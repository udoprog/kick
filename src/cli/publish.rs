use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};

use crate::error::{Context, Message, Result};
use clap::Parser;
use fanfare::Scope;
use musli::{Decode, Encode};

use relative_path::{RelativePath, RelativePathBuf};
use semver::Version;
use terrarium::Filesystem;

use crate::cargo::{
    BUILD_DEPENDENCIES, DEPENDENCIES, DEV_DEPENDENCIES, Dependency, Manifest, Package,
};
use crate::changes::{AllowDirty, Change, NoVerify, RepoMatcher};
use crate::cli::WithRepos;
use crate::cli::crate_names;
use crate::cli::dangerous::{Affected, Dangerous};
use crate::cli::index::{CRATES_IO, Index};
use crate::cli::with_repos::repo_label;
use crate::ctxt::{Ctxt, Paths};
use crate::model::Repo;
use crate::process::Command;
use crate::restore::restore_written;
use crate::system::Git;
use crate::terminal;
use crate::tilde::Tilde;
use crate::version_groups::{self, ResolvedGroups};
use crate::workspace::{CARGO_TOML, Crates};

/// Directory, relative to the package being published, where the original
/// manifest is kept while a modified one is being published. Cargo never
/// packages the `target` directory of a package.
const BACKUP_DIR: [&str; 2] = ["target", "kick-publish"];
/// The target trug modules are built for.
const WASM_TARGET: &str = "wasm32-unknown-unknown";
/// File name of the kept manifest.
const BACKUP_NAME: &str = "Cargo.toml.keep";
/// Where older versions of kick kept the original manifest.
const LEGACY_BACKUP_NAME: &str = "Cargo.toml.keep";

#[derive(Default, Debug, Parser)]
pub(crate) struct Opts {
    /// Provide a list of crates which we do not verify locally by adding
    /// --no-verify to cargo publish.
    #[arg(long)]
    no_verify: Vec<String>,
    /// Provide a list of crates which are published with their uncommitted
    /// changes by adding --allow-dirty to cargo publish.
    #[arg(long)]
    allow_dirty: Vec<String>,
    /// Provide a list of crates which we remove all dev-dependencies from
    /// since it contributes to circular dependencies during publishing.
    #[arg(long)]
    remove_dev: Vec<String>,
    /// Do not remove dev-dependencies which form a cycle with the crates being
    /// published.
    ///
    /// By default, when a crate has to be published before a crate it has a
    /// versioned dev-dependency on, that dev-dependency is temporarily removed
    /// from its Cargo.toml while publishing, since cargo would otherwise fail
    /// to resolve it against the registry. With this option the manifest is
    /// left alone and only --no-verify is passed instead.
    #[arg(long)]
    keep_circular_dev: bool,
    /// Skip publishing a crate, even when a crate in its `[[version_group]]`
    /// is named.
    #[arg(long)]
    skip: Vec<String>,
    /// Ignore `[[version_group]]` configuration, and only publish the named
    /// crates rather than every crate in their version group.
    #[arg(long)]
    no_group: bool,
    /// Perform a dry run by passing --dry-run to cargo publish.
    #[arg(long)]
    dry_run: bool,
    /// Allow publishing from more than one repo with --save, by giving the
    /// phrase which is asked for without this option, like
    /// `publish-3-repos`.
    #[arg(long, value_name = "WHAT")]
    pub(crate) allow_dangerous: Option<String>,
    /// Options passed to cargo publish.
    #[arg(long = "option", short = 'O')]
    cargo_options: Vec<OsString>,
    /// The registry index checked while planning for versions which are
    /// already published, which are then skipped: a sparse index URL
    /// (`sparse+https://...`), a `file://` URL or a local directory with the
    /// same layout.
    ///
    /// By default this is the one of crates.io, which is not checked for
    /// crates with another registry in their `publish` field.
    #[arg(long, value_name = "URL")]
    index: Option<String>,
    /// List of crates to consider when publishing. Naming a crate in a
    /// `[[version_group]]` publishes every publishable crate in the group,
    /// unless `--no-group` is passed.
    crates: Vec<String>,
}

pub(crate) async fn entry<'repo>(with_repos: &mut WithRepos<'repo>, opts: &Opts) -> Result<()> {
    let others = [
        &opts.skip,
        &opts.no_verify,
        &opts.allow_dirty,
        &opts.remove_dev,
    ];

    crate_names::check(
        with_repos.cx(),
        opts.crates.iter().map(String::as_str),
        others.into_iter().flatten().map(String::as_str),
        opts.no_group,
    )?;

    let index = PublishIndex::open(with_repos.cx().fs, opts.index.as_deref())?;

    with_repos
        .run_async(
            "planning publish",
            format_args!("publish: {opts:?}"),
            async |scope, cx, repo| publish(scope, cx, opts, repo, &index).await,
            |()| Ok(()),
        )
        .await?;

    Ok(())
}

#[tracing::instrument(skip_all)]
async fn publish(
    scope: &Scope,
    cx: &Ctxt<'_>,
    opts: &Opts,
    repo: &Repo,
    index: &PublishIndex,
) -> Result<()> {
    let workspace = repo.workspace(cx)?;
    let no_verify = opts.no_verify.iter().cloned().collect::<HashSet<_>>();
    let allow_dirty = opts.allow_dirty.iter().cloned().collect::<HashSet<_>>();
    let remove_dev = opts.remove_dev.iter().cloned().collect::<HashSet<_>>();
    let skip = opts.skip.iter().cloned().collect::<HashSet<_>>();

    let groups = if opts.crates.is_empty() || opts.no_group {
        ResolvedGroups::default()
    } else {
        let mut known = BTreeSet::new();
        let mut releasable = BTreeSet::new();

        for manifest in workspace.manifests() {
            let Some(package) = manifest.as_package() else {
                continue;
            };

            let name = package.name()?;
            known.insert(name);

            if package.is_publish(workspace) {
                releasable.insert(name);
            }
        }

        ResolvedGroups::resolve(cx.config.version_groups(repo), &known, &releasable)?
    };

    let planned = select(plan(workspace)?, &opts.crates, &skip, &groups);

    scope.activity("looking up published versions");
    let planned = unpublished(workspace, planned, index).await?;

    scope.result(match planned.len() {
        0 => String::from("nothing to publish"),
        1 => String::from("1 crate to publish"),
        n => format!("{n} crates to publish"),
    });

    for planned in planned {
        let name = planned.name;

        let circular = !planned.circular_dev.is_empty();

        let no_verify = match (no_verify.contains(name), circular && opts.keep_circular_dev) {
            (true, _) => Some(NoVerify::Argument),
            (_, true) => Some(NoVerify::Circular),
            _ => None,
        };

        let remove_dev = remove_dev.contains(name);

        let circular_dev = if opts.keep_circular_dev || remove_dev {
            Vec::new()
        } else {
            planned.circular_dev
        };

        let allow_dirty = match (
            allow_dirty.contains(name),
            remove_dev,
            !circular_dev.is_empty(),
        ) {
            (true, _, _) => Some(AllowDirty::Argument),
            (_, true, _) => Some(AllowDirty::DevDependency),
            (_, _, true) => Some(AllowDirty::CircularDevDependency),
            _ => None,
        };

        let trug_wasm = match planned.manifest.as_package() {
            Some(package) => trug_module_wasm(package).with_context(|| {
                Message::RelativePath(cx.display(planned.manifest.path()).to_string())
            })?,
            None => None,
        };

        cx.change(Change::Publish {
            name: name.to_owned(),
            manifest_dir: planned.manifest.dir().to_owned(),
            dry_run: opts.dry_run,
            no_verify,
            allow_dirty,
            remove_dev,
            args: opts.cargo_options.clone(),
            circular_dev,
            depends_on: planned.depends_on,
            trug_wasm,
        })?;
    }

    Ok(())
}

/// Fail if saving would publish crates from more than one repo, unless
/// `allow` is the phrase for it.
///
/// If nothing would be published for real, this returns the phrase which is
/// needed to do so, if any.
pub(crate) fn confirm(cx: &Ctxt<'_>, save: bool, allow: Option<&str>) -> Result<Option<String>> {
    let mut crates = Vec::new();

    for change in cx.changes().iter().filter(|c| !c.written) {
        if let Change::Publish {
            name,
            manifest_dir,
            dry_run,
            ..
        } = &change.change
        {
            crates.push((name.clone(), manifest_dir.clone(), *dry_run));
        }
    }

    let publishes = save && crates.iter().any(|(_, _, dry_run)| !dry_run);

    if publishes {
        crates.retain(|(_, _, dry_run)| !dry_run);
    }

    let dangerous = dangerous(cx, &crates);

    if publishes {
        dangerous.check(allow)?;
        return Ok(None);
    }

    Ok(dangerous.required().map(str::to_owned))
}

/// Describe publishing the given crates, grouped by the repo they are in.
///
/// A staged crate whose repo is no longer configured counts as a repo of its
/// own, even if it is inside of another repo.
fn dangerous(cx: &Ctxt<'_>, crates: &[(String, RelativePathBuf, bool)]) -> Dangerous {
    let matcher = RepoMatcher::new(cx);
    let repos = cx.repos().collect::<Vec<_>>();
    let mut groups = BTreeMap::<_, (Option<&Crates>, Vec<_>)>::new();

    for (name, dir, _) in crates {
        // NB: The project root stands in for its repos when none are
        // configured, so being inside of a repo doesn't mean the crate belongs
        // to it.
        let found = matcher.match_rel(cx, dir).and_then(|index| {
            let repo = repos.get(index).copied()?;
            let workspace = repo.try_workspace(cx).ok().flatten()?;
            workspace.packages().find(|m| m.dir() == dir)?;
            Some((index, repo, workspace))
        });

        let (key, workspace) = match found {
            Some((index, repo, workspace)) => ((Some(index), repo.path()), Some(workspace)),
            None => ((None, dir.as_relative_path()), None),
        };

        groups
            .entry(key)
            .or_insert_with(|| (workspace, Vec::new()))
            .1
            .push((name, dir));
    }

    let affected = groups
        .into_iter()
        .map(|((_, path), (workspace, crates))| {
            let details = crates
                .into_iter()
                .map(
                    |(name, dir)| match workspace.and_then(|w| crate_version(w, dir)) {
                        Some(version) => format!("{name} {version}"),
                        None => name.clone(),
                    },
                )
                .collect();

            Affected {
                name: repo_label(cx, path),
                details,
            }
        })
        .collect::<Vec<_>>();

    let count = affected.len();
    let s = if count == 1 { "" } else { "s" };

    Dangerous {
        action: format!("publish crates from {count} repo{s}, which can't be undone"),
        phrase: format!("publish-{count}-repos"),
        threshold: 1,
        affected,
    }
}

/// The crate `name` in `dir` along with its version, if it can be determined.
pub(crate) fn crate_label(
    cx: &Ctxt<'_>,
    matcher: &RepoMatcher,
    name: &str,
    dir: &RelativePath,
) -> String {
    let version = matcher
        .match_rel(cx, dir)
        .and_then(|index| cx.repos().nth(index)?.try_workspace(cx).ok().flatten())
        .and_then(|workspace| crate_version(workspace, dir));

    match version {
        Some(version) => format!("{name} {version}"),
        None => name.to_owned(),
    }
}

/// The version of the crate in `dir`, if it can be determined.
fn crate_version(workspace: &Crates, dir: &RelativePath) -> Option<Version> {
    let manifest = workspace.packages().find(|m| m.dir() == dir)?;
    let inherited = version_groups::workspace_version(workspace).ok().flatten();

    version_groups::package_version(manifest.as_package()?, inherited.as_ref())
        .ok()?
        .version()
        .cloned()
}

/// Keep the planned crates which are selected for publishing.
///
/// With no `named` crates every planned crate is selected. Otherwise the named
/// crates are, along with the other members of their version group in
/// `groups`. Crates in `skip` are never selected.
fn select<'a>(
    planned: Vec<Planned<'a>>,
    named: &[String],
    skip: &HashSet<String>,
    groups: &ResolvedGroups,
) -> Vec<Planned<'a>> {
    if named.is_empty() {
        return planned
            .into_iter()
            .filter(|p| !skip.contains(p.name))
            .collect();
    }

    let named_set = named.iter().map(String::as_str).collect::<HashSet<_>>();

    // Crates pulled in by a group, with the named crate which pulled them in.
    let mut pulled = HashMap::<&str, &str>::new();

    for name in named {
        for member in groups.group_of(name).into_iter().flatten() {
            if !named_set.contains(member.as_str()) {
                pulled.entry(member.as_str()).or_insert(name.as_str());
            }
        }
    }

    let mut output = Vec::with_capacity(planned.len());

    for p in planned {
        if skip.contains(p.name) {
            continue;
        }

        if !named_set.contains(p.name) {
            let Some(by) = pulled.get(p.name) else {
                continue;
            };

            let group = groups.entry_of(p.name).unwrap_or(by);
            tracing::info!(
                "Publishing {} since it shares the version group `{group}` with {by}",
                p.name
            );
        }

        output.push(p);
    }

    output
}

/// The index which is checked for versions which are already published.
struct PublishIndex {
    index: Index,
    /// Only crates which are published to crates.io are on the index.
    is_crates_io: bool,
}

impl PublishIndex {
    /// Open the index which was asked for, which is taken to be the one every
    /// crate is published to, else the one of crates.io.
    fn open(fs: &Filesystem, index: Option<&str>) -> Result<Self> {
        Ok(Self {
            index: Index::open(fs, index.unwrap_or(CRATES_IO))?.without_missing_warning(),
            is_crates_io: index.is_none(),
        })
    }

    /// Test if `package` is published to the registry of the index.
    fn has(&self, workspace: &Crates, package: Package<'_>) -> bool {
        !self.is_crates_io || package.is_publish_to_crates_io(workspace)
    }
}

/// Drop the planned crates whose current version is already on the index,
/// yanked versions included since cargo cannot publish them again.
///
/// Crates which could not be looked up or are published to another registry
/// are kept, leaving it to `cargo publish` to tell whether they are already
/// published.
async fn unpublished<'a>(
    workspace: &Crates,
    planned: Vec<Planned<'a>>,
    index: &PublishIndex,
) -> Result<Vec<Planned<'a>>> {
    let workspace_version = version_groups::workspace_version(workspace)?;

    let mut versions = Vec::with_capacity(planned.len());

    for p in &planned {
        let version = match p.manifest.as_package() {
            Some(package) if index.has(workspace, package) => {
                version_groups::package_version(package, workspace_version.as_ref())?
                    .version()
                    .cloned()
            }
            _ => None,
        };

        versions.push(version);
    }

    let lookups = planned
        .iter()
        .zip(&versions)
        .map(|(p, version)| async move {
            let version = version.as_ref()?;
            Some(index.index.is_published(p.name, version).await)
        });

    let published = futures_util::future::join_all(lookups).await;

    let mut output = Vec::with_capacity(planned.len());

    for ((p, version), published) in planned.into_iter().zip(&versions).zip(published) {
        match (version, published) {
            (Some(version), Some(Ok(true))) => {
                tracing::info!("{}@{version} is already published, skipping", p.name);
                continue;
            }
            (Some(version), Some(Err(error))) => {
                tracing::warn!(
                    "Could not check if {}@{version} is already published: {error:#}",
                    p.name
                );
            }
            _ => {}
        }

        output.push(p);
    }

    Ok(output)
}

/// A dev-dependency which is removed from a manifest while publishing since
/// it refers to a crate which is published later.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub(crate) struct CircularDev {
    /// The `cfg` of the `[target.<cfg>.dev-dependencies]` table the dependency
    /// is declared in, or `None` for `[dev-dependencies]`.
    pub(crate) target: Option<String>,
    /// The key the dependency is declared under.
    pub(crate) key: String,
    /// The package the dependency refers to.
    pub(crate) package: String,
}

impl fmt::Display for CircularDev {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.target {
            Some(target) => write!(f, "[target.'{target}'.dev-dependencies] ")?,
            None => write!(f, "[dev-dependencies] ")?,
        }

        write!(f, "{}", self.key)?;

        if self.key != self.package {
            write!(f, " (package {})", self.package)?;
        }

        Ok(())
    }
}

/// A crate in the order it should be published.
struct Planned<'a> {
    manifest: &'a Manifest,
    name: &'a str,
    /// Dev-dependencies which have to be removed while publishing since they
    /// refer to crates which are published later.
    circular_dev: Vec<CircularDev>,
    /// Crates in the workspace which have to be published before this one.
    depends_on: Vec<String>,
}

struct Node<'a> {
    id: usize,
    manifest: &'a Manifest,
    name: &'a str,
    deps: Vec<Edge<'a>>,
}

impl<'a> Node<'a> {
    /// The dependencies which have to be published first and aren't yet.
    fn remaining(&self, published: &HashSet<usize>) -> impl Iterator<Item = &Edge<'a>> {
        self.deps
            .iter()
            .filter(|e| !e.is_broken && !published.contains(&e.to))
    }

    /// Test if the crate only waits on dev-dependencies.
    fn is_only_dev(&self, published: &HashSet<usize>) -> bool {
        self.remaining(published)
            .all(|e| matches!(e.dep.kind, DepKind::Dev))
    }

    /// Test if the crate waits on itself through the `pending` crates.
    fn is_on_cycle(&self, pending: &[Node<'_>]) -> bool {
        let mut visited = HashSet::new();
        let mut queue = vec![self.deps.as_slice()];

        while let Some(deps) = queue.pop() {
            let next = pending
                .iter()
                .filter(|n| deps.iter().any(|e| !e.is_broken && e.to == n.id));

            for node in next {
                if node.id == self.id {
                    return true;
                }

                if visited.insert(node.id) {
                    queue.push(&node.deps);
                }
            }
        }

        false
    }
}

/// A dependency on another crate which is published.
struct Edge<'a> {
    dep: Dep<'a>,
    /// The id of the node it refers to.
    to: usize,
    /// It is a dev-dependency which was dropped to break a cycle.
    is_broken: bool,
}

/// Order the publishable crates in the workspace so that every crate is
/// published after the crates it depends on.
///
/// Cycles can only be broken through dev-dependencies. When no crate can be
/// published, the dev-dependencies of a crate which only waits on
/// dev-dependencies are dropped from the graph and reported as
/// [`CircularDev`]. Dev-dependencies without a version are ignored, since cargo
/// strips them when packaging.
fn plan(workspace: &Crates) -> Result<Vec<Planned<'_>>> {
    let mut nodes = Vec::new();

    for manifest in workspace.packages() {
        let Some(p) = manifest.as_package() else {
            continue;
        };

        if !p.is_publish(workspace) {
            continue;
        }

        nodes.push(Node {
            id: nodes.len(),
            manifest,
            name: p.name()?,
            deps: Vec::new(),
        });
    }

    let index = nodes
        .iter()
        .map(|n| (n.name, n.id))
        .collect::<HashMap<_, _>>();

    for node in &mut nodes {
        node.deps = collect_deps(node.manifest, workspace)?
            .into_iter()
            .filter(|d| d.name != node.name)
            .filter_map(|dep| {
                Some(Edge {
                    to: *index.get(dep.name)?,
                    dep,
                    is_broken: false,
                })
            })
            .collect();

        for edge in &node.deps {
            tracing::trace!("{} -> {}", node.name, edge.dep);
        }
    }

    let mut pending = nodes;
    let mut published = HashSet::new();
    let mut ordered = Vec::with_capacity(pending.len());

    while !pending.is_empty() {
        let count = pending.len();

        for node in std::mem::take(&mut pending) {
            if node.remaining(&published).next().is_some() {
                pending.push(node);
                continue;
            }

            tracing::trace!("Adding: {}", node.name);
            published.insert(node.id);
            ordered.push(node);
        }

        if pending.len() < count {
            continue;
        }

        // Every pending crate waits on another pending crate, so there is a
        // cycle. Break it by dropping the dev-dependencies of a crate which
        // only waits on dev-dependencies, preferring one which is part of a
        // cycle itself so that unrelated dev-dependencies are kept.
        let candidate = pending
            .iter()
            .position(|n| n.is_only_dev(&published) && n.is_on_cycle(&pending))
            .or_else(|| pending.iter().position(|n| n.is_only_dev(&published)));

        let Some(node) = candidate.and_then(|i| pending.get_mut(i)) else {
            let pending = pending
                .iter()
                .map(|node| {
                    let deps = node
                        .remaining(&published)
                        .map(|e| e.dep.to_string())
                        .collect::<Vec<_>>();
                    format!("{} -> [{}]", node.name, deps.join(", "))
                })
                .collect::<Vec<_>>();

            let ordered = ordered.iter().map(|n| n.name).collect::<Vec<_>>();

            return Err(Message::PublishCyclicDependencies {
                pending: pending.join(", "),
                ordered: format!("{ordered:?}"),
            }
            .into());
        };

        tracing::trace!("Breaking dev-dependencies of: {}", node.name);

        for edge in &mut node.deps {
            edge.is_broken = !published.contains(&edge.to);
        }
    }

    let mut output = Vec::with_capacity(ordered.len());

    for node in ordered {
        let mut circular_dev = Vec::new();
        let mut depends_on = Vec::<String>::new();

        for Edge { dep, is_broken, .. } in node.deps {
            if is_broken {
                circular_dev.push(CircularDev {
                    target: dep.target.map(str::to_owned),
                    key: dep.key.to_owned(),
                    package: dep.name.to_owned(),
                });
            } else if !depends_on.iter().any(|n| n == dep.name) {
                depends_on.push(dep.name.to_owned());
            }
        }

        output.push(Planned {
            manifest: node.manifest,
            name: node.name,
            circular_dev,
            depends_on,
        });
    }

    Ok(output)
}

/// Collect every dependency of a manifest which matters for publishing,
/// including those in `[target.<cfg>.*]` tables.
fn collect_deps<'a>(manifest: &'a Manifest, workspace: &'a Crates) -> Result<Vec<Dep<'a>>> {
    let mut tables = Vec::new();

    let top = [
        (DepKind::Runtime, manifest.dependencies(workspace)),
        (DepKind::Dev, manifest.dev_dependencies(workspace)),
        (DepKind::Build, manifest.build_dependencies(workspace)),
    ];

    for (kind, deps) in top {
        tables.extend(deps.map(|deps| (kind, None, deps)));
    }

    for (kind, key) in [
        (DepKind::Runtime, DEPENDENCIES),
        (DepKind::Dev, DEV_DEPENDENCIES),
        (DepKind::Build, BUILD_DEPENDENCIES),
    ] {
        for (target, deps) in manifest.target_dependencies(workspace, key) {
            tables.push((kind, Some(target), deps));
        }
    }

    let mut output = Vec::new();

    for (kind, target, deps) in tables {
        for dep in deps.iter() {
            // Cargo strips dev-dependencies without a version when packaging,
            // so they don't constrain the publishing order.
            if matches!(kind, DepKind::Dev) && !dep.has_version()? {
                continue;
            }

            output.push(Dep::new(kind, target, dep)?);
        }
    }

    Ok(output)
}

#[derive(Debug, Clone, Copy)]
enum DepKind {
    Runtime,
    Dev,
    Build,
}

struct Dep<'a> {
    name: &'a str,
    key: &'a str,
    target: Option<&'a str>,
    kind: DepKind,
}

impl<'a> Dep<'a> {
    #[inline]
    fn new(kind: DepKind, target: Option<&'a str>, dep: Dependency<'a>) -> Result<Self> {
        Ok(Self {
            name: *dep.package()?,
            key: dep.key(),
            target,
            kind,
        })
    }
}

impl fmt::Display for Dep<'_> {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.name)?;

        match &self.kind {
            DepKind::Runtime => (),
            DepKind::Dev => {
                write!(f, " (dev)")?;
            }
            DepKind::Build => {
                write!(f, " (build)")?;
            }
        }

        if let Some(target) = self.target {
            write!(f, " (target {target})")?;
        }

        Ok(())
    }
}

impl fmt::Debug for Dep<'_> {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Dep({self})")
    }
}

/// Remove dev-dependencies from a manifest before it is published.
///
/// If `all` is set, every dev-dependency table is removed, otherwise only the
/// `circular` entries. Returns a description of what was removed.
pub(crate) fn strip_dev_dependencies(
    paths: Paths<'_>,
    manifest: &mut Manifest,
    all: bool,
    circular: &[CircularDev],
) -> Vec<String> {
    let mut removed = Vec::new();

    if all {
        if manifest.remove_all(DEV_DEPENDENCIES) {
            removed.push(String::from("all dev-dependencies due to `--remove-dev`"));
        }

        return removed;
    }

    for dev in circular {
        if manifest.remove_dev_dependency(dev.target.as_deref(), &dev.key) {
            removed.push(format!("{dev}, since `{}` is published later", dev.package));
        } else {
            tracing::warn!(
                "{}: Missing dev-dependency {dev}",
                paths.display(manifest.path())
            );
        }
    }

    removed
}

/// Fail if an interrupted publish left a modified manifest behind.
#[allow(
    clippy::disallowed_methods,
    reason = "cargo publishes from the directory"
)]
pub(crate) fn check_leftover_backup(dir: &Path) -> Result<()> {
    for path in [
        backup_dir(dir).join(BACKUP_NAME),
        dir.join(LEGACY_BACKUP_NAME),
    ] {
        if path.exists() {
            return Err(Message::PublishLeftoverBackup {
                backup: path,
                manifest: dir.join(CARGO_TOML),
            }
            .into());
        }
    }

    Ok(())
}

fn backup_dir(dir: &Path) -> PathBuf {
    BACKUP_DIR
        .iter()
        .fold(dir.to_owned(), |path, c| path.join(c))
}

/// Keeps the original manifest of a package while a modified one is
/// published, and puts it back when dropped. Since kick catches Ctrl-C, this
/// also happens when publishing is interrupted.
pub(crate) struct ManifestBackup {
    fs: Filesystem,
    manifest: PathBuf,
    backup: PathBuf,
    /// Directories which were created for the backup and should be removed.
    created: Vec<PathBuf>,
    /// The content written to the manifest, which it must still have to be
    /// restored.
    written: Vec<u8>,
    armed: bool,
}

#[allow(
    clippy::disallowed_methods,
    reason = "cargo reads the manifest while it is replaced"
)]
impl ManifestBackup {
    /// Back up the manifest in `dir` and replace it with `manifest`.
    pub(crate) fn replace(fs: &Filesystem, dir: &Path, manifest: &Manifest) -> Result<Self> {
        check_leftover_backup(dir)?;

        let mut this = Self {
            fs: fs.clone(),
            manifest: dir.join(CARGO_TOML),
            backup: backup_dir(dir).join(BACKUP_NAME),
            created: Vec::new(),
            written: manifest.to_toml_string().into_bytes(),
            armed: false,
        };

        let mut current = dir.to_owned();

        for c in BACKUP_DIR {
            current.push(c);

            if !current.is_dir() {
                fs::create_dir(&current).with_context(|| Message::CreatingDir(current.clone()))?;
                this.created.push(current.clone());
            }
        }

        fs::copy(&this.manifest, &this.backup).with_context(|| Message::CopyingPath {
            from: this.manifest.clone(),
            to: this.backup.clone(),
        })?;

        this.armed = true;

        fs::write(&this.manifest, &this.written)
            .with_context(|| Message::WritingFile(this.manifest.clone()))?;

        Ok(this)
    }

    /// Put the original manifest back, unless the manifest was changed by
    /// something else while it was replaced.
    pub(crate) fn restore(&mut self) -> Result<()> {
        if std::mem::take(&mut self.armed) {
            restore_written(&self.fs, &self.backup, &self.manifest, &self.written)?;
        }

        for dir in self.created.drain(..).rev() {
            // Only removes the directory if it is empty, which it isn't if
            // something else put files in it.
            _ = fs::remove_dir(&dir);
        }

        Ok(())
    }
}

impl Drop for ManifestBackup {
    #[inline]
    fn drop(&mut self) {
        if let Err(error) = self.restore() {
            tracing::error!(
                "Failed to restore {} from {}: {}",
                self.manifest.tilde(),
                self.backup.tilde(),
                error.display_chain()
            );
        }
    }
}

/// The prebuilt wasm of a trug module, from
/// `[package.metadata.trug.module] wasm`, relative to the crate root.
pub(crate) fn trug_module_wasm(package: Package<'_>) -> Result<Option<RelativePathBuf>> {
    let Some(wasm) = package
        .table()
        .get("metadata")
        .and_then(|value| value.as_table()?.get("trug"))
        .and_then(|value| value.as_table()?.get("module"))
        .and_then(|value| value.as_table()?.get("wasm"))
    else {
        return Ok(None);
    };

    let Some(wasm) = wasm.as_str() else {
        return Err(Message::TrugWasmNotString.into());
    };

    let mut path = RelativePathBuf::new();

    for c in Path::new(wasm).components() {
        match c {
            std::path::Component::Normal(c) => {
                let Some(c) = c.to_str() else {
                    return Err(Message::TrugWasmInvalidUtf8 {
                        wasm: wasm.to_owned(),
                    }
                    .into());
                };

                path.push(c);
            }
            std::path::Component::CurDir => {}
            _ => {
                return Err(Message::TrugWasmOutsideCrate {
                    wasm: wasm.to_owned(),
                }
                .into());
            }
        }
    }

    if path.as_str().is_empty() {
        return Err(Message::TrugWasmMustNameFile {
            wasm: wasm.to_owned(),
        }
        .into());
    }

    Ok(Some(path))
}

/// Arguments to `cargo` which build the trug module `name` the way trug
/// builds modules from source.
pub(crate) fn trug_build_args(name: &str) -> Vec<String> {
    let mut args = vec![
        String::from("build"),
        String::from("-p"),
        name.to_owned(),
        String::from("--lib"),
        String::from("--target"),
        String::from(WASM_TARGET),
        String::from("--release"),
    ];

    for config in [
        "profile.release.opt-level=\"s\"",
        "profile.release.lto=true",
        "profile.release.codegen-units=1",
    ] {
        args.push(String::from("--config"));
        args.push(String::from(config));
    }

    args.push(String::from("--message-format"));
    args.push(String::from("json-render-diagnostics"));
    args
}

#[cfg(test)]
fn wasm_artifact(messages: &str, manifest: &Path) -> Option<PathBuf> {
    let decoded: Vec<_> = messages
        .lines()
        .filter_map(|line| crate::cargo::runner::decode_message(line).ok())
        .collect();

    crate::cargo::runner::find_wasm_artifact(&decoded, manifest)
}

/// Fail unless the toolchain cargo uses in `dir` has the wasm target.
#[allow(clippy::disallowed_methods, reason = "rustup installs the target")]
fn check_wasm_target(scope: &Scope, dir: &Path) -> Result<()> {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| OsString::from("rustc"));

    let output = Command::new(rustc)
        .args(["--print", "sysroot"])
        .lookup()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .current_dir(dir)
        .output(scope)?;

    if !output.status.success() {
        return Err(Message::RustcSysrootFailed {
            status: output.status.to_string(),
        }
        .into());
    }

    let sysroot = String::from_utf8_lossy(&output.stdout);
    let target = Path::new(sysroot.trim())
        .join("lib")
        .join("rustlib")
        .join(WASM_TARGET);

    if !target.is_dir() {
        return Err(Message::MissingWasmTarget {
            target: WASM_TARGET,
        }
        .into());
    }

    Ok(())
}

/// Build the trug module `name` in `dir` and copy its wasm to `wasm` in the
/// crate root.
pub(crate) fn build_trug_module(
    scope: &Scope,
    dir: &Path,
    name: &str,
    wasm: &RelativePathBuf,
) -> Result<()> {
    check_wasm_target(scope, dir)?;

    let mut command = Command::new("cargo");
    command
        .args(trug_build_args(name))
        .stdin(Stdio::null())
        .current_dir(dir);

    let output = crate::cargo::runner::run(scope, &mut command)?;

    if !output.status.success() {
        return Err(Message::TrugBuildFailed {
            status: output.status.to_string(),
        }
        .into());
    }

    let Some(artifact) =
        crate::cargo::runner::find_wasm_artifact(&output.messages, &dir.join(CARGO_TOML))
    else {
        return Err(Message::TrugNoWasmProduced.into());
    };

    copy_wasm(&artifact, dir, wasm)?;
    Ok(())
}

/// Copy a built wasm to `wasm` in the crate root `dir`, returning where it
/// was copied to.
#[allow(
    clippy::disallowed_methods,
    reason = "cargo builds the file, and packages the copy"
)]
fn copy_wasm(artifact: &Path, dir: &Path, wasm: &RelativePath) -> Result<PathBuf> {
    let to = wasm.to_path(dir);

    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent).with_context(|| Message::CreatingDir(parent.to_owned()))?;
    }

    fs::copy(artifact, &to).with_context(|| Message::CopyingPath {
        from: artifact.to_owned(),
        to: to.clone(),
    })?;

    Ok(to)
}

/// Test if `cargo package --list` output names `wasm`.
fn is_packaged(list: &str, wasm: &RelativePathBuf) -> bool {
    list.lines()
        .any(|line| RelativePath::new(line.trim()).normalize() == wasm.normalize())
}

/// Fail unless the crate `name` in `dir` packages `wasm`.
pub(crate) fn check_trug_packaged(
    scope: &Scope,
    dir: &Path,
    name: &str,
    wasm: &RelativePathBuf,
) -> Result<()> {
    // The wasm is not committed, so cargo would count it as dirty.
    let output = Command::new("cargo")
        .args(["package", "--list", "--allow-dirty", "-p", name])
        .lookup()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .current_dir(dir)
        .output(scope)?;

    if !output.status.success() {
        return Err(Message::CargoPackageListFailed {
            status: output.status.to_string(),
            stderr: terminal::hide(String::from_utf8_lossy(&output.stderr).trim_end()),
        }
        .into());
    }

    if !is_packaged(&String::from_utf8_lossy(&output.stdout), wasm) {
        return Err(Message::TrugNotInPackage {
            wasm: wasm.to_string(),
        }
        .into());
    }

    Ok(())
}

/// Fail like cargo would if the crate `name` in `dir` has uncommitted changes,
/// apart from the files `except` relative to `dir` and those of other packages
/// inside of it, which are not part of the crate.
#[allow(clippy::disallowed_methods, reason = "git says which files there are")]
pub(crate) fn check_clean_except(
    scope: &Scope,
    git: &Git,
    dir: &Path,
    name: &str,
    except: &[&str],
) -> Result<()> {
    let mut dirty = git.dirty_paths(scope, dir, except)?;

    if !dirty.is_empty() {
        let prefix = git.prefix(scope, dir)?;

        dirty.retain(|path| {
            let path = path.strip_prefix(&prefix).unwrap_or(path);

            !Path::new(path)
                .ancestors()
                .skip(1)
                .filter(|parent| !parent.as_os_str().is_empty())
                .any(|parent| dir.join(parent).join("Cargo.toml").is_file())
        });
    }

    if !dirty.is_empty() {
        return Err(Message::CrateDirtyFiles {
            count: dirty.len(),
            files: dirty.join("\n"),
            name: name.to_owned(),
        }
        .into());
    }

    Ok(())
}

/// The outcome of running cargo publish.
pub(crate) struct CargoPublish {
    pub(crate) status: ExitStatus,
    /// Cargo reported that the crate is already published.
    pub(crate) already_exists: bool,
}

/// Run a `cargo publish` command for the crate `name`, passing its output
/// through while checking whether the crate is already published.
pub(crate) fn run_cargo_publish(
    scope: &Scope,
    command: &mut Command,
    name: &str,
) -> Result<CargoPublish> {
    let mut already_exists = false;
    let mut check_line = |line: &str| {
        already_exists |= is_already_exists(line, name);

        if is_waiting_for_index(line) {
            scope.activity("waiting for the index");
        }
    };

    let output = crate::cargo::runner::run_with(
        scope,
        command,
        crate::cargo::runner::RunOptions {
            on_stderr_line: Some(&mut check_line),
            ..Default::default()
        },
    )?;

    Ok(CargoPublish {
        status: output.status,
        already_exists,
    })
}

/// Test if a line of cargo output says that the crate `name` already exists
/// on the registry, like `error: crate foo@1.0.0 already exists on crates.io
/// index`.
fn is_already_exists(line: &str, name: &str) -> bool {
    let Some((_, rest)) = line.split_once(&format!("crate {name}@")) else {
        return false;
    };

    rest.contains(" already exists on ")
}

/// Test if a line of cargo output says that it waits for the uploaded crate to
/// show up, like `note: waiting for foo v1.0.0 to be available at registry
/// `crates-io``.
fn is_waiting_for_index(line: &str) -> bool {
    line.contains("waiting for ") && line.contains(" to be available at ")
}

#[cfg(test)]
mod tests;
