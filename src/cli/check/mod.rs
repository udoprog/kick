pub(crate) mod cargo;
pub(crate) mod ci;
mod readme;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::time::Duration;

use crate::error::{Context, Error, Message, Result};
use clap::Parser;
use fanfare::{Diagnostic, Scope};
use relative_path::RelativePath;
use semver::Version;

use crate::KICK_TOML;
use crate::actions::latest::{self, LatestVersions};
use crate::cargo::Package;
use crate::changes::{self, Change};
use crate::ctxt::{Ctxt, Paths};
use crate::manifest;
use crate::model::{Repo, UpdateParams};
use crate::overlay;
use crate::urls::{self, Test as UrlTest, UrlError, Urls};
use crate::version_groups::{self, ResolvedGroups};
use crate::workspace::Crates;

use crate::cli::WithRepos;

/// How long to wait for the answer to each URL.
const URL_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Default, Debug, Parser)]
pub(crate) struct Opts {
    /// Fetch every URL the documentation links to, and report the ones which
    /// are broken.
    #[arg(long)]
    url_checks: bool,
    /// Enable or disable check lints for this run (`id`, `+id`, or `-id`).
    #[arg(
        long = "lint",
        short = 'L',
        value_name = "LINT",
        value_delimiter = ',',
        allow_hyphen_values = true
    )]
    pub(crate) lints: Vec<String>,
}

/// Check the selected repos, staging changes for what needs fixing.
///
/// Returns the number of bad URLs found, which are left for the user to fix.
pub(crate) async fn entry<'repo>(with_repos: &mut WithRepos<'repo>, opts: &Opts) -> Result<usize> {
    let scope = with_repos.scope().clone();
    let urls = std::sync::Mutex::new(Urls::default());
    let latest = latest_actions(&scope, &with_repos.cx);
    check_root_manifest(&with_repos.cx)?;

    // Each finding stands by itself, so those made before an error are kept.
    with_repos.run_keeping(
        "check",
        format_args!("check: {opts:?}"),
        |scope, cx, repo| {
            let mut local_urls = Urls::default();
            let result = check(scope, cx, repo, &mut local_urls, latest.as_ref());
            urls.lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend(local_urls);
            result
        },
    )?;

    let urls = urls.into_inner().unwrap_or_else(|e| e.into_inner());

    let paths = with_repos.cx.paths;

    let mut problems = report_bad_urls(
        &scope,
        paths,
        urls.bad_urls().map(|(url, test)| {
            let message = match &test.error {
                Some(error) => format!("bad url `{url}`: {error}"),
                None => format!("bad url `{url}`"),
            };

            (message, test)
        }),
    )?;

    if opts.url_checks && urls.check_urls() > 0 {
        let bad = scope
            .step("checking urls")
            .run_async(|step| async move { url_checks(&step, paths, urls).await })
            .await?;
        problems = problems.saturating_add(bad);
    }

    Ok(problems)
}

/// The exit code of `kick check` when it leaves anything to fix, distinct
/// from errors (1) and command line usage errors (2, from clap).
pub(crate) const FINDINGS: u8 = 3;

/// Test if a check leaves work to do once changes have been applied: changes
/// which are staged but not saved, or problems which kick doesn't fix, of which
/// `problems` are those returned by [`entry`].
pub(crate) fn leaves_work(cx: &Ctxt<'_>, problems: usize) -> bool {
    cx.can_save() || problems > 0 || changes::unfixed_problems(cx) > 0
}

/// Get the latest versions of the actions used by the repos which are checked
/// for ci, through the cache, warning about each configuration file which
/// still uses `[actions.latest]` and about failed lookups.
///
/// Failing to get them never fails the check, actions are then not upgraded
/// beyond what `[actions.latest]` says.
fn latest_actions(scope: &Scope, cx: &Ctxt<'_>) -> Option<LatestVersions> {
    let repos = cx
        .repos()
        .filter(|repo| {
            cx.config.is_enabled(repo, crate::lints::CI)
                && cx.config.is_enabled(repo, crate::lints::CI_ACTION_VERSIONS)
        })
        .collect::<Vec<_>>();

    if repos.is_empty() {
        return None;
    }

    let deprecated = repos
        .iter()
        .flat_map(|repo| cx.config.action_latest(repo))
        .map(|latest| latest.source.as_path())
        .collect::<BTreeSet<&Path>>();

    for path in deprecated {
        tracing::warn!("{}", latest::deprecation_warning(path));
    }

    match latest::latest_versions(scope, cx, repos, false) {
        Ok(versions) => {
            for warning in latest::failure_warnings(&versions) {
                tracing::warn!("{warning}");
            }

            Some(versions)
        }
        Err(error) => {
            tracing::warn!(
                "Failed to get the latest versions of actions, not upgrading them: {error:#}"
            );
            None
        }
    }
}

/// Check the configuration file in the root of the project, unless the root is
/// a repo which it is checked with.
fn check_root_manifest(cx: &Ctxt<'_>) -> Result<()> {
    let is_root = |repo: &Repo| repo.path().normalize().as_str().is_empty();
    let mut repos = cx.repos().peekable();

    if repos.peek().is_none() || repos.any(is_root) {
        return Ok(());
    }

    if !cx.config.is_base_enabled(crate::lints::CONFIG) {
        return Ok(());
    }

    check_manifest(cx, RelativePath::new(KICK_TOML))
}

/// Stage the update of the configuration file at `path` if it is outdated.
fn check_manifest(cx: &Ctxt<'_>, path: &RelativePath) -> Result<()> {
    let path = path.normalize();

    if !cx.config.outdated.iter().any(|p| p.normalize() == path) {
        return Ok(());
    }

    // NB: Absolute, since staged changes can be saved from another directory.
    let files = match manifest::fix::update(
        cx.fs,
        &overlay::key(cx.fs, &cx.to_path(&path)),
        cx.paths.home,
    ) {
        Ok(files) => files,
        // NB: The file still works as far as it can be loaded, so this
        // shouldn't prevent the rest from being checked.
        Err(error) => {
            tracing::warn!("{}", error.display_chain());
            return Ok(());
        }
    };

    if !files.is_empty() {
        cx.change(Change::UpdateManifest { path, files })?;
    }

    Ok(())
}

/// Report bad URLs, each a message and where it was found, sorted by place and
/// returning how many there are.
///
/// The documentation of a crate is read both for its own README and for that of
/// its repo, so the same place is only reported once.
fn report_bad_urls<'a>(
    scope: &Scope,
    paths: Paths<'_>,
    bad: impl IntoIterator<Item = (String, &'a UrlTest)>,
) -> Result<usize> {
    let mut places = BTreeMap::new();

    for (message, test) in bad {
        let (line, column, string) =
            changes::temporary_line_fix(&test.file, test.range.start, test.line_offset)?;

        places.insert((&test.path, line, column, message), string);
    }

    let count = places.len();

    for ((path, line, column, message), string) in places {
        scope.emit(
            Diagnostic::error(message)
                .file(paths.display(path))
                .line(line)
                .column(column)
                .note(string.trim()),
        );
    }

    Ok(count)
}

#[tracing::instrument(skip_all)]
fn check(
    scope: &Scope,
    cx: &Ctxt<'_>,
    repo: &Repo,
    urls: &mut Urls,
    latest: Option<&LatestVersions>,
) -> Result<()> {
    if cx.config.is_enabled(repo, crate::lints::CONFIG) {
        check_manifest(cx, &repo.path().join(KICK_TOML))?;
    }

    let crates = scope
        .step("opening workspace")
        .run(|_| repo.workspace(cx))?;
    check_crates(scope, cx, repo, crates, urls, latest)
}

/// Check a repo with the given workspace, staging changes for what needs
/// fixing.
///
/// Actions are upgraded to the versions in `latest`, see [`ci::build`].
pub(crate) fn check_crates(
    scope: &Scope,
    cx: &Ctxt<'_>,
    repo: &Repo,
    crates: &Crates,
    urls: &mut Urls,
    latest: Option<&LatestVersions>,
) -> Result<()> {
    let primary_manifest = crates.primary_package()?;
    let primary_package = primary_manifest.ensure_package()?;
    let primary_params = cx.crate_params(crates, primary_package, repo)?;
    let repo_url = repo.web_url().map(|url| url.to_string());

    let group_versions = version_group_mismatches(cx, repo, crates)?;

    let packages: Vec<_> = crates.packages().collect();
    let pkg_total = packages.len();

    warn_unknown_crates(cx, repo, crates)?;

    scope.step("checking Cargo.toml").run(|step| {
        for (idx, manifest) in packages.iter().enumerate() {
            if pkg_total > 1 {
                step.progress(idx.saturating_add(1), pkg_total);
            }

            let rust_version = primary_package.rust_version(crates);

            let package = manifest.ensure_package()?;
            let name = package.name()?;
            let documentation = documentation(cx, repo, crates, primary_package, package)?;

            let existing =
                cx.config
                    .crate_lint_str(repo, name, crate::lints::CARGO_DOCUMENTATION, "existing");

            let update_params = UpdateParams {
                license: Some(cx.config.license(repo, name)),
                readme: Some(readme::README_MD),
                repository: repo_url.as_deref(),
                documentation: documentation.as_deref(),
                replace_documentation: existing == Some("replace"),
                authors: cx.config.authors(repo, name),
            };

            cargo::work_cargo_toml(
                cx,
                crates,
                manifest,
                &update_params,
                rust_version,
                group_versions.get(name),
            )?;
        }

        Ok::<_, Error>(())
    })?;

    if cx.config.is_enabled(repo, crate::lints::CI) {
        scope.step("checking CI workflows").run(|_| {
            ci::build(cx, primary_manifest, repo, crates, latest).context(Message::CiChange)
        })?;
    }

    let is_readme_enabled = |name| cx.config.is_crate_enabled(repo, name, crate::lints::README);
    let root_readme = is_readme_enabled(primary_package.name()?);
    let mut readmes = Vec::new();

    for (idx, manifest) in packages.iter().enumerate() {
        let Some(package) = manifest.as_package() else {
            continue;
        };

        if package.is_publish(crates) && is_readme_enabled(package.name()?) {
            readmes.push((idx, manifest, package));
        }
    }

    if root_readme || !readmes.is_empty() {
        scope.step("checking README.md").run(|step| {
            if root_readme {
                readme::build(
                    step,
                    cx,
                    repo.path(),
                    repo,
                    crates,
                    primary_manifest,
                    &primary_params,
                    urls,
                    true,
                    false,
                    true,
                )?;
            }

            for (idx, manifest, package) in readmes {
                if pkg_total > 1 {
                    step.progress(idx.saturating_add(1), pkg_total);
                }

                let params = cx.crate_params(crates, package, repo)?;

                readme::build(
                    step,
                    cx,
                    manifest.dir(),
                    repo,
                    crates,
                    manifest,
                    &params,
                    urls,
                    manifest.dir() != repo.path(),
                    true,
                    manifest.dir() == primary_manifest.dir(),
                )?;
            }

            Ok::<_, Error>(())
        })?;
    }

    Ok(())
}

/// The documentation link configured for a package, `None` if there is none or
/// the lint is disabled for it.
///
/// One which is set for the whole repo names the `primary` package, whichever
/// package it is for.
fn documentation(
    cx: &Ctxt<'_>,
    repo: &Repo,
    crates: &Crates,
    primary: Package<'_>,
    package: Package<'_>,
) -> Result<Option<String>> {
    let name = package.name()?;

    if !cx
        .config
        .is_crate_enabled(repo, name, crate::lints::CARGO_DOCUMENTATION)
    {
        return Ok(None);
    }

    let (template, package) = if let Some(template) = cx.config.crate_documentation(repo, name) {
        (template, package)
    } else if let Some(template) = cx.config.documentation(repo) {
        (template, primary)
    } else {
        return Ok(None);
    };

    let variables = cx.config.crate_variables(repo, name);
    let params = cx.params(crates, package, repo, variables)?;
    Ok(Some(template.render(&params)?))
}

/// Warn about crates which are configured, but which the repo doesn't have.
fn warn_unknown_crates(cx: &Ctxt<'_>, repo: &Repo, crates: &Crates) -> Result<()> {
    let mut known = BTreeSet::new();

    for package in crates.packages().filter_map(|m| m.as_package()) {
        known.insert(package.name()?);
    }

    for name in cx.config.unknown_crates(repo, &known) {
        let known = known.iter().copied().collect::<Vec<_>>().join(", ");

        tracing::warn!(
            "{}: configuration for unknown crate `{name}`, the crates are: {known}",
            cx.display(repo.path()),
        );
    }

    Ok(())
}

/// Find crates whose version disagree with the rest of their
/// `[[version_group]]`, and the version they are expected to have.
fn version_group_mismatches(
    cx: &Ctxt<'_>,
    repo: &Repo,
    crates: &Crates,
) -> Result<HashMap<String, Version>> {
    let groups = cx.config.version_groups(repo);

    if groups.is_empty() {
        return Ok(HashMap::new());
    }

    let workspace_version = version_groups::workspace_version(crates)?;
    let mut known = BTreeSet::new();
    let mut versions = Vec::new();

    for manifest in crates.packages() {
        let Some(package) = manifest.as_package() else {
            continue;
        };

        let name = package.name()?;
        known.insert(name);

        if !package.is_publish(crates) {
            continue;
        }

        let version = version_groups::package_version(package, workspace_version.as_ref())?;
        versions.push((name, version.version().cloned()));
    }

    let releasable = versions
        .iter()
        .map(|(name, _)| *name)
        .collect::<BTreeSet<_>>();
    let groups = ResolvedGroups::resolve(groups, &known, &releasable)?;

    Ok(version_groups::mismatches(
        &groups,
        versions.iter().map(|(name, v)| (*name, v.as_ref())),
    ))
}

/// Perform url checks, returning the number of URLs which failed.
async fn url_checks(scope: &Scope, paths: Paths<'_>, urls: Urls) -> Result<usize> {
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);

    let total = urls.check_urls();
    let client = urls::client(URL_TIMEOUT)?;
    let checks = urls.check_urls_task(&client, 3, tx);
    tokio::pin!(checks);
    let mut count = 1;
    let mut completed = false;
    let mut failed = Vec::new();

    scope.progress(0, total);

    loop {
        tokio::select! {
            result = checks.as_mut(), if !completed => {
                result?;
                completed = true;
            }
            result = rx.recv() => {
                let Some(result) = result else {
                    break;
                };

                failed.extend(result);

                scope.progress(count, total);
                count = count.saturating_add(1);
            }
        }
    }

    report_bad_urls(
        scope,
        paths,
        failed.iter().flat_map(|UrlError { url, cause, tests }| {
            tests
                .iter()
                .map(move |test| (format!("bad url `{url}`: {cause}"), test))
        }),
    )?;

    if !failed.is_empty() {
        scope.result(format!("{} bad", failed.len()));
    }

    Ok(failed.len())
}

#[cfg(test)]
mod tests {
    use fanfare::testing::Recorder;
    use nondestructive::yaml;
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    use crate::changes::{Change, Warning};
    use crate::config::{self, Distribution, Os};
    use crate::ctxt::{Ctxt, Paths};
    use crate::env::Env;
    use crate::model::Repo;
    use crate::overlay::Overlay;
    use crate::system::{Git, System};
    use crate::templates::Templating;
    use crate::urls::Urls;
    use crate::worktree::tests::git;

    #[test]
    fn primary_package_from_directory_without_origin() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("beta");

        for name in ["alpha", "beta"] {
            fs::create_dir_all(root.join(name).join("src")).unwrap();
            fs::write(
                root.join(name).join("Cargo.toml"),
                format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
            )
            .unwrap();
            fs::write(root.join(name).join("src/lib.rs"), "").unwrap();
        }

        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"alpha\", \"beta\"]\n",
        )
        .unwrap();

        git(dir.path(), &["init", "-q", root.to_str().unwrap()]);

        with_repo(&root, |cx, repo| {
            assert!(repo.url().is_none());

            let crates = repo.workspace(cx).unwrap();
            let primary = crates.primary_package().unwrap();
            assert_eq!(primary.ensure_package().unwrap().name().unwrap(), "beta");

            super::check(&Recorder::new(), cx, repo, &mut Urls::default(), None).unwrap();
        });
    }

    /// The documentation of a crate in the root of a repo is read twice, for
    /// the README of the repo and for that of the crate.
    #[test]
    fn bad_urls_are_reported_once_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("name");

        let up = crate::urls::tests::serve(|_| Some(200));
        let down = crate::urls::tests::refused();

        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"name\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(
            root.join("src/lib.rs"),
            format!(
                "//! See <{down}/b>.\n//!\n//! See <{up}/ok> and <ftp://example.com/>.\n//!\n//! See <{down}/a> and <{down}/b>.\n"
            ),
        )
        .unwrap();

        git(dir.path(), &["init", "-q", root.to_str().unwrap()]);

        with_repo(&root, |cx, repo| {
            let mut urls = Urls::default();
            super::check(&Recorder::new(), cx, repo, &mut urls, None).unwrap();
            assert_eq!(urls.check_urls(), 3);
            assert_eq!(urls.bad_urls().count(), 2);

            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();

            let (failed, shown) = fanfare::testing::record(|scope| {
                runtime.block_on(super::url_checks(scope, cx.paths, urls))
            });
            assert_eq!(failed.unwrap(), 2);

            let shown = shown
                .diagnostics()
                .iter()
                .map(|d| {
                    let (message, _) = d.message().split_once(": ").unwrap();
                    (d.line().unwrap(), message.to_owned())
                })
                .collect::<Vec<_>>();

            assert_eq!(
                shown,
                [
                    (1, format!("bad url `{down}/b`")),
                    (5, format!("bad url `{down}/a`")),
                    (5, format!("bad url `{down}/b`")),
                ]
            );
        });
    }

    /// The `Cargo.toml` that checking a package with the given `origin` and
    /// extra `[package]` lines leaves behind.
    fn checked_manifest(origin: &str, package: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("name");

        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/lib.rs"), "").unwrap();

        let original = format!(
            "[package]\nname = \"name\"\nversion = \"0.1.0\"\nedition = \"2024\"\n{package}"
        );
        fs::write(root.join("Cargo.toml"), &original).unwrap();

        git(dir.path(), &["init", "-q", root.to_str().unwrap()]);
        git(&root, &["remote", "add", "origin", origin]);

        fixed_manifest(&root).unwrap_or(original)
    }

    #[test]
    fn package_repository_has_no_git_suffix() {
        let expected = "repository = \"https://github.com/owner/name\"\n";

        for origin in [
            "git@github.com:owner/name.git",
            "https://github.com/owner/name.git",
            "https://github.com/owner/name",
        ] {
            for package in [
                "",
                expected,
                "repository = \"https://github.com/owner/name.git\"\n",
            ] {
                let manifest = checked_manifest(origin, package);
                assert!(
                    manifest.contains(expected),
                    "origin {origin:?}, package {package:?}:\n{manifest}"
                );
            }
        }
    }

    #[test]
    fn package_repository_from_configured_url_has_no_git_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("name");

        fs::create_dir_all(path.join("src")).unwrap();
        fs::write(path.join("src/lib.rs"), "").unwrap();
        fs::write(
            path.join("Cargo.toml"),
            "[package]\nname = \"name\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(
            root.join("Kick.toml"),
            "[repo.\"name\"]\nurl = \"https://github.com/owner/name.git\"\n",
        )
        .unwrap();

        git(&root, &["init", "-q", path.to_str().unwrap()]);

        let manifest = fixed_manifest(&root).unwrap();
        assert!(
            manifest.contains("repository = \"https://github.com/owner/name\"\n"),
            "{manifest}"
        );
    }

    #[test]
    fn redundant_homepage_is_removed_with_git_suffix_in_origin() {
        let manifest = checked_manifest(
            "git@github.com:owner/name.git",
            "homepage = \"https://github.com/owner/name\"\n",
        );
        assert!(!manifest.contains("homepage"), "{manifest}");
    }

    #[test]
    fn package_params_resolve_inherited_fields() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("name");

        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/lib.rs"), "").unwrap();
        fs::write(
            root.join("Cargo.toml"),
            r#"
            [workspace.package]
            version = "1.2.3"
            rust-version = "1.85"
            homepage = "https://example.com"
            keywords = ["a", "b"]
            license = "MIT"

            [package]
            name = "name"
            version.workspace = true
            rust-version.workspace = true
            homepage.workspace = true
            keywords.workspace = true
            description = "Hello"
            "#,
        )
        .unwrap();

        git(dir.path(), &["init", "-q", root.to_str().unwrap()]);

        with_repo(&root, |cx, repo| {
            let variables = crate::cli::variables::variables(cx, repo).unwrap();
            let package = variables["package"].as_table().unwrap();
            assert_eq!(package["version"].as_str(), Some("1.2.3"));
            assert_eq!(package["rust_version"].as_str(), Some("1.85"));
            assert_eq!(package["homepage"].as_str(), Some("https://example.com"));
            assert_eq!(package["description"].as_str(), Some("Hello"));
            assert_eq!(package["keywords"].as_array().unwrap().len(), 2);
            // Not inherited by the package.
            assert!(!package.contains_key("license"));
        });
    }

    #[test]
    fn ci_uses_inherited_rust_version() {
        for (workspace, package) in [
            ("", "rust-version = \"1.70\""),
            ("rust-version = \"1.70\"", "rust-version.workspace = true"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap().join("name");

            fs::create_dir_all(root.join("src")).unwrap();
            fs::create_dir_all(root.join(".github/workflows")).unwrap();
            fs::write(root.join("src/lib.rs"), "").unwrap();
            fs::write(
                root.join("Cargo.toml"),
                format!(
                    "[package]\nname = \"name\"\n{package}\n\n[workspace.package]\n{workspace}\n"
                ),
            )
            .unwrap();
            fs::write(
                root.join(".github/workflows/ci.yml"),
                r#"
name: CI
on: push
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
    - uses: dtolnay/rust-toolchain@1.60
"#,
            )
            .unwrap();

            git(dir.path(), &["init", "-q", root.to_str().unwrap()]);

            let mut reported = Vec::new();

            with_repo(&root, |cx, repo| {
                super::check(&Recorder::new(), cx, repo, &mut Urls::default(), None).unwrap();

                for change in cx.changes.lock().unwrap().iter() {
                    if let Change::BadWorkflow { edits, .. } = &change.change {
                        reported.extend(edits.changes().map(|c| c.reason().to_owned()));
                    }
                }
            });

            let expected =
                "Outdated rust version in rust-toolchain action: got `1.60` but expected `1.70`";
            assert!(
                reported.iter().any(|reason| reason == expected),
                "{package}: {reported:?}"
            );
        }
    }

    /// Check a repo with the given `Kick.toml` and workflows, returning what
    /// is warned about and the workflows as they are changed.
    fn checked_workflows(
        kick: &str,
        workflows: &[(&str, &str)],
    ) -> (Vec<String>, BTreeMap<String, String>) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("name");
        let path = root.join(".github/workflows");

        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(&path).unwrap();
        fs::write(root.join("src/lib.rs"), "").unwrap();
        fs::write(root.join("Kick.toml"), format!("kick = \"1.0\"\n{kick}")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"name\"\nversion = \"0.1.0\"\nrust-version = \"1.70\"\n\n[features]\na = []\n",
        )
        .unwrap();

        for (name, content) in workflows {
            fs::write(path.join(name), content).unwrap();
        }

        git(dir.path(), &["init", "-q", root.to_str().unwrap()]);

        let mut warnings = Vec::new();
        let mut changed = BTreeMap::new();

        with_repo(&root, |cx, repo| {
            super::check(&Recorder::new(), cx, repo, &mut Urls::default(), None).unwrap();

            for warning in cx.warnings().iter() {
                let path = warning.path().file_name().unwrap_or_default();

                warnings.push(match warning {
                    Warning::WorkflowNotUnderstood { error, .. } => format!("{path}: {error}"),
                    Warning::WorkflowLeftOut { used, .. } => format!("{path}: not {used}"),
                    Warning::WrongWorkflowName { actual, .. } => format!("{path}: name {actual}"),
                    Warning::ActionMissingKey { key, .. } => format!("{path}: key {key}"),
                    Warning::MissingFeature {
                        feature,
                        is_fixable,
                        ..
                    } => format!("{path}: feature {feature}, fixable: {is_fixable}"),
                    _ => continue,
                });
            }

            for change in cx.changes().iter() {
                match &change.change {
                    Change::MissingWorkflow { id, .. } => warnings.push(format!("missing {id}")),
                    Change::BadWorkflow { path, .. } => {
                        let content = cx.read_path_to_string(&cx.to_path(path)).unwrap();
                        let name = path.file_name().unwrap().to_owned();
                        changed.insert(name, content.unwrap());
                    }
                    _ => {}
                }
            }
        });

        (warnings, changed)
    }

    const OUTDATED: &str = "on: push
jobs:
  test:
    runs-on: [self-hosted, linux]
    steps:
    - uses: dtolnay/rust-toolchain@1.60
";

    #[test]
    fn workflow_which_is_not_understood_leaves_the_rest_to_be_checked() {
        let (warnings, changed) = checked_workflows(
            "[workflows.ci]\nbranch = \"main\"\n[workflows.off]\ndisable = true\n",
            &[
                ("a.yml", "on: push\njobs:\n  test:\n    steps: []\n"),
                ("b.yml", "- not\n- a workflow\n"),
                ("c.yml", "jobs: [\n"),
                ("ci.yaml", OUTDATED),
                ("off.yml", "jobs: [\n"),
            ],
        );

        assert_eq!(warnings.len(), 3, "{warnings:?}");
        assert_eq!(warnings[0], "a.yml: Building job `test`: Missing runs-on");
        assert_eq!(warnings[1], "b.yml: Root is not a mapping");
        assert!(warnings[2].contains("Reading YAML file"), "{warnings:?}");

        assert_eq!(changed.keys().collect::<Vec<_>>(), ["ci.yaml"]);
        let ci = &changed["ci.yaml"];
        assert!(ci.contains("rust-toolchain@1.70"), "{ci}");
        assert!(ci.contains("branches"), "{ci}");
    }

    #[test]
    fn workflow_which_another_file_is_used_for_is_warned_about() {
        let empty = "on: push\njobs: {}\n";

        let (warnings, _) = checked_workflows(
            "[workflows.off]\ndisable = true\n",
            &[
                ("ci.yaml", empty),
                ("ci.yml", empty),
                ("off.yaml", empty),
                ("off.yml", empty),
                ("one.yaml", empty),
            ],
        );

        assert_eq!(warnings, ["ci.yaml: not ./.github/workflows/ci.yml"]);
    }

    #[test]
    fn name_of_a_workflow_is_only_required_if_it_is_configured() {
        let ci = |name: &str| format!("{name}on: push\njobs: {{}}\n");

        assert_eq!(
            checked_workflows("", &[("ci.yml", &ci(""))]),
            (Vec::new(), BTreeMap::new())
        );

        let kick = "[workflows.ci]\nname = \"CI\"\n";

        for (name, expected) in [
            ("", Some("name: CI\n")),
            ("name:\n", Some("name: CI\n")),
            ("name: CI\n", None),
        ] {
            let (warnings, changed) = checked_workflows(kick, &[("ci.yml", &ci(name))]);
            assert_eq!(warnings, [""; 0]);
            assert_eq!(changed.get("ci.yml").cloned(), expected.map(ci), "{name}");
        }

        let (warnings, changed) = checked_workflows(kick, &[("ci.yml", &ci("name: Test\n"))]);
        assert_eq!(warnings, ["ci.yml: name Test"]);
        assert!(changed.is_empty());
    }

    #[test]
    fn events_are_only_changed_to_configure_them() {
        let ci = |on: &str| format!("on: {on}\njobs: {{}}\n");

        for on in ["push", "[push, pull_request]", "\n  - push"] {
            assert_eq!(
                checked_workflows("", &[("ci.yml", &ci(on))]),
                (Vec::new(), BTreeMap::new())
            );
        }

        let (warnings, _) = checked_workflows("", &[("ci.yml", &ci("1"))]);
        assert_eq!(warnings, ["ci.yml: key on"]);

        let kick = "[workflows.ci]\nbranch = \"main\"\n";

        for (on, others) in [
            ("push", &[][..]),
            ("[pull_request, push]", &["pull_request"]),
            ("workflow_dispatch", &["workflow_dispatch"]),
        ] {
            let (warnings, changed) = checked_workflows(kick, &[("ci.yml", &ci(on))]);
            assert_eq!(warnings, [""; 0]);

            let doc = yaml::from_slice(&changed["ci.yml"]).unwrap();
            let root = doc.as_ref().as_mapping().unwrap();
            let on = root.get("on").unwrap().as_mapping().unwrap();
            assert_eq!(on.len(), others.len() + 1, "{changed:?}");

            let push = on.get("push").unwrap().as_mapping().unwrap();
            let branches = push.get("branches").unwrap().as_sequence().unwrap();
            assert_eq!(branches.get(0).unwrap().as_str(), Some("main"));

            for other in others {
                assert!(on.get(other).unwrap().is_null(), "{changed:?}");
            }
        }
    }

    #[test]
    fn unknown_features_are_only_fixable_where_they_can_be_removed() {
        for (steps, is_fixable) in [
            ("    - run: cargo check -F bad\n", true),
            (
                "    - run: |\n        cargo check -F bad\n        true\n",
                false,
            ),
            ("    - run: cargo check -F ${{ matrix.one }}\n", true),
            ("    - run: cargo check -F ${{ matrix.several }}\n", false),
            ("    - run: cargo check ${{ matrix.args }}\n", true),
            ("    - run: cargo check -F ${{ matrix.excluded }}\n", false),
        ] {
            let ci = format!(
                "on: push
jobs:
  test:
    runs-on: ubuntu-latest
    strategy:
      matrix:
        {}
    steps:
{steps}",
                match steps {
                    s if s.contains("one") => "one: [bad]",
                    s if s.contains("several") => "several: ['a,bad']",
                    s if s.contains("excluded") =>
                        "{excluded: [bad], os: [a, b], exclude: [{excluded: bad, os: b}]}",
                    _ => "args: [-F bad]",
                }
            );

            let (warnings, _) = checked_workflows("", &[("ci.yml", &ci)]);
            let expected = format!("ci.yml: feature bad, fixable: {is_fixable}");
            assert_eq!(warnings, [expected], "{steps}");
        }
    }

    #[test]
    fn site_badge_requires_distinct_homepage() {
        let site_badge = |package: &str| {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap().join("name");

            fs::create_dir_all(root.join("src")).unwrap();
            fs::write(root.join("src/lib.rs"), "//! Hello.\n").unwrap();
            fs::write(
                root.join("Cargo.toml"),
                format!("[package]\nname = \"name\"\nversion = \"0.1.0\"\n{package}"),
            )
            .unwrap();
            fs::write(
                root.join("Kick.toml"),
                r#"
                kick = "1.0"

                [[badge]]
                alt = "github"
                src = "github.svg"
                href = "https://github.com/{{package.repo}}"
                height = "20"

                [[badge]]
                id = "site"
                alt = "site"
                src = "site.svg"
                if = "package.homepage and package.homepage != package.repository"
                href = "{{package.homepage}}"
                height = "20"
                "#,
            )
            .unwrap();

            git(dir.path(), &["init", "-q", root.to_str().unwrap()]);
            let origin = "git@github.com:owner/name.git";
            git(&root, &["remote", "add", "origin", origin]);

            let mut found = Vec::new();

            with_repo(&root, |cx, repo| {
                super::check(&Recorder::new(), cx, repo, &mut Urls::default(), None).unwrap();

                for change in cx.changes.lock().unwrap().iter() {
                    if let Change::UpdateLib { lib: file, .. }
                    | Change::UpdateReadme { readme: file, .. } = &change.change
                    {
                        let text = file.lines().map(|l| l.to_string()).collect::<String>();
                        assert!(text.contains("github.svg"), "{text}");
                        assert!(!text.contains("]()"), "{text}");
                        found.push(text.contains("(https://example.com/name/)"));
                    }
                }
            });

            // Both the crate documentation and the readme are generated.
            assert_eq!(found.len(), 2);
            assert_eq!(found[0], found[1]);
            found[0]
        };

        assert!(site_badge(
            "homepage = \"https://example.com/name/\"\nrepository = \"https://github.com/owner/name\"\n"
        ));

        for package in [
            "",
            "homepage = \"\"\n",
            "repository = \"https://github.com/owner/name\"\n",
            "homepage = \"https://github.com/owner/name\"\nrepository = \"https://github.com/owner/name\"\n",
        ] {
            assert!(!site_badge(package), "{package}");
        }
    }

    /// Each crate is checked against its own license and authors, and one
    /// which inherits its license only has it reported.
    #[test]
    fn crates_are_checked_against_their_own_settings() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("main");

        for (name, license) in [
            ("main", "license = \"MIT\""),
            ("data", "license = \"MIT\""),
            ("right", "license = \"Zlib\""),
            ("inherits", "license.workspace = true"),
        ] {
            fs::create_dir_all(root.join(name).join("src")).unwrap();
            fs::write(root.join(name).join("src/lib.rs"), "").unwrap();
            fs::write(
                root.join(name).join("Cargo.toml"),
                format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n{license}\n"),
            )
            .unwrap();
        }

        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"main\", \"data\", \"right\", \"inherits\"]\n\
             [workspace.package]\nlicense = \"MIT\"\n",
        )
        .unwrap();

        fs::write(
            root.join("Kick.toml"),
            "license = \"MIT\"\nauthors = [\"one\"]\ndisabled = [\"ci\", \"readme\"]\n\
             [crate.data]\nlicense = \"MIT AND Unicode-3.0\"\nauthors = [\"two\"]\n\
             [crate.right]\nlicense = \"Zlib\"\n\
             [crate.inherits]\nlicense = \"ISC\"\n",
        )
        .unwrap();

        git(dir.path(), &["init", "-q", root.to_str().unwrap()]);

        let mut found = BTreeMap::new();

        with_repo(&root, |cx, repo| {
            super::check(&Recorder::new(), cx, repo, &mut Urls::default(), None).unwrap();

            for change in cx.changes.lock().unwrap().iter() {
                if let Change::CargoTomlIssues {
                    path,
                    cargo: Some(cargo),
                    issues,
                } = &change.change
                {
                    let license = issues
                        .iter()
                        .map(|issue| issue.to_string())
                        .filter(|issue| issue.starts_with("package.license"))
                        .collect::<Vec<_>>();

                    found.insert(
                        path.normalize().to_string(),
                        (license, cargo.to_toml_string()),
                    );
                }
            }
        });

        let (issues, main) = &found["main/Cargo.toml"];
        assert!(issues.is_empty(), "{issues:?}");
        assert!(main.contains("license = \"MIT\"\n"), "{main}");
        assert!(main.contains("authors = [\"one\"]\n"), "{main}");

        let (issues, data) = &found["data/Cargo.toml"];
        assert_eq!(issues, &["package.license: wrong"]);
        assert!(
            data.contains("license = \"MIT AND Unicode-3.0\"\n"),
            "{data}"
        );
        assert!(data.contains("authors = [\"one\", \"two\"]\n"), "{data}");

        let (issues, right) = &found["right/Cargo.toml"];
        assert!(issues.is_empty(), "{issues:?}");
        assert!(right.contains("license = \"Zlib\"\n"), "{right}");

        let (issues, inherits) = &found["inherits/Cargo.toml"];
        assert_eq!(issues, &["package.license: wrong in `[workspace.package]`"]);
        assert!(
            inherits.contains("license.workspace = true\n"),
            "{inherits}"
        );
    }

    /// Check the single repo loaded from `root`, returning its `Cargo.toml` if
    /// the check changes it.
    fn fixed_manifest(root: &Path) -> Option<String> {
        let mut fixed = None;

        with_repo(root, |cx, repo| {
            super::check(&Recorder::new(), cx, repo, &mut Urls::default(), None).unwrap();

            for change in cx.changes.lock().unwrap().iter() {
                if let Change::CargoTomlIssues {
                    cargo: Some(cargo), ..
                } = &change.change
                {
                    fixed = Some(cargo.to_toml_string());
                }
            }
        });

        fixed
    }

    /// Call `f` with the single repo loaded from `root`.
    fn with_repo(root: &Path, f: impl FnOnce(&Ctxt<'_>, &Repo)) {
        let templating = Templating::new().unwrap();
        let defaults = config::defaults();

        let paths = Paths {
            root,
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };

        let loaded =
            config::load_all_with(&crate::testing::real(), paths, &templating, &defaults, None);
        assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);

        let git_command = Git::new("git".into());
        let (repos, _) = crate::cli::collect_repos(
            &fanfare::testing::Recorder::new(),
            &crate::testing::real(),
            &loaded.config,
            root,
            Some(&git_command),
        )
        .unwrap();
        assert_eq!(repos.len(), 1);

        let system = System::default();
        let env = Env::new();

        let cx = Ctxt {
            fs: &crate::testing::real(),
            term: Arc::new(AtomicBool::new(false)),
            system: &system,
            git_credentials: &None,
            os: Os::Linux,
            dist: Distribution::Other,
            paths,
            config: &loaded.config,
            repos: &repos,
            rustc_version: None,
            warnings: std::sync::Mutex::new(Vec::new()),
            changes: std::sync::Mutex::new(Vec::new()),
            env: &env,
            overlay: Overlay::new(&crate::testing::real()),
        };

        f(&cx, &repos[0]);
    }
}
