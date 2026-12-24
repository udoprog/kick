//! A filesystem cache of the most recent versions of the GitHub actions used
//! by workflows.
//!
//! The actions used are tallied from the workflows of the selected repos,
//! keyed by `owner/repo`. For each, the tags and branches of its repo are
//! listed with gix (no objects are fetched), from which two versions are
//! picked:
//!
//! * The latest major, the highest `vN` among refs named `vN`.
//! * The latest semver, the highest `X.Y.Z` among refs named `X.Y.Z` or
//!   `vX.Y.Z`. Pre-releases and build metadata are not considered.
//!
//! The results are stored in `<cache>/actions/latest.json`, and an entry is
//! refreshed when it is missing or older than [`MAX_AGE`]. A failed lookup
//! keeps whatever was cached before.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;

use bstr::{BStr, ByteSlice};
use chrono::{DateTime, TimeDelta, Utc};
use fanfare::Scope;
use nondestructive::yaml;
use serde::{Deserialize, Serialize};
use terrarium::Filesystem;

use crate::ctxt::Ctxt;
use crate::error::{Context, Message, Result};
use crate::fs::TempFile;
use crate::model::Repo;
use crate::tilde::Tilde;
use crate::workflows::WorkflowManifests;

/// Where action repos are looked up.
const GITHUB_BASE: &str = "https://github.com";

/// How old a cached entry may be before it is refreshed.
pub(crate) const MAX_AGE: TimeDelta = TimeDelta::hours(24);

/// The maximum number of lookups which run at once.
const MAX_CONCURRENT_LOOKUPS: usize = 4;

/// The name of the cache file, in the actions cache directory.
const CACHE_FILE: &str = "latest.json";

/// The bare repo which lookups are configured with, in the actions cache
/// directory. Action repos live under `<owner>/<repo>`, and owners cannot
/// contain a dot.
const LS_REFS_REPO: &str = "ls-refs.git";

/// The version of the cache file format.
const CACHE_VERSION: u32 = 1;

/// The actions used by workflows, keyed by `owner/repo`, with every ref they
/// are used at.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Tally {
    pub(crate) actions: BTreeMap<String, BTreeSet<String>>,
    /// The errors of workflows which couldn't be read.
    pub(crate) unread: Vec<String>,
}

impl Tally {
    /// Tally the actions used by the workflows of `repos`, skipping any actions
    /// excluded under `[lint.ci-action-versions]` for each repo.
    pub(crate) fn from_repos<'a>(
        cx: &Ctxt<'_>,
        repos: impl IntoIterator<Item = &'a Repo>,
    ) -> Result<Self> {
        let mut tally = Self::default();

        for repo in repos {
            let excluded: HashSet<String> = cx
                .config
                .lint_string_list(repo, crate::lints::CI_ACTION_VERSIONS, "exclude")
                .into_iter()
                .collect();
            let workflows = WorkflowManifests::new(cx, repo)?;

            for workflow in workflows.workflows() {
                match workflow {
                    Ok(workflow) => tally.add_workflow_excluding(&workflow.doc, &excluded),
                    // Callers decide how to report it, since a check does so by
                    // itself.
                    Err(error) => tally.unread.push(error.display_chain().to_string()),
                }
            }
        }

        Ok(tally)
    }

    /// Add the actions used by the steps and jobs of a workflow.
    #[cfg(test)]
    fn add_workflow(&mut self, doc: &yaml::Document) {
        self.add_workflow_excluding(doc, &HashSet::new());
    }

    /// Add the actions used by the steps and jobs of a workflow, skipping any
    /// action present in `excluded`.
    fn add_workflow_excluding(&mut self, doc: &yaml::Document, excluded: &HashSet<String>) {
        let Some(jobs) = doc
            .as_ref()
            .as_mapping()
            .and_then(|m| m.get("jobs")?.as_mapping())
        else {
            return;
        };

        for (_, job) in jobs {
            let Some(job) = job.as_mapping() else {
                continue;
            };

            // A reusable workflow.
            if let Some(uses) = job.get("uses").and_then(|v| v.as_str()) {
                self.add(uses, excluded);
            }

            let Some(steps) = job.get("steps").and_then(|v| v.as_sequence()) else {
                continue;
            };

            for step in steps {
                if let Some(uses) = step.as_mapping().and_then(|m| m.get("uses")?.as_str()) {
                    self.add(uses, excluded);
                }
            }
        }
    }

    fn add(&mut self, uses: &str, excluded: &HashSet<String>) {
        if let Some((name, version)) = parse_uses(uses) {
            let base = uses.trim().split_once('@').map(|(b, _)| b).unwrap_or(name);
            if excluded.contains(base) || excluded.contains(name) {
                return;
            }

            self.actions
                .entry(name.to_owned())
                .or_default()
                .insert(version.to_owned());
        }
    }
}

/// Parse `owner/repo[/path]@ref` into `owner/repo` and `ref`.
///
/// Local (`./path`) and `docker://` uses, and uses with expressions in them,
/// give `None`.
pub(crate) fn parse_uses(uses: &str) -> Option<(&str, &str)> {
    let uses = uses.trim();

    if uses.starts_with("./") || uses.starts_with("docker://") || uses.contains("${{") {
        return None;
    }

    let (path, version) = uses.split_once('@')?;

    if version.is_empty() {
        return None;
    }

    let (owner, rest) = path.split_once('/')?;

    let (repo, name) = match rest.split_once('/') {
        Some((repo, rest)) => (repo, path.strip_suffix(rest)?.strip_suffix('/')?),
        None => (rest, path),
    };

    if owner.is_empty() || repo.is_empty() {
        return None;
    }

    Some((name, version))
}

/// The latest versions found among the refs of an action repo.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Latest {
    /// The latest major version, like `v4`.
    pub(crate) major: Option<String>,
    /// The latest semver version as it is named, like `v4.2.2`.
    pub(crate) semver: Option<String>,
}

impl Latest {
    /// Pick the latest versions among full ref names such as
    /// `refs/tags/v4.2.2` or `refs/heads/v4`.
    pub(crate) fn from_refs<'a>(refs: impl IntoIterator<Item = &'a BStr>) -> Self {
        let mut major = None::<(u64, &str)>;
        // Ordered by version, then preferring tags and `v`-prefixed names, so
        // that the pick is the same however the remote orders its refs.
        let mut semver = None::<((semver::Version, bool, bool), &str)>;

        for full in refs {
            let (is_tag, name) = if let Some(name) = full.strip_prefix(b"refs/tags/") {
                (true, name)
            } else if let Some(name) = full.strip_prefix(b"refs/heads/") {
                (false, name)
            } else {
                continue;
            };

            let Ok(name) = name.to_str() else {
                continue;
            };

            if let Some(n) = parse_major(name) {
                if major.is_none_or(|(m, _)| n > m) {
                    major = Some((n, name));
                }

                continue;
            }

            if let Some(version) = parse_semver(name) {
                let key = (version, is_tag, name.starts_with('v'));

                if semver.as_ref().is_none_or(|(k, _)| key > *k) {
                    semver = Some((key, name));
                }
            }
        }

        Self {
            major: major.map(|(_, name)| name.to_owned()),
            semver: semver.map(|(_, name)| name.to_owned()),
        }
    }

    /// The version a use of the action at `current` should be upgraded to,
    /// keeping the style of the ref: a major ref like `v4` is upgraded to the
    /// latest major and a semver ref like `v4.1.2` to the latest semver.
    ///
    /// Other refs, such as branches and commit hashes, and refs which are
    /// already at or past the latest version give `None`.
    pub(crate) fn upgrade(&self, current: &str) -> Option<&str> {
        if let Some(current) = parse_major(current) {
            let latest = self.major.as_deref()?;
            return (parse_major(latest)? > current).then_some(latest);
        }

        if let Some(current) = parse_semver(current) {
            let latest = self.semver.as_deref()?;
            return (parse_semver(latest)? > current).then_some(latest);
        }

        None
    }

    fn describe(&self) -> String {
        match (&self.major, &self.semver) {
            (Some(major), Some(semver)) => format!("{major}, {semver}"),
            (Some(major), None) => major.clone(),
            (None, Some(semver)) => semver.clone(),
            (None, None) => String::from("no versions"),
        }
    }
}

/// Parse a major version ref name, `vN`.
fn parse_major(name: &str) -> Option<u64> {
    let digits = name.strip_prefix('v')?;

    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }

    digits.parse().ok()
}

/// Parse a semver ref name, `X.Y.Z` or `vX.Y.Z`, without pre-release or build
/// metadata.
fn parse_semver(name: &str) -> Option<semver::Version> {
    let version = name.strip_prefix('v').unwrap_or(name);
    let version = semver::Version::parse(version).ok()?;

    if !version.pre.is_empty() || !version.build.is_empty() {
        return None;
    }

    Some(version)
}

/// A cached entry for one action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Entry {
    #[serde(flatten)]
    pub(crate) latest: Latest,
    /// When the refs were listed.
    pub(crate) fetched_at: DateTime<Utc>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct CacheFile {
    version: u32,
    actions: BTreeMap<String, Entry>,
}

/// The latest versions of the tallied actions.
#[derive(Debug, Default)]
pub(crate) struct LatestVersions {
    /// The tally the versions were looked up for.
    pub(crate) tally: Tally,
    /// The latest versions of every tallied action that has been looked up
    /// successfully at some point, fresh or not.
    pub(crate) entries: BTreeMap<String, Entry>,
    /// Actions whose lookup failed this time, with the error.
    pub(crate) failed: BTreeMap<String, String>,
    /// The actions which were looked up this time.
    pub(crate) refreshed: BTreeSet<String>,
}

/// Warnings for the actions in `versions` whose lookup failed, one per action,
/// saying what is used instead.
pub(crate) fn failure_warnings(versions: &LatestVersions) -> Vec<String> {
    versions
        .failed
        .iter()
        .map(|(name, error)| match versions.entries.get(name) {
            Some(entry) => {
                let at = entry.fetched_at.format("%Y-%m-%d %H:%M UTC");
                format!(
                    "{name}: Failed to look up the latest version, using the one cached at {at}: {error}"
                )
            }
            None => format!(
                "{name}: Failed to look up the latest version, not upgrading it: {error}"
            ),
        })
        .collect()
}

/// The warning for a configuration file which uses the deprecated
/// `[actions.latest]`.
pub(crate) fn deprecation_warning(path: &Path) -> String {
    format!(
        "{}: `[actions.latest]` is deprecated, the latest versions of actions now come from the cache (see `kick actions latest`); versions set here are still used while present",
        path.tilde()
    )
}

/// Tally the actions used by `repos` and get their latest versions, looking up
/// those not cached or cached more than [`MAX_AGE`] ago, or all of them if
/// `force` is set.
///
/// A failed lookup is reported in [`LatestVersions::failed`] and never fails
/// the call; whatever was cached for the action before is kept.
pub(crate) fn latest_versions<'a>(
    scope: &Scope,
    cx: &Ctxt<'_>,
    repos: impl IntoIterator<Item = &'a Repo>,
    force: bool,
) -> Result<LatestVersions> {
    let cache = cx.paths.cache.context(Message::MissingProjectDirs)?;

    let tally = Tally::from_repos(cx, repos)?;

    let options = Options {
        fs: cx.fs,
        dir: cache.join("actions"),
        base: GITHUB_BASE,
        now: Utc::now(),
        force,
    };

    refresh(scope, &options, tally)
}

struct Options<'a> {
    fs: &'a Filesystem,
    /// The actions cache directory.
    dir: PathBuf,
    /// Where action repos are looked up, `<base>/<owner>/<repo>`.
    base: &'a str,
    now: DateTime<Utc>,
    force: bool,
}

/// Refresh the cache for every action in `tally`.
fn refresh(scope: &Scope, options: &Options<'_>, tally: Tally) -> Result<LatestVersions> {
    let path = options.dir.join(CACHE_FILE);
    let mut cache = read_cache(options.fs, &path);

    let stale = tally
        .actions
        .keys()
        .filter(|name| {
            options.force
                || cache.actions.get(name.as_str()).is_none_or(|e| {
                    options.now.signed_duration_since(e.fetched_at) >= MAX_AGE
                        || e.fetched_at > options.now
                })
        })
        .cloned()
        .collect::<Vec<_>>();

    let mut out = LatestVersions::default();

    if !stale.is_empty() {
        let results = lookup_all(scope, options, &stale)?;

        for (name, result) in stale.into_iter().zip(results) {
            match result {
                Ok(latest) => {
                    cache.actions.insert(
                        name.clone(),
                        Entry {
                            latest,
                            fetched_at: options.now,
                        },
                    );
                }
                Err(error) => {
                    // Callers decide how to report failures, since they
                    // know what falls back to the cached entry.
                    tracing::debug!(
                        "Failed to look up latest version of {name}: {}",
                        error.display_chain()
                    );
                    out.failed
                        .insert(name.clone(), error.display_chain().to_string());
                }
            }

            out.refreshed.insert(name);
        }

        cache.version = CACHE_VERSION;
        write_cache(options.fs, &path, &cache)?;
    }

    for name in tally.actions.keys() {
        if let Some(entry) = cache.actions.get(name) {
            out.entries.insert(name.clone(), entry.clone());
        }
    }

    out.tally = tally;
    Ok(out)
}

/// Read the cache file, treating a missing or unreadable one as empty.
fn read_cache(fs: &Filesystem, path: &Path) -> CacheFile {
    let bytes = match fs.read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return CacheFile::default(),
        Err(error) => {
            tracing::warn!("{}: Failed to read: {error}", path.tilde());
            return CacheFile::default();
        }
    };

    match serde_json::from_slice::<CacheFile>(&bytes) {
        Ok(cache) if cache.version == CACHE_VERSION => cache,
        Ok(cache) => {
            tracing::debug!(
                "{}: Ignoring cache of version {}",
                path.tilde(),
                cache.version
            );
            CacheFile::default()
        }
        Err(error) => {
            tracing::warn!("{}: Ignoring unreadable cache: {error}", path.tilde());
            CacheFile::default()
        }
    }
}

/// Write the cache file atomically, so that concurrent readers never see a
/// partial file.
fn write_cache(fs: &Filesystem, path: &Path, cache: &CacheFile) -> Result<()> {
    let dir = path
        .parent()
        .with_context(|| Message::MissingParentDir(path.to_owned()))?;

    fs.create_dir_all(dir)
        .with_context(|| Message::CreatingDir(dir.to_owned()))?;

    let mut file = TempFile::new(fs, dir, ".kick-", 0o600)
        .with_context(|| Message::CreatingTempFile(dir.to_owned()))?;

    serde_json::to_writer_pretty(&mut file, cache)
        .with_context(|| Message::SerializingCache(path.to_owned()))?;
    file.write_all(b"\n")
        .with_context(|| Message::WritingFile(path.to_owned()))?;

    file.persist(path)
        .with_context(|| Message::PersistingFile(path.to_owned()))?;

    Ok(())
}

/// Open or initialize the bare repo which lookups are configured with.
#[allow(clippy::disallowed_methods, reason = "gix opens the repo itself")]
fn open_ls_refs_repo(dir: &Path) -> Result<gix::ThreadSafeRepository> {
    let git_dir = dir.join(LS_REFS_REPO);

    let error = match gix::open(&git_dir) {
        Ok(r) => return Ok(r.into_sync()),
        Err(error) => error,
    };

    if !error.is_not_found() {
        return Err(error).with_context(|| Message::OpeningGitRepo(git_dir));
    }

    std::fs::create_dir_all(&git_dir).with_context(|| Message::CreatingDir(git_dir.clone()))?;

    match gix::init_bare(&git_dir) {
        Ok(r) => Ok(r.into_sync()),
        // Another process might have initialized it first.
        Err(init) => match gix::open(&git_dir) {
            Ok(r) => Ok(r.into_sync()),
            Err(_) => Err(init).with_context(|| Message::InitializingGitRepo(git_dir)),
        },
    }
}

/// Look up every action in `names`, at most [`MAX_CONCURRENT_LOOKUPS`] at
/// once, returning one result per name in order.
fn lookup_all(
    scope: &Scope,
    options: &Options<'_>,
    names: &[String],
) -> Result<Vec<Result<Latest>>> {
    let repo = open_ls_refs_repo(&options.dir)?;

    let next = Mutex::new(names.iter().enumerate());
    let workers = MAX_CONCURRENT_LOOKUPS.min(names.len());
    let parent = tracing::Span::current();

    let progress = scope.group("looking up actions", names.len());

    let done = thread::scope(|s| {
        let handles = (0..workers)
            .map(|_| {
                let (next, parent, progress, repo) = (&next, &parent, &progress, &repo);

                s.spawn(move || {
                    let _enter = parent.enter();
                    let repo = repo.to_thread_local();
                    let mut done = Vec::new();

                    loop {
                        let Some((index, name)) =
                            next.lock().unwrap_or_else(|e| e.into_inner()).next()
                        else {
                            break;
                        };

                        let url = format!("{}/{name}", options.base);
                        let task = progress.task(name);

                        let result = crate::gix::ls_refs(&repo, &url)
                            .map(|refs| Latest::from_refs(refs.iter().map(|r| r.as_ref())));

                        task.result(match &result {
                            Ok(latest) => latest.describe(),
                            Err(error) => error.display_chain().to_string(),
                        });

                        match &result {
                            Ok(..) => task.ok(),
                            Err(..) => task.fail(),
                        }

                        done.push((index, result));
                    }

                    done
                })
            })
            .collect::<Vec<_>>();

        handles
            .into_iter()
            .flat_map(|handle| handle.join().unwrap_or_default())
            .collect::<Vec<_>>()
    });

    let mut results = names.iter().map(|_| None).collect::<Vec<_>>();

    for (index, result) in done {
        if let Some(slot) = results.get_mut(index) {
            *slot = Some(result);
        }
    }

    Ok(results
        .into_iter()
        .map(|r| r.unwrap_or_else(|| Err(Message::ActionLookupDidNotRun.into())))
        .collect())
}

#[cfg(test)]
mod tests;
