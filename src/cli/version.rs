use std::collections::{BTreeSet, HashMap, HashSet};

use anyhow::{Context, Result, bail};
use clap::Parser;
use nondestructive::toml::{TableMut, Value};
use semver::{Comparator, Op, Prerelease, Version, VersionReq};

use crate::cargo;
use crate::changes::{Change, ReleasePackage};
use crate::cli::WithRepos;
use crate::cli::check;
use crate::ctxt::Ctxt;
use crate::model::Repo;
use crate::release::{Date, ReleaseOpts};
use crate::urls::Urls;
use crate::version_groups::{self, PackageVersion, ResolvedGroups};

#[derive(Default, Debug, Parser)]
pub(crate) struct Opts {
    /// Set an exact version, in [crate=]version form.
    ///
    /// `--exact <version>` sets every selected crate (all publishable crates
    /// when none are named) to that version, while `--exact <crate>=<version>`
    /// sets a single crate. Either way, a crate in a `[[version_group]]` pulls
    /// in its whole group unless `--no-group` is given.
    #[arg(long, alias = "override")]
    exact: Vec<String>,
    /// Perform a major version bump.
    #[arg(long)]
    major: bool,
    /// Perform a minor version bump.
    #[arg(long)]
    minor: bool,
    /// Perform a patch bump.
    #[arg(long)]
    patch: bool,
    /// Perform a breaking bump under Cargo's semver: major, or minor on
    /// `0.y.z`, or patch on `0.0.z`.
    #[arg(long, conflicts_with_all = ["major", "minor", "patch", "feature", "fix"])]
    breaking: bool,
    /// Perform a compatible feature bump under Cargo's semver: minor, or patch
    /// on `0.y.z`. Fails on `0.0.z`, where every bump is breaking.
    #[arg(long, conflicts_with_all = ["major", "minor", "patch", "fix"])]
    feature: bool,
    /// Perform a compatible fix bump under Cargo's semver: patch. Fails on
    /// `0.0.z`, where every bump is breaking.
    #[arg(long, conflicts_with_all = ["major", "minor", "patch"])]
    fix: bool,
    /// Set a prerelease string.
    #[arg(long)]
    pre: Option<String>,
    /// Make a commit with the new version with the message `Release
    /// <version>`, and tag it `<version>`.
    ///
    /// When only some of the crates are named, or the changed crates end up
    /// with different versions, the message names every crate whose version changes, like
    /// `Release foo-1.2.0, bar-0.3.0`, and each of them is tagged
    /// `<crate>-<version>`. The crates of a `[[version_group]]` are one entry,
    /// named after the group's `name` or else its first published crate.
    /// Naming every crate which changes with none named, all at one version,
    /// makes the same release as naming none.
    #[arg(long)]
    commit: bool,
    /// Print the planned version changes, the files which would be saved and
    /// the release commit without recording any change.
    #[arg(long)]
    dry_run: bool,
    /// Don't check the repo with the changed versions, which stages fixes for
    /// anything `kick check` finds along with the version changes.
    #[arg(long)]
    no_check: bool,
    /// Ignore `[[version_group]]` configuration, and only change the version of
    /// the selected crates rather than every crate in their version group.
    #[arg(long)]
    no_group: bool,
    /// Verify that the version being released, as given through `--version` or
    /// `KICK_VERSION`, matches the version in `Cargo.toml`, and fail if it
    /// doesn't.
    ///
    /// A version which names a crate or `[[version_group]]`, like the
    /// `trug-0.1.4` tags made by `--commit`, is compared to the version of that
    /// crate or every crate in that group. Otherwise it is compared to the
    /// version of the primary crate.
    #[arg(long)]
    verify: bool,
    /// The version to check with `--verify`, which takes priority over
    /// `KICK_VERSION`. This is a wobbly version, see `kick help define`.
    #[arg(long, value_name = "VERSION", requires = "verify")]
    version: Option<String>,
    /// Filter crate names to bump.
    ///
    /// Crates in the same `[[version_group]]` as a selected crate are also
    /// bumped to the same version unless `--no-group` is specified.
    crates: Vec<String>,
}

impl Opts {
    /// Test if the command only reports, so it records no changes.
    pub(crate) fn is_read_only(&self) -> bool {
        self.verify || self.dry_run || !self.is_change()
    }

    fn is_change(&self) -> bool {
        self.major
            || self.minor
            || self.patch
            || self.intent().is_some()
            || self.pre.is_some()
            || !self.exact.is_empty()
    }

    /// The positional part to bump, if any.
    fn part(&self) -> Option<Part> {
        if self.major {
            Some(Part::Major)
        } else if self.minor {
            Some(Part::Minor)
        } else if self.patch {
            Some(Part::Patch)
        } else {
            None
        }
    }

    /// The Cargo semver intent to bump for, if any.
    fn intent(&self) -> Option<Intent> {
        if self.breaking {
            Some(Intent::Breaking)
        } else if self.feature {
            Some(Intent::Feature)
        } else if self.fix {
            Some(Intent::Fix)
        } else {
            None
        }
    }
}

pub(crate) fn entry<'repo>(with_repos: &mut WithRepos<'repo>, opts: &Opts) -> Result<()> {
    if opts.verify && (opts.is_change() || opts.commit || opts.dry_run) {
        bail!(
            "`--verify` cannot be combined with `--major`, `--minor`, `--patch`, `--breaking`, `--feature`, `--fix`, `--pre`, `--exact`, `--commit` or `--dry-run`"
        );
    }

    if opts.commit && !opts.is_change() {
        bail!(
            "`--commit` requires one of `--major`, `--minor`, `--patch`, `--breaking`, `--feature`, `--fix`, `--pre` or `--exact`"
        );
    }

    let mut version_set = VersionSet {
        part: opts.part(),
        intent: opts.intent(),
        pre: match &opts.pre {
            Some(pre) if !pre.is_empty() => {
                Some(Prerelease::new(pre).with_context(|| pre.clone())?)
            }
            Some(..) => Some(Prerelease::EMPTY),
            _ => None,
        },
        ..VersionSet::default()
    };

    // Parse explicit version upgrades.
    for version in &opts.exact {
        if let Some((id, version)) = version.split_once('=') {
            version_set
                .crates
                .insert(id.to_string(), Version::parse(version)?);
        } else {
            version_set.any = Some(Version::parse(version)?);
        }
    }

    let filter = opts
        .crates
        .iter()
        .map(|s| s.as_str())
        .collect::<HashSet<_>>();

    with_repos.run(
        "bump version",
        format_args!("version: {opts:?}"),
        |cx, repo| {
            crate::tui::set_step("processing versions");
            version(cx, opts, repo, &version_set, &filter)
        },
    )?;

    Ok(())
}

/// Verify that `version` matches the version of every crate it is for: the
/// crate, or the crates of the version group, named by `name`, or else the
/// `primary` crate.
///
/// Returns a line describing what was verified.
fn verify(
    packages: &[Candidate],
    groups: &ResolvedGroups,
    tag: &str,
    name: Option<&str>,
    primary: Option<&str>,
    version: &Version,
) -> Result<String> {
    let checked = packages
        .iter()
        .filter(|p| match name {
            Some(name) => p.name == name || groups.entry_of(&p.name) == Some(name),
            None => primary == Some(p.name.as_str()),
        })
        .collect::<Vec<_>>();

    if checked.is_empty() {
        bail!(
            "Version `{tag}` is named `{}`, which is not a crate or version group in the workspace",
            name.unwrap_or_default()
        );
    }

    let mut mismatches = Vec::new();

    for p in &checked {
        match p.version.version() {
            Some(v) if v == version => {}
            Some(v) => mismatches.push(format!("`{}` has version {v}", p.name)),
            None => mismatches.push(format!("`{}` has no version", p.name)),
        }
    }

    if !mismatches.is_empty() {
        bail!(
            "Version `{tag}` ({version}) does not match Cargo.toml: {}",
            mismatches.join(", ")
        );
    }

    let names = checked
        .iter()
        .map(|p| p.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");

    Ok(format!("{tag}: matches version {version} of {names}"))
}

/// The entries named by a release commit in its per-crate form: every crate
/// whose version is changed, including those pulled in by a version group or
/// the workspace version, ordered by name.
///
/// The members of a version group are one entry, named after the group or
/// else the first published crate listed in it.
fn release_packages(
    versions: &HashMap<String, VersionChange>,
    groups: &ResolvedGroups,
) -> Vec<ReleasePackage> {
    versions
        .iter()
        .map(|(name, change)| {
            let name = groups.entry_of(name).unwrap_or(name);
            (name, &change.new)
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|(name, version)| ReleasePackage {
            name: name.to_owned(),
            version: version.clone(),
        })
        .collect()
}

/// Test if the release commit names its entries, which it does when the
/// changed crates end up with different versions, or when the named crates
/// don't cover every crate which would change with no crates named.
///
/// Naming every crate, with every one ending up at the same version, makes the
/// same release as naming none.
fn is_per_crate_release(
    candidates: &[Candidate],
    groups: &ResolvedGroups,
    filter: &HashSet<&str>,
    version_set: &VersionSet,
    versions: &HashMap<String, VersionChange>,
) -> bool {
    let distinct = versions
        .values()
        .map(|change| &change.new)
        .collect::<HashSet<_>>();

    if distinct.len() > 1 {
        return true;
    }

    if filter.is_empty() {
        return false;
    }

    // Compare against what would change with no crates named. If that can't be
    // planned, the named crates can't be said to cover it.
    let Ok(all) = plan(candidates, groups, &HashSet::new(), version_set) else {
        return true;
    };

    all.versions != *versions
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct VersionChange {
    old: Version,
    new: Version,
}

/// A crate which is a candidate for having its version changed.
#[derive(Debug, Clone)]
struct Candidate {
    name: String,
    version: PackageVersion,
}

/// The planned version changes.
#[derive(Debug, Default)]
struct Plan {
    /// Version changes for each crate.
    versions: HashMap<String, VersionChange>,
    /// The new `[workspace.package] version`, if it should change.
    workspace: Option<Version>,
}

/// Plan version changes for the given candidates.
fn plan(
    candidates: &[Candidate],
    groups: &ResolvedGroups,
    filter: &HashSet<&str>,
    version_set: &VersionSet,
) -> Result<Plan> {
    let by_name = candidates
        .iter()
        .map(|c| (c.name.as_str(), c))
        .collect::<HashMap<_, _>>();

    let is_selected = |name: &str| {
        if filter.is_empty() || filter.contains(name) {
            return true;
        }

        groups
            .group_of(name)
            .is_some_and(|group| group.iter().any(|m| filter.contains(m.as_str())))
    };

    // Expand overrides to cover every member of a group.
    let mut overrides = HashMap::<&str, (&str, &Version)>::new();

    for (name, version) in &version_set.crates {
        let members = match groups.group_of(name) {
            Some(group) => group.iter().map(String::as_str).collect::<Vec<_>>(),
            None => vec![name.as_str()],
        };

        for member in members {
            if let Some((other, existing)) = overrides.insert(member, (name, version))
                && existing != version
            {
                bail!(
                    "Conflicting version overrides for version group containing `{member}`: {other}={existing} and {name}={version}"
                );
            }
        }
    }

    let mut versions = HashMap::new();
    // Bump bases which have no compatible bump for the requested intent.
    let mut unstable = BTreeSet::new();

    for candidate in candidates {
        let name = candidate.name.as_str();

        if !is_selected(name) {
            continue;
        }

        let current = candidate.version.version();

        if version_set.is_bump() {
            let base = match groups.group_of(name) {
                Some(group) => group
                    .iter()
                    .flat_map(|m| by_name.get(m.as_str())?.version.version())
                    .max(),
                None => current,
            };

            let Some(base) = base else {
                continue;
            };

            if let Some(intent) = version_set.intent
                && intent.part(base).is_none()
            {
                let what = match groups.entry_of(name) {
                    Some(entry) => format!("version group `{entry}` ({base})"),
                    None => format!("`{name}` ({base})"),
                };

                unstable.insert(what);
                continue;
            }

            let to = version_set.bump(base)?;

            tracing::trace!(
                name,
                from = base.to_string(),
                to = to.to_string(),
                "Bump version"
            );

            versions.insert(
                name.to_string(),
                VersionChange {
                    old: current.unwrap_or(&to).clone(),
                    new: to,
                },
            );

            continue;
        }

        let version = overrides
            .get(name)
            .map(|(_, v)| *v)
            .or(version_set.any.as_ref());

        if let Some(version) = version {
            tracing::trace!(?name, version = ?version.to_string(), "Set version");

            versions.insert(
                name.to_string(),
                VersionChange {
                    old: current.unwrap_or(version).clone(),
                    new: version.clone(),
                },
            );
        }
    }

    if let Some(intent) = version_set.intent
        && !unstable.is_empty()
    {
        let flag = intent.flag();
        let what = unstable.into_iter().collect::<Vec<_>>().join(", ");
        bail!(
            "`{flag}` has no compatible bump for a 0.0.z version: {what}. Every bump of a 0.0.z version is breaking for Cargo, so use `--breaking`, or `--patch` to bump the patch version explicitly"
        );
    }

    // Crates which inherit their version from the workspace all share one
    // version, so changing one of them changes the workspace version.
    let mut workspace = None::<(&str, Version)>;

    for candidate in candidates {
        if !candidate.version.is_inherited() {
            continue;
        }

        let Some(change) = versions.get(&candidate.name) else {
            continue;
        };

        match &workspace {
            Some((other, version)) if *version != change.new => {
                bail!(
                    "Crates `{other}` and `{}` inherit their version from the workspace but would get different versions: {version} and {}",
                    candidate.name,
                    change.new
                );
            }
            Some(..) => {}
            None => {
                workspace = Some((&candidate.name, change.new.clone()));
            }
        }
    }

    let workspace = workspace.map(|(_, v)| v);

    if let Some(new) = &workspace {
        for candidate in candidates {
            if candidate.version.is_inherited() && !versions.contains_key(&candidate.name) {
                versions.insert(
                    candidate.name.clone(),
                    VersionChange {
                        old: candidate.version.version().unwrap_or(new).clone(),
                        new: new.clone(),
                    },
                );
            }
        }
    }

    Ok(Plan {
        versions,
        workspace,
    })
}

#[tracing::instrument(skip_all)]
fn version(
    cx: &Ctxt<'_>,
    opts: &Opts,
    repo: &Repo,
    version_set: &VersionSet,
    filter: &HashSet<&str>,
) -> Result<()> {
    let workspace = repo.workspace(cx)?;
    let workspace_version = version_groups::workspace_version(workspace)?;

    let mut packages = Vec::new();
    let mut candidates = Vec::new();
    let mut known = BTreeSet::new();

    for manifest in workspace.manifests() {
        let Some(package) = manifest.as_package() else {
            continue;
        };

        let name = package.name()?;
        known.insert(name);

        let candidate = Candidate {
            name: name.to_owned(),
            version: version_groups::package_version(package, workspace_version.as_ref())?,
        };

        if package.is_publish() {
            candidates.push(candidate.clone());
        }

        packages.push(candidate);
    }

    let groups = if opts.no_group {
        ResolvedGroups::default()
    } else {
        let releasable = candidates
            .iter()
            .map(|c| c.name.as_str())
            .collect::<BTreeSet<_>>();
        ResolvedGroups::resolve(cx.config.version_groups(repo), &known, &releasable)?
    };

    if opts.verify {
        let release_opts = ReleaseOpts::with_version(opts.version.clone());
        let Some(version) = release_opts.try_env_argument(cx.env, Date::today()?)? else {
            bail!("`--verify` requires a version through `--version` or KICK_VERSION");
        };

        let primary = match version.name() {
            Some(..) => None,
            None => Some(workspace.primary_package()?.ensure_package()?.name()?),
        };

        let line = verify(
            &packages,
            &groups,
            &version.tag(),
            version.name(),
            primary,
            &version.semver()?,
        )?;

        println!("{}: {line}", cx.display(repo.path()));
        return Ok(());
    }

    if !opts.is_change() {
        for line in listing(&candidates, &groups, filter) {
            println!("{}: {line}", cx.display(repo.path()));
        }

        return Ok(());
    }

    let plan = plan(&candidates, &groups, filter, version_set)?;

    for line in report(&candidates, workspace_version.as_ref(), &plan) {
        println!("{}: {line}", cx.display(repo.path()));
    }

    let Plan {
        versions,
        workspace: new_workspace_version,
    } = plan;

    let mut workspace_version_updated = false;

    for manifest in workspace.manifests() {
        let mut changed_manifest = false;
        let mut replaced = Vec::new();
        let mut modified = manifest.clone();

        if let Some(package) = manifest.as_package() {
            let name = package.name()?;

            if let Some(VersionChange { old, new: version }) = versions.get(name) {
                let root = cx.to_path(modified.dir());
                let old_string = old.to_string();
                let version_string = version.to_string();

                for replacement in cx.config.version(repo) {
                    if matches!(&replacement.package_name, Some(id) if id != name) {
                        continue;
                    }

                    replaced.extend(
                        replacement
                            .replace_in(&cx.overlay, &root, "version", &old_string, &version_string)
                            .context("Failed to replace version string")?,
                    );
                }

                let inherited =
                    version_groups::package_version(package, None).is_ok_and(|v| v.is_inherited());

                if !inherited && package.version() != Some(version_string.as_str()) {
                    modified
                        .ensure_package_mut()?
                        .insert_version(&version_string)?;
                    changed_manifest = true;
                }
            }
        }

        if let Some(mut root) = modified.root_mut() {
            changed_manifest |= modify_manifest_table(&mut root, &versions)?;

            if let Some(mut workspace) = root
                .get_into_mut(cargo::WORKSPACE)
                .and_then(|d| d.into_table_mut())
            {
                changed_manifest |= modify_manifest_table(&mut workspace, &versions)?;

                if let Some(new) = &new_workspace_version
                    && let Some(mut version) = workspace
                        .get_into_mut("package")
                        .and_then(|p| p.into_table_mut())
                        .and_then(|p| p.get_into_mut("version"))
                    && let Some(old) = version.as_ref().as_str()
                {
                    workspace_version_updated = true;
                    let new = new.to_string();

                    if old != new {
                        version.set_string(new);
                        changed_manifest = true;
                    }
                }
            }
        }

        if changed_manifest {
            cx.change(Change::SavePackage { manifest: modified })?;
        }

        for replaced in replaced {
            cx.change(Change::Replace { replaced })?;
        }
    }

    if let Some(new) = &new_workspace_version
        && !workspace_version_updated
    {
        bail!("Cannot set workspace version to {new}: no `[workspace.package] version` found");
    }

    update_locks(cx, workspace, &versions)?;

    if opts.commit {
        let per_crate = is_per_crate_release(&candidates, &groups, filter, version_set, &versions);

        let (path, version, packages) = if !per_crate {
            let manifest = workspace.primary_package()?;
            let primary = manifest.ensure_package()?;

            let version = versions
                .get(primary.name()?)
                .context("Missing version for primary package")?
                .new
                .clone();

            (manifest.dir().to_owned(), version, Vec::new())
        } else {
            let packages = release_packages(&versions, &groups);

            let Some(first) = packages.first() else {
                bail!("No crates to release");
            };

            (repo.path().to_owned(), first.version.clone(), packages)
        };

        cx.change(Change::ReleaseCommit {
            path,
            version,
            packages,
        })?;
    }

    if !opts.no_check {
        // Check the workspace as it is with the staged version changes, so
        // that fixes are staged against the changed versions.
        let crates = repo.require_workspace(cx)?;
        let mut urls = Urls::default();

        // Actions are only upgraded by `kick check`, which looks up their
        // latest versions.
        check::check_crates(cx, repo, &crates, &mut urls, None)
            .context("Checking with the changed versions")?;
    }

    Ok(())
}

/// The name of the lock file cargo keeps next to a workspace root.
const CARGO_LOCK: &str = "Cargo.lock";

/// Stage updates to the tracked `Cargo.lock` files of the workspace, so the
/// versions of workspace packages in them match the changed manifests.
///
/// Otherwise the next cargo command rewrites the lock, which then is left out
/// of a release commit and makes `cargo publish` refuse a dirty checkout.
///
/// The entries are rewritten directly rather than with `cargo update
/// --workspace`, so that no registry dependency can move and no network or
/// registry index is needed. A missing lock is not created, and one which is
/// not tracked by git is left alone.
fn update_locks(
    cx: &Ctxt<'_>,
    workspace: &crate::workspace::Crates,
    versions: &HashMap<String, VersionChange>,
) -> Result<()> {
    if versions.is_empty() {
        return Ok(());
    }

    let mut seen = BTreeSet::new();

    for manifest in workspace.manifests() {
        let path = manifest.dir().join(CARGO_LOCK);

        if !seen.insert(path.clone()) {
            continue;
        }

        let Some(lock) = cx.read_to_string(&path)? else {
            continue;
        };

        let full = cx.to_path(&path);

        if let Some(git) = cx.system.git.first() {
            let dir = full.parent().context("lock file has no parent")?;

            if !git
                .is_tracked(dir, std::path::Path::new(CARGO_LOCK))
                .with_context(|| format!("Testing if {} is tracked", cx.display(&path)))?
            {
                tracing::debug!(path = %cx.display(&path), "Leaving untracked lock file alone");
                continue;
            }
        }

        let Some((content, packages)) =
            update_lock(&lock, versions).with_context(|| cx.display(&path).to_string())?
        else {
            continue;
        };

        cx.change(Change::UpdateLock {
            path,
            packages,
            content,
        })?;
    }

    Ok(())
}

/// Update the versions of the workspace packages in `versions` in the content
/// of a `Cargo.lock`, along with the dependencies which name them by version.
///
/// Packages from a registry or any other source are left untouched, since
/// only workspace packages have no `source`.
///
/// Returns the new content and the names of the updated packages, or `None`
/// if nothing changes.
fn update_lock(
    lock: &str,
    versions: &HashMap<String, VersionChange>,
) -> Result<Option<(String, Vec<String>)>> {
    let mut doc = nondestructive::toml::from_slice(lock).context("Parsing lock file")?;

    let Some(mut packages) = doc
        .as_mut()
        .into_table_mut()
        .and_then(|root| root.get_into_mut("package"))
        .and_then(|packages| packages.into_array_mut())
    else {
        return Ok(None);
    };

    let mut updated = BTreeSet::new();

    for index in 0..packages.len() {
        let Some(mut package) = packages
            .get_mut(index)
            .and_then(|package| package.into_table_mut())
        else {
            continue;
        };

        if package.contains_key("source") {
            continue;
        }

        let Some(name) = package.as_ref().get("name").and_then(|v| v.as_str()) else {
            continue;
        };

        let name = name.to_owned();

        if let Some(change) = versions.get(&name)
            && change.old != change.new
            && let Some(mut version) = package.get_mut("version")
            && version.as_ref().as_str() == Some(change.old.to_string().as_str())
        {
            updated.insert(name);
            version.set_string(change.new.to_string());
        }
    }

    // Dependencies only name a version when more than one package by that
    // name is locked, as `name version` for a workspace package.
    for index in 0..packages.len() {
        let Some(mut deps) = packages
            .get_mut(index)
            .and_then(|package| package.into_table_mut())
            .and_then(|package| package.get_into_mut("dependencies"))
            .and_then(|deps| deps.into_array_mut())
        else {
            continue;
        };

        for index in 0..deps.len() {
            let Some(mut dep) = deps.get_mut(index) else {
                continue;
            };

            let Some((name, version)) = dep.as_ref().as_str().and_then(|d| d.split_once(' '))
            else {
                continue;
            };

            if let Some(change) = versions.get(name)
                && version == change.old.to_string()
                && updated.contains(name)
            {
                let new = format!("{name} {}", change.new);
                dep.set_string(new);
            }
        }
    }

    if updated.is_empty() {
        return Ok(None);
    }

    Ok(Some((doc.to_string(), updated.into_iter().collect())))
}

/// List the current version of each selected candidate.
fn listing(
    candidates: &[Candidate],
    groups: &ResolvedGroups,
    filter: &HashSet<&str>,
) -> Vec<String> {
    let mut lines = Vec::new();

    for candidate in candidates {
        let name = candidate.name.as_str();

        if !filter.is_empty() && !filter.contains(name) {
            continue;
        }

        let mut line = format!("{name} {}", display_version(candidate.version.version()));
        let mut notes = Vec::new();

        if candidate.version.is_inherited() {
            notes.push(String::from("workspace"));
        }

        if let Some(group) = groups.group_of(name) {
            notes.push(format!("group: {}", group.join(", ")));
        }

        if !notes.is_empty() {
            line.push_str(&format!(" ({})", notes.join("; ")));
        }

        lines.push(line);
    }

    lines
}

/// Report the version change of each crate and of the workspace in a plan.
fn report(candidates: &[Candidate], workspace: Option<&Version>, plan: &Plan) -> Vec<String> {
    let mut lines = Vec::new();

    if let Some(new) = &plan.workspace {
        lines.push(change_line("[workspace.package] version", workspace, new));
    }

    for candidate in candidates {
        if let Some(change) = plan.versions.get(&candidate.name) {
            lines.push(change_line(
                &candidate.name,
                candidate.version.version(),
                &change.new,
            ));
        }
    }

    lines
}

fn change_line(what: &str, old: Option<&Version>, new: &Version) -> String {
    if old == Some(new) {
        format!("{what} {new} (unchanged)")
    } else {
        format!("{what} {} -> {new}", display_version(old))
    }
}

fn display_version(version: Option<&Version>) -> String {
    match version {
        Some(version) => version.to_string(),
        None => String::from("(none)"),
    }
}

/// A part of a version to bump.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    Major,
    Minor,
    Patch,
}

/// The kind of change a bump is for under Cargo's semver, where the leftmost
/// non-zero part of a version is the breaking one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Intent {
    Breaking,
    Feature,
    Fix,
}

impl Intent {
    /// The part to bump on `from` for this intent, or `None` if there is no
    /// compatible bump, which is the case for features and fixes on `0.0.z`.
    fn part(self, from: &Version) -> Option<Part> {
        match (self, from.major, from.minor) {
            (Intent::Breaking, 0, 0) => Some(Part::Patch),
            (Intent::Breaking, 0, _) => Some(Part::Minor),
            (Intent::Breaking, _, _) => Some(Part::Major),
            (Intent::Feature | Intent::Fix, 0, 0) => None,
            (Intent::Feature, 0, _) => Some(Part::Patch),
            (Intent::Feature, _, _) => Some(Part::Minor),
            (Intent::Fix, _, _) => Some(Part::Patch),
        }
    }

    /// The command line flag for this intent.
    fn flag(self) -> &'static str {
        match self {
            Intent::Breaking => "--breaking",
            Intent::Feature => "--feature",
            Intent::Fix => "--fix",
        }
    }
}

#[derive(Debug, Default)]
struct VersionSet {
    any: Option<Version>,
    crates: HashMap<String, Version>,
    part: Option<Part>,
    intent: Option<Intent>,
    pre: Option<Prerelease>,
}

impl VersionSet {
    fn is_bump(&self) -> bool {
        self.part.is_some() || self.intent.is_some() || self.pre.is_some()
    }

    /// Bump the given version.
    fn bump(&self, from: &Version) -> Result<Version> {
        let part = match self.intent {
            Some(intent) => Some(intent.part(from).with_context(|| {
                format!(
                    "`{}` has no compatible bump for version {from}",
                    intent.flag()
                )
            })?),
            None => self.part,
        };

        let mut to = from.clone();

        if let Some(part) = part {
            let overflow = || format!("Bumping version {from} overflows");

            match part {
                Part::Major => {
                    to.major = to.major.checked_add(1).with_context(overflow)?;
                    to.minor = 0;
                    to.patch = 0;
                }
                Part::Minor => {
                    to.minor = to.minor.checked_add(1).with_context(overflow)?;
                    to.patch = 0;
                }
                Part::Patch => {
                    to.patch = to.patch.checked_add(1).with_context(overflow)?;
                }
            }

            to.pre = Prerelease::default();
        }

        if let Some(pre) = &self.pre {
            to.pre = pre.clone();
        }

        Ok(to)
    }
}

/// Modify the dependency tables of a manifest or `[workspace]` table, and
/// those of its `[target.<cfg>]` tables.
fn modify_manifest_table(
    table: &mut TableMut<'_>,
    versions: &HashMap<String, VersionChange>,
) -> Result<bool> {
    let mut changed = false;

    if let Some(mut targets) = table
        .get_mut(cargo::TARGET)
        .and_then(|t| t.into_table_mut())
    {
        for cfg in keys(&targets) {
            if let Some(mut target) = targets.get_mut(&cfg).and_then(|t| t.into_table_mut()) {
                changed |= modify_dependency_tables(&mut target, versions)?;
            }
        }
    }

    changed |= modify_dependency_tables(table, versions)?;
    Ok(changed)
}

/// Modify each kind of dependency table in `table`.
fn modify_dependency_tables(
    table: &mut TableMut<'_>,
    versions: &HashMap<String, VersionChange>,
) -> Result<bool> {
    let mut changed = false;

    for key in cargo::DEPS {
        if let Some(mut deps) = table.get_mut(key).and_then(|d| d.into_table_mut()) {
            changed |= modify_dependencies(&mut deps, versions)?;
        }
    }

    Ok(changed)
}

/// The keys of a table.
fn keys(table: &TableMut<'_>) -> Vec<String> {
    table
        .as_ref()
        .iter()
        .map(|(key, _)| key.to_owned())
        .collect()
}

/// Extract package name.
fn package_name<'a>(key: &'a str, dep: Value<'a>) -> &'a str {
    if let Some(value) = dep
        .as_table()
        .and_then(|t| t.get("package"))
        .and_then(|v| v.as_str())
    {
        return value;
    }

    key
}

/// Modify dependencies in place.
fn modify_dependencies(
    deps: &mut TableMut<'_>,
    versions: &HashMap<String, VersionChange>,
) -> Result<bool> {
    let mut changed = false;

    for key in keys(deps) {
        let Some(dep) = deps.as_ref().get(&key) else {
            continue;
        };

        let Some(VersionChange { old, new }) = versions.get(package_name(&key, dep)) else {
            continue;
        };

        let Some(existing) = find_version(dep) else {
            continue;
        };

        let existing = existing
            .as_str()
            .context("found version was not a string")?
            .to_owned();

        let new = modify_version_req(&existing, old, new)?;

        if existing == new {
            continue;
        }

        let Some(mut dep) = deps.get_mut(&key) else {
            continue;
        };

        if dep.as_ref().as_str().is_some() {
            dep.set_string(new);
        } else if let Some(mut version) =
            dep.into_table_mut().and_then(|t| t.get_into_mut("version"))
        {
            version.set_string(new);
        } else {
            continue;
        }

        changed = true;
    }

    Ok(changed)
}

/// Find the value corresponding to the version in use: the dependency itself
/// if it is a string, else its `version` key.
fn find_version(dep: Value<'_>) -> Option<Value<'_>> {
    if dep.as_str().is_some() {
        return Some(dep);
    }

    dep.as_table()?.get("version")
}

/// Parse and return a modified version requirement.
fn modify_version_req(req: &str, o: &Version, n: &Version) -> Result<String> {
    let mut req = VersionReq::parse(req)?;

    // Special case: we don't want to expand single caret requirements.
    if let &[
        Comparator {
            op: Op::Caret,
            major,
            minor: Some(minor),
            patch: Some(patch),
            ref pre,
        },
    ] = &req.comparators[..]
        && (o.major == major || o.minor == minor || o.patch == patch || o.pre != *pre)
    {
        let mut v = n.clone();
        v.build = Default::default();
        return Ok(v.to_string());
    }

    let mut modified = false;

    for c in req.comparators.iter_mut() {
        if c.major == o.major
            && c.minor.unwrap_or(0) == o.minor
            && c.patch.unwrap_or(0) == o.patch
            && c.pre == o.pre
        {
            c.major = n.major;
            c.minor = Some(n.minor);
            c.patch = Some(n.patch);
            c.pre = n.pre.clone();
            modified = true;
        }
    }

    if modified {
        return Ok(req.to_string());
    }

    // If old requirement matches, no need to modify it.
    if req.matches(n) {
        return Ok(req.to_string());
    }

    // If it doesn't match, it is weird. So just straight up replace it.
    let mut v = n.clone();
    v.build = Default::default();
    Ok(v.to_string())
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeSet, HashMap, HashSet};

    use clap::Parser;
    use semver::Version;

    use super::{
        Candidate, Intent, Opts, Part, Plan, VersionChange, VersionSet, is_per_crate_release,
        listing, modify_manifest_table, plan, release_packages, report, update_lock, verify,
    };
    use crate::changes::ReleasePackage;
    use crate::version_groups::{PackageVersion, ResolvedGroups, VersionGroup};

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    fn explicit(name: &str, version: &str) -> Candidate {
        Candidate {
            name: name.to_owned(),
            version: PackageVersion::Explicit(v(version)),
        }
    }

    fn inherited(name: &str, version: &str) -> Candidate {
        Candidate {
            name: name.to_owned(),
            version: PackageVersion::Inherited(Some(v(version))),
        }
    }

    fn groups(candidates: &[Candidate], groups: &[&[&str]]) -> ResolvedGroups {
        let groups = groups.iter().map(|g| (None, *g)).collect::<Vec<_>>();
        named_groups(candidates, &groups)
    }

    fn named_groups(
        candidates: &[Candidate],
        groups: &[(Option<&str>, &[&str])],
    ) -> ResolvedGroups {
        let known = candidates
            .iter()
            .map(|c| c.name.as_str())
            .collect::<BTreeSet<_>>();

        let groups = groups
            .iter()
            .map(|(name, g)| VersionGroup {
                name: name.map(str::to_owned),
                crates: g.iter().map(|s| (*s).to_owned()).collect(),
            })
            .collect::<Vec<_>>();

        ResolvedGroups::resolve(&groups, &known, &known).unwrap()
    }

    fn package(name: &str, version: &str) -> ReleasePackage {
        ReleasePackage {
            name: name.to_owned(),
            version: v(version),
        }
    }

    fn change(old: &str, new: &str) -> VersionChange {
        VersionChange {
            old: v(old),
            new: v(new),
        }
    }

    fn patch() -> VersionSet {
        VersionSet {
            part: Some(Part::Patch),
            ..VersionSet::default()
        }
    }

    fn intent(intent: Intent) -> VersionSet {
        VersionSet {
            intent: Some(intent),
            ..VersionSet::default()
        }
    }

    #[test]
    fn verify_named_crate() {
        let packages = [explicit("trug", "0.1.4"), explicit("trug-module", "0.1.1")];
        let groups = ResolvedGroups::default();

        let line = verify(
            &packages,
            &groups,
            "trug-0.1.4",
            Some("trug"),
            None,
            &v("0.1.4"),
        )
        .unwrap();
        assert_eq!(line, "trug-0.1.4: matches version 0.1.4 of trug");

        let line = verify(
            &packages,
            &groups,
            "trug-module-0.1.1",
            Some("trug-module"),
            None,
            &v("0.1.1"),
        )
        .unwrap();
        assert_eq!(
            line,
            "trug-module-0.1.1: matches version 0.1.1 of trug-module"
        );

        let error = verify(
            &packages,
            &groups,
            "trug-0.1.5",
            Some("trug"),
            None,
            &v("0.1.5"),
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            error,
            "Version `trug-0.1.5` (0.1.5) does not match Cargo.toml: `trug` has version 0.1.4"
        );

        let error = verify(
            &packages,
            &groups,
            "other-0.1.4",
            Some("other"),
            None,
            &v("0.1.4"),
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("named `other`, which is not a crate"),
            "{error}"
        );
    }

    #[test]
    fn verify_primary_crate() {
        let packages = [explicit("a", "1.0.0"), inherited("b", "2.0.0")];
        let groups = ResolvedGroups::default();

        let line = verify(&packages, &groups, "2.0.0", None, Some("b"), &v("2.0.0")).unwrap();
        assert_eq!(line, "2.0.0: matches version 2.0.0 of b");

        let error = verify(&packages, &groups, "1.0.0", None, Some("b"), &v("1.0.0"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("`b` has version 2.0.0"), "{error}");
    }

    #[test]
    fn verify_version_group() {
        let packages = [
            explicit("a", "1.0.0"),
            explicit("b", "1.0.0"),
            explicit("c", "0.5.0"),
        ];
        let groups = named_groups(&packages, &[(Some("ab"), &["a", "b"])]);

        let line = verify(
            &packages,
            &groups,
            "ab-1.0.0",
            Some("ab"),
            None,
            &v("1.0.0"),
        )
        .unwrap();
        assert_eq!(line, "ab-1.0.0: matches version 1.0.0 of a, b");

        let packages = [
            explicit("a", "1.0.0"),
            explicit("b", "1.1.0"),
            explicit("c", "0.5.0"),
        ];

        let error = verify(
            &packages,
            &groups,
            "ab-1.0.0",
            Some("ab"),
            None,
            &v("1.0.0"),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("`b` has version 1.1.0"), "{error}");
    }

    #[test]
    fn group_bump_uses_highest_version() {
        let candidates = [
            explicit("foo", "1.0.0"),
            explicit("foo-macros", "1.2.0"),
            explicit("bar", "0.1.0"),
        ];
        let groups = groups(&candidates, &[&["foo", "foo-macros"]]);
        let filter = HashSet::from(["foo"]);

        let Plan {
            versions,
            workspace,
        } = plan(&candidates, &groups, &filter, &patch()).unwrap();

        assert_eq!(versions.len(), 2);
        assert_eq!(versions["foo"], change("1.0.0", "1.2.1"));
        assert_eq!(versions["foo-macros"], change("1.2.0", "1.2.1"));
        assert_eq!(workspace, None);
    }

    #[test]
    fn release_packages_collapse_group_to_first_crate() {
        let candidates = [
            explicit("foo", "1.0.0"),
            explicit("foo-macros", "1.2.0"),
            explicit("bar", "0.1.0"),
        ];
        // Config order, not sorted order, decides the entry.
        let groups = groups(&candidates, &[&["foo-macros", "foo"]]);
        let filter = HashSet::from(["foo"]);

        let Plan { versions, .. } = plan(&candidates, &groups, &filter, &patch()).unwrap();

        assert_eq!(versions.len(), 2);
        assert!(is_per_crate_release(
            &candidates,
            &groups,
            &filter,
            &patch(),
            &versions
        ));
        assert_eq!(
            release_packages(&versions, &groups),
            [package("foo-macros", "1.2.1")]
        );
    }

    #[test]
    fn release_packages_skip_unpublished_first_crate() {
        let candidates = [explicit("foo", "1.0.0"), explicit("foo-macros", "1.2.0")];
        // `foo-internal` is known but not published, so it isn't a candidate.
        let known = BTreeSet::from(["foo", "foo-internal", "foo-macros"]);
        let releasable = BTreeSet::from(["foo", "foo-macros"]);
        let config = [VersionGroup {
            name: None,
            crates: ["foo-internal", "foo-macros", "foo"]
                .map(str::to_owned)
                .to_vec(),
        }];
        let groups = ResolvedGroups::resolve(&config, &known, &releasable).unwrap();
        let filter = HashSet::from(["foo"]);

        let Plan { versions, .. } = plan(&candidates, &groups, &filter, &patch()).unwrap();

        assert_eq!(
            release_packages(&versions, &groups),
            [package("foo-macros", "1.2.1")]
        );
    }

    #[test]
    fn release_packages_use_group_name() {
        let candidates = [explicit("foo", "1.0.0"), explicit("foo-macros", "1.2.0")];
        let groups = named_groups(&candidates, &[(Some("foo-suite"), &["foo", "foo-macros"])]);
        let filter = HashSet::from(["foo-macros"]);

        let Plan { versions, .. } = plan(&candidates, &groups, &filter, &patch()).unwrap();

        assert_eq!(
            release_packages(&versions, &groups),
            [package("foo-suite", "1.2.1")]
        );
    }

    #[test]
    fn release_packages_ungrouped() {
        let candidates = [explicit("foo", "1.0.0"), explicit("bar", "0.1.0")];
        let groups = ResolvedGroups::default();
        let filter = HashSet::from(["foo", "bar"]);

        let Plan { versions, .. } = plan(&candidates, &groups, &filter, &patch()).unwrap();

        assert!(is_per_crate_release(
            &candidates,
            &groups,
            &filter,
            &patch(),
            &versions
        ));
        assert_eq!(
            release_packages(&versions, &groups),
            [package("bar", "0.1.1"), package("foo", "1.0.1")]
        );
    }

    #[test]
    fn all_named_at_one_version_stays_bare() {
        let candidates = [explicit("foo", "1.0.0"), explicit("bar", "1.0.0")];
        let groups = ResolvedGroups::default();
        let filter = HashSet::from(["foo", "bar"]);

        let Plan { versions, .. } = plan(&candidates, &groups, &filter, &patch()).unwrap();

        assert_eq!(versions.len(), 2);
        assert!(!is_per_crate_release(
            &candidates,
            &groups,
            &filter,
            &patch(),
            &versions
        ));
    }

    #[test]
    fn all_named_through_group_stays_bare() {
        let candidates = [
            explicit("foo", "1.0.0"),
            explicit("foo-macros", "1.0.0"),
            explicit("bar", "1.0.0"),
        ];
        let groups = groups(&candidates, &[&["foo", "foo-macros"]]);
        // `foo-macros` is pulled in by its group.
        let filter = HashSet::from(["foo", "bar"]);

        let Plan { versions, .. } = plan(&candidates, &groups, &filter, &patch()).unwrap();

        assert_eq!(versions.len(), 3);
        assert!(!is_per_crate_release(
            &candidates,
            &groups,
            &filter,
            &patch(),
            &versions
        ));
    }

    #[test]
    fn all_named_through_workspace_stays_bare() {
        let candidates = [inherited("foo", "1.0.0"), inherited("bar", "1.0.0")];
        let groups = ResolvedGroups::default();
        // `bar` is pulled in by the workspace version.
        let filter = HashSet::from(["foo"]);

        let Plan { versions, .. } = plan(&candidates, &groups, &filter, &patch()).unwrap();

        assert_eq!(versions.len(), 2);
        assert!(!is_per_crate_release(
            &candidates,
            &groups,
            &filter,
            &patch(),
            &versions
        ));
    }

    #[test]
    fn subset_at_one_version_releases_per_crate() {
        let candidates = [explicit("foo", "1.0.0"), explicit("bar", "1.0.0")];
        let groups = ResolvedGroups::default();
        let filter = HashSet::from(["foo"]);

        let Plan { versions, .. } = plan(&candidates, &groups, &filter, &patch()).unwrap();

        assert!(is_per_crate_release(
            &candidates,
            &groups,
            &filter,
            &patch(),
            &versions
        ));
        assert_eq!(
            release_packages(&versions, &groups),
            [package("foo", "1.0.1")]
        );
    }

    #[test]
    fn all_named_at_different_versions_releases_per_crate() {
        let candidates = [explicit("foo", "1.0.0"), explicit("bar", "0.1.0")];
        let groups = ResolvedGroups::default();
        let filter = HashSet::from(["foo", "bar"]);

        let Plan { versions, .. } = plan(&candidates, &groups, &filter, &patch()).unwrap();

        assert!(is_per_crate_release(
            &candidates,
            &groups,
            &filter,
            &patch(),
            &versions
        ));
    }

    #[test]
    fn distinct_versions_release_per_crate() {
        let candidates = [
            explicit("foo", "1.0.0"),
            explicit("foo-macros", "1.2.0"),
            explicit("bar", "0.1.0"),
            explicit("baz", "0.4.0"),
            explicit("qux", "2.0.0"),
        ];
        let groups = named_groups(
            &candidates,
            &[
                (None, &["foo", "foo-macros"]),
                (Some("bq"), &["baz", "qux"]),
            ],
        );
        let filter = HashSet::new();

        let Plan { versions, .. } = plan(&candidates, &groups, &filter, &patch()).unwrap();

        assert_eq!(versions.len(), 5);
        assert!(is_per_crate_release(
            &candidates,
            &groups,
            &filter,
            &patch(),
            &versions
        ));
        assert_eq!(
            release_packages(&versions, &groups),
            [
                package("bar", "0.1.1"),
                package("bq", "2.0.1"),
                package("foo", "1.2.1"),
            ]
        );
    }

    #[test]
    fn same_version_without_filter_stays_bare() {
        let candidates = [
            explicit("foo", "1.0.0"),
            explicit("foo-macros", "1.0.0"),
            explicit("bar", "1.0.0"),
        ];
        let groups = groups(&candidates, &[&["foo", "foo-macros"]]);
        let filter = HashSet::new();

        let Plan { versions, .. } = plan(&candidates, &groups, &filter, &patch()).unwrap();

        assert_eq!(versions.len(), 3);
        assert!(!is_per_crate_release(
            &candidates,
            &groups,
            &filter,
            &patch(),
            &versions
        ));
    }

    #[test]
    fn no_group_bumps_individually() {
        let candidates = [explicit("foo", "1.0.0"), explicit("foo-macros", "1.2.0")];
        let groups = ResolvedGroups::default();
        let filter = HashSet::from(["foo"]);

        let plan = plan(&candidates, &groups, &filter, &patch()).unwrap();
        assert_eq!(plan.versions.len(), 1);
        assert_eq!(plan.versions["foo"], change("1.0.0", "1.0.1"));
    }

    #[test]
    fn group_override_applies_to_group() {
        let candidates = [
            explicit("foo", "1.0.0"),
            explicit("foo-macros", "1.2.0"),
            explicit("bar", "0.1.0"),
        ];
        let groups = groups(&candidates, &[&["foo", "foo-macros"]]);

        let mut set = VersionSet::default();
        set.crates.insert("foo".to_owned(), v("2.0.0"));

        let plan = plan(&candidates, &groups, &HashSet::new(), &set).unwrap();
        assert_eq!(plan.versions.len(), 2);
        assert_eq!(plan.versions["foo"].new, v("2.0.0"));
        assert_eq!(plan.versions["foo-macros"].new, v("2.0.0"));
    }

    #[test]
    fn bare_exact_version_applies_to_group() {
        let candidates = [
            explicit("foo", "1.0.0"),
            explicit("foo-macros", "1.2.0"),
            explicit("bar", "0.1.0"),
        ];
        let groups = groups(&candidates, &[&["foo", "foo-macros"]]);

        let set = VersionSet {
            any: Some(v("2.0.0")),
            ..VersionSet::default()
        };
        let filter = HashSet::from(["foo"]);

        let plan = plan(&candidates, &groups, &filter, &set).unwrap();
        assert_eq!(plan.versions.len(), 2);
        assert_eq!(plan.versions["foo"].new, v("2.0.0"));
        assert_eq!(plan.versions["foo-macros"].new, v("2.0.0"));
        assert!(!plan.versions.contains_key("bar"));
    }

    #[test]
    fn conflicting_group_overrides() {
        let candidates = [explicit("foo", "1.0.0"), explicit("foo-macros", "1.2.0")];
        let groups = groups(&candidates, &[&["foo", "foo-macros"]]);

        let mut set = VersionSet::default();
        set.crates.insert("foo".to_owned(), v("2.0.0"));
        set.crates.insert("foo-macros".to_owned(), v("2.1.0"));

        let error = plan(&candidates, &groups, &HashSet::new(), &set).unwrap_err();
        assert!(error.to_string().contains("Conflicting"), "{error}");

        // Agreeing overrides are fine.
        set.crates.insert("foo-macros".to_owned(), v("2.0.0"));
        assert!(plan(&candidates, &groups, &HashSet::new(), &set).is_ok());
    }

    #[test]
    fn inherited_members_update_workspace() {
        let candidates = [
            inherited("foo", "1.0.0"),
            explicit("foo-macros", "1.1.0"),
            inherited("bar", "1.0.0"),
        ];
        let groups = groups(&candidates, &[&["foo", "foo-macros"]]);
        let filter = HashSet::from(["foo-macros"]);

        let plan = plan(&candidates, &groups, &filter, &patch()).unwrap();
        assert_eq!(plan.workspace, Some(v("1.1.1")));
        assert_eq!(plan.versions["foo"], change("1.0.0", "1.1.1"));
        assert_eq!(plan.versions["foo-macros"], change("1.1.0", "1.1.1"));
        // `bar` shares the workspace version, so it changes too.
        assert_eq!(plan.versions["bar"], change("1.0.0", "1.1.1"));
    }

    #[test]
    fn inherited_conflict() {
        let candidates = [
            inherited("foo", "1.0.0"),
            explicit("foo-macros", "1.1.0"),
            inherited("bar", "1.0.0"),
        ];
        let groups = groups(&candidates, &[&["foo", "foo-macros"]]);

        let error = plan(&candidates, &groups, &HashSet::new(), &patch()).unwrap_err();
        assert!(error.to_string().contains("inherit"), "{error}");
    }

    #[test]
    fn listing_without_bump() {
        let candidates = [
            inherited("foo", "1.0.0"),
            explicit("foo-macros", "1.1.0"),
            explicit("bar", "0.1.0"),
            Candidate {
                name: "baz".to_owned(),
                version: PackageVersion::Missing,
            },
        ];
        let groups = groups(&candidates, &[&["foo", "foo-macros"]]);

        assert_eq!(
            listing(&candidates, &groups, &HashSet::new()),
            [
                "foo 1.0.0 (workspace; group: foo, foo-macros)",
                "foo-macros 1.1.0 (group: foo, foo-macros)",
                "bar 0.1.0",
                "baz (none)",
            ]
        );

        let filter = HashSet::from(["foo-macros", "bar"]);

        assert_eq!(
            listing(&candidates, &groups, &filter),
            ["foo-macros 1.1.0 (group: foo, foo-macros)", "bar 0.1.0"]
        );
    }

    #[test]
    fn override_reports_current_version() {
        let candidates = [
            explicit("foo", "1.0.0"),
            explicit("foo-macros", "1.2.0"),
            explicit("bar", "0.1.0"),
        ];
        let groups = groups(&candidates, &[&["foo", "foo-macros"]]);

        let mut set = VersionSet::default();
        set.crates.insert("foo".to_owned(), v("1.2.0"));

        let planned = plan(&candidates, &groups, &HashSet::new(), &set).unwrap();
        assert_eq!(planned.versions.len(), 2);
        assert_eq!(planned.versions["foo"], change("1.0.0", "1.2.0"));
        assert_eq!(planned.versions["foo-macros"], change("1.2.0", "1.2.0"));

        assert_eq!(
            report(&candidates, None, &planned),
            ["foo 1.0.0 -> 1.2.0", "foo-macros 1.2.0 (unchanged)"]
        );

        let set = VersionSet {
            any: Some(v("0.3.0")),
            ..VersionSet::default()
        };

        let plan = plan(
            &candidates,
            &ResolvedGroups::default(),
            &HashSet::new(),
            &set,
        )
        .unwrap();
        assert_eq!(plan.versions["bar"], change("0.1.0", "0.3.0"));
        assert_eq!(
            report(&candidates, None, &plan),
            [
                "foo 1.0.0 -> 0.3.0",
                "foo-macros 1.2.0 -> 0.3.0",
                "bar 0.1.0 -> 0.3.0"
            ]
        );
    }

    #[test]
    fn report_workspace_change() {
        let candidates = [
            inherited("foo", "1.0.0"),
            explicit("foo-macros", "1.1.0"),
            inherited("bar", "1.0.0"),
        ];
        let groups = groups(&candidates, &[&["foo", "foo-macros"]]);
        let filter = HashSet::from(["foo-macros"]);

        let plan = plan(&candidates, &groups, &filter, &patch()).unwrap();

        assert_eq!(
            report(&candidates, Some(&v("1.0.0")), &plan),
            [
                "[workspace.package] version 1.0.0 -> 1.1.1",
                "foo 1.0.0 -> 1.1.1",
                "foo-macros 1.1.0 -> 1.1.1",
                "bar 1.0.0 -> 1.1.1",
            ]
        );
    }

    const LOCK: &str = r#"# This file is automatically @generated by Cargo.
# It is not intended for manual editing.
version = 4

[[package]]
name = "serde"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "0000"

[[package]]
name = "trug"
version = "0.1.4"
dependencies = [
 "serde",
 "trug-module 0.1.1",
]

[[package]]
name = "trug-module"
version = "0.1.1"

[[package]]
name = "trug-module"
version = "0.1.1"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "1111"

[[package]]
name = "unrelated"
version = "0.1.1"
"#;

    #[test]
    fn lock_updates_member_entries() {
        let versions = HashMap::from([
            (String::from("trug"), change("0.1.4", "0.2.0")),
            (String::from("trug-module"), change("0.1.1", "0.2.0")),
        ]);

        let (content, packages) = update_lock(LOCK, &versions).unwrap().unwrap();
        assert_eq!(packages, ["trug", "trug-module"]);

        let expected = LOCK
            .replace(
                "name = \"trug\"\nversion = \"0.1.4\"",
                "name = \"trug\"\nversion = \"0.2.0\"",
            )
            .replace(" \"trug-module 0.1.1\",", " \"trug-module 0.2.0\",")
            .replace(
                "name = \"trug-module\"\nversion = \"0.1.1\"\n\n",
                "name = \"trug-module\"\nversion = \"0.2.0\"\n\n",
            );

        // The registry package by the same name and every other package are
        // untouched.
        assert_eq!(content, expected);
        assert!(content.contains("version = \"0.1.1\"\nsource = \"registry"));
        assert!(content.contains("name = \"unrelated\"\nversion = \"0.1.1\""));
    }

    #[test]
    fn lock_without_changes() {
        let versions = HashMap::from([(String::from("other"), change("0.1.0", "0.2.0"))]);
        assert!(update_lock(LOCK, &versions).unwrap().is_none());

        let versions = HashMap::from([(String::from("trug"), change("0.1.4", "0.1.4"))]);
        assert!(update_lock(LOCK, &versions).unwrap().is_none());
    }

    #[test]
    fn dependency_versions_keep_formatting() {
        let mut manifest = crate::cargo::Manifest::parse_for_test(
            "Cargo.toml",
            r#"[dependencies]
a = "1.0.0" # Plain.
b = { version = "=1.0.0",   path = "../b" } # Inline.
renamed = { package = "a", version = "1.0" }
other = "1.0.0"

[dependencies.c]
version = "1.0.0" # Table.

[target.'cfg(unix)'.dev-dependencies]
a = "1" # Target.
"#,
        )
        .unwrap();

        let change = |old: &str, new: &str| VersionChange {
            old: v(old),
            new: v(new),
        };

        let versions = HashMap::from([
            (String::from("a"), change("1.0.0", "2.0.0")),
            (String::from("b"), change("1.0.0", "1.1.0")),
            (String::from("c"), change("1.0.0", "1.2.0")),
        ]);

        let mut root = manifest.root_mut().unwrap();
        assert!(modify_manifest_table(&mut root, &versions).unwrap());

        assert_eq!(
            manifest.to_toml_string(),
            r#"[dependencies]
a = "2.0.0" # Plain.
b = { version = "=1.1.0",   path = "../b" } # Inline.
renamed = { package = "a", version = "^2.0.0" }
other = "1.0.0"

[dependencies.c]
version = "1.2.0" # Table.

[target.'cfg(unix)'.dev-dependencies]
a = "^2.0.0" # Target.
"#
        );
    }

    fn bump(intent: Intent, from: &str) -> Option<String> {
        let set = super::tests::intent(intent);
        set.bump(&v(from)).ok().map(|v| v.to_string())
    }

    #[test]
    fn intent_bumps() {
        let cases = [
            (Intent::Breaking, "1.2.3", Some("2.0.0")),
            (Intent::Breaking, "0.3.4", Some("0.4.0")),
            (Intent::Breaking, "0.0.4", Some("0.0.5")),
            (Intent::Feature, "1.2.3", Some("1.3.0")),
            (Intent::Feature, "0.3.4", Some("0.3.5")),
            (Intent::Feature, "0.0.4", None),
            (Intent::Fix, "1.2.3", Some("1.2.4")),
            (Intent::Fix, "0.3.4", Some("0.3.5")),
            (Intent::Fix, "0.0.4", None),
        ];

        for (intent, from, expected) in cases {
            assert_eq!(
                bump(intent, from).as_deref(),
                expected,
                "{intent:?} on {from}"
            );
        }
    }

    #[test]
    fn intent_bump_with_pre() {
        let set = VersionSet {
            intent: Some(Intent::Feature),
            pre: Some(semver::Prerelease::new("alpha.1").unwrap()),
            ..VersionSet::default()
        };

        assert_eq!(set.bump(&v("0.3.4")).unwrap(), v("0.3.5-alpha.1"));
        assert_eq!(set.bump(&v("1.2.3-beta")).unwrap(), v("1.3.0-alpha.1"));
    }

    #[test]
    fn bump_overflow_errors() {
        let max = u64::MAX;

        let error = intent(Intent::Breaking)
            .bump(&v(&format!("{max}.0.0")))
            .unwrap_err();
        assert!(error.to_string().contains("overflows"), "{error}");

        assert!(intent(Intent::Fix).bump(&v(&format!("1.0.{max}"))).is_err());
        assert!(patch().bump(&v(&format!("1.0.{max}"))).is_err());

        let minor = VersionSet {
            part: Some(Part::Minor),
            ..VersionSet::default()
        };
        assert!(minor.bump(&v(&format!("1.{max}.0"))).is_err());
    }

    #[test]
    fn intent_mixed_stable_and_unstable() {
        let candidates = [explicit("foo", "1.2.3"), explicit("bar", "0.3.4")];
        let groups = ResolvedGroups::default();
        let filter = HashSet::new();

        let feature = plan(&candidates, &groups, &filter, &intent(Intent::Feature)).unwrap();
        assert_eq!(feature.versions.len(), 2);
        assert_eq!(feature.versions["foo"], change("1.2.3", "1.3.0"));
        assert_eq!(feature.versions["bar"], change("0.3.4", "0.3.5"));

        let breaking = plan(&candidates, &groups, &filter, &intent(Intent::Breaking)).unwrap();
        assert_eq!(breaking.versions["foo"], change("1.2.3", "2.0.0"));
        assert_eq!(breaking.versions["bar"], change("0.3.4", "0.4.0"));
    }

    #[test]
    fn intent_group_bumps_from_highest_version() {
        let candidates = [
            explicit("foo", "0.9.0"),
            explicit("foo-macros", "1.2.0"),
            explicit("bar", "0.1.0"),
        ];
        let groups = groups(&candidates, &[&["foo", "foo-macros"]]);
        let filter = HashSet::new();

        let plan = plan(&candidates, &groups, &filter, &intent(Intent::Feature)).unwrap();
        assert_eq!(plan.versions.len(), 3);
        assert_eq!(plan.versions["foo"], change("0.9.0", "1.3.0"));
        assert_eq!(plan.versions["foo-macros"], change("1.2.0", "1.3.0"));
        assert_eq!(plan.versions["bar"], change("0.1.0", "0.1.1"));
    }

    #[test]
    fn intent_unstable_errors_naming_crates_and_groups() {
        let candidates = [
            explicit("foo", "0.0.1"),
            explicit("foo-macros", "0.0.2"),
            explicit("bar", "0.0.3"),
            explicit("baz", "1.0.0"),
        ];
        let groups = named_groups(&candidates, &[(Some("foo"), &["foo", "foo-macros"])]);
        let filter = HashSet::new();

        for flag in [Intent::Feature, Intent::Fix] {
            let error = plan(&candidates, &groups, &filter, &intent(flag)).unwrap_err();
            let error = error.to_string();
            assert!(error.contains(flag.flag()), "{error}");
            assert!(error.contains("`bar` (0.0.3)"), "{error}");
            assert!(error.contains("version group `foo` (0.0.2)"), "{error}");
            assert!(!error.contains("baz"), "{error}");
            assert!(error.contains("`--breaking`"), "{error}");
            assert!(error.contains("`--patch`"), "{error}");
        }

        // Only selected crates are considered.
        let filter = HashSet::from(["baz"]);
        let plan = plan(&candidates, &groups, &filter, &intent(Intent::Fix)).unwrap();
        assert_eq!(plan.versions.len(), 1);
        assert_eq!(plan.versions["baz"], change("1.0.0", "1.0.1"));
    }

    #[test]
    fn intent_flags_parse() {
        let parse = |args: &[&str]| {
            Opts::try_parse_from(std::iter::once("version").chain(args.iter().copied()))
        };

        let opts = parse(&["--breaking"]).unwrap();
        assert_eq!(opts.intent(), Some(Intent::Breaking));
        assert!(opts.is_change());
        let opts = parse(&["--feature", "--pre", "alpha", "--commit", "foo"]).unwrap();
        assert_eq!(opts.intent(), Some(Intent::Feature));
        let opts = parse(&["--fix", "--no-group", "--dry-run"]).unwrap();
        assert_eq!(opts.intent(), Some(Intent::Fix));
        assert_eq!(opts.part(), None);

        let conflicts = [
            "--breaking",
            "--feature",
            "--fix",
            "--major",
            "--minor",
            "--patch",
        ];

        for (i, a) in conflicts.iter().enumerate() {
            for b in &conflicts[i + 1..] {
                let intent = |f: &str| matches!(f, "--breaking" | "--feature" | "--fix");

                if intent(a) || intent(b) {
                    assert!(parse(&[a, b]).is_err(), "{a} {b} should conflict");
                }
            }
        }
    }
}
