//! Serialized execution plans and outcome tracking.
//!
//! Each multi-repo execution (`kick run`, `kick sync`, `kick github-action`)
//! is persisted as a gzipped musli archive under the user's state directory
//! (`<state>/executions/<id>.gz`), mirroring how staged changes are stored.
//!
//! When any repo fails or the run is interrupted, its `Failed`/`Pending`
//! status and captured output remain in the execution record so it can be
//! inspected with `kick execution show [id]` and resumed with
//! `kick execution --continue [id]`. The record is saved as each repo is done,
//! so that this holds for a run which is killed too.
//!
//! Records hold what is needed to run the command again, such as the values
//! given with `-E`, so only the user can read them.

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::ctxt::Redirect;
use crate::error::{Context, Error, Message, Result};
use chrono::{DateTime, Local, NaiveDateTime, Utc};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use musli::storage::Encoding;
use musli::{Decode, Encode};
use rand::RngExt;
use relative_path::{RelativePath, RelativePathBuf};

use crate::tilde::Tilde;

const ENCODING: Encoding = Encoding::new();

/// Magic header for serialized execution files.
const MAGIC: &[u8] = b"\0kick-exec\x01";

/// What the names of files which are still being written start with.
const TEMP_PREFIX: &str = ".tmp-";

/// How many random characters follow [`TEMP_PREFIX`].
const TEMP_RANDOM: usize = 6;

/// How the time in an identifier is written, see [`generate_id`].
const ID_FORMAT: &str = "%Y%m%d-%H%M%S";

/// Maximum number of stored executions retained by GC.
pub(crate) const MAX_EXECUTIONS: usize = 20;

/// Maximum age of stored executions and staged change files before GC removes
/// them (14 days).
pub(crate) const MAX_AGE: Duration = Duration::from_secs(14 * 24 * 60 * 60);

/// Status of an individual repository within an execution plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Encode, Decode)]
pub(crate) enum ItemStatus {
    Pending,
    Succeeded,
    Failed,
}

impl ItemStatus {
    /// Returns `true` if this item still needs to be run when continuing.
    #[inline]
    pub(crate) fn needs_run(self) -> bool {
        matches!(self, Self::Pending | Self::Failed)
    }
}

/// Recorded execution state and outcome for a single repository.
#[derive(Debug, Clone, Encode, Decode)]
pub(crate) struct ExecutionItem {
    /// Repo path relative to the execution root.
    pub(crate) repo: RelativePathBuf,
    /// Human-readable display label for the repo.
    pub(crate) display: String,
    /// Current status of the repo in this execution.
    pub(crate) status: ItemStatus,
    /// Captured stdout bytes (when buffered).
    pub(crate) stdout: Vec<u8>,
    /// Captured stderr bytes (when buffered).
    pub(crate) stderr: Vec<u8>,
    /// Error message if the repo failed.
    pub(crate) error: Option<String>,
    /// Wall-clock duration in milliseconds for the last attempt.
    pub(crate) duration_ms: u64,
}

impl ExecutionItem {
    pub(crate) fn pending(repo: RelativePathBuf, display: String) -> Self {
        Self {
            repo,
            display,
            status: ItemStatus::Pending,
            stdout: Vec::new(),
            stderr: Vec::new(),
            error: None,
            duration_ms: 0,
        }
    }
}

/// Serializable snapshot of `BatchOptions`.
#[derive(Debug, Clone, Default, Encode, Decode)]
pub(crate) struct BatchSpec {
    pub(crate) run_on: Vec<String>,
    pub(crate) env: Vec<String>,
    pub(crate) verbose: u8,
    pub(crate) exposed: bool,
    pub(crate) dry_run: bool,
    pub(crate) interactive: bool,
    pub(crate) fix: bool,
    pub(crate) keep: bool,
    pub(crate) shell: Option<String>,
    pub(crate) matrix_ignore: Vec<String>,
    pub(crate) matrix_filter: Vec<String>,
}

/// Serializable specification for `kick run`.
#[derive(Debug, Clone, Encode, Decode)]
pub(crate) struct RunSpec {
    pub(crate) command: Option<String>,
    pub(crate) args: Vec<String>,
    pub(crate) batch: BatchSpec,
    pub(crate) first_os: bool,
    pub(crate) each_os: bool,
    pub(crate) workflow: Option<String>,
    pub(crate) job: Option<String>,
    pub(crate) list_jobs: bool,
    pub(crate) same_os: bool,
    pub(crate) version_env: Option<String>,
    pub(crate) version_msi: bool,
    pub(crate) version: Option<String>,
}

/// Serializable specification for `kick sync`.
#[derive(Debug, Clone, Encode, Decode)]
pub(crate) struct SyncSpec {
    pub(crate) init_git: bool,
}

/// Serializable specification for `kick github-action`.
#[derive(Debug, Clone, Encode, Decode)]
pub(crate) struct GithubActionSpec {
    pub(crate) id: String,
    pub(crate) input: Vec<String>,
    pub(crate) batch: BatchSpec,
}

/// What command an execution plan represents so it can be continued later.
#[derive(Debug, Clone, Encode, Decode)]
pub(crate) enum ExecutionSpec {
    Run(RunSpec),
    Sync(SyncSpec),
    GithubAction(GithubActionSpec),
}

/// A git worktree which was used instead of the main checkout of a repo.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub(crate) struct ExecutionWorktree {
    /// Repo path relative to the execution root.
    pub(crate) repo: RelativePathBuf,
    /// Path of the worktree relative to the execution root.
    pub(crate) path: RelativePathBuf,
}

/// A persisted execution plan and its outcomes.
#[derive(Debug, Clone, Encode, Decode)]
pub(crate) struct Execution {
    /// Chronologically sortable unique identifier.
    pub(crate) id: String,
    /// Creation timestamp (UTC seconds since Unix epoch).
    pub(crate) created_at: i64,
    /// Last update timestamp (UTC seconds since Unix epoch).
    pub(crate) updated_at: i64,
    /// Short human-readable description (e.g. `Running \`true\``).
    pub(crate) label: String,
    /// Canonical root directory the execution was started against.
    pub(crate) root: PathBuf,
    /// Whether this execution targeted global repos.
    pub(crate) global: bool,
    /// Serializable command specification for `--continue`.
    pub(crate) spec: ExecutionSpec,
    /// Per-repository items and their recorded outcomes.
    pub(crate) items: Vec<ExecutionItem>,
    /// The worktree which was selected, missing from older records.
    #[musli(default, skip_encoding_if = Option::is_none)]
    pub(crate) worktree: Option<ExecutionWorktree>,
}

impl Execution {
    /// Construct a new execution plan with all `items` initially `Pending`.
    pub(crate) fn new(
        label: impl Into<String>,
        root: PathBuf,
        redirect: Option<Redirect<'_>>,
        global: bool,
        spec: ExecutionSpec,
        items: Vec<ExecutionItem>,
    ) -> Self {
        let now = Utc::now();
        let id = generate_id(now);
        let ts = now.timestamp();

        Self {
            id,
            created_at: ts,
            updated_at: ts,
            label: label.into(),
            root,
            global,
            spec,
            items,
            worktree: redirect.map(|redirect| ExecutionWorktree {
                repo: redirect.repo.to_owned(),
                path: redirect.worktree.to_owned(),
            }),
        }
    }

    /// Record the outcome of a repository in this execution.
    pub(crate) fn record_outcome(
        &mut self,
        repo: &RelativePath,
        status: ItemStatus,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
        error: Option<String>,
        duration_ms: u64,
    ) {
        self.updated_at = Utc::now().timestamp();

        if let Some(item) = self.items.iter_mut().find(|i| i.repo == repo) {
            item.status = status;
            item.stdout = stdout;
            item.stderr = stderr;
            item.error = error;
            item.duration_ms = duration_ms;
        }
    }

    /// Count `(succeeded, failed, pending)` items.
    pub(crate) fn counts(&self) -> (usize, usize, usize) {
        let mut succeeded = 0usize;
        let mut failed = 0usize;
        let mut pending = 0usize;

        for item in &self.items {
            match item.status {
                ItemStatus::Succeeded => succeeded = succeeded.saturating_add(1),
                ItemStatus::Failed => failed = failed.saturating_add(1),
                ItemStatus::Pending => pending = pending.saturating_add(1),
            }
        }

        (succeeded, failed, pending)
    }

    /// Returns `true` if any items failed or are still pending.
    pub(crate) fn has_remaining(&self) -> bool {
        self.items.iter().any(|i| i.status.needs_run())
    }

    /// Paths of repos that still need to run (`Failed` or `Pending`).
    pub(crate) fn remaining_repos(&self) -> Vec<RelativePathBuf> {
        self.items
            .iter()
            .filter(|i| i.status.needs_run())
            .map(|i| i.repo.clone())
            .collect()
    }

    /// Format the creation timestamp in local time.
    pub(crate) fn created_local(&self) -> String {
        DateTime::from_timestamp(self.created_at, 0)
            .map(|dt| {
                dt.with_timezone(&Local)
                    .format("%Y-%m-%d %H:%M:%S")
                    .to_string()
            })
            .unwrap_or_else(|| self.created_at.to_string())
    }
}

fn generate_id(now: DateTime<Utc>) -> String {
    let mut rng = rand::rng();
    let suffix: u16 = rng.random();
    format!("{}-{suffix:04x}", now.format(ID_FORMAT))
}

/// Whether `id` is one made by [`generate_id`].
fn is_id(id: &str) -> bool {
    let Some((time, suffix)) = id.rsplit_once('-') else {
        return false;
    };

    time.len() == 15
        && NaiveDateTime::parse_from_str(time, ID_FORMAT).is_ok()
        && suffix.len() == 4
        && suffix.chars().all(|c| c.is_ascii_hexdigit())
}

/// The execution which is stored in a file with the given name, if it is named
/// like one.
fn record_id(name: &str) -> Option<&str> {
    name.strip_suffix(".gz").filter(|id| is_id(id))
}

/// Whether a file with the given name is one which is still being written, or
/// is left of a save which was cut off.
fn is_temporary(name: &str) -> bool {
    name.strip_prefix(TEMP_PREFIX).is_some_and(|random| {
        random.len() == TEMP_RANDOM && random.chars().all(|c| c.is_ascii_alphanumeric())
    })
}

/// Summary of a stored execution for listing.
#[derive(Debug, Clone)]
pub(crate) struct ExecutionSummary {
    pub(crate) id: String,
    pub(crate) created_at: i64,
    pub(crate) label: String,
    pub(crate) total: usize,
    pub(crate) succeeded: usize,
    pub(crate) failed: usize,
    pub(crate) pending: usize,
}

impl ExecutionSummary {
    pub(crate) fn created_local(&self) -> String {
        DateTime::from_timestamp(self.created_at, 0)
            .map(|dt| {
                dt.with_timezone(&Local)
                    .format("%Y-%m-%d %H:%M:%S")
                    .to_string()
            })
            .unwrap_or_else(|| self.created_at.to_string())
    }
}

/// Result of running garbage collection.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GcReport {
    pub(crate) removed_executions: usize,
    pub(crate) removed_changes: usize,
}

/// Directory-backed store for serialized execution plans.
#[derive(Debug, Clone)]
pub(crate) struct ExecutionStore {
    dir: PathBuf,
}

impl ExecutionStore {
    /// Locate the executions directory under `state_base` (or `fallback_dir`).
    pub(crate) fn new(state_base: Option<&Path>, fallback_dir: &Path) -> Self {
        let dir = match state_base {
            Some(base) => base.join("executions"),
            None => fallback_dir.join("executions"),
        };

        Self { dir }
    }

    /// Path to the serialized file for execution `id`.
    pub(crate) fn path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.gz"))
    }

    /// Persist `execution` to disk.
    ///
    /// This replaces the file as a whole, so that there is always a complete
    /// one to load.
    pub(crate) fn save(&self, execution: &Execution) -> Result<PathBuf> {
        create_private_dir(&self.dir).with_context(|| Message::CreatingDir(self.dir.clone()))?;
        let path = self.path(&execution.id);

        let mut buf = Vec::from(MAGIC);
        ENCODING
            .to_writer(&mut buf, execution)
            .with_context(|| Message::EncodingExecution {
                id: execution.id.clone(),
            })?;

        // NB: Temporary files are only accessible by the user.
        let mut file = tempfile::Builder::new()
            .prefix(TEMP_PREFIX)
            .rand_bytes(TEMP_RANDOM)
            .tempfile_in(&self.dir)
            .with_context(|| Message::CreatingTempFile(self.dir.clone()))?;

        let mut encoder = GzEncoder::new(&mut file, Compression::default());
        encoder
            .write_all(&buf)
            .with_context(|| Message::Path(path.clone()))?;
        encoder
            .finish()
            .with_context(|| Message::Path(path.clone()))?;

        file.as_file()
            .sync_all()
            .with_context(|| Message::SyncingFile(path.clone()))?;
        file.persist(&path)
            .with_context(|| Message::PersistingFile(path.clone()))?;

        Ok(path)
    }

    /// Record the outcome of a repo and save it at once, so that it's known
    /// even if the rest of the run is killed.
    pub(crate) fn record(
        &self,
        execution: &mut Execution,
        repo: &RelativePath,
        result: &Result<()>,
        stdout: Vec<u8>,
        duration_ms: u64,
    ) {
        let (status, error) = match result {
            Ok(()) => (ItemStatus::Succeeded, None),
            Err(error) => (ItemStatus::Failed, Some(error.display_chain().to_string())),
        };

        execution.record_outcome(repo, status, stdout, Vec::new(), error, duration_ms);

        // NB: It's saved again at the end, which warns if it fails.
        if let Err(error) = self.save(execution) {
            tracing::debug!(?error, "Failed to save execution");
        }
    }

    /// Make stored executions which others have access to accessible by the user
    /// only.
    ///
    /// Without a home directory they are stored in the project, where a
    /// directory of the same name can be there for something else. Files which
    /// aren't named like kick names them are left alone, and so is the directory
    /// if it has any.
    #[cfg(unix)]
    pub(crate) fn secure(&self) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let mode = match fs::metadata(&self.dir) {
            Ok(m) => m.permissions().mode(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                return Err(e).with_context(|| Message::ReadingMetadata(self.dir.clone()));
            }
        };

        if mode & 0o077 == 0 {
            return Ok(());
        }

        let set_mode =
            |path: &Path, mode| match fs::set_permissions(path, fs::Permissions::from_mode(mode)) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => {
                    Err(e).with_context(|| Message::SettingPermissions(path.to_owned()))
                }
                _ => Ok(()),
            };

        let mut any = false;
        let mut all = true;

        for entry in fs::read_dir(&self.dir).with_context(|| Message::Path(self.dir.clone()))? {
            let entry = entry.with_context(|| Message::Path(self.dir.clone()))?;

            let is_stored = entry.file_type().is_ok_and(|ty| ty.is_file())
                && entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| record_id(name).is_some() || is_temporary(name));

            if is_stored {
                set_mode(&entry.path(), 0o600)?;
            }

            any |= is_stored;
            all &= is_stored;
        }

        if !any || !all {
            return Ok(());
        }

        // NB: Last, since the files are left alone once this is done.
        set_mode(&self.dir, mode & 0o700)
    }

    /// The directory of the user isn't accessible by others.
    #[cfg(not(unix))]
    pub(crate) fn secure(&self) -> Result<()> {
        Ok(())
    }

    /// Load a specific execution by `id` (or prefix match if unambiguous).
    pub(crate) fn load(&self, id: &str) -> Result<Execution> {
        validate_id(id)?;

        let exact = self.path(id);
        if exact.is_file() {
            return load_file(&exact);
        }

        // Allow unambiguous prefix matching for ergonomic CLI usage.
        let ids = self.list_ids()?;
        let matches: Vec<&String> = ids
            .iter()
            .filter(|candidate| candidate.starts_with(id))
            .collect();

        match matches.as_slice() {
            [only] => load_file(&self.path(only)),
            [] => Err(Error::from(Message::ExecutionNotFound {
                id: id.to_owned(),
            })),
            many => {
                let matches = many
                    .iter()
                    .take(5)
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                Err(Error::from(Message::ExecutionPrefixAmbiguous {
                    id: id.to_owned(),
                    matches,
                }))
            }
        }
    }

    /// Load the most recent execution, if any exists.
    pub(crate) fn load_latest(&self) -> Result<Option<Execution>> {
        let ids = self.list_ids()?;
        let Some(latest) = ids.first() else {
            return Ok(None);
        };

        Ok(Some(load_file(&self.path(latest))?))
    }

    /// Load either the given `id` or the latest execution when `id` is `None`.
    pub(crate) fn load_or_latest(&self, id: Option<&str>) -> Result<Execution> {
        match id {
            Some(id) => self.load(id),
            None => self.load_latest()?.context(Message::NoExecutionsFound),
        }
    }

    /// List all stored execution IDs, newest first.
    pub(crate) fn list_ids(&self) -> Result<Vec<String>> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).with_context(|| Message::Path(self.dir.clone())),
        };

        let mut ids = Vec::new();

        for entry in entries {
            let entry = entry.with_context(|| Message::Path(self.dir.clone()))?;
            let path = entry.path();

            if !entry.file_type().is_ok_and(|ft| ft.is_file()) {
                continue;
            }

            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };

            if let Some(id) = record_id(name) {
                ids.push(id.to_owned());
            }
        }

        // Chronological IDs sort newest-first in reverse lexicographical order.
        ids.sort_by(|a, b| b.cmp(a));
        Ok(ids)
    }

    /// List summaries of all stored executions, newest first.
    pub(crate) fn list(&self) -> Result<Vec<ExecutionSummary>> {
        let ids = self.list_ids()?;
        let mut out = Vec::with_capacity(ids.len());

        for id in ids {
            let path = self.path(&id);
            match load_file(&path) {
                Ok(exec) => {
                    let (succeeded, failed, pending) = exec.counts();
                    out.push(ExecutionSummary {
                        id: exec.id,
                        created_at: exec.created_at,
                        label: exec.label,
                        total: exec.items.len(),
                        succeeded,
                        failed,
                        pending,
                    });
                }
                Err(error) => {
                    tracing::debug!(path = %path.tilde(), ?error, "Skipping unreadable execution");
                }
            }
        }

        Ok(out)
    }

    /// Garbage collect old executions, retaining at most `max_keep` recent
    /// executions and pruning any older than `max_age` (while always keeping
    /// the most recent execution if it still has failed or pending items).
    pub(crate) fn gc(&self, max_keep: usize, max_age: Duration) -> Result<usize> {
        let ids = self.list_ids()?;
        let now = SystemTime::now();
        let mut removed = 0usize;

        self.remove_temporary(now, max_age);

        for (index, id) in ids.iter().enumerate() {
            let path = self.path(id);

            let too_many = index >= max_keep;
            let too_old = is_older_than(&path, now, max_age);

            if !too_many && !too_old {
                continue;
            }

            // Never drop the most recent execution if it still has work remaining.
            if index == 0
                && let Ok(exec) = load_file(&path)
                && exec.has_remaining()
            {
                continue;
            }

            if fs::remove_file(&path).is_ok() {
                tracing::trace!(path = %path.tilde(), "Removed old execution");
                removed = removed.saturating_add(1);
            }
        }

        Ok(removed)
    }

    /// Remove what is left of saves which were cut off.
    fn remove_temporary(&self, now: SystemTime, max_age: Duration) {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };

        for entry in entries.flatten() {
            let is_temporary = entry.file_name().to_str().is_some_and(is_temporary);

            let path = entry.path();

            if is_temporary && is_older_than(&path, now, max_age) && fs::remove_file(&path).is_ok()
            {
                tracing::trace!(path = %path.tilde(), "Removed old temporary file");
            }
        }
    }
}

/// Create a directory which only the user has access to, in parents which are
/// like any other.
fn create_private_dir(dir: &Path) -> io::Result<()> {
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent)?;
    }

    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = fs::DirBuilder::new();

    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }

    match builder.create(dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => Err(e),
        _ => Ok(()),
    }
}

/// Garbage collect stale staged change files (`.gz`) under `state_base` older
/// than `max_age`.
pub(crate) fn gc_old_changes(state_base: Option<&Path>, max_age: Duration) -> Result<usize> {
    let Some(base) = state_base else {
        return Ok(0);
    };

    let now = SystemTime::now();
    let mut removed = 0usize;

    let global_changes = base.join("global-changes.gz");
    if global_changes.is_file()
        && is_older_than(&global_changes, now, max_age)
        && fs::remove_file(&global_changes).is_ok()
    {
        tracing::trace!(path = %global_changes.tilde(), "Removed old global changes");
        removed = removed.saturating_add(1);
    }

    let projects_dir = base.join("projects");
    let entries = match fs::read_dir(&projects_dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(removed),
        Err(e) => return Err(e).with_context(|| Message::Path(projects_dir.clone())),
    };

    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };

        let path = entry.path();
        if !entry.file_type().is_ok_and(|ft| ft.is_file()) {
            continue;
        }

        if path.extension().and_then(|e| e.to_str()) != Some("gz") {
            continue;
        }

        if is_older_than(&path, now, max_age) && fs::remove_file(&path).is_ok() {
            tracing::trace!(path = %path.tilde(), "Removed old staged changes");
            removed = removed.saturating_add(1);
        }
    }

    Ok(removed)
}

/// Run garbage collection for both old executions and old staged changes.
pub(crate) fn gc_all(store: &ExecutionStore, state_base: Option<&Path>) -> Result<GcReport> {
    let removed_executions = store.gc(MAX_EXECUTIONS, MAX_AGE)?;
    let removed_changes = gc_old_changes(state_base, MAX_AGE)?;

    Ok(GcReport {
        removed_executions,
        removed_changes,
    })
}

fn is_older_than(path: &Path, now: SystemTime, max_age: Duration) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };

    let Ok(modified) = meta.modified() else {
        return false;
    };

    now.duration_since(modified).is_ok_and(|age| age > max_age)
}

fn validate_id(id: &str) -> Result<()> {
    if id.is_empty()
        || id.contains('/')
        || id.contains('\\')
        || id.contains("..")
        || id.contains('\0')
    {
        return Err(Error::from(Message::InvalidExecutionId {
            id: id.to_owned(),
        }));
    }

    Ok(())
}

fn load_file(path: &Path) -> Result<Execution> {
    let file = fs::File::open(path).with_context(|| Message::Path(path.to_owned()))?;
    let mut decoder = GzDecoder::new(file);
    let mut buf = Vec::new();
    decoder
        .read_to_end(&mut buf)
        .with_context(|| Message::Path(path.to_owned()))?;

    let Some(rest) = buf.strip_prefix(MAGIC) else {
        return Err(Error::from(Message::InvalidExecutionHeader(
            path.to_owned(),
        )));
    };

    let execution = ENCODING
        .from_slice_traced(rest)
        .with_context(|| Message::Path(path.to_owned()))?;
    Ok(execution)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime};

    use musli::Encode;
    use relative_path::{RelativePath, RelativePathBuf};

    use super::{
        BatchSpec, ENCODING, Execution, ExecutionItem, ExecutionSpec, ExecutionStore,
        ExecutionWorktree, ItemStatus, MAGIC, RunSpec, TEMP_PREFIX, Utc, gc_old_changes,
        generate_id, is_id, is_temporary, record_id,
    };
    use crate::ctxt::Redirect;
    use crate::error::{Error, Message};

    fn sample(repos: &[&str], redirect: Option<Redirect<'_>>) -> Execution {
        let items = repos
            .iter()
            .map(|&repo| ExecutionItem::pending(repo.into(), repo.to_owned()))
            .collect();

        Execution::new(
            "Running `true`",
            PathBuf::from("/tmp/root"),
            redirect,
            false,
            sample_spec(),
            items,
        )
    }

    fn sample_spec() -> ExecutionSpec {
        ExecutionSpec::Run(RunSpec {
            command: Some(String::from("true")),
            args: Vec::new(),
            batch: BatchSpec::default(),
            first_os: false,
            each_os: false,
            workflow: None,
            job: None,
            list_jobs: false,
            same_os: false,
            version_env: None,
            version_msi: false,
            version: None,
        })
    }

    #[test]
    fn save_load_record_and_continue_remaining() {
        let dir = tempfile::tempdir().unwrap();
        let store = ExecutionStore::new(Some(dir.path()), dir.path());

        let mut exec = Execution::new(
            "Running `true`",
            PathBuf::from("/tmp/root"),
            None,
            true,
            sample_spec(),
            vec![
                ExecutionItem::pending(RelativePathBuf::from("repos/a"), String::from("repos/a")),
                ExecutionItem::pending(RelativePathBuf::from("repos/b"), String::from("repos/b")),
                ExecutionItem::pending(RelativePathBuf::from("repos/c"), String::from("repos/c")),
            ],
        );

        exec.record_outcome(
            RelativePathBuf::from("repos/a").as_relative_path(),
            ItemStatus::Succeeded,
            b"ok\n".to_vec(),
            Vec::new(),
            None,
            12,
        );
        exec.record_outcome(
            RelativePathBuf::from("repos/b").as_relative_path(),
            ItemStatus::Failed,
            Vec::new(),
            b"boom\n".to_vec(),
            Some(String::from("exit status: 1")),
            34,
        );

        store.save(&exec).unwrap();

        let loaded = store.load_latest().unwrap().unwrap();
        assert_eq!(loaded.id, exec.id);
        assert_eq!(loaded.counts(), (1, 1, 1));
        assert!(loaded.has_remaining());
        assert_eq!(
            loaded.remaining_repos(),
            vec![
                RelativePathBuf::from("repos/b"),
                RelativePathBuf::from("repos/c"),
            ]
        );

        // Prefix lookup works.
        let by_prefix = store.load(&exec.id[..8]).unwrap();
        assert_eq!(by_prefix.id, exec.id);
    }

    #[test]
    fn each_outcome_is_saved_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = ExecutionStore::new(Some(dir.path()), dir.path());
        let mut exec = sample(&["a", "b", "c"], None);
        store.save(&exec).unwrap();

        let id = exec.id.clone();
        assert_eq!(store.load(&id).unwrap().counts(), (0, 0, 3));

        store.record(
            &mut exec,
            RelativePath::new("a"),
            &Ok(()),
            b"ok".to_vec(),
            1,
        );
        assert_eq!(store.load(&id).unwrap().counts(), (1, 0, 2));

        let failed = Err(Error::new(Message::NoExecutionsFound));
        store.record(&mut exec, RelativePath::new("b"), &failed, Vec::new(), 1);

        let loaded = store.load(&id).unwrap();
        assert_eq!(loaded.counts(), (1, 1, 1));
        assert_eq!(loaded.items[0].stdout, b"ok");
        assert_eq!(
            loaded.items[1].error.as_deref(),
            Some("No executions found")
        );

        // Nothing is left behind next to it.
        assert_eq!(fs::read_dir(&store.dir).unwrap().count(), 1);
    }

    #[test]
    fn worktree_is_stored() {
        let dir = tempfile::tempdir().unwrap();
        let store = ExecutionStore::new(Some(dir.path()), dir.path());

        let redirect = Redirect {
            repo: RelativePath::new("a"),
            worktree: RelativePath::new("a/.wt/x"),
        };

        let exec = sample(&["a"], Some(redirect));
        store.save(&exec).unwrap();

        assert_eq!(
            store.load(&exec.id).unwrap().worktree,
            Some(ExecutionWorktree {
                repo: "a".into(),
                path: "a/.wt/x".into(),
            })
        );
    }

    /// Records used to end with the items.
    #[test]
    fn record_without_worktree_is_loaded() {
        #[derive(Encode)]
        struct Old {
            id: String,
            created_at: i64,
            updated_at: i64,
            label: String,
            root: PathBuf,
            global: bool,
            spec: ExecutionSpec,
            items: Vec<ExecutionItem>,
        }

        let exec = sample(&["a", "b"], None);

        let old = Old {
            id: exec.id.clone(),
            created_at: exec.created_at,
            updated_at: exec.updated_at,
            label: exec.label.clone(),
            root: exec.root.clone(),
            global: exec.global,
            spec: exec.spec.clone(),
            items: exec.items.clone(),
        };

        let encoded = ENCODING.to_vec(&old).unwrap();

        // One without a worktree can be read by older versions too.
        assert_eq!(encoded, ENCODING.to_vec(&exec).unwrap());

        let dir = tempfile::tempdir().unwrap();
        let store = ExecutionStore::new(Some(dir.path()), dir.path());
        fs::create_dir_all(&store.dir).unwrap();

        let file = fs::File::create(store.path(&exec.id)).unwrap();
        let mut encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
        std::io::Write::write_all(&mut encoder, &[MAGIC, &encoded].concat()).unwrap();
        encoder.finish().unwrap();

        let loaded = store.load(&exec.id).unwrap();
        assert_eq!(loaded.worktree, None);
        assert_eq!(loaded.remaining_repos(), ["a", "b"]);
    }

    #[cfg(unix)]
    #[test]
    fn only_the_user_has_access() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let store = ExecutionStore::new(Some(dir.path()), dir.path());

        // There is nothing to do before the first execution.
        store.secure().unwrap();
        assert!(!store.dir.exists());

        let mode =
            |path: &std::path::Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let set_mode = |path: &std::path::Path, mode| {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        };

        let path = store.save(&sample(&["a"], None)).unwrap();
        assert_eq!((mode(&store.dir), mode(&path)), (0o700, 0o600));

        // As older versions left them.
        set_mode(&store.dir, 0o755);
        set_mode(&path, 0o644);

        store.secure().unwrap();
        assert_eq!((mode(&store.dir), mode(&path)), (0o700, 0o600));
    }

    /// What isn't stored by kick, which can be in a directory of the same name in
    /// a project.
    const UNRELATED: &[&str] = &[
        "run.sh",
        "backup.gz",
        "20260104-000000.gz",
        "20260104-000000-zzzz.gz",
        "20261304-000000-0004.gz",
        "20260104-000000-0004.gz.sh",
        ".tmp-notes.txt",
        "20260104-000000-\u{f6}\u{f6}.gz",
    ];

    #[test]
    fn stored_files_are_told_by_their_name() {
        for name in UNRELATED {
            assert!(record_id(name).is_none(), "{name}");
            assert!(!is_temporary(name), "{name}");
        }

        assert_eq!(
            record_id("20260104-000000-0a4f.gz"),
            Some("20260104-000000-0a4f")
        );
        assert!(is_id(&generate_id(Utc::now())));
        assert!(is_temporary(".tmp-aB3dE6"));
    }

    #[cfg(unix)]
    #[test]
    fn files_which_are_not_stored_by_kick_are_left_alone() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let store = ExecutionStore::new(None, dir.path());

        let mode =
            |path: &std::path::Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let set_mode = |path: &std::path::Path, mode| {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        };

        // Nothing tells what an empty directory is for.
        fs::create_dir(&store.dir).unwrap();
        set_mode(&store.dir, 0o755);
        store.secure().unwrap();
        assert_eq!(mode(&store.dir), 0o755);

        for name in UNRELATED {
            let path = store.dir.join(name);
            fs::write(&path, b"").unwrap();
            set_mode(&path, 0o755);
            let file = fs::File::open(&path).unwrap();
            file.set_modified(SystemTime::UNIX_EPOCH).unwrap();
        }

        let stored = store.save(&sample(&["a"], None)).unwrap();
        let temporary = store.dir.join(format!("{TEMP_PREFIX}aB3dE6"));
        fs::write(&temporary, b"").unwrap();
        set_mode(&stored, 0o644);
        set_mode(&temporary, 0o644);

        store.secure().unwrap();
        assert_eq!((mode(&stored), mode(&temporary)), (0o600, 0o600));
        assert_eq!(mode(&store.dir), 0o755);

        // Neither are they listed or removed as if they were old executions.
        assert_eq!(store.list_ids().unwrap().len(), 1);
        store.gc(0, Duration::from_secs(3600)).unwrap();

        for name in UNRELATED {
            let path = store.dir.join(name);
            assert_eq!(mode(&path), 0o755, "{name}");
            fs::remove_file(&path).unwrap();
        }

        // Once there is nothing else the directory is only for kick.
        store.secure().unwrap();
        assert_eq!(mode(&store.dir), 0o700);
    }

    #[test]
    fn gc_removes_stale_temporary_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = ExecutionStore::new(Some(dir.path()), dir.path());
        store.save(&sample(&["a"], None)).unwrap();

        let old = store.dir.join(format!("{TEMP_PREFIX}0ldOld"));
        let fresh = store.dir.join(format!("{TEMP_PREFIX}Fresh0"));

        fs::write(&fresh, b"").unwrap();
        fs::File::create(&old)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(7200))
            .unwrap();

        assert_eq!(store.gc(20, Duration::from_secs(3600)).unwrap(), 0);
        assert!(!old.exists());
        assert!(fresh.exists());
        assert_eq!(store.list_ids().unwrap().len(), 1);
    }

    #[test]
    fn gc_prunes_excess_and_preserves_latest_incomplete() {
        let dir = tempfile::tempdir().unwrap();
        let store = ExecutionStore::new(Some(dir.path()), dir.path());

        for i in 0..5 {
            let mut exec = Execution::new(
                format!("Run {i}"),
                PathBuf::from("/tmp/root"),
                None,
                false,
                sample_spec(),
                vec![ExecutionItem::pending(
                    RelativePathBuf::from("repos/a"),
                    String::from("repos/a"),
                )],
            );
            exec.id = format!("2026011{i}-000000-000{i}");
            if i < 4 {
                exec.record_outcome(
                    RelativePathBuf::from("repos/a").as_relative_path(),
                    ItemStatus::Succeeded,
                    Vec::new(),
                    Vec::new(),
                    None,
                    1,
                );
            }
            store.save(&exec).unwrap();
        }

        // Keep at most 2: removes 3 oldest, retains newest 2.
        let removed = store.gc(2, Duration::from_secs(3600)).unwrap();
        assert_eq!(removed, 3);
        assert_eq!(store.list_ids().unwrap().len(), 2);

        // Even with max_keep = 0, the newest execution is preserved because it has a pending item.
        let removed = store.gc(0, Duration::from_secs(3600)).unwrap();
        assert_eq!(removed, 1);
        assert_eq!(store.list_ids().unwrap(), vec!["20260114-000000-0004"]);
    }

    #[test]
    fn gc_old_changes_removes_stale_gz_only() {
        let dir = tempfile::tempdir().unwrap();
        let projects = dir.path().join("projects");
        fs::create_dir_all(&projects).unwrap();

        let old_file = projects.join("old.gz");
        let fresh_file = projects.join("fresh.gz");
        let other_file = projects.join("keep.txt");

        fs::write(&old_file, b"old").unwrap();
        fs::write(&fresh_file, b"fresh").unwrap();
        fs::write(&other_file, b"txt").unwrap();

        // Backdate old_file and other_file by 2 hours.
        let old_time = SystemTime::now() - Duration::from_secs(7200);
        fs::OpenOptions::new()
            .write(true)
            .open(&old_file)
            .unwrap()
            .set_modified(old_time)
            .unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&other_file)
            .unwrap()
            .set_modified(old_time)
            .unwrap();

        let removed = gc_old_changes(Some(dir.path()), Duration::from_secs(3600)).unwrap();
        assert_eq!(removed, 1);
        assert!(!old_file.exists());
        assert!(fresh_file.exists());
        assert!(other_file.exists());
    }
}
