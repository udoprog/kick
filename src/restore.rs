#![cfg_attr(not(test), deny(clippy::disallowed_methods, clippy::disallowed_types))]

use std::io;
use std::path::{Path, PathBuf};

use terrarium::Filesystem;

use crate::error::{Context, Error, Message, Result};
use crate::tilde::Tilde;
use crate::utils::move_paths;

struct Entry {
    from: PathBuf,
    to: PathBuf,
    /// What kick wrote to `to`, which it must still have to be replaced.
    written: Option<Vec<u8>>,
}

/// Files moved out of the way, which are moved back when restored or
/// dropped.
pub(crate) struct Restore {
    fs: Filesystem,
    paths: Vec<Entry>,
}

impl Restore {
    pub(crate) fn new(fs: &Filesystem) -> Self {
        Self {
            fs: fs.clone(),
            paths: Vec::new(),
        }
    }

    /// Move `from` back to `to`, replacing whatever is at `to`.
    pub(crate) fn insert(&mut self, from: impl AsRef<Path>, to: impl AsRef<Path>) {
        self.paths.push(Entry {
            from: from.as_ref().to_owned(),
            to: to.as_ref().to_owned(),
            written: None,
        });
    }

    /// Move `from` back to `to`, unless `to` no longer has the content kick
    /// temporarily wrote to it, see [`restore_written`].
    pub(crate) fn insert_written(
        &mut self,
        from: impl AsRef<Path>,
        to: impl AsRef<Path>,
        written: Vec<u8>,
    ) {
        self.paths.push(Entry {
            from: from.as_ref().to_owned(),
            to: to.as_ref().to_owned(),
            written: Some(written),
        });
    }

    /// Restore every file, returning the first error after trying all of
    /// them.
    pub(crate) fn restore(&mut self) -> Result<()> {
        let mut first = None;

        for e in self.paths.drain(..) {
            let result = match &e.written {
                Some(written) => restore_written(&self.fs, &e.from, &e.to, written),
                None => move_paths(&self.fs, &e.from, &e.to),
            };

            if let Err(error) = result {
                tracing::error!(
                    "Failed to restore {}: {}",
                    e.to.tilde(),
                    error.display_chain()
                );
                first.get_or_insert(error);
            }
        }

        match first {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

impl Drop for Restore {
    #[inline]
    fn drop(&mut self) {
        _ = self.restore();
    }
}

/// Move the original file kept at `kept` back to `path`, which kick
/// temporarily replaced with `written`.
///
/// If `path` no longer has the written content, something else changed it in
/// the meantime. It is then left as it is, the original is left at `kept`,
/// and an error naming both is returned.
pub(crate) fn restore_written(
    fs: &Filesystem,
    kept: &Path,
    path: &Path,
    written: &[u8],
) -> Result<()> {
    match fs.read(path) {
        Ok(current) if current != written => {
            return Err(Error::from(Message::RestoreFileChanged {
                path: path.to_owned(),
                kept: kept.to_owned(),
            }));
        }
        Ok(..) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| Message::Path(path.to_owned())),
    }

    move_paths(fs, kept, path)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use terrarium::{Filesystem, Memory};

    use super::{Restore, restore_written};

    const PATH: &str = "/Cargo.toml";
    const KEPT: &str = "/Cargo.toml.original";

    fn with_files(files: &[(&str, &str)]) -> (Memory, Filesystem) {
        let memory = Memory::new();

        for (path, content) in files {
            memory.put(path, content.as_bytes()).unwrap();
        }

        let fs = Filesystem::from(memory.clone());
        (memory, fs)
    }

    #[test]
    fn restores_unchanged() {
        let (_, fs) = with_files(&[(KEPT, "original"), (PATH, "written")]);

        restore_written(&fs, Path::new(KEPT), Path::new(PATH), b"written").unwrap();
        assert_eq!(fs.read_to_string(PATH).unwrap(), "original");
        assert!(!fs.exists(KEPT));
    }

    #[test]
    fn keeps_changed() {
        let (_, fs) = with_files(&[(KEPT, "original"), (PATH, "edited")]);

        let mut restore = Restore::new(&fs);
        restore.insert_written(KEPT, PATH, b"written".to_vec());
        let error = restore.restore().unwrap_err().to_string();

        assert!(error.contains(PATH), "{error}");
        assert!(error.contains(KEPT), "{error}");
        assert_eq!(fs.read_to_string(PATH).unwrap(), "edited");
        assert_eq!(fs.read_to_string(KEPT).unwrap(), "original");
    }

    #[test]
    fn restores_unverified_and_on_drop() {
        let (_, fs) = with_files(&[(KEPT, "original"), (PATH, "generated")]);

        {
            let mut restore = Restore::new(&fs);
            restore.insert(KEPT, PATH);
        }

        assert_eq!(fs.read_to_string(PATH).unwrap(), "original");
        assert!(!fs.exists(KEPT));
    }

    /// The original is never lost, and the other files are still restored.
    #[test]
    fn failing_to_restore_keeps_the_original() {
        const LOCK: &str = "/Cargo.lock";
        const LOCK_KEPT: &str = "/Cargo.lock.original";

        let mut failures = 0;

        for after in 0.. {
            let (memory, fs) = with_files(&[
                (KEPT, "original"),
                (PATH, "written"),
                (LOCK_KEPT, "lock"),
                (LOCK, "generated"),
            ]);

            let mut restore = Restore::new(&fs);
            restore.insert_written(KEPT, PATH, b"written".to_vec());
            restore.insert(LOCK_KEPT, LOCK);

            let _ = memory.fail(after, 1);
            let result = restore.restore();
            let failed = memory.fail(0, 0);
            assert_eq!(result.is_err(), failed, "{after}");

            let mut kept = 0;

            for (from, to, original) in [(KEPT, PATH, "original"), (LOCK_KEPT, LOCK, "lock")] {
                if fs.exists(from) {
                    assert_eq!(fs.read_to_string(from).unwrap(), original, "{after}");
                    kept += 1;
                } else {
                    assert_eq!(fs.read_to_string(to).unwrap(), original, "{after}");
                }
            }

            assert_eq!(kept, usize::from(failed), "{after}");

            if !failed {
                break;
            }

            failures += 1;
        }

        // Removing what is in the way and moving the original, for both files.
        assert_eq!(failures, 4);
    }
}
