//! An in-memory overlay over the filesystem which holds pending file writes.
//!
//! Reads made through the overlay see pending writes, and record the content
//! of a file the first time it is read so that a write derived from it can be
//! verified against the filesystem before it is saved.

#![cfg_attr(not(test), deny(clippy::disallowed_methods, clippy::disallowed_types))]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use musli::{Decode, Encode};
use terrarium::{DirBuilder, Filesystem};

use crate::error::{Context, Error, Message, Result};
use crate::fs::TempFile;
use crate::tilde::Tilde;

/// The recorded original content of a file, `None` if it did not exist.
type Original = Option<Vec<u8>>;

#[derive(Default)]
struct Entry {
    /// How the path is displayed.
    display: PathBuf,
    /// The content the file had when it was first read or written through the
    /// overlay.
    original: Original,
    /// Pending content to write.
    pending: Option<Vec<u8>>,
    /// Indexes of the changes which contributed to the pending content.
    changes: BTreeSet<usize>,
    /// If the original content was recorded with staged changes.
    expected: bool,
    /// The pending content the entry had when it was copied into a fork.
    forked: Option<Vec<u8>>,
}

type Files = BTreeMap<PathBuf, Entry>;

/// An in-memory filesystem overlay.
pub(crate) struct Overlay {
    fs: Filesystem,
    files: Arc<Mutex<Files>>,
    /// The files of the overlay this is a fork of.
    parent: Option<Arc<Mutex<Files>>>,
}

fn lock(files: &Mutex<Files>) -> MutexGuard<'_, Files> {
    files.lock().unwrap_or_else(|e| e.into_inner())
}

/// A file which is expected to have the given content before a pending write
/// to it is saved, as stored with staged changes.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub(crate) struct Expected {
    pub(crate) path: PathBuf,
    pub(crate) original: Option<Vec<u8>>,
}

/// A pending write to a file.
#[derive(Debug, Clone)]
pub(crate) struct PendingWrite {
    /// The absolute path to the file.
    pub(crate) path: PathBuf,
    /// How the path is displayed.
    pub(crate) display: PathBuf,
    /// The content the file is expected to have, `None` if it is expected to
    /// be missing.
    pub(crate) original: Original,
    /// The content to write.
    pub(crate) content: Vec<u8>,
    /// Indexes of changes which contributed to this write.
    pub(crate) changes: BTreeSet<usize>,
}

impl PendingWrite {
    /// Test if the write would leave the file as it is.
    pub(crate) fn is_unchanged(&self) -> bool {
        self.original.as_deref() == Some(self.content.as_slice())
    }
}

impl Overlay {
    /// Construct a new empty overlay over the given filesystem.
    pub(crate) fn new(fs: &Filesystem) -> Self {
        Self {
            fs: fs.clone(),
            files: Arc::default(),
            parent: None,
        }
    }

    /// Construct an overlay which sees the pending writes of this one, but
    /// whose own writes are only seen here once it is merged.
    pub(crate) fn fork(&self) -> Self {
        Self {
            fs: self.fs.clone(),
            files: Arc::default(),
            parent: Some(self.files.clone()),
        }
    }

    /// Add the writes made in a fork, with `offset` added to the indexes of
    /// the changes which contributed to them.
    ///
    /// Adds nothing if any of the files was written here after the fork first
    /// used it, since that write would be undone. Returns how those files are
    /// displayed.
    pub(crate) fn merge(&self, fork: Self, offset: usize) -> Result<(), Vec<PathBuf>> {
        let written = std::mem::take(&mut *fork.lock())
            .into_iter()
            .filter(|(_, e)| !e.changes.is_empty())
            .collect::<Vec<_>>();

        let mut files = self.lock();

        let conflicts = written
            .iter()
            .filter(|(path, e)| {
                let current = files.get(path).and_then(|e| e.pending.as_ref());
                current != e.forked.as_ref() && current != e.pending.as_ref()
            })
            .map(|(_, e)| e.display.clone())
            .collect::<Vec<_>>();

        if !conflicts.is_empty() {
            return Err(conflicts);
        }

        for (path, fork) in written {
            let entry = files.entry(path).or_insert_with(|| Entry {
                display: fork.display,
                original: fork.original,
                ..Entry::default()
            });

            entry.pending = fork.pending;
            entry
                .changes
                .extend(fork.changes.iter().map(|n| n.saturating_add(offset)));
        }

        Ok(())
    }

    fn lock(&self) -> MutexGuard<'_, Files> {
        lock(&self.files)
    }

    /// Copy the entry for `key` from the overlay this is a fork of, if any.
    fn inherit(&self, key: &Path) -> Option<Entry> {
        let files = lock(self.parent.as_ref()?);
        let entry = files.get(key)?;

        Some(Entry {
            display: entry.display.clone(),
            original: entry.original.clone(),
            pending: entry.pending.clone(),
            changes: BTreeSet::new(),
            expected: entry.expected,
            forked: entry.pending.clone(),
        })
    }

    /// Record the content a file is expected to have, as when loading staged
    /// changes. Reads through the overlay see this content instead of what is
    /// on disk, so that changes are derived from what they were staged
    /// against.
    pub(crate) fn expect(&self, expected: Expected) {
        let path = key(&self.fs, &expected.path);
        let display = display(&self.fs, &path);
        let mut files = self.lock();
        let entry = files.entry(path).or_default();
        entry.display = display;
        entry.original = expected.original;
        entry.pending = None;
        entry.changes.clear();
        entry.expected = true;
    }

    /// How every file with a pending write is displayed which was not
    /// recorded with [`Overlay::expect`].
    pub(crate) fn unexpected(&self) -> Vec<PathBuf> {
        let files = self.lock();

        files
            .values()
            .filter(|e| e.pending.is_some() && !e.expected)
            .map(|e| e.display.clone())
            .collect()
    }

    /// Read a file through the overlay, `None` if it does not exist.
    pub(crate) fn read(&self, path: &Path) -> io::Result<Option<Vec<u8>>> {
        let key = key(&self.fs, path);
        let mut files = self.lock();

        if let Some(entry) = files.get(&key) {
            return Ok(entry.pending.as_ref().or(entry.original.as_ref()).cloned());
        }

        if let Some(entry) = self.inherit(&key) {
            let content = entry.pending.as_ref().or(entry.original.as_ref()).cloned();
            files.insert(key, entry);
            return Ok(content);
        }

        let original = read_original(&self.fs, path)?;

        files.insert(
            key,
            Entry {
                display: path.to_owned(),
                original: original.clone(),
                ..Entry::default()
            },
        );

        Ok(original)
    }

    /// Read a file through the overlay as a string.
    pub(crate) fn read_to_string(&self, path: &Path) -> io::Result<Option<String>> {
        let Some(bytes) = self.read(path)? else {
            return Ok(None);
        };

        String::from_utf8(bytes)
            .map(Some)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    /// Test if the given path is a file as seen through the overlay.
    pub(crate) fn is_file(&self, path: &Path) -> bool {
        let key = key(&self.fs, path);
        let exists = |e: &Entry| e.pending.is_some() || e.original.is_some();

        if let Some(entry) = self.lock().get(&key) {
            return exists(entry);
        }

        match self.inherit(&key) {
            Some(entry) => exists(&entry),
            None => self.fs.is_file(path),
        }
    }

    /// Test if the given path has a pending write.
    pub(crate) fn is_pending(&self, path: &Path) -> bool {
        let key = key(&self.fs, path);

        if let Some(entry) = self.lock().get(&key) {
            return entry.pending.is_some();
        }

        self.inherit(&key).is_some_and(|e| e.pending.is_some())
    }

    /// Get the names of files which are pending to be written directly in
    /// the given directory.
    pub(crate) fn pending_in(&self, dir: &Path) -> Vec<PathBuf> {
        let dir = key(&self.fs, dir);

        let pending = |files: &Files| {
            files
                .iter()
                .filter(|(path, e)| e.pending.is_some() && path.parent() == Some(dir.as_path()))
                .flat_map(|(path, _)| Some(dir.join(path.file_name()?)))
                .collect::<BTreeSet<_>>()
        };

        let mut paths = pending(&self.lock());

        if let Some(parent) = &self.parent {
            paths.extend(pending(&lock(parent)));
        }

        paths.into_iter().collect()
    }

    /// Stage a write of the given content, contributed by the change with the
    /// given index.
    pub(crate) fn write(&self, path: &Path, content: Vec<u8>, change: usize) -> Result<()> {
        let key = key(&self.fs, path);
        let mut files = self.lock();

        let entry = match files.entry(key) {
            std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::btree_map::Entry::Vacant(e) => match self.inherit(e.key()) {
                Some(entry) => e.insert(entry),
                None => {
                    let original = read_original(&self.fs, path)
                        .with_context(|| Message::ReadingFile(path.to_owned()))?;

                    e.insert(Entry {
                        display: path.to_owned(),
                        original,
                        ..Entry::default()
                    })
                }
            },
        };

        entry.pending = Some(content);
        entry.changes.insert(change);
        Ok(())
    }

    /// Get every pending write.
    pub(crate) fn pending(&self) -> Vec<PendingWrite> {
        let files = self.lock();
        let mut writes = Vec::new();

        for (path, entry) in files.iter() {
            let Some(content) = &entry.pending else {
                continue;
            };

            writes.push(PendingWrite {
                path: path.clone(),
                display: entry.display.clone(),
                original: entry.original.clone(),
                content: content.clone(),
                changes: entry.changes.clone(),
            });
        }

        writes
    }

    /// Mark the given write as saved, so its content is the new original.
    pub(crate) fn saved(&self, path: &Path) {
        if let Some(entry) = self.lock().get_mut(&key(&self.fs, path)) {
            entry.original = entry.pending.take();
            entry.changes.clear();
        }
    }

    /// The expected original content of every file with a pending write, to be
    /// stored with staged changes.
    pub(crate) fn expected(&self) -> Vec<Expected> {
        let files = self.lock();

        files
            .iter()
            .filter(|(_, e)| e.pending.is_some())
            .map(|(path, e)| Expected {
                path: path.clone(),
                original: e.original.clone(),
            })
            .collect()
    }
}

/// A file whose content differs from what a pending write was derived from.
#[derive(Debug)]
pub(crate) struct Conflict {
    pub(crate) display: PathBuf,
    pub(crate) reason: &'static str,
}

impl fmt::Display for Conflict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.display.tilde(), self.reason)
    }
}

/// The outcome of [`commit`].
#[derive(Debug, Default)]
pub(crate) struct Commit {
    /// Paths which were written.
    pub(crate) written: Vec<PathBuf>,
    /// Files which were not written since they changed after their writes
    /// were staged.
    pub(crate) conflicts: Vec<Conflict>,
    /// Files which failed to be written.
    pub(crate) errors: Vec<(PathBuf, Error)>,
    /// Files which failed to be restored after another write failed.
    pub(crate) rollback_errors: Vec<(PathBuf, Error)>,
}

impl Commit {
    /// Test if every write was saved.
    pub(crate) fn is_complete(&self) -> bool {
        self.conflicts.is_empty() && self.errors.is_empty()
    }
}

/// Save the given writes.
///
/// Every file is first verified to still have the content its write was
/// derived from. Unless `partial` is set, nothing is written if any file
/// changed, and if writing one file fails the files already written are
/// restored. With `partial` set, every write which can be saved is saved.
pub(crate) fn commit(fs: &Filesystem, writes: &[PendingWrite], partial: bool) -> Commit {
    let mut commit = Commit::default();
    let mut ready = Vec::new();

    for w in writes {
        match verify(fs, w) {
            Ok(()) => ready.push(w),
            Err(conflict) => commit.conflicts.push(conflict),
        }
    }

    if !partial && !commit.conflicts.is_empty() {
        return commit;
    }

    let mut done = Vec::<(&PendingWrite, Vec<PathBuf>)>::new();

    for w in ready {
        if w.is_unchanged() {
            commit.written.push(w.path.clone());
            continue;
        }

        let created = match create_parents(fs, &w.path) {
            Ok(created) => created,
            Err(error) => {
                commit.errors.push((w.display.clone(), error));

                if !partial {
                    break;
                }

                continue;
            }
        };

        match write_atomic(fs, &w.path, &w.content)
            .with_context(|| Message::Path(w.display.clone()))
        {
            Ok(()) => {
                commit.written.push(w.path.clone());
                done.push((w, created));
            }
            Err(error) => {
                remove_dirs(fs, &created);
                commit.errors.push((w.display.clone(), error));

                if !partial {
                    break;
                }
            }
        }
    }

    if !partial && !commit.errors.is_empty() {
        commit.written.clear();

        for (w, created) in done.into_iter().rev() {
            let result = match &w.original {
                Some(original) => write_atomic(fs, &w.path, original),
                None => fs
                    .remove_file(&w.path)
                    .with_context(|| Message::RemovingFile(w.path.clone())),
            };

            match result {
                Ok(()) => remove_dirs(fs, &created),
                Err(error) => commit.rollback_errors.push((w.display.clone(), error)),
            }
        }
    }

    commit
}

/// Verify that the file still has the content the write was derived from.
fn verify(fs: &Filesystem, w: &PendingWrite) -> Result<(), Conflict> {
    let current = match read_original(fs, &w.path) {
        Ok(current) => current,
        Err(..) => {
            return Err(Conflict {
                display: w.display.clone(),
                reason: "could not be read to verify that it is unchanged",
            });
        }
    };

    match (&w.original, &current) {
        (None, None) => Ok(()),
        (Some(a), Some(b)) if a == b => Ok(()),
        (None, Some(..)) => Err(Conflict {
            display: w.display.clone(),
            reason: "was created after changes to it were staged",
        }),
        (Some(..), None) => Err(Conflict {
            display: w.display.clone(),
            reason: "was removed after changes to it were staged",
        }),
        (Some(..), Some(..)) => Err(Conflict {
            display: w.display.clone(),
            reason: "was modified after changes to it were staged",
        }),
    }
}

/// Create missing parent directories of the given path, returning the ones
/// created from the outermost one.
fn create_parents(fs: &Filesystem, path: &Path) -> Result<Vec<PathBuf>> {
    let mut missing = Vec::new();
    let mut current = path.parent();

    while let Some(dir) = current {
        if dir.as_os_str().is_empty() || fs.exists(dir) {
            break;
        }

        missing.push(dir.to_owned());
        current = dir.parent();
    }

    missing.reverse();

    let mut created = Vec::with_capacity(missing.len());

    for dir in missing {
        if let Err(error) = fs.create_dir_with(&dir, &DirBuilder::new()) {
            remove_dirs(fs, &created);
            return Err(error).with_context(|| Message::Path(dir));
        }

        created.push(dir);
    }

    Ok(created)
}

/// Remove directories created by [`create_parents`] if they are empty.
fn remove_dirs(fs: &Filesystem, created: &[PathBuf]) {
    for dir in created.iter().rev() {
        _ = fs.remove_dir(dir);
    }
}

/// Write a file by persisting a temporary file next to it, keeping the
/// permissions of an existing file and writing through symbolic links.
pub(crate) fn write_atomic(fs: &Filesystem, path: &Path, content: &[u8]) -> Result<()> {
    let path = match fs.canonicalize(path) {
        Ok(path) => path,
        Err(e) if e.kind() == io::ErrorKind::NotFound => path.to_owned(),
        Err(e) => return Err(e).with_context(|| Message::CanonicalizingPath(path.to_owned())),
    };

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));

    let permissions = match fs.metadata(&path) {
        Ok(m) => Some(m.permissions()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| Message::ReadingMetadata(path.clone())),
    };

    // An existing file might be private, so nobody else can read the new one
    // until it has the same permissions. A new file is like any other.
    let mode = if permissions.is_some() { 0o600 } else { 0o666 };

    let mut file = TempFile::new(fs, parent, ".kick-", mode)
        .with_context(|| Message::CreatingTempFile(parent.to_owned()))?;
    file.write_all(content)
        .with_context(|| Message::WritingFile(path.clone()))?;
    file.sync_all()
        .with_context(|| Message::SyncingFile(path.clone()))?;

    if let Some(permissions) = permissions {
        file.set_permissions(permissions)
            .with_context(|| Message::SettingPermissions(path.clone()))?;
    }

    file.persist(&path)
        .map_err(|e| e.error)
        .with_context(|| Message::PersistingFile(path.clone()))?;
    Ok(())
}

pub(crate) fn read_original(fs: &Filesystem, path: &Path) -> io::Result<Original> {
    match fs.read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// The key a path is stored under: absolute and lexically normalized, so
/// that it is the same however it was spelled and from wherever kick runs.
pub(crate) fn key(fs: &Filesystem, path: &Path) -> PathBuf {
    // NB: An empty path is not the current directory.
    let joined = (!path.is_absolute() && !path.as_os_str().is_empty())
        .then(|| fs.current_dir().ok())
        .flatten()
        .map(|current| current.join(path));

    let path = joined.as_deref().unwrap_or(path);
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
    let mut out = PathBuf::new();

    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(c);
                }
            }
            c => out.push(c),
        }
    }

    out
}

/// How to display a path stored under its key: relative to the current
/// directory when it is under it.
fn display(fs: &Filesystem, path: &Path) -> PathBuf {
    let Ok(current) = fs.current_dir() else {
        return path.to_owned();
    };

    match path.strip_prefix(&current) {
        Ok(rest) if !rest.as_os_str().is_empty() => rest.to_owned(),
        _ => path.to_owned(),
    }
}

#[cfg(test)]
mod tests;
