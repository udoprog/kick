//! The directories of sessions, and removing those which were left behind.
//!
//! These have scripts with secrets filled in. A session removes its directory at
//! the end, but not if kick is killed. So it has a lock on a file in there for
//! as long as it runs, which the system releases however kick ends, and the next
//! run removes every directory whose lock is free.
//!
//! This is safe for any number of runs at the same time, since a directory is
//! only ever used by the session which made it:
//!
//! * A lock file is locked before it has its name, so one which is free has been
//!   left behind and is never locked by a session again.
//! * A directory without a lock file is one which is being set up or removed, or
//!   is from a version of kick without locks. It is left alone until nothing has
//!   changed in it for [`MAX_AGE`].

#![allow(
    clippy::disallowed_methods,
    reason = "the programs of a session use its directory"
)]

use std::fs::{self, File, TryLockError};
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime};

use crate::ctxt::Ctxt;
use crate::error::{Context, Message, Result};
use crate::tilde::Tilde;

use super::host::{Host, System, create_file, make_dir};

/// The directory in the cache which has those of the sessions.
pub(super) const SESSIONS_DIR: &str = "sessions";

/// The file which is locked for as long as a session runs.
const LOCK: &str = ".kick.lock";

/// The name of [`LOCK`] until it is locked.
const NEW_LOCK: &str = ".kick.lock.new";

/// The file which tells that a directory was asked to be kept.
const KEEP: &str = ".kick.keep";

/// How long a directory without a lock file is left alone.
const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Keeps other runs from removing a directory for as long as it isn't dropped.
#[derive(Default)]
pub(super) struct Claim {
    lock: Option<File>,
}

impl Drop for Claim {
    fn drop(&mut self) {
        // NB: A program which is being started on another thread has the file
        // open until it runs, so closing it wouldn't release the lock yet.
        if let Some(lock) = &self.lock
            && let Err(error) = lock.unlock()
        {
            tracing::warn!("Failed to unlock the directory of a session: {error}");
        }
    }
}

/// Make the directory of a session, which no other run removes while it is
/// claimed, or ever if it is to be kept.
pub(super) fn claim(dir: &Path, keep: bool) -> Result<Claim> {
    make_dir(dir)?;

    if keep {
        let path = dir.join(KEEP);
        create_file(&path).with_context(|| Message::CreatingFile(path))?;
        return Ok(Claim::default());
    }

    let new = dir.join(NEW_LOCK);
    let lock = create_file(&new).with_context(|| Message::OpeningLockFile(new.clone()))?;

    // NB: Some file systems have no locks, where the age has to do.
    if let Err(error) = lock.lock() {
        tracing::warn!(
            "Another run might remove {} if a step takes more than a day, since it can't be locked: {error}",
            dir.tilde()
        );
        return Ok(Claim::default());
    }

    let path = dir.join(LOCK);

    fs::rename(&new, &path).with_context(|| Message::RenamingPath {
        from: new.clone(),
        to: path.clone(),
    })?;

    Ok(Claim { lock: Some(lock) })
}

/// Remove the directories of sessions which ended without doing so, such as
/// when kick was killed.
pub(crate) fn remove_abandoned(cx: &Ctxt<'_>) {
    if let Some(cache) = cx.paths.cache {
        sweep(&cache.join(SESSIONS_DIR), SystemTime::now());
    }
}

/// Remove every abandoned directory in `sessions`, warning about those which
/// can't be.
fn sweep(sessions: &Path, now: SystemTime) {
    let warn = |path: &Path, error: &io::Error| {
        if error.kind() != io::ErrorKind::NotFound {
            tracing::warn!(
                "Failed to look for what killed runs left in {}: {error}",
                path.tilde()
            );
        }
    };

    let entries = match fs::read_dir(sessions) {
        Ok(entries) => entries,
        Err(error) => return warn(sessions, &error),
    };

    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                warn(sessions, &error);
                continue;
            }
        };

        let is_session = entry.file_name().to_str().is_some_and(is_id)
            && entry.file_type().is_ok_and(|ty| ty.is_dir());

        if !is_session {
            continue;
        }

        let path = entry.path();

        match abandoned(&path, now) {
            // NB: The claim is held meanwhile, so that only one run removes it.
            Ok(Some(_claim)) => {
                if let Err(error) = System.remove(&path) {
                    tracing::warn!("{}", error.display_chain());
                }
            }
            Ok(None) => {}
            Err(error) => warn(&path, &error),
        }
    }
}

/// Whether this is the name of the directory of a session.
fn is_id(name: &str) -> bool {
    name.len() == 16 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Claim a directory if no session uses it.
fn abandoned(dir: &Path, now: SystemTime) -> io::Result<Option<Claim>> {
    if dir.join(KEEP).try_exists()? {
        return Ok(None);
    }

    // NB: Writable, which some network file systems insist on for a lock.
    let lock = match File::options().write(true).open(dir.join(LOCK)) {
        Ok(lock) => lock,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(is_old(dir, now)?.then(Claim::default));
        }
        Err(error) => return Err(error),
    };

    match lock.try_lock() {
        Ok(()) => Ok(Some(Claim { lock: Some(lock) })),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

/// Whether nothing directly in a directory has changed for [`MAX_AGE`].
///
/// The files which steps write to are emptied before each of them, which doesn't
/// change the directory itself.
fn is_old(dir: &Path, now: SystemTime) -> io::Result<bool> {
    let mut changed = fs::metadata(dir)?.modified()?;

    for entry in fs::read_dir(dir)? {
        changed = changed.max(entry?.metadata()?.modified()?);
    }

    Ok(now.duration_since(changed).is_ok_and(|age| age > MAX_AGE))
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime};

    use tempfile::TempDir;

    use super::{Claim, KEEP, LOCK, MAX_AGE, NEW_LOCK, abandoned, claim, sweep};

    const ID: &str = "0123456789abcdef";

    /// The directories of sessions, where one of them has a script.
    fn sessions() -> (TempDir, PathBuf) {
        let sessions = tempfile::tempdir().unwrap();
        let dir = sessions.path().join(ID);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("kick-0.bash"), "echo hunter2").unwrap();
        (sessions, dir)
    }

    fn later() -> SystemTime {
        SystemTime::now() + MAX_AGE + Duration::from_secs(60)
    }

    #[test]
    fn directory_is_removed_once_its_session_is_gone() {
        let (sessions, dir) = sessions();

        let claimed = claim(&dir, false).unwrap();
        assert!(dir.join(LOCK).exists());
        assert!(!dir.join(NEW_LOCK).exists());

        // However long it has been running.
        sweep(sessions.path(), later());
        assert!(dir.join("kick-0.bash").exists());

        // The system releases the lock of a process which is killed.
        drop(claimed);
        sweep(sessions.path(), SystemTime::now());
        assert!(!dir.exists());
        assert!(sessions.path().exists());
    }

    #[test]
    fn directory_which_is_kept_is_never_removed() {
        let (sessions, dir) = sessions();
        drop(claim(&dir, true).unwrap());
        assert!(dir.join(KEEP).exists());

        sweep(sessions.path(), later());
        assert!(dir.join("kick-0.bash").exists());
    }

    #[test]
    fn directory_without_a_lock_is_removed_once_it_is_old() {
        let (sessions, dir) = sessions();

        sweep(sessions.path(), SystemTime::now());
        assert!(dir.exists());

        // A session which is about to have its lock.
        File::create(dir.join(NEW_LOCK)).unwrap();
        sweep(sessions.path(), SystemTime::now());
        assert!(dir.exists());

        sweep(sessions.path(), later());
        assert!(!dir.exists());
    }

    #[test]
    fn directory_is_as_old_as_the_latest_change_in_it() {
        let (sessions, dir) = sessions();
        let now = later();

        let script = File::options().write(true).open(dir.join("kick-0.bash"));
        script.unwrap().set_modified(now).unwrap();

        sweep(sessions.path(), now);
        assert!(dir.exists());
    }

    #[test]
    fn directory_is_only_removed_by_one_run() {
        let (sessions, dir) = sessions();
        drop(claim(&dir, false).unwrap());

        let now = SystemTime::now();
        let claimed: Claim = abandoned(&dir, now).unwrap().unwrap();
        assert!(abandoned(&dir, now).unwrap().is_none());

        sweep(sessions.path(), now);
        assert!(dir.exists());

        drop(claimed);
        sweep(sessions.path(), now);
        assert!(!dir.exists());
    }

    #[test]
    fn lock_is_released_while_its_file_is_still_open_elsewhere() {
        let (_sessions, dir) = sessions();
        let claimed = claim(&dir, false).unwrap();

        // As a program which is being started has it for a moment.
        let _copy = claimed.lock.as_ref().unwrap().try_clone().unwrap();

        drop(claimed);
        assert!(abandoned(&dir, SystemTime::now()).unwrap().is_some());
    }

    #[test]
    fn runs_which_start_and_sweep_at_once_leave_each_other_alone() {
        let sessions = tempfile::tempdir().unwrap();
        let sessions = sessions.path();

        std::thread::scope(|s| {
            for thread in 0..4u64 {
                s.spawn(move || {
                    for n in 0..50 {
                        let dir = sessions.join(format!("{:016x}", (thread << 32) | n));
                        let claimed = claim(&dir, false).unwrap();
                        fs::write(dir.join("kick-0.bash"), "echo").unwrap();

                        sweep(sessions, SystemTime::now());
                        assert!(dir.join("kick-0.bash").exists());

                        // Every other one ends by itself, and the rest are killed.
                        if n % 2 == 0 {
                            fs::remove_dir_all(&dir).unwrap();
                        }

                        drop(claimed);
                    }
                });
            }
        });

        sweep(sessions, SystemTime::now());
        assert_eq!(fs::read_dir(sessions).unwrap().count(), 0);
    }

    #[test]
    fn what_is_not_a_session_is_left_alone() {
        let sessions = tempfile::tempdir().unwrap();
        let others = ["0123456789ABCDEF", "0123", "mine"].map(|name| sessions.path().join(name));

        for other in &others {
            fs::create_dir(other).unwrap();
        }

        let file = sessions.path().join(ID);
        fs::write(&file, "").unwrap();

        sweep(sessions.path(), later());
        assert!(others.iter().all(|other| other.exists()));
        assert!(file.exists());

        // There might not have been any session yet.
        sweep(&sessions.path().join("missing"), later());
    }
}
