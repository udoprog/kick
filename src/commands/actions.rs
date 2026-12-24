use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::str;
use std::sync::Mutex;
use std::thread;

use crate::error::{Context, Error, Message, Result};
use bstr::BString;
use fanfare::Scope;
use gix::ObjectId;
use relative_path::RelativePathBuf;
use semver::Version;
use serde::{Deserialize, Serialize};
use tracing::Level;

use crate::action::ActionKind;
use crate::ctxt::Ctxt;
use crate::terminal;
use crate::workflows::Eval;

use super::{ActionError, ActionName, ActionRunner, ActionRunners};

const GITHUB_BASE: &str = "https://github.com";
const WORKDIR: &str = "workdir";
const GIT: &str = "git";
const KICK_META_JSON: &str = ".kick-meta.json";
/// Version of the workdir layout.
///
/// * `v1` exported only the main, pre and post scripts of node actions,
///   renamed and flat in the workdir. Such workdirs are re-exported.
/// * `v2` exports the whole tree of every action.
const CURRENT_VERSION: &str = "v2";
/// Older layout versions whose meta can still be read, but whose workdir must
/// be re-exported.
const STALE_VERSIONS: &[&str] = &["v1"];

#[derive(PartialEq, Eq, Hash)]
pub(crate) struct StringObjectId(pub(crate) ObjectId);

impl Serialize for StringObjectId {
    #[inline]
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.collect_str(&self.0.to_hex())
    }
}

impl<'de> Deserialize<'de> for StringObjectId {
    #[inline]
    fn deserialize<D>(deserializer: D) -> Result<StringObjectId, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        ObjectId::from_hex(s.as_bytes())
            .map(StringObjectId)
            .map_err(serde::de::Error::custom)
    }
}

#[derive(Deserialize)]
struct KickMeta {
    id: StringObjectId,
    files: Vec<(RelativePathBuf, StringObjectId)>,
    /// Whether the workdir uses the current layout.
    #[serde(skip, default)]
    current: bool,
}

#[derive(Serialize)]
struct KickMetaRef<'a> {
    version: &'a str,
    id: StringObjectId,
    files: &'a [(RelativePathBuf, StringObjectId)],
}

/// Loaded uses.
#[derive(Default)]
pub(crate) struct Actions {
    actions: BTreeSet<ActionName>,
    changed: Vec<ActionName>,
    pub(crate) found_node_versions: BTreeSet<Version>,
}

impl Actions {
    /// Add an action to synchronize.
    pub(super) fn insert_action(&mut self, action: ActionName) {
        if self.actions.insert(action.clone()) {
            self.changed.push(action);
        }
    }

    /// Synchronize github uses.
    ///
    /// Distinct repos are fetched concurrently, after which every action is
    /// loaded, exported and registered in the order it was inserted. One which
    /// can't be is registered with its error, since the steps using it might
    /// all be skipped.
    pub(super) fn synchronize(
        &mut self,
        scope: &Scope,
        runners: &mut ActionRunners,
        cx: &Ctxt<'_>,
        eval: &Eval,
    ) -> Result<()> {
        let pending = self
            .changed
            .drain(..)
            .filter(|action| !runners.contains(&action.to_string()))
            .collect::<Vec<_>>();

        if pending.is_empty() {
            return Ok(());
        }

        let cache_dir = cx.paths.cache.context(Message::MissingProjectDirs)?;

        let actions_dir = cache_dir.join("actions");
        let (groups, order) = group_by_repo(&actions_dir, &pending);

        let mut opened = Vec::with_capacity(groups.len());

        for group in &groups {
            match open_repo(&group.repo_dir) {
                Ok(repo) => opened.push(Some(repo)),
                Err(error) => {
                    let error = ActionError::from(Error::with_source(group.context(), error));

                    for action in &group.actions {
                        runners.insert_error(action.to_string(), error.clone());
                    }

                    opened.push(None);
                }
            }
        }

        let fetched = fetch_all(scope, &groups, &opened)?;

        // Load, export and register in a deterministic order.
        for (index, action) in order {
            let (Some(group), Some(Some((r, _))), Some(Some(remotes))) =
                (groups.get(index), opened.get(index), fetched.get(index))
            else {
                continue;
            };

            let result = load_action(
                runners,
                eval,
                &r.to_thread_local(),
                &group.repo_dir,
                action,
                remotes.as_deref(),
                &mut self.found_node_versions,
            );

            if let Err(error) = result {
                let key = action.to_string();
                let error = Error::with_source(
                    Message::SyncingGithubAction {
                        action: key.clone(),
                    },
                    error,
                );
                runners.insert_error(key, error);
            }
        }

        Ok(())
    }
}

/// Group actions by repo, so that a single fetch covers every version of it and
/// no two fetches write the same bare git dir at once.
///
/// Also returns every action in order, with the index of its group.
fn group_by_repo<'a>(
    actions_dir: &Path,
    actions: &'a [ActionName],
) -> (Vec<RepoGroup<'a>>, Vec<(usize, &'a ActionName)>) {
    let mut groups = Vec::<RepoGroup<'_>>::new();
    let mut order = Vec::with_capacity(actions.len());

    for action in actions {
        let of_repo = |g: &RepoGroup<'_>| g.owner == action.owner && g.repo == action.repo;

        let index = match groups.iter().position(of_repo) {
            Some(index) => index,
            None => {
                groups.push(RepoGroup {
                    owner: &action.owner,
                    repo: &action.repo,
                    repo_dir: actions_dir.join(&action.owner).join(&action.repo),
                    actions: Vec::new(),
                });

                groups.len().saturating_sub(1)
            }
        };

        if let Some(group) = groups.get_mut(index) {
            group.actions.push(action);
        }

        order.push((index, action));
    }

    (groups, order)
}

/// Maximum number of repos fetched at once.
const MAX_CONCURRENT_FETCHES: usize = 4;

/// The lock file in an action's repo directory, which serializes kick
/// processes fetching or exporting the same action.
const LOCK: &str = ".kick.lock";

/// Every pending action of one repo.
struct RepoGroup<'a> {
    owner: &'a str,
    repo: &'a str,
    repo_dir: PathBuf,
    actions: Vec<&'a ActionName>,
}

impl RepoGroup<'_> {
    fn context(&self) -> Message {
        Message::SyncingGithubAction {
            action: self.label(),
        }
    }

    /// Every pending action of the group, like `owner/repo@v1, owner/repo@v2`.
    fn label(&self) -> String {
        let actions = self.actions.iter().map(ToString::to_string);
        actions.collect::<Vec<_>>().join(", ")
    }

    /// The versions of the actions, which several of them can share.
    fn versions(&self) -> BTreeSet<&str> {
        self.actions.iter().map(|a| a.version.as_str()).collect()
    }

    /// Refspecs fetching every version into a local ref of the same name, so
    /// that the next fetch has it to negotiate with and receives nothing if
    /// the version is unchanged.
    fn refspecs(&self) -> Vec<BString> {
        let mut refspecs = Vec::new();

        for version in self.versions() {
            for name in version_refs(version) {
                refspecs.push(BString::from(format!("+{name}:{name}")));
            }
        }

        refspecs
    }
}

/// The remote refs that a version can name.
fn version_refs(version: &str) -> [BString; 2] {
    [
        BString::from(format!("refs/heads/{version}")),
        BString::from(format!("refs/tags/{version}")),
    ]
}

/// Open or initialize the bare git dir of an action repo.
///
/// Returns the repository and whether it already existed.
#[allow(clippy::disallowed_methods, reason = "gix opens the repo itself")]
fn open_repo(repo_dir: &Path) -> Result<(gix::ThreadSafeRepository, bool)> {
    let git_dir = repo_dir.join(GIT);

    if !git_dir.is_dir() {
        fs::create_dir_all(&git_dir).with_context(|| Message::CreatingRepoDir(git_dir.clone()))?;
    }

    let _lock = lock_repo(repo_dir)?;

    let (r, open) = match gix::open(&git_dir) {
        Ok(r) => (r, true),
        Err(error) if error.is_not_found() => (
            gix::init_bare(&git_dir).context(Message::OpeningCacheRepo)?,
            false,
        ),
        Err(error) => return Err(error).context(Message::OpeningCacheRepo),
    };

    Ok((r.into_sync(), open))
}

/// Take an exclusive lock on an action repo directory.
#[allow(
    clippy::disallowed_methods,
    reason = "the lock is for a repo which gix opens itself"
)]
fn lock_repo(repo_dir: &Path) -> Result<Option<File>> {
    let path = repo_dir.join(LOCK);

    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| Message::OpeningLockFile(path.clone()))?;

    match file.lock() {
        Ok(()) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::Unsupported => {
            let path = terminal::hide_debug(&path);
            tracing::warn!(%path, "File locking is not supported");
            Ok(None)
        }
        Err(error) => Err(error).with_context(|| Message::LockingFile(path)),
    }
}

/// The outcome of fetching one repo group, indexed like the groups.
///
/// The outer `None` means the group could not be fetched or loaded at all and
/// its error has been reported. An inner `None` means the fetch failed, so its
/// actions are loaded from the cached workdir instead.
type Fetched = Option<Option<Vec<(BString, ObjectId)>>>;

/// Fetch every opened repo group, at most [`MAX_CONCURRENT_FETCHES`] at once.
fn fetch_all(
    scope: &Scope,
    groups: &[RepoGroup<'_>],
    opened: &[Option<(gix::ThreadSafeRepository, bool)>],
) -> Result<Vec<Fetched>> {
    let jobs = groups
        .iter()
        .zip(opened)
        .enumerate()
        .filter_map(|(index, (group, opened))| Some((index, group, opened.as_ref()?)))
        .collect::<Vec<_>>();

    if jobs.is_empty() {
        return Ok(groups.iter().map(|_| None).collect());
    }

    let progress = scope.group("fetching actions", jobs.len());
    let next = Mutex::new(jobs.into_iter());
    let workers = MAX_CONCURRENT_FETCHES.min(groups.len());

    let parent = tracing::Span::current();

    let results = thread::scope(|s| {
        let handles = (0..workers)
            .map(|_| {
                let next = &next;
                let parent = &parent;
                let progress = &progress;

                s.spawn(move || {
                    let _enter = parent.enter();
                    let mut done = Vec::new();

                    loop {
                        let Some((index, group, (r, open))) =
                            next.lock().unwrap_or_else(|e| e.into_inner()).next()
                        else {
                            break;
                        };

                        done.push((index, fetch(progress, group, r, *open)));
                    }

                    done
                })
            })
            .collect::<Vec<_>>();

        handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .map_err(|_| Error::new(Message::ActionFetchWorkerPanicked))
            })
            .collect::<Vec<_>>()
    });

    let mut done = HashMap::new();

    for result in results {
        done.extend(result?);
    }

    Ok((0..groups.len()).map(|index| done.remove(&index)).collect())
}

/// Fetch every version of a repo group in one call.
///
/// Returns `None` if the fetch failed.
fn fetch(
    progress: &fanfare::Group,
    group: &RepoGroup<'_>,
    r: &gix::ThreadSafeRepository,
    open: bool,
) -> Option<Vec<(BString, ObjectId)>> {
    let url = format!("{GITHUB_BASE}/{}/{}", group.owner, group.repo);

    let span = tracing::span!(
        Level::DEBUG,
        "fetch_action",
        url = %terminal::hide_debug(&url),
        versions = %terminal::hide_debug(group.versions())
    );
    let _enter = span.enter();

    let _lock = match lock_repo(&group.repo_dir) {
        Ok(lock) => lock,
        Err(error) => {
            tracing::warn!(error = %terminal::hide_debug(&error), "Failed to lock repo");
            return None;
        }
    };

    tracing::debug!(git_dir = %terminal::hide_debug(r.git_dir()), "Syncing");

    let label = terminal::hide(group.label());

    let result = crate::gix::fetch(progress, &label, |progress| {
        crate::gix::sync(
            &r.to_thread_local(),
            &url,
            &group.refspecs(),
            open,
            progress,
        )
    });

    match result {
        Ok(remotes) => {
            tracing::debug!(remotes = %terminal::hide_debug(&remotes), "Found remotes");
            Some(remotes)
        }
        Err(error) => {
            tracing::warn!(error = %terminal::hide_debug(&error), "Failed to sync remote");
            None
        }
    }
}

/// Load, export and register a single fetched action.
///
/// If `remotes` is `None` or contains no action for `version`, the action is
/// loaded from the id recorded in its cached workdir. Without one, this fails
/// with why it couldn't be loaded from `remotes`.
#[allow(
    clippy::disallowed_methods,
    reason = "the action is run from the directory"
)]
fn load_action(
    runners: &mut ActionRunners,
    eval: &Eval,
    r: &gix::Repository,
    repo_dir: &Path,
    action: &ActionName,
    remotes: Option<&[(BString, ObjectId)]>,
    node_versions: &mut BTreeSet<Version>,
) -> Result<()> {
    let key = action.to_string();
    let version = action.version.as_str();
    let dir = &action.path;

    let work_dir = repo_dir.join(WORKDIR).join(version);
    let meta_path = work_dir.join(KICK_META_JSON);

    let span = tracing::span!(
        Level::DEBUG,
        "load_action",
        key = %terminal::hide_debug(&key),
        repo_dir = %terminal::hide_debug(repo_dir)
    );
    let _enter = span.enter();

    // Serialize with other kick processes exporting the same action.
    let _lock = lock_repo(repo_dir)?;

    let mut expected = version_refs(version).into_iter().collect::<HashSet<_>>();

    let mut found = None;
    let mut not_loaded = None;

    for (remote_name, id) in remotes.into_iter().flatten() {
        if !expected.remove(remote_name) {
            continue;
        };

        let mut files = Vec::new();

        let (kind, action) = match crate::action::load(r, eval, *id, dir, &mut files) {
            Ok(found) => found,
            Err(error) => {
                tracing::debug!(
                    remote_name = %terminal::hide_debug(remote_name),
                    ?id,
                    error = %terminal::hide_debug(&error),
                    "Not an action"
                );
                not_loaded.get_or_insert(error);
                continue;
            }
        };

        tracing::debug!(
            remote_name = %terminal::hide_debug(remote_name),
            ?id,
            kind = %terminal::hide_debug(&kind),
            "Found action"
        );

        fs::create_dir_all(&work_dir)
            .with_context(|| Message::CreatingWorkDir(work_dir.clone()))?;

        let meta = match load_meta(&meta_path)? {
            Some(meta) => KickMeta {
                id: StringObjectId(*id),
                ..meta
            },
            None => KickMeta {
                id: StringObjectId(*id),
                files: Vec::new(),
                current: false,
            },
        };

        found = Some((kind, action, files, meta));
        break;
    }

    // Try to read out remaining versions from the workdir cache.
    if found.is_none() {
        let Some(meta) = load_meta(&meta_path)? else {
            return Err(match (not_loaded, remotes) {
                (Some(error), _) => error,
                (None, Some(_)) => Message::ActionNoBranchOrTag {
                    version: version.to_owned(),
                }
                .into(),
                (None, None) => Message::ActionNotFetchedOrCached.into(),
            });
        };

        // Load an action runner directly out of a repository without checking it out.
        let mut files = Vec::new();
        let (kind, action) = crate::action::load(r, eval, meta.id.0, dir, &mut files)?;
        found = Some((kind, action, files, meta));
    }

    let (kind, action, repo_files, meta) = found.context(Message::NoActionFound)?;

    let mut current = meta
        .files
        .iter()
        .map(|(k, v)| (k, v))
        .collect::<HashMap<_, _>>();

    let export = 'export: {
        if !meta.current {
            break 'export true;
        }

        // TODO: Only look at files that we care about instead of every file.
        for (path, actual_hash) in &repo_files {
            let Some(hash) = current.remove(path) else {
                break 'export true;
            };

            if *hash != *actual_hash {
                break 'export true;
            }
        }

        // Files removed from the action.
        !current.is_empty()
    };

    tracing::debug!(export, "Loading runner");

    if export {
        // Start from an empty workdir, so that files from an older layout or
        // an older version of the action do not linger.
        match fs::remove_dir_all(&work_dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e).with_context(|| Message::ClearingWorkDir(work_dir.clone()));
            }
        }

        fs::create_dir_all(&work_dir)
            .with_context(|| Message::CreatingWorkDir(work_dir.clone()))?;
    }

    let action = action.load(kind, &work_dir, export)?;

    if export {
        write_meta(
            &meta_path,
            KickMetaRef {
                version: CURRENT_VERSION,
                id: meta.id,
                files: &repo_files,
            },
        )?;
    }

    if let ActionKind::Node { node_version, .. } = action.kind {
        node_versions.insert(Version::new(node_version, 0, 0));
    }

    let runner = ActionRunner::new(
        action.kind,
        action.defaults,
        action.outputs,
        Rc::from(dir.to_path(work_dir)),
        Rc::from(repo_dir),
    );

    runners.insert(key, runner);
    Ok(())
}

#[allow(
    clippy::disallowed_methods,
    reason = "describes a directory which an action is run from"
)]
fn load_meta(path: &Path) -> Result<Option<KickMeta>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| Message::Path(path.to_owned())),
    };

    // One which is cut off or damaged is made again, like one which is missing.
    let value = match serde_json::from_slice::<serde_json::Value>(&bytes) {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(
                ?error,
                path = %terminal::hide_debug(path),
                "Failed to parse kick meta"
            );
            return Ok(None);
        }
    };

    let Some(version) = value.get("version").and_then(|version| version.as_str()) else {
        _ = fs::remove_file(path);
        return Ok(None);
    };

    let current = version == CURRENT_VERSION;

    if !current && !STALE_VERSIONS.contains(&version) {
        _ = fs::remove_file(path);
        return Ok(None);
    }

    match serde_json::from_value::<KickMeta>(value) {
        Ok(meta) => Ok(Some(KickMeta { current, ..meta })),
        Err(error) => {
            _ = fs::remove_file(path);
            tracing::warn!(
                ?error,
                path = %terminal::hide_debug(path),
                "Failed to parse kick meta"
            );
            Ok(None)
        }
    }
}

/// Write the meta file atomically, so that it is never left cut off.
#[allow(
    clippy::disallowed_methods,
    reason = "describes a directory which an action is run from"
)]
fn write_meta(path: &Path, value: KickMetaRef<'_>) -> Result<()> {
    let dir = path
        .parent()
        .with_context(|| Message::MissingParentDir(path.to_owned()))?;

    let mut file = tempfile::NamedTempFile::new_in(dir)
        .with_context(|| Message::CreatingKickMeta(path.to_owned()))?;

    serde_json::to_writer_pretty(&mut file, &value)
        .with_context(|| Message::WritingKickMeta(path.to_owned()))?;

    file.persist(path)
        .with_context(|| Message::PersistingFile(path.to_owned()))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::Uses;
    use crate::rstr::RStr;

    const DOCKER: &str = "runs:\n  using: docker\n";
    const COMPOSITE: &str = "runs:\n  using: composite\n  steps: []\n";

    /// Load `me/action@v1` from a repository where the given refs each contain
    /// an `action.yml`, or which can't be fetched.
    fn load(repo_dir: &Path, refs: Option<&[(&str, &str)]>) -> Result<(), String> {
        let refs = refs.map(|refs| {
            let refs = refs.iter();
            refs.map(|&(name, manifest)| (name, vec![("action.yml", manifest)]))
                .collect::<Vec<_>>()
        });

        let mut runners = ActionRunners::default();
        load_named(&mut runners, repo_dir, "me/action@v1", refs.as_deref())
    }

    /// Load an action from a repository where the given refs each contain some
    /// files.
    fn load_named(
        runners: &mut ActionRunners,
        repo_dir: &Path,
        name: &str,
        refs: Option<&[(&str, Vec<(&str, &str)>)]>,
    ) -> Result<(), String> {
        let (r, _) = open_repo(repo_dir).unwrap();
        let r = r.to_thread_local();

        let remotes = refs.map(|refs| {
            let refs = refs.iter().map(|(name, files)| {
                let mut tree = r.empty_tree().edit().unwrap();
                let kind = gix::objs::tree::EntryKind::Blob;

                for &(path, contents) in files {
                    let blob = r.write_blob(contents).unwrap();
                    tree.upsert(path, kind, blob).unwrap();
                }

                (BString::from(*name), tree.write().unwrap().detach())
            });

            refs.collect::<Vec<_>>()
        });

        load_action(
            runners,
            Eval::empty(),
            &r,
            repo_dir,
            &action(name),
            remotes.as_deref(),
            &mut BTreeSet::new(),
        )
        .map_err(|error| error.display_chain().to_string())
    }

    fn action(name: &str) -> ActionName {
        Uses::parse(RStr::new(name)).unwrap().to_action()
    }

    #[test]
    fn meta_which_is_cut_off_is_made_again() {
        let dir = tempfile::tempdir().unwrap();
        let refs = [("refs/tags/v1", COMPOSITE)];
        let meta = dir.path().join("workdir/v1").join(KICK_META_JSON);

        for contents in ["", "{\"version\": \"v2\", \"id\":"] {
            assert_eq!(load(dir.path(), Some(&refs)), Ok(()));
            fs::write(&meta, contents).unwrap();

            assert_eq!(load(dir.path(), Some(&refs)), Ok(()));
            assert!(load_meta(&meta).unwrap().is_some_and(|meta| meta.current));
            assert_eq!(load(dir.path(), None), Ok(()));
        }
    }

    #[test]
    fn actions_of_a_repo_share_what_is_fetched() {
        let names = [
            "actions/cache@v4",
            "me/action@v1",
            "actions/cache/restore@v4",
            "actions/cache/save@v3",
        ];

        let actions = names.map(action);
        let (groups, order) = group_by_repo(Path::new("/cache"), &actions);
        let dirs = groups.iter().map(|group| group.repo_dir.as_path());

        assert!(dirs.eq([
            Path::new("/cache/actions/cache"),
            Path::new("/cache/me/action")
        ]));

        assert_eq!(
            groups[0].refspecs(),
            [
                "+refs/heads/v3:refs/heads/v3",
                "+refs/tags/v3:refs/tags/v3",
                "+refs/heads/v4:refs/heads/v4",
                "+refs/tags/v4:refs/tags/v4",
            ]
        );

        let order = order
            .iter()
            .map(|(index, action)| (*index, action.to_string()));
        assert!(order.eq([0, 1, 0, 0].into_iter().zip(names.map(str::to_owned))));
    }

    #[test]
    fn action_in_a_directory_is_loaded_beside_the_one_in_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let who = |who: &str| format!("inputs: {{who: {{default: {who}}}}}\n{COMPOSITE}");
        let (root, sub) = (who("root"), who("sub"));
        let files = vec![("action.yml", &*root), ("a/b/action.yml", &*sub)];
        let refs = [("refs/tags/v1", files)];
        let work_dir = dir.path().join("workdir/v1");

        // The second time around it is only in the cache.
        for refs in [Some(&refs[..]), None] {
            let mut runners = ActionRunners::default();

            for (name, action_path, who) in [
                ("me/action@v1", work_dir.clone(), "root"),
                ("me/action/a/b@v1", work_dir.join("a/b"), "sub"),
            ] {
                load_named(&mut runners, dir.path(), name, refs).unwrap();
                let runner = runners.get(name).unwrap();
                assert_eq!(runner.action_path(), action_path);
                assert_eq!(runner.repo_dir(), dir.path());
                assert!(runner.defaults().eq([("who", who)]));
                assert!(runner.action_path().join("action.yml").is_file());
            }
        }
    }

    #[test]
    fn action_which_cannot_be_loaded_tells_why() {
        let dir = tempfile::tempdir().unwrap();
        let list = "runs:\n  using: composite\n  steps:\n  - env: {A: [1]}\n";

        for (refs, expected) in [
            (
                Some(&[("refs/tags/v1", DOCKER)][..]),
                "Processing action.yml: Unsupported .runs.using: docker",
            ),
            (
                Some(&[("refs/tags/v1", list)]),
                "Processing action.yml: .steps[0]: .env.A: \
                 Expected text, a number or a boolean, but found a list",
            ),
            (
                Some(&[("refs/tags/v2", COMPOSITE)]),
                "There is no branch or tag named `v1`",
            ),
            (None, "It could not be fetched, and is not in the cache"),
        ] {
            assert_eq!(load(dir.path(), refs), Err(expected.to_owned()));
        }
    }

    #[test]
    fn action_is_loaded_from_the_ref_or_cache_which_has_it() {
        let dir = tempfile::tempdir().unwrap();

        let refs = [("refs/heads/v1", DOCKER), ("refs/tags/v1", COMPOSITE)];
        assert_eq!(load(dir.path(), Some(&refs)), Ok(()));

        assert_eq!(load(dir.path(), Some(&refs[..1])), Ok(()));
        assert_eq!(load(dir.path(), None), Ok(()));
    }
}
