use core::fmt;
use std::io;
use std::path::Path;

use clap::Parser;
use fanfare::Scope;
use relative_path::RelativePath;
use semver::{Op, Version, VersionReq};
use terrarium::Filesystem;

use crate::cargo::{
    BUILD_DEPENDENCIES, DEPENDENCIES, DEPS, DEV_DEPENDENCIES, Dependencies, DependencyItem,
    Manifest,
};
use crate::cli::WithRepos;
use crate::cli::index::{CRATES_IO, Index, Release};
use crate::ctxt::Ctxt;
use crate::error::{Context, Error, Message, Result};
use crate::manifest;
use crate::model::Repo;
use crate::workspace::{self, Crates};

#[derive(Debug, Parser)]
pub(crate) struct Opts {
    /// The crate to look for, optionally followed by a semver selector such as
    /// `serde <1.0.200`, `sqll <= 0.14.7` or `tokio@^0.2`.
    ///
    /// The selector may be part of the same argument or given as further
    /// arguments, which are joined with spaces, and may be preceded by `@`.
    ///
    /// A declaration matches the selector when the lowest version its
    /// requirement admits does, so `1.2` is tested as `1.2.0`. Path and git
    /// dependencies without a version only match when no selector is given.
    ///
    /// Optional with `--outdated` and `--patched`, which then report every
    /// dependency.
    #[arg(
        value_name = "CRATE [SELECTOR]",
        required_unless_present_any = ["outdated", "patched"],
        num_args = 1..
    )]
    spec: Vec<String>,
    /// Only report versioned registry dependencies whose requirement does not
    /// admit the newest version published on the index, and is not ahead of it.
    ///
    /// Path and git dependencies are left out, and so are those which name
    /// another registry than crates.io.
    #[arg(long)]
    outdated: bool,
    /// Report crates overridden through `[patch.<source>]` tables or legacy
    /// `[replace]` entries instead of dependency declarations.
    ///
    /// A selector matches the `version` of a patch entry, or the version of a
    /// `[replace]` spec such as `foo:1.2.3`.
    #[arg(long, conflicts_with = "outdated")]
    patched: bool,
    /// With `--outdated`, also check every registry package locked in the
    /// workspace's `Cargo.lock`, transitive dependencies included.
    #[arg(long, requires = "outdated", conflicts_with = "patched")]
    transitive: bool,
    /// The index to compare against with `--outdated`: a sparse index URL
    /// (`sparse+https://...`), a `file://` URL or a local directory with the
    /// same layout.
    // Clap waives `requires` for an arg that conflicts with a present one, so
    // the conflict with `patched` is spelled out.
    #[arg(
        long,
        value_name = "URL",
        requires = "outdated",
        conflicts_with = "patched",
        default_value = CRATES_IO
    )]
    index: String,
}

#[derive(Debug, Clone)]
struct Spec {
    name: String,
    selector: Option<VersionReq>,
}

fn parse_spec(input: &str) -> Result<Spec, String> {
    let input = input.trim();

    let split = input
        .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_')))
        .unwrap_or(input.len());

    let (name, rest) = input.split_at_checked(split).unwrap_or(("", input));

    if name.is_empty() {
        return Err(format!("missing crate name in `{input}`"));
    }

    let rest = rest.trim_start();

    let selector = match rest.strip_prefix('@') {
        Some(selector) => Some(selector.trim()),
        None if rest.is_empty() => None,
        None => Some(rest),
    };

    let selector = match selector {
        Some(selector) => Some(
            VersionReq::parse(selector)
                .map_err(|error| format!("invalid selector `{selector}`: {error}"))?,
        ),
        None => None,
    };

    Ok(Spec {
        name: name.to_owned(),
        selector,
    })
}

pub(crate) async fn entry(with_repos: &mut WithRepos<'_>, opts: &Opts) -> Result<()> {
    if opts.transitive {
        return transitive_entry(with_repos, opts).await;
    }

    if opts.outdated {
        return outdated_entry(with_repos, opts).await;
    }

    if opts.patched {
        return patched_entry(with_repos, opts);
    }

    let raw_spec = opts.spec.join(" ");
    let spec = parse_spec(&raw_spec).map_err(|reason| {
        Error::new(Message::InvalidDepSpec {
            spec: raw_spec,
            reason,
        })
    })?;
    let matches = std::sync::atomic::AtomicUsize::new(0);
    let repos = std::sync::atomic::AtomicUsize::new(0);

    with_repos.run(
        "find dependents",
        format_args!("deps: {spec:?}"),
        |scope, cx, repo| {
            scope.activity("scanning manifests");
            let count = deps(scope, cx, repo, &spec)?;

            if count > 0 {
                matches.fetch_add(count, std::sync::atomic::Ordering::Relaxed);
                repos.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }

            Ok(())
        },
    )?;

    let matches = matches.load(std::sync::atomic::Ordering::Relaxed);
    let repos = repos.load(std::sync::atomic::Ordering::Relaxed);
    let s = |n: usize| if n == 1 { "" } else { "s" };
    println!(
        "{matches} declaration{} in {repos} repo{}",
        s(matches),
        s(repos)
    );
    Ok(())
}

fn deps(scope: &Scope, cx: &Ctxt<'_>, repo: &Repo, spec: &Spec) -> Result<usize> {
    use std::fmt::Write as _;

    let Some(crates) = workspace::open(cx, repo)? else {
        return Ok(0);
    };

    let found = find(&crates, Some(spec))?;

    if !found.is_empty() {
        let mut out = String::new();
        for found in &found {
            let manifest = found
                .manifest
                .strip_prefix(repo.path())
                .unwrap_or(found.manifest);

            let _ = writeln!(out, "{}: {manifest} {found}", cx.display(repo.path()));
        }
        crate::terminal::write_output(scope, out.as_bytes(), &[]);
    }

    Ok(found.len())
}

fn optional_spec(opts: &Opts) -> Result<Option<Spec>> {
    if opts.spec.is_empty() {
        return Ok(None);
    }

    let raw_spec = opts.spec.join(" ");
    Ok(Some(parse_spec(&raw_spec).map_err(|reason| {
        Error::new(Message::InvalidDepSpec {
            spec: raw_spec,
            reason,
        })
    })?))
}

fn patched_entry(with_repos: &mut WithRepos<'_>, opts: &Opts) -> Result<()> {
    use std::fmt::Write as _;

    let spec = optional_spec(opts)?;
    let matches = std::sync::atomic::AtomicUsize::new(0);
    let repos = std::sync::atomic::AtomicUsize::new(0);

    with_repos.run(
        "find patched dependencies",
        format_args!("deps --patched: {spec:?}"),
        |scope, cx, repo| {
            scope.activity("scanning patches");
            let Some(crates) = workspace::open(cx, repo)? else {
                return Ok(());
            };

            let found = find_patched(&crates, spec.as_ref())?;

            if !found.is_empty() {
                let mut out = String::new();
                for found in &found {
                    let manifest = found
                        .manifest
                        .strip_prefix(repo.path())
                        .unwrap_or(found.manifest);

                    let _ = writeln!(out, "{}: {manifest} {found}", cx.display(repo.path()));
                }
                crate::terminal::write_output(scope, out.as_bytes(), &[]);

                matches.fetch_add(found.len(), std::sync::atomic::Ordering::Relaxed);
                repos.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }

            Ok(())
        },
    )?;

    let matches = matches.load(std::sync::atomic::Ordering::Relaxed);
    let repos = repos.load(std::sync::atomic::Ordering::Relaxed);
    let s = |n: usize| if n == 1 { "" } else { "s" };
    println!(
        "{matches} patched declaration{} in {repos} repo{}",
        s(matches),
        s(repos)
    );
    Ok(())
}

async fn outdated_entry(with_repos: &mut WithRepos<'_>, opts: &Opts) -> Result<()> {
    let spec = optional_spec(opts)?;
    let index = Index::open(with_repos.cx().fs, &opts.index)?;
    let (mut matches, mut repos) = (0usize, 0usize);

    with_repos
        .run_async(
            "find outdated dependencies",
            format_args!("deps --outdated: {spec:?}"),
            async |_, cx, repo| {
                let Some(crates) = workspace::open(cx, repo)? else {
                    return Ok(Vec::new());
                };

                let found = outdated(&crates, spec.as_ref(), &index).await?;
                let mut lines = Vec::with_capacity(found.len());

                for (found, latest) in &found {
                    let manifest = found
                        .manifest
                        .strip_prefix(repo.path())
                        .unwrap_or(found.manifest);

                    lines.push(format!(
                        "{}: {manifest} {found} (latest {latest})",
                        cx.display(repo.path())
                    ));
                }

                Ok(lines)
            },
            |lines| {
                if !lines.is_empty() {
                    matches = matches.saturating_add(lines.len());
                    repos = repos.saturating_add(1);
                }

                for line in lines {
                    println!("{line}");
                }

                Ok(())
            },
        )
        .await?;

    let s = |n: usize| if n == 1 { "" } else { "s" };
    println!(
        "{matches} outdated declaration{} in {repos} repo{}",
        s(matches),
        s(repos)
    );
    Ok(())
}

#[derive(Default)]
struct Report {
    lines: Vec<String>,
    counts: Counts,
}

/// How many outdated dependencies there are of each kind.
#[derive(Default, Clone, Copy)]
struct Counts {
    requirement: usize,
    locked: usize,
    transitive: usize,
}

impl Counts {
    fn add(&mut self, found: &Outdated<'_>) {
        let count = match found {
            Outdated::Requirement(..) => &mut self.requirement,
            Outdated::Locked(..) => &mut self.locked,
            Outdated::Transitive(..) => &mut self.transitive,
        };

        *count = count.saturating_add(1);
    }

    fn merge(self, other: Self) -> Self {
        Self {
            requirement: self.requirement.saturating_add(other.requirement),
            locked: self.locked.saturating_add(other.locked),
            transitive: self.transitive.saturating_add(other.transitive),
        }
    }

    fn total(self) -> usize {
        self.requirement
            .saturating_add(self.locked)
            .saturating_add(self.transitive)
    }
}

async fn transitive_entry(with_repos: &mut WithRepos<'_>, opts: &Opts) -> Result<()> {
    let spec = optional_spec(opts)?;
    let index = Index::open(with_repos.cx().fs, &opts.index)?;
    let (mut counts, mut repos) = (Counts::default(), 0usize);

    with_repos
        .run_async(
            "find outdated dependencies",
            format_args!("deps --outdated --transitive: {spec:?}"),
            async |_, cx, repo| {
                let Some(crates) = workspace::open(cx, repo)? else {
                    return Ok(Report::default());
                };

                let Some(root) = crates.manifests().next() else {
                    return Ok(Report::default());
                };

                let lock_path = root.dir().join(CARGO_LOCK);
                let lock = read_lock(cx.fs, &cx.to_path(&lock_path))?;
                let lock_path = lock_path.strip_prefix(repo.path()).unwrap_or(&lock_path);
                let repo_path = cx.display(repo.path());

                let mut report = Report::default();

                if lock.is_none() {
                    report.lines.push(format!(
                        "{repo_path}: no {lock_path}, transitive dependencies not checked"
                    ));
                }

                let lock = lock.unwrap_or_default();

                for found in transitive(&crates, &lock, spec.as_ref(), &index).await? {
                    report.counts.add(&found);

                    let line = match &found {
                        Outdated::Requirement(found, latest) => {
                            let manifest = found
                                .manifest
                                .strip_prefix(repo.path())
                                .unwrap_or(found.manifest);
                            format!("requirement: {manifest} {found} (latest {latest})")
                        }
                        locked => format!("{}: {lock_path} {locked}", locked.label()),
                    };

                    report.lines.push(format!("{repo_path}: {line}"));
                }

                Ok(report)
            },
            |report| {
                if report.counts.total() > 0 {
                    repos = repos.saturating_add(1);
                }

                counts = counts.merge(report.counts);

                for line in report.lines {
                    println!("{line}");
                }

                Ok(())
            },
        )
        .await?;

    let s = |n: usize| if n == 1 { "" } else { "s" };
    let total = counts.total();
    let Counts {
        requirement,
        locked,
        transitive,
    } = counts;
    println!(
        "{total} outdated dependenc{} in {repos} repo{}: {requirement} requirement{}, {locked} locked, {transitive} transitive",
        if total == 1 { "y" } else { "ies" },
        s(repos),
        s(requirement),
    );
    Ok(())
}

const CARGO_LOCK: &str = "Cargo.lock";

/// An outdated dependency found with `--transitive`.
enum Outdated<'a> {
    /// A declaration whose requirement does not admit the latest version.
    Requirement(Found<'a>, Version),
    /// A locked direct dependency which `cargo update` can raise to the latest
    /// version.
    Locked(&'a LockedPackage, Version),
    /// A locked package which no declaration of the workspace resolves to.
    Transitive(&'a LockedPackage, Version),
}

impl Outdated<'_> {
    /// The order the kinds are reported in.
    fn category(&self) -> usize {
        match self {
            Outdated::Requirement(..) => 0,
            Outdated::Locked(..) => 1,
            Outdated::Transitive(..) => 2,
        }
    }

    fn label(&self) -> &'static str {
        match self {
            Outdated::Requirement(..) => "requirement",
            Outdated::Locked(..) => "locked",
            Outdated::Transitive(..) => "transitive",
        }
    }
}

impl fmt::Display for Outdated<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Outdated::Requirement(found, latest) => write!(f, "{found} (latest {latest})"),
            Outdated::Locked(package, latest) => {
                write!(f, "{} {} (latest {latest})", package.name, package.version)
            }
            Outdated::Transitive(package, latest) => {
                write!(f, "{} {} (latest {latest}", package.name, package.version)?;

                if !package.dependents.is_empty() {
                    write!(f, ", via {}", package.dependents.join(", "))?;
                }

                write!(f, ")")
            }
        }
    }
}

/// A registry package resolved in a `Cargo.lock`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct LockedPackage {
    pub(crate) name: String,
    pub(crate) version: Version,
    /// The locked packages which depend on this one.
    dependents: Vec<String>,
}

pub(crate) fn read_lock(fs: &Filesystem, path: &Path) -> Result<Option<Vec<LockedPackage>>> {
    let input = match fs.read_to_string(path) {
        Ok(input) => input,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| Message::ReadingFile(path.to_owned())),
    };

    let lock = parse_lock(&input).with_context(|| Message::ParsingFile(path.to_owned()))?;
    Ok(Some(lock))
}

/// Parse the registry packages of a `Cargo.lock`.
fn parse_lock(input: &str) -> Result<Vec<LockedPackage>> {
    struct Package<'a> {
        name: &'a str,
        version: &'a str,
        source: Option<&'a str>,
        dependencies: Vec<&'a str>,
    }

    let doc = manifest::parse(input)?;
    let mut packages = Vec::new();

    for package in doc
        .as_ref()
        .as_table()
        .and_then(|lock| lock.get("package")?.as_array())
        .into_iter()
        .flatten()
        .filter_map(|package| package.as_table())
    {
        let get = |key| package.get(key).and_then(|v| v.as_str());

        packages.push(Package {
            name: get("name").context(Message::LockedPackageMissingKey { key: "name" })?,
            version: get("version").context(Message::LockedPackageMissingKey { key: "version" })?,
            source: get("source"),
            dependencies: package
                .get("dependencies")
                .and_then(|d| d.as_array())
                .into_iter()
                .flatten()
                .filter_map(|d| d.as_str())
                .collect(),
        });
    }

    let mut dependents = vec![Vec::new(); packages.len()];

    // Entries are `name`, `name version` or `name version (source)`, the
    // version only being present when the name alone is ambiguous.
    for package in &packages {
        for dependency in &package.dependencies {
            let mut parts = dependency.split_whitespace();
            let name = parts.next().unwrap_or_default();
            let version = parts.next();

            for (other, dependents) in packages.iter().zip(&mut dependents) {
                if other.name == name && version.is_none_or(|v| v == other.version) {
                    dependents.push(package.name.to_owned());
                }
            }
        }
    }

    let mut output = Vec::new();

    for (package, mut dependents) in packages.into_iter().zip(dependents) {
        let registry = package
            .source
            .is_some_and(|s| s.starts_with("registry+") || s.starts_with("sparse+"));

        if !registry {
            continue;
        }

        let Ok(version) = Version::parse(package.version) else {
            tracing::warn!(
                "Ignoring unparseable locked version `{}` of `{}`",
                package.version,
                package.name
            );
            continue;
        };

        dependents.sort();
        dependents.dedup();

        output.push(LockedPackage {
            name: package.name.to_owned(),
            version,
            dependents,
        });
    }

    Ok(output)
}

/// Find the outdated declarations of a workspace, followed by the locked
/// packages which have a newer release on the index.
///
/// A locked package is direct when a declaration's requirement admits its
/// version. If one of those requirements also excludes the latest version, it
/// is already reported as a requirement.
async fn transitive<'a>(
    crates: &'a Crates,
    lock: &'a [LockedPackage],
    spec: Option<&Spec>,
    index: &Index,
) -> Result<Vec<Outdated<'a>>> {
    let mut output = outdated(crates, spec, index)
        .await?
        .into_iter()
        .map(|(found, latest)| Outdated::Requirement(found, latest))
        .collect::<Vec<_>>();

    let declared = find(crates, None)?
        .into_iter()
        .filter(|found| found.source.is_none())
        .filter_map(|found| {
            let requirement = VersionReq::parse(found.version?).ok()?;
            Some((found.package, requirement, found.registry.is_some()))
        })
        .collect::<Vec<_>>();

    let declarations = |package: &'a LockedPackage| {
        declared
            .iter()
            .filter(move |(name, r, _)| *name == package.name && r.matches(&package.version))
    };

    let selected = lock
        .iter()
        .filter(|package| {
            spec.is_none_or(|spec| {
                spec.name == package.name
                    && spec
                        .selector
                        .as_ref()
                        .is_none_or(|selector| selector.matches(&package.version))
            })
        })
        .filter(|&package| !declarations(package).any(|&(_, _, elsewhere)| elsewhere))
        .collect::<Vec<_>>();

    index
        .prefetch(selected.iter().map(|package| package.name.as_str()))
        .await?;

    for package in selected {
        let Some(releases) = index.releases(&package.name).await? else {
            continue;
        };

        let Some(latest) = newest(&releases, !package.version.pre.is_empty()) else {
            continue;
        };

        if *latest <= package.version {
            continue;
        }

        let mut direct = false;
        let mut blocked = false;

        for (_, requirement, _) in declarations(package) {
            direct = true;
            blocked |= !requirement.matches(latest);
        }

        let latest = latest.clone();

        match (direct, blocked) {
            (false, _) => output.push(Outdated::Transitive(package, latest)),
            (true, false) => output.push(Outdated::Locked(package, latest)),
            (true, true) => {}
        }
    }

    output.sort_by_key(Outdated::category);
    Ok(output)
}

/// Find every versioned registry declaration in a workspace whose requirement
/// is behind the latest version on the index, together with that version.
async fn outdated<'a>(
    crates: &'a Crates,
    spec: Option<&Spec>,
    index: &Index,
) -> Result<Vec<(Found<'a>, Version)>> {
    let mut candidates = Vec::new();

    for found in find(crates, spec)? {
        let (Some(version), None) = (found.version, found.source) else {
            continue;
        };

        if let Some(registry) = found.registry {
            tracing::warn!(
                "{}: Not checking `{}` from the registry `{registry}`",
                found.manifest,
                found.package
            );
            continue;
        }

        let Ok(requirement) = VersionReq::parse(version) else {
            tracing::warn!(
                "{}: Ignoring unparseable requirement `{version}` for `{}`",
                found.manifest,
                found.package
            );
            continue;
        };

        candidates.push((found, requirement));
    }

    index
        .prefetch(candidates.iter().map(|(found, _)| found.package))
        .await?;

    let mut output = Vec::new();

    for (found, requirement) in candidates {
        let Some(releases) = index.releases(found.package).await? else {
            continue;
        };

        let Some(latest) = latest(&releases, &requirement) else {
            continue;
        };

        // A requirement which only admits versions above the latest one is ahead
        // of the index.
        if !requirement.matches(latest)
            && lowest(&requirement).is_some_and(|lowest| *latest > lowest)
        {
            let latest = latest.clone();
            output.push((found, latest));
        }
    }

    Ok(output)
}

/// The newest non-yanked release, ignoring pre-releases unless the
/// requirement names one.
fn latest<'a>(releases: &'a [Release], requirement: &VersionReq) -> Option<&'a Version> {
    newest(
        releases,
        requirement.comparators.iter().any(|c| !c.pre.is_empty()),
    )
}

/// The newest non-yanked release, including pre-releases if `pre` is set.
fn newest(releases: &[Release], pre: bool) -> Option<&Version> {
    releases
        .iter()
        .filter(|r| !r.yanked && (pre || r.version.pre.is_empty()))
        .map(|r| &r.version)
        .max()
}

/// A declaration of the searched for crate.
struct Found<'a> {
    manifest: &'a RelativePath,
    table: String,
    key: &'a str,
    package: &'a str,
    version: Option<&'a str>,
    source: Option<&'static str>,
    /// The registry it names, if it isn't crates.io.
    registry: Option<&'a str>,
    /// Source keys with their values, shown in place of `source` when set.
    details: Vec<(&'static str, &'a str)>,
    renamed: bool,
    workspace: bool,
}

impl fmt::Display for Found<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.table, self.key)?;

        if self.renamed {
            write!(f, " (package = {:?})", self.package)?;
        }

        match (self.version, self.source) {
            (Some(version), _) => write!(f, " = {version:?}")?,
            _ if !self.details.is_empty() => {}
            (None, Some(source)) => write!(f, " = {source}")?,
            (None, None) => write!(f, " = (no version)")?,
        }

        if !self.details.is_empty() {
            write!(f, " (")?;

            for (n, (key, value)) in self.details.iter().enumerate() {
                if n > 0 {
                    write!(f, ", ")?;
                }

                write!(f, "{key} = {value:?}")?;
            }

            write!(f, ")")?;
        }

        if self.workspace {
            write!(f, " (workspace)")?;
        }

        Ok(())
    }
}

/// Find every declaration of the crate in `spec` across the manifests of a
/// workspace which matches its selector, or every declaration without a spec.
fn find<'a>(crates: &'a Crates, spec: Option<&Spec>) -> Result<Vec<Found<'a>>> {
    let mut output = Vec::new();

    for manifest in crates.manifests() {
        for (table, dependencies) in tables(manifest, crates) {
            for dep in dependencies.iter() {
                let package = *dep.package()?;
                let version = dep.lookup(DependencyItem::version)?.map(|v| *v);

                if !spec.is_none_or(|spec| spec_matches(spec, package, version)) {
                    continue;
                }

                output.push(Found {
                    manifest: manifest.path(),
                    table: table.clone(),
                    key: dep.key(),
                    package,
                    version,
                    source: dep.lookup(DependencyItem::source)?.map(|v| *v),
                    registry: dep.lookup(DependencyItem::registry)?.map(|v| *v),
                    details: Vec::new(),
                    renamed: dep.key() != package,
                    workspace: dep.is_workspace(),
                });
            }
        }
    }

    Ok(output)
}

/// Find every `[patch.<source>]` entry and legacy `[replace]` entry across the
/// manifests of a workspace which overrides the crate in `spec` and matches
/// its selector, or every entry without a spec.
fn find_patched<'a>(crates: &'a Crates, spec: Option<&Spec>) -> Result<Vec<Found<'a>>> {
    let mut output = Vec::new();

    for manifest in crates.manifests() {
        let mut tables = manifest
            .patches(crates)
            .into_iter()
            .map(|(source, entries)| (format!("patch.{}", toml_key(source)), entries, false))
            .collect::<Vec<_>>();

        tables.extend(
            manifest
                .replace(crates)
                .map(|entries| ("replace".to_owned(), entries, true)),
        );

        for (table, entries, replace) in tables {
            for entry in entries.iter() {
                let version = entry.lookup(DependencyItem::version)?.map(|v| *v);

                let (package, selected) = if replace {
                    replace_spec(entry.key())
                } else {
                    (*entry.package()?, version)
                };

                if !spec.is_none_or(|spec| spec_matches(spec, package, selected)) {
                    continue;
                }

                let details = entry
                    .lookup(|item| Some(item.source_details()))?
                    .map(|v| v.into_value())
                    .unwrap_or_default();

                output.push(Found {
                    manifest: manifest.path(),
                    table: table.clone(),
                    key: entry.key(),
                    package,
                    version,
                    source: entry.lookup(DependencyItem::source)?.map(|v| *v),
                    registry: entry.lookup(DependencyItem::registry)?.map(|v| *v),
                    details,
                    renamed: !replace && entry.key() != package,
                    workspace: false,
                });
            }
        }
    }

    Ok(output)
}

/// The package name and version of a `[replace]` package id spec such as
/// `foo:1.2.3` or `https://github.com/rust-lang/crates.io-index#foo:1.2.3`.
fn replace_spec(key: &str) -> (&str, Option<&str>) {
    let key = key.rsplit_once('#').map_or(key, |(_, key)| key);

    match key.split_once(['@', ':']) {
        Some((package, version)) => (package, Some(version)),
        None => (key, None),
    }
}

/// Test if a declaration of `package` with the given version requirement
/// matches `spec`. Declarations without a version only match without a
/// selector.
fn spec_matches(spec: &Spec, package: &str, version: Option<&str>) -> bool {
    if package != spec.name {
        return false;
    }

    match (&spec.selector, version) {
        (None, _) => true,
        (Some(selector), Some(version)) => matches(selector, version),
        (Some(_), None) => false,
    }
}

/// Every dependency table in a manifest, with its display name.
fn tables<'a>(manifest: &'a Manifest, crates: &'a Crates) -> Vec<(String, Dependencies<'a>)> {
    let mut output = Vec::new();

    let direct = [
        (DEPENDENCIES, manifest.dependencies(crates)),
        (DEV_DEPENDENCIES, manifest.dev_dependencies(crates)),
        (BUILD_DEPENDENCIES, manifest.build_dependencies(crates)),
    ];

    for (kind, dependencies) in direct {
        output.extend(dependencies.map(|d| (kind.to_owned(), d)));
    }

    for kind in DEPS {
        for (cfg, dependencies) in manifest.target_dependencies(crates, kind) {
            output.push((format!("target.{}.{kind}", toml_key(cfg)), dependencies));
        }
    }

    if let Some(dependencies) = manifest.workspace_dependencies(crates) {
        output.push(("workspace.dependencies".to_owned(), dependencies));
    }

    output
}

fn toml_key(key: &str) -> String {
    let bare = !key.is_empty()
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));

    if bare {
        key.to_owned()
    } else {
        format!("'{key}'")
    }
}

/// Test if the lowest version admitted by the declared `requirement` matches
/// `selector`. Requirements which cannot be parsed never match.
fn matches(selector: &VersionReq, requirement: &str) -> bool {
    let Ok(requirement) = VersionReq::parse(requirement) else {
        tracing::warn!("Ignoring unparseable requirement `{requirement}`");
        return false;
    };

    let Some(lowest) = lowest(&requirement) else {
        tracing::warn!("Ignoring requirement `{requirement}` which no version matches");
        return false;
    };

    selector.matches(&lowest)
}

/// The lowest version a requirement admits, with missing minor and patch
/// components taken as 0, or `None` if there is no version which is high
/// enough.
fn lowest(requirement: &VersionReq) -> Option<Version> {
    let mut lowest = Version::new(0, 0, 0);

    for c in &requirement.comparators {
        let (minor, patch) = (c.minor.unwrap_or(0), c.patch.unwrap_or(0));

        let version = match c.op {
            Op::Greater if c.pre.is_empty() => next_version(c.major, c.minor, c.patch)?,
            Op::Greater => Version::new(c.major, minor, patch),
            Op::Less | Op::LessEq => continue,
            _ => {
                let mut version = Version::new(c.major, minor, patch);
                version.pre = c.pre.clone();
                version
            }
        };

        if version > lowest {
            lowest = version;
        }
    }

    Some(lowest)
}

/// The version which follows every version with the given components.
fn next_version(major: u64, minor: Option<u64>, patch: Option<u64>) -> Option<Version> {
    if let Some(minor) = minor {
        if let Some(patch) = patch.and_then(|patch| patch.checked_add(1)) {
            return Some(Version::new(major, minor, patch));
        }

        if let Some(minor) = minor.checked_add(1) {
            return Some(Version::new(major, minor, 0));
        }
    }

    Some(Version::new(major.checked_add(1)?, 0, 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn crates(manifests: &[(&str, &str)]) -> Crates {
        let manifests = manifests
            .iter()
            .map(|(path, input)| Manifest::parse_for_test(path, input).unwrap())
            .collect();

        Crates::from_manifests_for_test(manifests)
    }

    fn search(crates: &Crates, spec: &str) -> Vec<String> {
        let spec = parse_spec(spec).unwrap();

        find(crates, Some(&spec))
            .unwrap()
            .into_iter()
            .map(|found| format!("{} {found}", found.manifest))
            .collect()
    }

    #[test]
    fn plain_and_tables() {
        let crates = crates(&[(
            "repo/Cargo.toml",
            r#"
            [package]
            name = "a"

            [dependencies]
            serde = "1.0.100"
            other = "1"

            [dev-dependencies]
            serde = { version = "1.0.150", features = ["derive"] }

            [build-dependencies]
            serde = "=1.0.200"
            "#,
        )]);

        assert_eq!(
            search(&crates, "serde"),
            [
                "repo/Cargo.toml [dependencies] serde = \"1.0.100\"",
                "repo/Cargo.toml [dev-dependencies] serde = \"1.0.150\"",
                "repo/Cargo.toml [build-dependencies] serde = \"=1.0.200\"",
            ]
        );
        assert!(search(&crates, "serde_json").is_empty());
    }

    #[test]
    fn renamed() {
        let crates = crates(&[(
            "Cargo.toml",
            r#"
            [package]
            name = "a"

            [dependencies]
            serde1 = { package = "serde", version = "1.0" }
            serde = { package = "not-serde", version = "1.0" }
            "#,
        )]);

        assert_eq!(
            search(&crates, "serde"),
            ["Cargo.toml [dependencies] serde1 (package = \"serde\") = \"1.0\""]
        );
    }

    #[test]
    fn workspace_inherited() {
        let crates = crates(&[
            (
                "Cargo.toml",
                r#"
                [workspace]
                members = ["a"]

                [workspace.dependencies]
                tokio = "0.2.5"
                sd = { package = "serde", version = "1.0.50" }
                "#,
            ),
            (
                "a/Cargo.toml",
                r#"
                [package]
                name = "a"

                [dependencies]
                tokio = { workspace = true, features = ["full"] }
                sd = { workspace = true }
                "#,
            ),
        ]);

        assert_eq!(
            search(&crates, "tokio@^0.2"),
            [
                "Cargo.toml [workspace.dependencies] tokio = \"0.2.5\"",
                "a/Cargo.toml [dependencies] tokio = \"0.2.5\" (workspace)",
            ]
        );
        assert!(search(&crates, "tokio@>=1").is_empty());
        assert_eq!(
            search(&crates, "serde@<1.0.200"),
            [
                "Cargo.toml [workspace.dependencies] sd (package = \"serde\") = \"1.0.50\"",
                "a/Cargo.toml [dependencies] sd (package = \"serde\") = \"1.0.50\" (workspace)",
            ]
        );
    }

    #[test]
    fn target_specific() {
        let crates = crates(&[(
            "Cargo.toml",
            r#"
            [package]
            name = "a"

            [target.'cfg(windows)'.dependencies]
            winapi = "0.3"

            [target.x86_64-pc-windows-msvc.dev-dependencies]
            winapi = "0.2"
            "#,
        )]);

        assert_eq!(
            search(&crates, "winapi@<0.3"),
            ["Cargo.toml [target.x86_64-pc-windows-msvc.dev-dependencies] winapi = \"0.2\""]
        );
        assert_eq!(
            search(&crates, "winapi"),
            [
                "Cargo.toml [target.'cfg(windows)'.dependencies] winapi = \"0.3\"",
                "Cargo.toml [target.x86_64-pc-windows-msvc.dev-dependencies] winapi = \"0.2\"",
            ]
        );
    }

    #[test]
    fn selector() {
        let crates = crates(&[(
            "Cargo.toml",
            r#"
            [package]
            name = "a"

            [dependencies]
            serde = "1.2"
            "#,
        )]);

        // `1.2` admits 1.2.0 at the lowest.
        assert_eq!(search(&crates, "serde@<1.2.1").len(), 1);
        assert_eq!(search(&crates, "serde@=1.2.0").len(), 1);
        assert!(search(&crates, "serde@<1.2.0").is_empty());
        assert!(search(&crates, "serde@>=2").is_empty());
    }

    #[test]
    fn path_dependency() {
        let crates = crates(&[(
            "Cargo.toml",
            r#"
            [package]
            name = "a"

            [dependencies]
            local = { path = "../local" }
            remote = { git = "https://example.com/remote" }
            both = { path = "../both", version = "0.1" }
            "#,
        )]);

        assert_eq!(
            search(&crates, "local"),
            ["Cargo.toml [dependencies] local = path"]
        );
        assert_eq!(
            search(&crates, "remote"),
            ["Cargo.toml [dependencies] remote = git"]
        );
        assert!(search(&crates, "local@*").is_empty());
        assert!(search(&crates, "remote@<1").is_empty());
        assert_eq!(
            search(&crates, "both@<1"),
            ["Cargo.toml [dependencies] both = \"0.1\""]
        );
    }

    #[test]
    fn lowest_versions() {
        let lowest = |req: &str| {
            lowest(&VersionReq::parse(req).unwrap())
                .unwrap()
                .to_string()
        };

        assert_eq!(lowest("1.2"), "1.2.0");
        assert_eq!(lowest("^0.4.3"), "0.4.3");
        assert_eq!(lowest("~1"), "1.0.0");
        assert_eq!(lowest("*"), "0.0.0");
        assert_eq!(lowest("1.*"), "1.0.0");
        assert_eq!(lowest(">=1.2, <2"), "1.2.0");
        assert_eq!(lowest("<2"), "0.0.0");
        assert_eq!(lowest(">1.2.3"), "1.2.4");
        assert_eq!(lowest(">1.2"), "1.3.0");
        assert_eq!(lowest(">1"), "2.0.0");
        assert_eq!(lowest("=1.0.0-beta.1"), "1.0.0-beta.1");
    }

    #[test]
    fn lowest_version_after_the_largest_numbers() {
        const MAX: u64 = u64::MAX;

        let lowest = |req: String| lowest(&VersionReq::parse(&req).unwrap());

        assert_eq!(lowest(format!(">1.2.{MAX}")), Some(Version::new(1, 3, 0)));
        assert_eq!(lowest(format!(">1.{MAX}")), Some(Version::new(2, 0, 0)));
        assert_eq!(
            lowest(format!(">1.{MAX}.{MAX}")),
            Some(Version::new(2, 0, 0))
        );
        assert_eq!(lowest(format!(">{MAX}")), None);
        assert_eq!(lowest(format!(">{MAX}.{MAX}.{MAX}")), None);

        let crates = crates(&[(
            "",
            &format!("[dependencies]\nserde = \">{MAX}\"\nother = \">1.2.{MAX}\"\n"),
        )]);

        assert!(search(&crates, "serde@>1").is_empty());
        assert_eq!(search(&crates, "other@>1.2").len(), 1);
    }

    #[test]
    fn spec_forms() {
        let spec = |input: &str| {
            let spec = parse_spec(input).unwrap();
            (spec.name, spec.selector.map(|s| s.to_string()))
        };

        let sqll = || ("sqll".to_owned(), Some("<=0.14.7".to_owned()));

        assert_eq!(spec("sqll <= 0.14.7"), sqll());
        assert_eq!(spec("sqll<=0.14.7"), sqll());
        assert_eq!(spec("sqll@<=0.14.7"), sqll());
        assert_eq!(spec("sqll @ <= 0.14.7"), sqll());
        assert_eq!(spec(&["sqll", "<=0.14.7"].join(" ")), sqll());
        assert_eq!(spec(&["sqll", "<=", "0.14.7"].join(" ")), sqll());
        assert_eq!(spec("serde_json"), ("serde_json".to_owned(), None));
        assert_eq!(spec("tokio-util "), ("tokio-util".to_owned(), None));
        assert_eq!(
            spec("serde >=1, <2"),
            ("serde".to_owned(), Some(">=1, <2".to_owned()))
        );
    }

    #[test]
    fn invalid_selector() {
        let error = parse_spec("serde@not a version").unwrap_err();
        assert!(error.contains("`not a version`"), "{error}");
        let error = parse_spec("serde <= banana").unwrap_err();
        assert!(error.contains("`<= banana`"), "{error}");
        assert!(parse_spec("@1").is_err());
        assert!(parse_spec("<=1").is_err());
        assert!(parse_spec("").is_err());
        assert!(parse_spec("serde@").is_err());
    }

    #[test]
    fn opts() {
        let parse = |args: &[&str]| Opts::try_parse_from([&["deps"][..], args].concat());

        assert!(parse(&[]).is_err());
        assert!(parse(&["--index", "dir", "serde"]).is_err());

        let opts = parse(&["--outdated"]).unwrap();
        assert!(opts.spec.is_empty());
        assert_eq!(opts.index, CRATES_IO);

        let opts = parse(&["--outdated", "--index", "dir", "serde", "<2"]).unwrap();
        assert_eq!(opts.spec, ["serde", "<2"]);
        assert_eq!(opts.index, "dir");

        let opts = parse(&["--patched"]).unwrap();
        assert!(opts.patched && opts.spec.is_empty());
        let opts = parse(&["--patched", "serde", "<2"]).unwrap();
        assert_eq!(opts.spec, ["serde", "<2"]);
        assert!(parse(&["--patched", "--outdated"]).is_err());
        assert!(parse(&["--patched", "--index", "dir"]).is_err());

        assert!(parse(&["--outdated", "--transitive"]).unwrap().transitive);
        assert!(parse(&["--transitive"]).is_err());
        assert!(parse(&["--patched", "--transitive"]).is_err());
    }

    fn search_patched(crates: &Crates, spec: Option<&str>) -> Vec<String> {
        let spec = spec.map(|spec| parse_spec(spec).unwrap());

        find_patched(crates, spec.as_ref())
            .unwrap()
            .into_iter()
            .map(|found| format!("{} {found}", found.manifest))
            .collect()
    }

    #[test]
    fn patched() {
        let crates = crates(&[
            (
                "Cargo.toml",
                r#"
                [workspace]
                members = ["a"]

                [workspace.dependencies]
                serde = "1.0.100"

                [patch.crates-io]
                serde = { path = "../serde" }
                tokio = { git = "https://github.com/tokio-rs/tokio", branch = "fix", version = "1.40.0" }
                sd = { package = "serde_derive", git = "https://example.com/serde", rev = "abc123" }
                not-serde = { package = "other", version = "1.0.0", path = "../other" }

                [patch."https://github.com/example/repo"]
                foo = { path = "../foo", version = "0.2.1" }
                bar = { git = "https://example.com/bar.git", tag = "v1" }

                [replace]
                "serde:1.0.150" = { git = "https://github.com/serde-rs/serde", rev = "def456" }
                "https://github.com/rust-lang/crates.io-index#foo:0.1.0" = { path = "../foo" }
                "#,
            ),
            (
                "a/Cargo.toml",
                r#"
                [package]
                name = "a"

                [dependencies]
                serde = { workspace = true }

                [patch.crates-io]
                bytes = { path = "../bytes" }
                "#,
            ),
        ]);

        assert_eq!(
            search_patched(&crates, None),
            [
                "Cargo.toml [patch.crates-io] serde (path = \"../serde\")",
                "Cargo.toml [patch.crates-io] tokio = \"1.40.0\" (git = \"https://github.com/tokio-rs/tokio\", branch = \"fix\")",
                "Cargo.toml [patch.crates-io] sd (package = \"serde_derive\") (git = \"https://example.com/serde\", rev = \"abc123\")",
                "Cargo.toml [patch.crates-io] not-serde (package = \"other\") = \"1.0.0\" (path = \"../other\")",
                "Cargo.toml [patch.'https://github.com/example/repo'] foo = \"0.2.1\" (path = \"../foo\")",
                "Cargo.toml [patch.'https://github.com/example/repo'] bar (git = \"https://example.com/bar.git\", tag = \"v1\")",
                "Cargo.toml [replace] serde:1.0.150 (git = \"https://github.com/serde-rs/serde\", rev = \"def456\")",
                "Cargo.toml [replace] https://github.com/rust-lang/crates.io-index#foo:0.1.0 (path = \"../foo\")",
                "a/Cargo.toml [patch.crates-io] bytes (path = \"../bytes\")",
            ]
        );

        // Renamed entries match their package, not their key.
        assert_eq!(
            search_patched(&crates, Some("serde_derive")),
            [
                "Cargo.toml [patch.crates-io] sd (package = \"serde_derive\") (git = \"https://example.com/serde\", rev = \"abc123\")"
            ]
        );
        assert!(search_patched(&crates, Some("not-serde")).is_empty());
        assert!(search_patched(&crates, Some("sd")).is_empty());

        assert_eq!(
            search_patched(&crates, Some("serde")),
            [
                "Cargo.toml [patch.crates-io] serde (path = \"../serde\")",
                "Cargo.toml [replace] serde:1.0.150 (git = \"https://github.com/serde-rs/serde\", rev = \"def456\")",
            ]
        );

        // Entries without a version only match without a selector.
        assert_eq!(
            search_patched(&crates, Some("serde <1.0.200")),
            [
                "Cargo.toml [replace] serde:1.0.150 (git = \"https://github.com/serde-rs/serde\", rev = \"def456\")"
            ]
        );
        assert!(search_patched(&crates, Some("serde >=1.0.200")).is_empty());
        assert_eq!(search_patched(&crates, Some("tokio@^1.40")).len(), 1);
        assert!(search_patched(&crates, Some("tokio@<1.40")).is_empty());
        assert_eq!(
            search_patched(&crates, Some("foo <1")),
            [
                "Cargo.toml [patch.'https://github.com/example/repo'] foo = \"0.2.1\" (path = \"../foo\")",
                "Cargo.toml [replace] https://github.com/rust-lang/crates.io-index#foo:0.1.0 (path = \"../foo\")",
            ]
        );
        assert!(search_patched(&crates, Some("bar *")).is_empty());

        // Plain searches are unaffected by patches.
        assert_eq!(
            search(&crates, "serde"),
            [
                "Cargo.toml [workspace.dependencies] serde = \"1.0.100\"",
                "a/Cargo.toml [dependencies] serde = \"1.0.100\" (workspace)",
            ]
        );
    }

    #[test]
    fn replace_specs() {
        assert_eq!(replace_spec("foo:1.2.3"), ("foo", Some("1.2.3")));
        assert_eq!(replace_spec("foo@1.2.3"), ("foo", Some("1.2.3")));
        assert_eq!(replace_spec("foo"), ("foo", None));
        assert_eq!(
            replace_spec("https://github.com/rust-lang/crates.io-index#foo:0.1.0"),
            ("foo", Some("0.1.0"))
        );
    }

    fn releases(input: &[(&str, bool)]) -> Vec<Release> {
        input
            .iter()
            .map(|&(version, yanked)| Release {
                version: Version::parse(version).unwrap(),
                yanked,
            })
            .collect()
    }

    #[test]
    fn latest_version() {
        let releases = releases(&[
            ("1.0.0", false),
            ("1.2.0", false),
            ("1.3.0", true),
            ("2.0.0-beta.1", false),
            ("1.10.0-rc.1", false),
        ]);

        let latest =
            |req: &str| latest(&releases, &VersionReq::parse(req).unwrap()).map(|v| v.to_string());

        assert_eq!(latest("1").as_deref(), Some("1.2.0"));
        assert_eq!(latest("=1.10.0-rc.1").as_deref(), Some("2.0.0-beta.1"));
        assert_eq!(latest("^2.0.0-beta.1").as_deref(), Some("2.0.0-beta.1"));

        let only_yanked = self::releases(&[("0.1.0", true), ("0.2.0-alpha", false)]);
        assert_eq!(
            super::latest(&only_yanked, &VersionReq::parse("0.1").unwrap()),
            None
        );
    }

    async fn search_outdated(crates: &Crates, spec: Option<&str>, index: &Index) -> Vec<String> {
        let spec = spec.map(|spec| parse_spec(spec).unwrap());

        outdated(crates, spec.as_ref(), index)
            .await
            .unwrap()
            .into_iter()
            .map(|(found, latest)| format!("{} {found} (latest {latest})", found.manifest))
            .collect()
    }

    #[tokio::test]
    async fn outdated_local_index() {
        let (fs, dir) = crate::testing::memory();

        crate::cli::index::write_for_test(
            &fs,
            &dir,
            "serde",
            &[("1.0.100", false), ("1.0.228", false), ("1.0.229", true)],
        );
        crate::cli::index::write_for_test(
            &fs,
            &dir,
            "syn",
            &[("1.0.109", false), ("2.0.100", false)],
        );
        crate::cli::index::write_for_test(
            &fs,
            &dir,
            "rand",
            &[("0.8.5", false), ("0.9.0-beta.1", false)],
        );
        crate::cli::index::write_for_test(&fs, &dir, "bytes", &[("1.10.1", false)]);

        let crates = crates(&[
            (
                "Cargo.toml",
                r#"
                [workspace]
                members = ["a"]

                [workspace.dependencies]
                syn = "1.0.50"
                "#,
            ),
            (
                "a/Cargo.toml",
                r#"
                [package]
                name = "a"

                [dependencies]
                serde = "1.0.100"
                pinned = { package = "serde", version = "=1.0.100" }
                syn = { workspace = true }
                rand = "0.8"
                bytes = "1"
                local = { path = "../local" }
                missing = "1"

                [target.'cfg(unix)'.dev-dependencies]
                syn = ">=1, <3"
                "#,
            ),
        ]);

        let index = Index::open(&fs, &format!("file://{}", dir.display())).unwrap();

        assert_eq!(
            search_outdated(&crates, None, &index).await,
            [
                "Cargo.toml [workspace.dependencies] syn = \"1.0.50\" (latest 2.0.100)",
                "a/Cargo.toml [dependencies] pinned (package = \"serde\") = \"=1.0.100\" (latest 1.0.228)",
                "a/Cargo.toml [dependencies] syn = \"1.0.50\" (workspace) (latest 2.0.100)",
            ]
        );

        assert_eq!(
            search_outdated(&crates, Some("serde"), &index).await,
            [
                "a/Cargo.toml [dependencies] pinned (package = \"serde\") = \"=1.0.100\" (latest 1.0.228)"
            ]
        );
        assert!(
            search_outdated(&crates, Some("serde >=1.0.200"), &index)
                .await
                .is_empty()
        );

        // Every crate was read once, unknown ones included.
        let cached = index.cached_for_test();
        let names = cached.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>();
        assert_eq!(names, ["bytes", "missing", "rand", "serde", "syn"]);
        assert!(cached.contains(&("missing".to_owned(), false)));
    }

    #[tokio::test]
    async fn outdated_only_compares_what_the_index_has() {
        let (fs, dir) = crate::testing::memory();

        for name in ["member", "shared", "remote", "ahead", "elsewhere", "behind"] {
            crate::cli::index::write_for_test(
                &fs,
                &dir,
                name,
                &[("0.4.0", false), ("0.5.0", false)],
            );
        }

        let crates = crates(&[
            (
                "Cargo.toml",
                r#"
                [workspace]
                members = ["a"]

                [workspace.dependencies]
                shared = { path = "shared", version = "0.6.0" }
                "#,
            ),
            (
                "a/Cargo.toml",
                r#"
                [package]
                name = "a"

                [dependencies]
                member = { path = "../member", version = "0.4.0" }
                shared = { workspace = true }
                remote = { git = "https://example.com/remote", version = "0.4.0" }
                ahead = "0.6.0"
                elsewhere = { version = "0.4.0", registry = "other" }
                behind = { version = "0.4.0", registry = "crates-io" }

                [dev-dependencies]
                elsewhere = { version = "0.4.0", registry-index = "sparse+https://example.com/" }
                "#,
            ),
        ]);

        let index = Index::open(&fs, &dir.display().to_string()).unwrap();
        let expected = "a/Cargo.toml [dependencies] behind = \"0.4.0\" (latest 0.5.0)";
        assert_eq!(search_outdated(&crates, None, &index).await, [expected]);

        // A path dependency isn't what a package from a registry resolves,
        // and one from another registry isn't compared either.
        let lock = parse_lock(
            r#"
            [[package]]
            name = "member"
            version = "0.4.0"
            source = "registry+https://github.com/rust-lang/crates.io-index"

            [[package]]
            name = "elsewhere"
            version = "0.4.0"
            source = "registry+https://example.com/index"
            "#,
        )
        .unwrap();

        assert_eq!(
            search_transitive(&crates, &lock, None, &index).await,
            [
                format!("requirement: {expected}"),
                "transitive: member 0.4.0 (latest 0.5.0)".to_owned(),
            ]
        );
    }

    const LOCK: &str = r#"
        version = 4

        [[package]]
        name = "a"
        version = "0.1.0"
        dependencies = ["serde", "serde_json", "syn 1.0.100"]

        [[package]]
        name = "serde"
        version = "1.0.100"
        source = "registry+https://github.com/rust-lang/crates.io-index"

        [[package]]
        name = "serde_json"
        version = "1.0.100"
        source = "registry+https://github.com/rust-lang/crates.io-index"
        dependencies = ["itoa", "serde", "syn 2.0.1"]

        [[package]]
        name = "itoa"
        version = "1.0.1"
        source = "registry+https://github.com/rust-lang/crates.io-index"

        [[package]]
        name = "syn"
        version = "1.0.100"
        source = "registry+https://github.com/rust-lang/crates.io-index"

        [[package]]
        name = "syn"
        version = "2.0.1"
        source = "registry+https://github.com/rust-lang/crates.io-index"

        [[package]]
        name = "local"
        version = "0.1.0"
        source = "git+https://example.com/local#abc123"
    "#;

    #[test]
    fn lock_packages() {
        let lock = parse_lock(LOCK).unwrap();

        let names = lock
            .iter()
            .map(|p| format!("{} {} {:?}", p.name, p.version, p.dependents))
            .collect::<Vec<_>>();

        assert_eq!(
            names,
            [
                "serde 1.0.100 [\"a\", \"serde_json\"]",
                "serde_json 1.0.100 [\"a\"]",
                "itoa 1.0.1 [\"serde_json\"]",
                "syn 1.0.100 [\"a\"]",
                "syn 2.0.1 [\"serde_json\"]",
            ]
        );
    }

    async fn search_transitive(
        crates: &Crates,
        lock: &[LockedPackage],
        spec: Option<&str>,
        index: &Index,
    ) -> Vec<String> {
        let spec = spec.map(|spec| parse_spec(spec).unwrap());

        transitive(crates, lock, spec.as_ref(), index)
            .await
            .unwrap()
            .into_iter()
            .map(|found| match &found {
                Outdated::Requirement(f, _) => format!("{}: {} {found}", found.label(), f.manifest),
                _ => format!("{}: {found}", found.label()),
            })
            .collect()
    }

    #[tokio::test]
    async fn transitive_local_index() {
        let (fs, dir) = crate::testing::memory();

        crate::cli::index::write_for_test(
            &fs,
            &dir,
            "serde",
            &[("1.0.100", false), ("1.0.228", false)],
        );
        crate::cli::index::write_for_test(&fs, &dir, "serde_json", &[("1.0.100", false)]);
        crate::cli::index::write_for_test(
            &fs,
            &dir,
            "itoa",
            &[("1.0.1", false), ("1.0.15", false)],
        );
        crate::cli::index::write_for_test(
            &fs,
            &dir,
            "syn",
            &[("1.0.109", false), ("2.0.100", false)],
        );

        let crates = crates(&[(
            "Cargo.toml",
            r#"
            [package]
            name = "a"

            [dependencies]
            serde = "1.0.100"
            serde_json = "1"
            syn = "1.0.50"
            "#,
        )]);

        let lock = parse_lock(LOCK).unwrap();
        let index = Index::open(&fs, &dir.display().to_string()).unwrap();

        assert_eq!(
            search_transitive(&crates, &lock, None, &index).await,
            [
                "requirement: Cargo.toml [dependencies] syn = \"1.0.50\" (latest 2.0.100)",
                "locked: serde 1.0.100 (latest 1.0.228)",
                "transitive: itoa 1.0.1 (latest 1.0.15, via serde_json)",
                "transitive: syn 2.0.1 (latest 2.0.100, via serde_json)",
            ]
        );

        assert_eq!(
            search_transitive(&crates, &lock, Some("syn >=2"), &index).await,
            ["transitive: syn 2.0.1 (latest 2.0.100, via serde_json)"]
        );

        assert_eq!(
            search_transitive(&crates, &[], None, &index).await,
            ["requirement: Cargo.toml [dependencies] syn = \"1.0.50\" (latest 2.0.100)"]
        );
    }
}
