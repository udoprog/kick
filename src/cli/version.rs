use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use clap::Parser;
use fanfare::Scope;
use nondestructive::toml::{TableMut, Value};
use semver::{Comparator, Op, Prerelease, Version, VersionReq};

use crate::cargo;
use crate::changes::{self, Change, ReleaseManifest, ReleasePackage};
use crate::cli::WithRepos;
use crate::cli::check;
use crate::cli::crate_names;
use crate::ctxt::Ctxt;
use crate::error::{Context, Error, Message, Result};
use crate::model::Repo;
use crate::release::{Date, ReleaseOpts};
use crate::urls::Urls;
use crate::version_groups::{self, PackageVersion, ResolvedGroups};
use crate::workspace::Crates;

#[derive(Default, Debug, Parser)]
pub(crate) struct Opts {
    /// Set an exact version, in [crate=]version form.
    ///
    /// `--exact <version>` sets every selected crate (all publishable crates
    /// when none are named) to that version, while `--exact <crate>=<version>`
    /// sets a single crate. Either way, a crate in a `[[version_group]]` pulls
    /// in its whole group unless `--no-group` is given.
    ///
    /// The version may be the one a crate already has, to release it with
    /// `--commit`. A crate set through `--exact <crate>=<version>` counts as
    /// named there.
    #[arg(long, alias = "override")]
    exact: Vec<String>,
    /// Perform a major version bump.
    ///
    /// The level flags, `--major`, `--minor`, `--patch`, `--breaking`,
    /// `--feature`, `--fix` and `--same`, each take the crates which get that
    /// level, so `--patch foo --minor bar baz` bumps `foo` by patch and `bar`
    /// and `baz` by minor in one run. One level flag may be given without
    /// crates, which applies it to the crates given as arguments, or else to
    /// every publishable crate not named by another level flag.
    #[arg(long, num_args = 0.., value_name = "CRATE")]
    major: Option<Vec<String>>,
    /// Perform a minor version bump. Takes crates like `--major`.
    #[arg(long, num_args = 0.., value_name = "CRATE")]
    minor: Option<Vec<String>>,
    /// Perform a patch bump. Takes crates like `--major`.
    #[arg(long, num_args = 0.., value_name = "CRATE")]
    patch: Option<Vec<String>>,
    /// Perform a breaking bump under Cargo's semver: major, or minor on
    /// `0.y.z`, or patch on `0.0.z`. Takes crates like `--major`.
    #[arg(long, num_args = 0.., value_name = "CRATE")]
    breaking: Option<Vec<String>>,
    /// Perform a compatible feature bump under Cargo's semver: minor, or patch
    /// on `0.y.z`. Fails on `0.0.z`, where every bump is breaking. Takes crates
    /// like `--major`.
    #[arg(long, num_args = 0.., value_name = "CRATE")]
    feature: Option<Vec<String>>,
    /// Perform a compatible fix bump under Cargo's semver: patch. Fails on
    /// `0.0.z`, where every bump is breaking. Takes crates like `--major`.
    #[arg(long, num_args = 0.., value_name = "CRATE")]
    fix: Option<Vec<String>>,
    /// Keep the current version without bumping it, to tag the current commit
    /// with `--commit`. Takes crates like `--major`.
    #[arg(long, num_args = 0.., value_name = "CRATE")]
    same: Option<Vec<String>>,
    /// Set a prerelease string.
    #[arg(long)]
    pre: Option<String>,
    /// Make a commit with the new version with the message `Release
    /// <version>`, and tag it `<version>`.
    ///
    /// Only the files which kick writes are committed, other modified files
    /// are left as they are with a warning.
    ///
    /// When only some of the crates are named, or the changed crates end up
    /// with different versions, the message names every crate whose version changes, like
    /// `Release foo-1.2.0, bar-0.3.0`, and each of them is tagged
    /// `<crate>-<version>`. The crates of a `[[version_group]]` are one entry,
    /// named after the group's `name` or else its first published crate.
    /// Naming every crate which changes with none named, all at one version,
    /// makes the same release as naming none.
    ///
    /// If the last commit already has every version being released, and kick
    /// has nothing to write, no commit is made and that one is tagged instead.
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
    /// A level flag given without crates applies to these. Crates in the same
    /// `[[version_group]]` as a selected crate are also bumped to the same
    /// version unless `--no-group` is specified.
    crates: Vec<String>,
}

impl Opts {
    /// Test if the command only reports, so it records no changes.
    pub(crate) fn is_read_only(&self) -> bool {
        self.verify || self.dry_run || !self.is_change()
    }

    fn is_change(&self) -> bool {
        self.level_flags().any(|(_, crates)| crates.is_some())
            || self.pre.is_some()
            || !self.exact.is_empty()
    }

    /// Each level flag with the crates given to it, if it was given.
    fn level_flags(&self) -> impl Iterator<Item = (Level, Option<&[String]>)> {
        [
            (Level::Part(Part::Major), &self.major),
            (Level::Part(Part::Minor), &self.minor),
            (Level::Part(Part::Patch), &self.patch),
            (Level::Intent(Intent::Breaking), &self.breaking),
            (Level::Intent(Intent::Feature), &self.feature),
            (Level::Intent(Intent::Fix), &self.fix),
            (Level::Same, &self.same),
        ]
        .into_iter()
        .map(|(level, crates)| (level, crates.as_deref()))
    }

    /// The levels to bump at: the one given without crates, if any, and each
    /// named crate with its level, in the order given.
    fn levels(&self) -> Result<(Option<Level>, Vec<(String, Level)>)> {
        let mut bare = None;
        let mut named = Vec::new();

        for (level, crates) in self.level_flags() {
            match crates {
                None => {}
                Some([]) => {
                    if let Some(other) = bare.replace(level) {
                        return Err(Error::new(Message::VersionMultipleBareLevels {
                            first: other.flag(),
                            second: level.flag(),
                        }));
                    }
                }
                Some(crates) => {
                    named.extend(crates.iter().map(|name| (name.clone(), level)));
                }
            }
        }

        if bare.is_none() && !named.is_empty() && !self.crates.is_empty() {
            let crates = self
                .crates
                .iter()
                .map(|c| format!("`{c}`"))
                .collect::<Vec<_>>()
                .join(", ");

            return Err(Error::new(Message::VersionMissingLevelForCrates {
                crates,
                example: self.crates.join(" "),
            }));
        }

        Ok((bare, named))
    }
}

pub(crate) fn entry<'repo>(with_repos: &mut WithRepos<'repo>, opts: &Opts) -> Result<()> {
    if opts.verify && (opts.is_change() || opts.commit || opts.dry_run) {
        return Err(Error::new(Message::VersionVerifyConflictingFlags));
    }

    if opts.commit && !opts.is_change() {
        return Err(Error::new(Message::VersionCommitRequiresChange));
    }

    let (level, levels) = opts.levels()?;

    let mut version_set = VersionSet {
        level,
        levels,
        pre: match &opts.pre {
            Some(pre) if !pre.is_empty() => Some(
                Prerelease::new(pre)
                    .with_context(|| Message::VersionInvalidPrerelease(pre.clone()))?,
            ),
            Some(..) => Some(Prerelease::EMPTY),
            _ => None,
        },
        ..VersionSet::default()
    };

    // Parse explicit version upgrades.
    for version in &opts.exact {
        if let Some((id, version)) = version.split_once('=') {
            version_set.crates.insert(
                id.to_string(),
                Version::parse(version)
                    .with_context(|| Message::VersionInvalid(version.to_owned()))?,
            );
        } else {
            version_set.any = Some(
                Version::parse(version)
                    .with_context(|| Message::VersionInvalid(version.to_owned()))?,
            );
        }
    }

    if version_set.any.is_some() && version_set.has_levels() {
        return Err(Error::new(Message::VersionExactWithLevel));
    }

    if version_set.pre.is_some() && version_set.has_same() && !version_set.has_bump_levels() {
        return Err(Error::new(Message::VersionSameWithPre));
    }

    if !opts.verify {
        let named = opts
            .crates
            .iter()
            .chain(version_set.levels.iter().map(|(name, _)| name))
            .chain(version_set.crates.keys())
            .map(String::as_str);

        crate_names::check(with_repos.cx(), named, [], opts.no_group)?;
    }

    let filter = opts
        .crates
        .iter()
        .map(|s| s.as_str())
        .collect::<HashSet<_>>();

    with_repos.run(
        "bump version",
        format_args!("version: {opts:?}"),
        |scope, cx, repo| {
            scope.activity("processing versions");
            version(scope, cx, opts, repo, &version_set, &filter)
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
        return Err(Error::new(Message::VersionVerifyUnknownTarget {
            tag: tag.to_owned(),
            name: name.unwrap_or_default().to_owned(),
        }));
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
        return Err(Error::new(Message::VersionVerifyMismatch {
            tag: tag.to_owned(),
            version: version.to_string(),
            mismatches: mismatches.join(", "),
        }));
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

/// The manifests of the crates in `versions`, which have the version each of
/// them is released as.
fn release_manifests(
    workspace: &Crates,
    versions: &HashMap<String, VersionChange>,
) -> Result<Vec<ReleaseManifest>> {
    let mut manifests = Vec::new();

    for manifest in workspace.packages() {
        let package = manifest.ensure_package()?;

        let Some(change) = versions.get(package.name()?) else {
            continue;
        };

        let inherited = version_groups::package_version(package, None)?.is_inherited();

        let workspace = if inherited {
            workspace
                .workspace_of(manifest.dir())
                .and_then(|(index, _)| workspace.manifests().nth(index))
                .map(|manifest| manifest.path().to_owned())
        } else {
            None
        };

        manifests.push(ReleaseManifest {
            path: manifest.path().to_owned(),
            workspace,
            version: change.new.clone(),
        });
    }

    Ok(manifests)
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

    // With crates named by a level flag or `--exact <crate>=<version>` there is
    // no one bump to compare against, so the release is per crate unless it
    // covers every crate which has a version.
    if !version_set.levels.is_empty() || !version_set.crates.is_empty() {
        return candidates
            .iter()
            .any(|c| c.version.version().is_some() && !versions.contains_key(&c.name));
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
fn plan<'a>(
    candidates: &'a [Candidate],
    groups: &'a ResolvedGroups,
    filter: &HashSet<&'a str>,
    version_set: &'a VersionSet,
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

    let members = |name: &'a str| match groups.group_of(name) {
        Some(group) => group.iter().map(String::as_str).collect::<Vec<_>>(),
        None => vec![name],
    };

    // Expand overrides to cover every member of a group.
    let mut overrides = HashMap::<&str, (&str, &Version)>::new();

    for (name, version) in &version_set.crates {
        for member in members(name) {
            if let Some((other, existing)) = overrides.insert(member, (name, version))
                && existing != version
            {
                return Err(Error::new(Message::VersionGroupConflictingOverrides {
                    member: member.to_owned(),
                    other: other.to_owned(),
                    existing: existing.to_string(),
                    name: name.to_owned(),
                    version: version.to_string(),
                }));
            }
        }
    }

    // The level of each crate to bump, with the crate it was named through,
    // expanded to cover every member of a group.
    let mut levels = HashMap::<&str, (Level, &str)>::new();

    let mut assign = |name: &'a str, level: Level| -> Result<()> {
        for member in members(name) {
            if let Some((existing, other)) = levels.insert(member, (level, name))
                && existing != level
            {
                if other == name {
                    return Err(Error::new(Message::VersionCrateMultipleLevels {
                        name: name.to_owned(),
                        first: existing.flag(),
                        second: level.flag(),
                    }));
                }

                return Err(Error::new(Message::VersionGroupConflictingLevels {
                    member: member.to_owned(),
                    first: existing.flag(),
                    other: other.to_owned(),
                    second: level.flag(),
                    name: name.to_owned(),
                }));
            }
        }

        Ok(())
    };

    for (name, level) in &version_set.levels {
        assign(name, *level)?;
    }

    if let Some(level) = version_set.level {
        if filter.is_empty() {
            // Every crate, or group, which isn't given a level or an exact
            // version by name.
            let rest = candidates
                .iter()
                .map(|c| c.name.as_str())
                .filter(|name| {
                    !members(name)
                        .into_iter()
                        .any(|m| levels.contains_key(m) || overrides.contains_key(m))
                })
                .collect::<Vec<_>>();

            for name in rest {
                levels.insert(name, (level, name));
            }
        } else {
            let mut filter = filter.iter().copied().collect::<Vec<_>>();
            filter.sort();

            for name in filter {
                assign(name, level)?;
            }
        }
    }

    let mut conflicts = overrides
        .iter()
        .filter_map(|(member, (name, version))| {
            let (level, other) = levels.get(member)?;
            Some(format!(
                "`--exact {name}={version}` and `{} {other}`",
                level.flag()
            ))
        })
        .collect::<Vec<_>>();

    if !conflicts.is_empty() {
        conflicts.sort();
        conflicts.dedup();
        return Err(Error::new(Message::VersionExactAndLevelConflict {
            conflicts: conflicts.join(", "),
        }));
    }

    let mut versions = HashMap::new();
    // Bump bases which have no compatible bump for their level, by flag.
    let mut unstable = BTreeMap::<&str, BTreeSet<String>>::new();

    for candidate in candidates {
        let name = candidate.name.as_str();
        let current = candidate.version.version();
        let level = levels.get(name).map(|(level, _)| *level);

        let bump = match level {
            Some(..) => true,
            None if !is_selected(name) => continue,
            None if overrides.contains_key(name) => false,
            // With level flags, only the crates given a level are bumped.
            None if version_set.has_levels() => continue,
            None => version_set.pre.is_some(),
        };

        if bump {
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

            if level == Some(Level::Same) {
                versions.insert(
                    name.to_string(),
                    VersionChange {
                        old: current.unwrap_or(base).clone(),
                        new: base.clone(),
                    },
                );

                continue;
            }

            if let Some(level) = level
                && level.part(base).is_none()
            {
                let what = match groups.entry_of(name) {
                    Some(entry) => format!("version group `{entry}` ({base})"),
                    None => format!("`{name}` ({base})"),
                };

                unstable.entry(level.flag()).or_default().insert(what);
                continue;
            }

            let to = version_set.bump(level, base)?;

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

    if !unstable.is_empty() {
        let what = if let (1, Some((flag, what))) = (unstable.len(), unstable.iter().next()) {
            let what = what.iter().cloned().collect::<Vec<_>>();
            format!(
                "`{flag}` has no compatible bump for a 0.0.z version: {}",
                what.join(", ")
            )
        } else {
            let what = unstable
                .iter()
                .flat_map(|(flag, what)| what.iter().map(move |w| format!("{w} with `{flag}`")))
                .collect::<Vec<_>>();
            let flags = unstable
                .keys()
                .map(|f| format!("`{f}`"))
                .collect::<Vec<_>>();
            format!(
                "{} have no compatible bump for a 0.0.z version: {}",
                flags.join(" and "),
                what.join(", ")
            )
        };

        return Err(Error::new(Message::VersionZeroZeroBumpDisallowed {
            detail: what,
        }));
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
                return Err(Error::new(Message::VersionInheritedWorkspaceConflict {
                    first: (*other).to_owned(),
                    second: candidate.name.clone(),
                    first_version: version.to_string(),
                    second_version: change.new.to_string(),
                }));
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

/// The planned `versions` along with those of every other package which
/// inherits its version from the workspace, if that changes to `workspace`.
///
/// These are the packages which are not published. They are not released, but
/// their version changes all the same.
fn with_inherited(
    packages: &[Candidate],
    versions: &HashMap<String, VersionChange>,
    workspace: Option<&Version>,
) -> HashMap<String, VersionChange> {
    let mut changed = versions.clone();

    let Some(new) = workspace else {
        return changed;
    };

    for package in packages.iter().filter(|p| p.version.is_inherited()) {
        changed
            .entry(package.name.clone())
            .or_insert_with(|| VersionChange {
                old: package.version.version().unwrap_or(new).clone(),
                new: new.clone(),
            });
    }

    changed
}

#[tracing::instrument(skip_all)]
fn version(
    scope: &Scope,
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

        if package.is_publish(workspace) {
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
            return Err(Error::new(Message::VersionVerifyMissingVersion));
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

        print_line(scope, cx, repo, &line);
        return Ok(());
    }

    if !opts.is_change() {
        for line in listing(&candidates, &groups, filter) {
            print_line(scope, cx, repo, &line);
        }

        return Ok(());
    }

    let plan = plan(&candidates, &groups, filter, version_set)?;

    for line in report(&candidates, workspace_version.as_ref(), &plan) {
        print_line(scope, cx, repo, &line);
    }

    let Plan {
        versions,
        workspace: new_workspace_version,
    } = plan;

    let changed = with_inherited(&packages, &versions, new_workspace_version.as_ref());

    // Replacements are made before any version is changed in a manifest, since a
    // pattern could otherwise capture the new version of one crate as the old
    // version of another.
    for manifest in workspace.packages() {
        let name = manifest.ensure_package()?.name()?;

        let Some(VersionChange { old, new }) = versions.get(name) else {
            continue;
        };

        if old == new {
            continue;
        }

        let root = cx.to_path(manifest.dir());
        let old = old.to_string();
        let new = new.to_string();

        for replacement in cx.config.version(repo, name) {
            if matches!(&replacement.package_name, Some(id) if id != name) {
                continue;
            }

            replacement
                .replace_in(
                    cx.fs,
                    &cx.overlay,
                    &root,
                    "version",
                    &old,
                    &new,
                    |replaced| cx.change(Change::Replace { replaced }),
                )
                .context(Message::VersionReplaceFailed)?;
        }
    }

    let mut workspace_version_updated = false;

    for manifest in workspace.manifests() {
        // Saving a manifest writes all of it, so it is read again to keep the
        // replacements made in it.
        let manifest = cargo::open(cx, manifest.path())?.with_context(|| {
            Message::WorkspaceMissingManifest {
                path: manifest.path().to_string(),
            }
        })?;

        let mut changed_manifest = false;
        let mut modified = manifest.clone();

        if let Some(package) = manifest.as_package() {
            let name = package.name()?;

            if let Some(VersionChange { new: version, .. }) = versions.get(name) {
                let version_string = version.to_string();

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
            changed_manifest |= modify_manifest_table(&mut root, &changed)?;

            if let Some(mut workspace) = root
                .get_into_mut(cargo::WORKSPACE)
                .and_then(|d| d.into_table_mut())
            {
                changed_manifest |= modify_manifest_table(&mut workspace, &changed)?;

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
    }

    if let Some(new) = &new_workspace_version
        && !workspace_version_updated
    {
        return Err(Error::new(Message::VersionMissingWorkspaceVersion {
            version: new.to_string(),
        }));
    }

    scope
        .step("updating Cargo.lock")
        .run(|step| update_locks(step, cx, workspace, &changed))?;

    let release = if opts.commit {
        let per_crate = is_per_crate_release(&candidates, &groups, filter, version_set, &versions);

        let (path, version, packages) = if !per_crate {
            let manifest = workspace.primary_package()?;
            let primary = manifest.ensure_package()?;

            let version = versions
                .get(primary.name()?)
                .ok_or_else(|| Error::new(Message::VersionMissingPrimaryVersion))?
                .new
                .clone();

            (manifest.dir().to_owned(), version, Vec::new())
        } else {
            let packages = release_packages(&versions, &groups);

            let Some(first) = packages.first() else {
                return Err(Error::new(Message::VersionNoCratesToRelease));
            };

            (repo.path().to_owned(), first.version.clone(), packages)
        };

        let manifests = release_manifests(workspace, &versions)?;

        changes::check_release_tags(scope, cx, &path, &version, &packages, &manifests)?;
        Some((path, version, packages, manifests))
    } else {
        None
    };

    if !opts.no_check {
        // Check the workspace as it is with the staged version changes, so
        // that fixes are staged against the changed versions.
        let crates = repo.require_workspace(cx)?;
        let mut urls = Urls::default();

        // Actions are only upgraded by `kick check`, which looks up their
        // latest versions.
        check::check_crates(scope, cx, repo, &crates, &mut urls, None)
            .context(Message::VersionCheckWithChanged)?;
    }

    if let Some((path, version, packages, manifests)) = release {
        // NB: Fixes staged by the check have to be committed, even if the
        // versions already are.
        let tag_only =
            changes::check_release_tags(scope, cx, &path, &version, &packages, &manifests)?;

        cx.change(Change::ReleaseCommit {
            path,
            version,
            packages,
            manifests,
            tag_only,
        })?;
    }

    Ok(())
}

fn print_line(scope: &Scope, cx: &Ctxt<'_>, repo: &Repo, line: &str) {
    let line = format!("{}: {line}\n", cx.display(repo.path()));
    crate::terminal::write_output(scope, line.as_bytes(), &[]);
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
    scope: &Scope,
    cx: &Ctxt<'_>,
    workspace: &Crates,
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

        if let Some(git) = cx.system.git.first() {
            let dir = cx.to_path(manifest.dir());

            if !git
                .is_tracked(scope, dir, std::path::Path::new(CARGO_LOCK))
                .with_context(|| Message::TestingTracked {
                    path: cx.display(&path).to_string(),
                })?
            {
                tracing::debug!(path = %cx.display(&path), "Leaving untracked lock file alone");
                continue;
            }
        }

        let Some((content, packages)) =
            update_lock(&lock, versions).with_context(|| Message::Path(cx.to_path(&path)))?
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
    let mut doc = nondestructive::toml::from_slice(lock).context(Message::ParsingLockFile)?;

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

/// The level of a bump: a part of the version, a kind of change, or keeping
/// the current version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    Part(Part),
    Intent(Intent),
    Same,
}

impl Level {
    /// Whether this level changes the version.
    fn is_bump(self) -> bool {
        !matches!(self, Level::Same)
    }

    /// The part to bump on `from`, or `None` if there is no compatible bump.
    fn part(self, from: &Version) -> Option<Part> {
        match self {
            Level::Part(part) => Some(part),
            Level::Intent(intent) => intent.part(from),
            Level::Same => None,
        }
    }

    /// The command line flag for this level.
    fn flag(self) -> &'static str {
        match self {
            Level::Part(Part::Major) => "--major",
            Level::Part(Part::Minor) => "--minor",
            Level::Part(Part::Patch) => "--patch",
            Level::Intent(intent) => intent.flag(),
            Level::Same => "--same",
        }
    }
}

#[derive(Debug, Default)]
struct VersionSet {
    /// The version set by `--exact <version>`.
    any: Option<Version>,
    /// The versions set by `--exact <crate>=<version>`.
    crates: HashMap<String, Version>,
    /// The level given without crates, which applies to the selected crates,
    /// or with none selected to every crate without a level or exact version.
    level: Option<Level>,
    /// The crates named by a level flag, with their level.
    levels: Vec<(String, Level)>,
    pre: Option<Prerelease>,
}

impl VersionSet {
    /// Test if any level flag is given.
    fn has_levels(&self) -> bool {
        self.level.is_some() || !self.levels.is_empty()
    }

    /// Test if `--same` is given.
    fn has_same(&self) -> bool {
        self.level == Some(Level::Same)
            || self.levels.iter().any(|(_, level)| *level == Level::Same)
    }

    /// Test if any level flag which changes a version is given.
    fn has_bump_levels(&self) -> bool {
        self.level.is_some_and(Level::is_bump)
            || self.levels.iter().any(|(_, level)| level.is_bump())
    }

    /// Bump the given version at `level`, or only set the prerelease without
    /// one.
    fn bump(&self, level: Option<Level>, from: &Version) -> Result<Version> {
        let part = match level {
            Some(level) => Some(level.part(from).ok_or_else(|| {
                Error::new(Message::VersionNoCompatibleBump {
                    flag: level.flag(),
                    version: from.to_string(),
                })
            })?),
            None => None,
        };

        let mut to = from.clone();

        if let Some(part) = part {
            let overflow = || {
                Error::new(Message::VersionBumpOverflow {
                    version: from.to_string(),
                })
            };

            match part {
                Part::Major => {
                    to.major = to.major.checked_add(1).ok_or_else(overflow)?;
                    to.minor = 0;
                    to.patch = 0;
                }
                Part::Minor => {
                    to.minor = to.minor.checked_add(1).ok_or_else(overflow)?;
                    to.patch = 0;
                }
                Part::Patch => {
                    to.patch = to.patch.checked_add(1).ok_or_else(overflow)?;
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
            .ok_or_else(|| Error::new(Message::LockVersionNotString))?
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

/// Parse and return a modified version requirement, which is as it was written
/// if nothing in it changes.
fn modify_version_req(written: &str, o: &Version, n: &Version) -> Result<String> {
    let mut req = VersionReq::parse(written)
        .with_context(|| Message::VersionInvalidReq(written.to_owned()))?;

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
        if (n.major, n.minor, n.patch, &n.pre) == (major, minor, patch, pre) {
            return Ok(written.to_owned());
        }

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

    if modified && o != n {
        return Ok(req.to_string());
    }

    // If old requirement matches, no need to modify it.
    if modified || req.matches(n) {
        return Ok(written.to_owned());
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
        Candidate, Intent, Level, Opts, Part, Plan, VersionChange, VersionSet,
        is_per_crate_release, listing, modify_manifest_table, modify_version_req, plan,
        release_packages, report, update_lock, verify,
    };
    use crate::changes::ReleasePackage;
    use crate::version_groups::{PackageVersion, ResolvedGroups, VersionGroup};

    impl VersionSet {
        /// Bump at the level given without crates.
        fn bump_level(&self, from: &Version) -> crate::error::Result<Version> {
            self.bump(self.level, from)
        }
    }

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
            level: Some(Level::Part(Part::Patch)),
            ..VersionSet::default()
        }
    }

    fn intent(intent: Intent) -> VersionSet {
        VersionSet {
            level: Some(Level::Intent(intent)),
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

    /// Set the version of each crate, like `--exact <crate>=<version>`.
    fn exact(crates: &[(&str, &str)]) -> VersionSet {
        VersionSet {
            crates: crates
                .iter()
                .map(|(name, version)| ((*name).to_owned(), v(version)))
                .collect(),
            ..VersionSet::default()
        }
    }

    #[test]
    fn exact_crates_release_per_crate_unless_all_are_covered() {
        let candidates = [explicit("foo", "1.0.0"), explicit("bar", "1.0.0")];
        let ungrouped = ResolvedGroups::default();
        let grouped = groups(&candidates, &[&["foo", "bar"]]);
        let none = HashSet::new();

        let one = exact(&[("foo", "1.1.0")]);
        let all = exact(&[("foo", "1.1.0"), ("bar", "1.1.0")]);
        let different = exact(&[("foo", "1.1.0"), ("bar", "1.2.0")]);
        let same = exact(&[("bar", "1.0.0")]);

        for (candidates, groups, set, expected) in [
            (&candidates[..], &ungrouped, &one, true),
            (&candidates[..], &ungrouped, &same, true),
            (&candidates[..], &ungrouped, &all, false),
            (&candidates[..], &ungrouped, &different, true),
            (&candidates[..], &grouped, &one, false),
            (&candidates[..1], &ungrouped, &one, false),
        ] {
            let Plan { versions, .. } = plan(candidates, groups, &none, set).unwrap();

            assert_eq!(
                is_per_crate_release(candidates, groups, &none, set, &versions),
                expected,
                "{versions:?}"
            );
        }
    }

    #[test]
    fn exact_crate_covers_workspace_version() {
        let candidates = [inherited("foo", "1.0.0"), inherited("bar", "1.0.0")];
        let groups = ResolvedGroups::default();
        let none = HashSet::new();
        let set = exact(&[("foo", "1.1.0")]);

        let Plan { versions, .. } = plan(&candidates, &groups, &none, &set).unwrap();

        assert_eq!(versions.len(), 2);
        assert!(!is_per_crate_release(
            &candidates,
            &groups,
            &none,
            &set,
            &versions
        ));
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

    #[test]
    fn requirements_which_do_not_change_stay_as_written() {
        let modify =
            |req: &str, old: &str, new: &str| modify_version_req(req, &v(old), &v(new)).unwrap();

        for req in ["1.2", "1", "^1.2", "~1.2", ">=1.2,<2", "1.*", "*"] {
            assert_eq!(modify(req, "1.2.3", "1.2.4"), req);
        }

        // The version stays the same.
        for req in ["1.2.3", "^1.2.3", "=1.2.3", ">1.2.3", "1.2"] {
            assert_eq!(modify(req, "1.2.3", "1.2.3"), req);
        }

        assert_eq!(modify("1.2.0", "1.2.0", "1.2.1"), "1.2.1");
        assert_eq!(modify("=1.2.3", "1.2.3", "1.2.4"), "=1.2.4");
        assert_eq!(modify("1.2", "1.2.3", "2.0.0"), "2.0.0");
        assert_eq!(modify("1.2", "1.2.3", "1.3.0"), "1.2");
    }

    fn bump(intent: Intent, from: &str) -> Option<String> {
        let set = super::tests::intent(intent);
        set.bump_level(&v(from)).ok().map(|v| v.to_string())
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
            level: Some(Level::Intent(Intent::Feature)),
            pre: Some(semver::Prerelease::new("alpha.1").unwrap()),
            ..VersionSet::default()
        };

        assert_eq!(set.bump_level(&v("0.3.4")).unwrap(), v("0.3.5-alpha.1"));
        assert_eq!(
            set.bump_level(&v("1.2.3-beta")).unwrap(),
            v("1.3.0-alpha.1")
        );
    }

    #[test]
    fn bump_overflow_errors() {
        let max = u64::MAX;

        let error = intent(Intent::Breaking)
            .bump_level(&v(&format!("{max}.0.0")))
            .unwrap_err();
        assert!(error.to_string().contains("overflows"), "{error}");

        assert!(
            intent(Intent::Fix)
                .bump_level(&v(&format!("1.0.{max}")))
                .is_err()
        );
        assert!(patch().bump_level(&v(&format!("1.0.{max}"))).is_err());

        let minor = VersionSet {
            level: Some(Level::Part(Part::Minor)),
            ..VersionSet::default()
        };
        assert!(minor.bump_level(&v(&format!("1.{max}.0"))).is_err());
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
            let err = plan(&candidates, &groups, &filter, &intent(flag)).unwrap_err();
            let error = err.to_string();
            let hints = err.hints().join("\n");
            assert!(error.contains(flag.flag()), "{error}");
            assert!(error.contains("`bar` (0.0.3)"), "{error}");
            assert!(error.contains("version group `foo` (0.0.2)"), "{error}");
            assert!(!error.contains("baz"), "{error}");
            assert!(hints.contains("`--breaking`"), "{hints}");
            assert!(hints.contains("`--patch`"), "{hints}");
        }

        // Only selected crates are considered.
        let filter = HashSet::from(["baz"]);
        let plan = plan(&candidates, &groups, &filter, &intent(Intent::Fix)).unwrap();
        assert_eq!(plan.versions.len(), 1);
        assert_eq!(plan.versions["baz"], change("1.0.0", "1.0.1"));
    }

    fn parse(args: &[&str]) -> std::result::Result<Opts, clap::Error> {
        Opts::try_parse_from(std::iter::once("version").chain(args.iter().copied()))
    }

    fn levels(args: &[&str]) -> crate::error::Result<(Option<Level>, Vec<(String, Level)>)> {
        parse(args).unwrap().levels()
    }

    const PATCH: Level = Level::Part(Part::Patch);
    const MINOR: Level = Level::Part(Part::Minor);
    const MAJOR: Level = Level::Part(Part::Major);
    const FEATURE: Level = Level::Intent(Intent::Feature);
    const FIX: Level = Level::Intent(Intent::Fix);
    const SAME: Level = Level::Same;

    fn named(levels: &[(&str, Level)]) -> Vec<(String, Level)> {
        levels.iter().map(|(n, l)| ((*n).to_owned(), *l)).collect()
    }

    #[test]
    fn levels_parse_named_crates() {
        let (bare, named_levels) = levels(&["--patch", "a", "--minor", "b", "c"]).unwrap();
        assert_eq!(bare, None);
        assert_eq!(
            named_levels,
            named(&[("b", MINOR), ("c", MINOR), ("a", PATCH)])
        );

        let opts = parse(&["--feature", "a", "--fix", "b", "--commit", "--dry-run"]).unwrap();
        assert!(opts.is_change());
        assert!(opts.commit && opts.dry_run);
        assert!(opts.crates.is_empty());
        assert_eq!(
            opts.levels().unwrap().1,
            named(&[("a", FEATURE), ("b", FIX)])
        );
    }

    #[test]
    fn levels_parse_bare_and_named() {
        let (bare, named_levels) = levels(&["--patch", "--minor", "b"]).unwrap();
        assert_eq!(bare, Some(PATCH));
        assert_eq!(named_levels, named(&[("b", MINOR)]));

        // A bare level with crates given as arguments.
        let opts = parse(&["a", "--patch", "--major", "b"]).unwrap();
        assert_eq!(opts.crates, ["a"]);
        assert_eq!(
            opts.levels().unwrap(),
            (Some(PATCH), named(&[("b", MAJOR)]))
        );
    }

    #[test]
    fn levels_parse_existing_forms() {
        let opts = parse(&["--patch"]).unwrap();
        assert!(opts.is_change());
        assert_eq!(opts.levels().unwrap(), (Some(PATCH), Vec::new()));

        // Crates after the flag are named by it.
        let opts = parse(&["--patch", "a", "b"]).unwrap();
        assert!(opts.crates.is_empty());
        assert_eq!(
            opts.levels().unwrap(),
            (None, named(&[("a", PATCH), ("b", PATCH)]))
        );

        let opts = parse(&["a", "--patch"]).unwrap();
        assert_eq!(opts.crates, ["a"]);
        assert_eq!(opts.levels().unwrap(), (Some(PATCH), Vec::new()));

        // Flags without values still end the crates of a level flag.
        let opts = parse(&["--feature", "--pre", "alpha", "--commit", "foo"]).unwrap();
        assert_eq!(opts.crates, ["foo"]);
        assert_eq!(opts.pre.as_deref(), Some("alpha"));
        assert_eq!(opts.levels().unwrap(), (Some(FEATURE), Vec::new()));

        let opts = parse(&["--fix", "--no-group", "--dry-run"]).unwrap();
        assert!(opts.no_group);
        assert_eq!(opts.levels().unwrap(), (Some(FIX), Vec::new()));

        let opts = parse(&["--pre", "alpha"]).unwrap();
        assert!(opts.is_change());
        assert_eq!(opts.levels().unwrap(), (None, Vec::new()));

        let opts = parse(&["a"]).unwrap();
        assert!(!opts.is_change());
    }

    #[test]
    fn levels_parse_errors() {
        let flags = [
            "--breaking",
            "--feature",
            "--fix",
            "--major",
            "--minor",
            "--patch",
            "--same",
        ];

        for (i, a) in flags.iter().enumerate() {
            for b in &flags[i + 1..] {
                let error = levels(&[a, b]).unwrap_err().to_string();
                assert!(error.contains("Only one level flag"), "{a} {b}: {error}");
                assert!(error.contains(a) && error.contains(b), "{error}");

                // Each with crates is fine.
                levels(&[a, "x", b, "y"]).unwrap();
            }
        }

        // Crates given as arguments need a bare level.
        let error = levels(&["a", "--patch", "b"]).unwrap_err().to_string();
        assert!(error.contains("No level given for `a`"), "{error}");
    }

    fn set(bare: Option<Level>, levels: &[(&str, Level)]) -> VersionSet {
        VersionSet {
            level: bare,
            levels: named(levels),
            ..VersionSet::default()
        }
    }

    #[test]
    fn mixed_levels() {
        let candidates = [
            explicit("a", "1.2.3"),
            explicit("b", "0.3.4"),
            explicit("c", "1.0.0"),
            explicit("d", "2.0.0"),
        ];
        let groups = ResolvedGroups::default();
        let none = HashSet::new();

        let set = set(None, &[("a", PATCH), ("b", MINOR), ("c", MINOR)]);
        let plan = plan(&candidates, &groups, &none, &set).unwrap();
        assert_eq!(plan.versions.len(), 3);
        assert_eq!(plan.versions["a"], change("1.2.3", "1.2.4"));
        assert_eq!(plan.versions["b"], change("0.3.4", "0.4.0"));
        assert_eq!(plan.versions["c"], change("1.0.0", "1.1.0"));

        assert!(is_per_crate_release(
            &candidates,
            &groups,
            &none,
            &set,
            &plan.versions
        ));
        assert_eq!(
            release_packages(&plan.versions, &groups),
            [
                package("a", "1.2.4"),
                package("b", "0.4.0"),
                package("c", "1.1.0"),
            ]
        );
    }

    #[test]
    fn mixed_levels_with_intents_and_pre() {
        let candidates = [explicit("a", "1.2.3"), explicit("b", "0.3.4")];
        let groups = ResolvedGroups::default();

        let set = VersionSet {
            pre: Some(semver::Prerelease::new("rc.1").unwrap()),
            ..set(
                None,
                &[("a", FEATURE), ("b", Level::Intent(Intent::Breaking))],
            )
        };

        let plan = plan(&candidates, &groups, &HashSet::new(), &set).unwrap();
        assert_eq!(plan.versions["a"], change("1.2.3", "1.3.0-rc.1"));
        assert_eq!(plan.versions["b"], change("0.3.4", "0.4.0-rc.1"));
    }

    #[test]
    fn bare_level_applies_to_the_rest() {
        let candidates = [
            explicit("a", "1.2.3"),
            explicit("b", "0.3.4"),
            explicit("c", "1.0.0"),
        ];
        let groups = ResolvedGroups::default();

        let set = set(Some(PATCH), &[("b", MINOR)]);
        let plan = plan(&candidates, &groups, &HashSet::new(), &set).unwrap();
        assert_eq!(plan.versions.len(), 3);
        assert_eq!(plan.versions["a"], change("1.2.3", "1.2.4"));
        assert_eq!(plan.versions["b"], change("0.3.4", "0.4.0"));
        assert_eq!(plan.versions["c"], change("1.0.0", "1.0.1"));

        // With crates given as arguments, the bare level only applies to them.
        let filter = HashSet::from(["a"]);
        let plan = super::plan(&candidates, &groups, &filter, &set).unwrap();
        assert_eq!(plan.versions.len(), 2);
        assert_eq!(plan.versions["a"], change("1.2.3", "1.2.4"));
        assert_eq!(plan.versions["b"], change("0.3.4", "0.4.0"));
    }

    #[test]
    fn mixed_levels_release_per_crate_unless_all_change_to_one_version() {
        let groups = ResolvedGroups::default();
        let none = HashSet::new();
        let set = set(None, &[("a", MINOR), ("b", PATCH)]);

        // Every crate ends up at one version, which is the same release as
        // bumping them all with one flag.
        let candidates = [explicit("a", "1.0.0"), explicit("b", "1.0.5")];
        let plan = plan(&candidates, &groups, &none, &set).unwrap();
        assert_eq!(plan.versions["a"], change("1.0.0", "1.1.0"));
        assert_eq!(plan.versions["b"], change("1.0.5", "1.0.6"));

        let set = self::set(None, &[("a", MINOR), ("b", MINOR)]);
        let plan = super::plan(&candidates, &groups, &none, &set).unwrap();
        assert_eq!(plan.versions["b"], change("1.0.5", "1.1.0"));
        assert!(!is_per_crate_release(
            &candidates,
            &groups,
            &none,
            &set,
            &plan.versions
        ));

        // A crate left alone makes it per crate.
        let candidates = [
            explicit("a", "1.0.0"),
            explicit("b", "1.0.5"),
            explicit("c", "1.0.0"),
        ];
        let plan = super::plan(&candidates, &groups, &none, &set).unwrap();
        assert_eq!(plan.versions.len(), 2);
        assert!(is_per_crate_release(
            &candidates,
            &groups,
            &none,
            &set,
            &plan.versions
        ));
        assert_eq!(
            release_packages(&plan.versions, &groups),
            [package("a", "1.1.0"), package("b", "1.1.0")]
        );
    }

    #[test]
    fn group_at_one_level() {
        let candidates = [
            explicit("foo", "1.0.0"),
            explicit("foo-macros", "1.2.0"),
            explicit("bar", "0.1.0"),
        ];
        let groups = groups(&candidates, &[&["foo", "foo-macros"]]);
        let none = HashSet::new();

        // Naming one member bumps the group from its highest version.
        let set = set(None, &[("foo", MINOR), ("bar", PATCH)]);
        let plan = plan(&candidates, &groups, &none, &set).unwrap();
        assert_eq!(plan.versions.len(), 3);
        assert_eq!(plan.versions["foo"], change("1.0.0", "1.3.0"));
        assert_eq!(plan.versions["foo-macros"], change("1.2.0", "1.3.0"));
        assert_eq!(plan.versions["bar"], change("0.1.0", "0.1.1"));

        // Members named under the same level are fine.
        let set = self::set(None, &[("foo", MINOR), ("foo-macros", MINOR)]);
        let plan = super::plan(&candidates, &groups, &none, &set).unwrap();
        assert_eq!(plan.versions.len(), 2);
        assert_eq!(plan.versions["foo"].new, v("1.3.0"));

        // A bare level leaves a group alone when one of its members is named.
        let set = self::set(Some(PATCH), &[("foo-macros", MAJOR)]);
        let plan = super::plan(&candidates, &groups, &none, &set).unwrap();
        assert_eq!(plan.versions["foo"].new, v("2.0.0"));
        assert_eq!(plan.versions["foo-macros"].new, v("2.0.0"));
        assert_eq!(plan.versions["bar"].new, v("0.1.1"));
    }

    #[test]
    fn group_members_at_different_levels() {
        let candidates = [explicit("foo", "1.0.0"), explicit("foo-macros", "1.2.0")];
        let groups = groups(&candidates, &[&["foo", "foo-macros"]]);
        let none = HashSet::new();

        let set = set(None, &[("foo", MINOR), ("foo-macros", PATCH)]);
        let err = plan(&candidates, &groups, &none, &set).unwrap_err();
        let error = err.to_string();
        assert!(error.contains("version group containing"), "{error}");
        assert!(error.contains("`--minor` for `foo`"), "{error}");
        assert!(error.contains("`--patch` for `foo-macros`"), "{error}");
        assert!(
            err.hints().iter().any(|h| h.contains("--no-group")),
            "{:?}",
            err.hints()
        );

        // Without groups they are bumped separately.
        let plan = super::plan(&candidates, &ResolvedGroups::default(), &none, &set).unwrap();
        assert_eq!(plan.versions["foo"].new, v("1.1.0"));
        assert_eq!(plan.versions["foo-macros"].new, v("1.2.1"));

        // A crate given as an argument conflicts with a group member named at
        // another level.
        let set = self::set(Some(PATCH), &[("foo-macros", MINOR)]);
        let filter = HashSet::from(["foo"]);
        let error = super::plan(&candidates, &groups, &filter, &set)
            .unwrap_err()
            .to_string();
        assert!(error.contains("version group containing"), "{error}");
    }

    #[test]
    fn crate_under_two_levels() {
        let candidates = [explicit("a", "1.0.0")];
        let groups = ResolvedGroups::default();

        let set = set(None, &[("a", PATCH), ("a", MINOR)]);
        let error = plan(&candidates, &groups, &HashSet::new(), &set)
            .unwrap_err()
            .to_string();
        assert_eq!(error, "`a` is given both `--patch` and `--minor`");

        // A crate given as an argument and named by another level.
        let set = self::set(Some(PATCH), &[("a", MINOR)]);
        let filter = HashSet::from(["a"]);
        let error = super::plan(&candidates, &groups, &filter, &set)
            .unwrap_err()
            .to_string();
        assert_eq!(error, "`a` is given both `--minor` and `--patch`");

        // The same level twice is fine.
        let set = self::set(None, &[("a", PATCH), ("a", PATCH)]);
        assert!(super::plan(&candidates, &groups, &HashSet::new(), &set).is_ok());
    }

    #[test]
    fn exact_with_levels() {
        let candidates = [
            explicit("foo", "1.0.0"),
            explicit("foo-macros", "1.2.0"),
            explicit("bar", "0.1.0"),
            explicit("baz", "0.2.0"),
        ];
        let groups = groups(&candidates, &[&["foo", "foo-macros"]]);
        let none = HashSet::new();

        // Exact versions for some crates, levels for others.
        let mut set = set(None, &[("bar", MINOR)]);
        set.crates.insert("foo".to_owned(), v("2.0.0"));
        let plan = plan(&candidates, &groups, &none, &set).unwrap();
        assert_eq!(plan.versions.len(), 3);
        assert_eq!(plan.versions["foo"].new, v("2.0.0"));
        assert_eq!(plan.versions["foo-macros"].new, v("2.0.0"));
        assert_eq!(plan.versions["bar"].new, v("0.2.0"));

        // A bare level skips crates with an exact version.
        set.level = Some(PATCH);
        let plan = super::plan(&candidates, &groups, &none, &set).unwrap();
        assert_eq!(plan.versions.len(), 4);
        assert_eq!(plan.versions["foo"].new, v("2.0.0"));
        assert_eq!(plan.versions["baz"].new, v("0.2.1"));

        // An exact version and a level for the same crate, or group.
        for name in ["foo", "foo-macros"] {
            let mut set = self::set(None, &[(name, MINOR)]);
            set.crates.insert("foo".to_owned(), v("2.0.0"));
            let error = super::plan(&candidates, &groups, &none, &set)
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("both an exact version and a level"),
                "{error}"
            );
            assert!(error.contains("`--exact foo=2.0.0`"), "{error}");
            assert!(error.contains(&format!("`--minor {name}`")), "{error}");
        }

        // A crate given as an argument with a bare level.
        let mut set = self::set(Some(PATCH), &[]);
        set.crates.insert("bar".to_owned(), v("1.0.0"));
        let filter = HashSet::from(["bar"]);
        let error = super::plan(&candidates, &groups, &filter, &set).unwrap_err();
        assert!(error.to_string().contains("`--patch bar`"), "{error}");
    }

    #[test]
    fn mixed_intents_refuse_every_unstable_crate() {
        let candidates = [
            explicit("a", "0.0.1"),
            explicit("b", "0.0.2"),
            explicit("c", "1.0.0"),
        ];
        let groups = ResolvedGroups::default();

        let set = set(None, &[("a", FEATURE), ("b", FIX), ("c", FIX)]);
        let error = plan(&candidates, &groups, &HashSet::new(), &set)
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            "`--feature` and `--fix` have no compatible bump for a 0.0.z version: `a` (0.0.1) with `--feature`, `b` (0.0.2) with `--fix`"
        );
        assert!(!error.contains("`c`"), "{error}");

        // A single flag keeps the short form.
        let set = self::set(Some(FIX), &[("c", MINOR)]);
        let error = super::plan(&candidates, &groups, &HashSet::new(), &set)
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            "`--fix` has no compatible bump for a 0.0.z version: `a` (0.0.1), `b` (0.0.2)"
        );
    }

    #[test]
    fn same_keeps_current_versions() {
        let candidates = [
            explicit("a", "0.0.1"),
            explicit("b", "1.2.3-rc.1"),
            explicit("c", "1.0.0"),
        ];
        let groups = ResolvedGroups::default();
        let none = HashSet::new();

        let same_all = set(Some(SAME), &[]);
        let planned = plan(&candidates, &groups, &none, &same_all).unwrap();
        assert_eq!(planned.versions["a"], change("0.0.1", "0.0.1"));
        assert_eq!(planned.versions["b"], change("1.2.3-rc.1", "1.2.3-rc.1"));
        assert_eq!(planned.versions["c"], change("1.0.0", "1.0.0"));
        assert!(is_per_crate_release(
            &candidates,
            &groups,
            &none,
            &same_all,
            &planned.versions
        ));

        // Combined with a bumped crate and `--pre`, `--same` leaves its crate
        // untouched while the bumped crate gets the prerelease.
        let mixed = VersionSet {
            pre: Some(semver::Prerelease::new("alpha.1").unwrap()),
            ..set(None, &[("a", SAME), ("c", PATCH)])
        };
        let planned = plan(&candidates, &groups, &none, &mixed).unwrap();
        assert_eq!(planned.versions.len(), 2);
        assert_eq!(planned.versions["a"], change("0.0.1", "0.0.1"));
        assert_eq!(planned.versions["c"], change("1.0.0", "1.0.1-alpha.1"));

        // All crates at one version stay a bare release.
        let uniform = [explicit("a", "0.1.0"), explicit("b", "0.1.0")];
        let planned = plan(&uniform, &groups, &none, &same_all).unwrap();
        assert!(!is_per_crate_release(
            &uniform,
            &groups,
            &none,
            &same_all,
            &planned.versions
        ));

        // Naming a subset releases per crate.
        let subset = set(None, &[("a", SAME)]);
        let planned = plan(&uniform, &groups, &none, &subset).unwrap();
        assert_eq!(planned.versions.len(), 1);
        assert!(is_per_crate_release(
            &uniform,
            &groups,
            &none,
            &subset,
            &planned.versions
        ));
    }

    #[test]
    fn same_with_groups_and_workspace() {
        let candidates = [
            explicit("foo", "1.0.0"),
            explicit("foo-macros", "1.0.0"),
            explicit("bar", "0.1.0"),
        ];
        let groups = groups(&candidates, &[&["foo", "foo-macros"]]);
        let none = HashSet::new();

        let subset = set(None, &[("foo", SAME)]);
        let planned = plan(&candidates, &groups, &none, &subset).unwrap();
        assert_eq!(planned.versions.len(), 2);
        assert_eq!(planned.versions["foo"], change("1.0.0", "1.0.0"));
        assert_eq!(planned.versions["foo-macros"], change("1.0.0", "1.0.0"));

        let inherited_candidates = [inherited("a", "0.2.0"), inherited("b", "0.2.0")];
        let subset = set(None, &[("a", SAME)]);
        let planned = plan(
            &inherited_candidates,
            &ResolvedGroups::default(),
            &none,
            &subset,
        )
        .unwrap();
        assert_eq!(planned.workspace, Some(v("0.2.0")));
        assert_eq!(planned.versions.len(), 2);
        assert!(!is_per_crate_release(
            &inherited_candidates,
            &ResolvedGroups::default(),
            &none,
            &subset,
            &planned.versions
        ));
    }

    #[test]
    fn same_parses_like_level_flag() {
        let opts = parse(&["--same", "--commit"]).unwrap();
        assert!(opts.is_change());
        assert_eq!(opts.levels().unwrap(), (Some(SAME), Vec::new()));

        let opts = parse(&["--same", "a", "b", "--commit"]).unwrap();
        assert!(opts.is_change());
        assert_eq!(
            opts.levels().unwrap(),
            (None, named(&[("a", SAME), ("b", SAME)]))
        );
    }
}
