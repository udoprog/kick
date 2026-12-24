#![cfg_attr(not(test), deny(clippy::disallowed_methods, clippy::disallowed_types))]

use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use rand::distr::{Alphanumeric, SampleString};
#[cfg(unix)]
use terrarium::unix::{MetadataExt, OpenOptionsExt, PermissionsExt};
use terrarium::{File, Filesystem, OpenOptions, Permissions};

use crate::error::{Context, Error, Message, Result};

/// The mode of a file with secrets.
const MODE: u32 = 0o600;

/// How many random characters the names of temporary files end with.
pub(crate) const TEMP_RANDOM: usize = 6;

/// How many names are tried for a temporary file.
const TEMP_RETRIES: usize = 1 << 16;

#[must_use]
pub(crate) enum FileIssue {
    #[cfg_attr(not(unix), allow(dead_code))]
    Mode,
    Error(io::Error),
}

impl FileIssue {
    pub(crate) fn fix(&self, fs: &Filesystem, p: impl AsRef<Path>) -> Result<()> {
        let p = p.as_ref();

        match self {
            Self::Mode => {
                fs.metadata(p)
                    .with_context(|| Message::ReadingMetadata(p.to_owned()))?;

                #[cfg(unix)]
                fs.set_permissions(p, Permissions::from_mode(MODE))
                    .with_context(|| Message::SettingPermissions(p.to_owned()))?;
            }
            Self::Error(..) => {
                return Err(Error::from(Message::CantFixFileIssue));
            }
        }

        Ok(())
    }
}

impl fmt::Display for FileIssue {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FileIssue::Mode => write!(f, "Expected mode 0600"),
            FileIssue::Error(e) => e.fmt(f),
        }
    }
}

/// Test if the path is secure.
pub(crate) fn test_secure(fs: &Filesystem, path: impl AsRef<Path>) -> Vec<FileIssue> {
    let mut issues = Vec::new();

    match fs.metadata(path) {
        Ok(m) => {
            #[cfg(not(unix))]
            {
                _ = m;
            }

            #[cfg(unix)]
            if m.mode() & 0o777 != MODE {
                issues.push(FileIssue::Mode);
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => {
            issues.push(FileIssue::Error(e));
        }
    }

    issues
}

/// Replace the file at `path` with one which only its owner can access.
///
/// The file is created with its final mode and then renamed, so this works even
/// if the existing file can't be written. Symbolic links are followed.
pub(crate) fn write_secure(fs: &Filesystem, path: &Path, content: &[u8]) -> Result<()> {
    let path = match fs.canonicalize(path) {
        Ok(path) => path,
        Err(e) if e.kind() == io::ErrorKind::NotFound => path.to_owned(),
        Err(e) => return Err(e).with_context(|| Message::CanonicalizingPath(path.to_owned())),
    };

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));

    let mut file = TempFile::new(fs, parent, ".kick-", MODE)
        .with_context(|| Message::CreatingTempFile(parent.to_owned()))?;

    file.write_all(content)
        .with_context(|| Message::WritingFile(path.clone()))?;
    file.sync_all()
        .with_context(|| Message::SyncingFile(path.clone()))?;
    file.persist(&path)
        .map_err(|e| e.error)
        .with_context(|| Message::PersistingFile(path.clone()))?;
    Ok(())
}

/// A new file which is removed when this is dropped, unless it was moved to
/// where it belongs with [`TempFile::persist`].
pub(crate) struct TempFile<'a> {
    fs: &'a Filesystem,
    path: PathBuf,
    file: File,
    persisted: bool,
}

impl<'a> TempFile<'a> {
    /// Create a file in `dir` whose name is `prefix` followed by
    /// [`TEMP_RANDOM`] random letters and digits.
    ///
    /// On Unix it has `mode` less the umask from when it is created.
    pub(crate) fn new(
        fs: &'a Filesystem,
        dir: &Path,
        prefix: &str,
        #[cfg_attr(not(unix), allow(unused_variables))] mode: u32,
    ) -> io::Result<Self> {
        // NB: So that it is still found if the current directory changes.
        let dir = if dir.is_absolute() {
            dir.to_owned()
        } else {
            fs.current_dir()?.join(dir)
        };

        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);

        #[cfg(unix)]
        options.mode(mode);

        for _ in 0..TEMP_RETRIES {
            let random = Alphanumeric.sample_string(&mut rand::rng(), TEMP_RANDOM);
            let path = dir.join(format!("{prefix}{random}"));

            match fs.open_with(&path, &options) {
                Ok(file) => {
                    return Ok(Self {
                        fs,
                        path,
                        file,
                        persisted: false,
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(at_path(e, &path)),
            }
        }

        let error = io::Error::new(
            io::ErrorKind::AlreadyExists,
            "too many temporary files exist",
        );
        Err(at_path(error, &dir))
    }

    pub(crate) fn sync_all(&self) -> io::Result<()> {
        self.file.sync_all()
    }

    pub(crate) fn set_permissions(&self, permissions: Permissions) -> io::Result<()> {
        self.fs.set_permissions(&self.path, permissions)
    }

    /// Move the file to `path`, replacing a file which is there.
    pub(crate) fn persist(mut self, path: &Path) -> Result<(), PersistError> {
        self.fs
            .rename(&self.path, path)
            .map_err(|error| PersistError { error })?;
        self.persisted = true;
        Ok(())
    }
}

impl Write for TempFile<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file.write(buf).map_err(|e| at_path(e, &self.path))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush().map_err(|e| at_path(e, &self.path))
    }
}

impl Drop for TempFile<'_> {
    fn drop(&mut self) {
        if !self.persisted {
            _ = self.fs.remove_file(&self.path);
        }
    }
}

/// Make `path` absolute like [`std::path::absolute`], using the current directory
/// of `fs`. Symbolic links are not followed.
pub(crate) fn absolute(fs: &Filesystem, path: &Path) -> io::Result<PathBuf> {
    // NB: An empty path is not the current directory.
    if path.is_absolute() || path.as_os_str().is_empty() {
        return std::path::absolute(path);
    }

    std::path::absolute(fs.current_dir()?.join(path))
}

fn at_path(error: io::Error, path: &Path) -> io::Error {
    io::Error::new(error.kind(), format!("{error} at path {path:?}"))
}

/// A temporary file could not be moved to where it belongs.
#[derive(Debug)]
pub(crate) struct PersistError {
    pub(crate) error: io::Error,
}

impl fmt::Display for PersistError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "failed to persist temporary file: {}", self.error)
    }
}

impl std::error::Error for PersistError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::Path;

    use terrarium::{Filesystem, Memory};

    use super::{TEMP_RANDOM, TempFile, write_secure};

    #[cfg(unix)]
    fn mode(fs: &Filesystem, path: &Path) -> u32 {
        use terrarium::unix::MetadataExt;
        fs.metadata(path).unwrap().mode() & 0o777
    }

    #[cfg(unix)]
    #[test]
    fn fixes_mode() {
        use terrarium::Permissions;
        use terrarium::unix::PermissionsExt;

        use super::test_secure;

        let fs = Filesystem::from(Memory::new());
        let path = Path::new("/secret");
        assert!(test_secure(&fs, path).is_empty());

        write_secure(&fs, path, b"a").unwrap();
        assert!(test_secure(&fs, path).is_empty());

        fs.set_permissions(path, Permissions::from_mode(0o644))
            .unwrap();
        let issues = test_secure(&fs, path);
        assert_eq!(issues.len(), 1);

        for issue in issues {
            issue.fix(&fs, path).unwrap();
        }

        assert_eq!(mode(&fs, path), 0o600);
        assert!(test_secure(&fs, path).is_empty());
    }

    #[test]
    fn temporary_file_is_private_and_removed() {
        let fs = Filesystem::from(Memory::new());
        let dir = Path::new("/dir");
        fs.create_dir_all(dir).unwrap();

        let file = TempFile::new(&fs, dir, ".tmp-", 0o600).unwrap();
        let entry = fs.read_dir(dir).unwrap().next().unwrap().unwrap();

        // Before anything is written to it.
        #[cfg(unix)]
        assert_eq!(mode(&fs, &entry.path()), 0o600);

        let name = entry.file_name().into_string().unwrap();
        let random = name.strip_prefix(".tmp-").unwrap();
        assert_eq!(random.len(), TEMP_RANDOM);
        assert!(random.chars().all(|c| c.is_ascii_alphanumeric()));

        drop(file);
        assert_eq!(fs.read_dir(dir).unwrap().count(), 0);
    }

    #[test]
    fn temporary_file_needs_a_directory() {
        let fs = Filesystem::from(Memory::new());
        let error = TempFile::new(&fs, Path::new("/dir"), ".tmp-", 0o600)
            .err()
            .unwrap();

        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(error.to_string().contains(" at path "), "{error}");
    }

    /// The old file is not written to, which its other name shows.
    #[test]
    fn write_secure_replaces_the_file() {
        let fs = Filesystem::from(Memory::new());
        fs.write("/secret", "old").unwrap();
        fs.hard_link("/secret", "/other").unwrap();

        write_secure(&fs, Path::new("/secret"), b"new").unwrap();
        assert_eq!(fs.read("/secret").unwrap(), b"new");
        assert_eq!(fs.read("/other").unwrap(), b"old");

        #[cfg(unix)]
        assert_eq!(mode(&fs, Path::new("/secret")), 0o600);
    }

    #[test]
    fn write_secure_follows_symbolic_links() {
        let fs = Filesystem::from(Memory::new());
        fs.create_dir_all("/real").unwrap();
        fs.write("/real/secret", "old").unwrap();
        fs.symlink("/real/secret", "/link").unwrap();

        write_secure(&fs, Path::new("/link"), b"new").unwrap();
        assert!(fs.is_symlink("/link"));
        assert_eq!(fs.read("/real/secret").unwrap(), b"new");
        assert_eq!(fs.read_dir("/real").unwrap().count(), 1);
    }

    #[test]
    fn failing_to_write_leaves_the_old_file() {
        let mut failures = 0;

        for after in 0.. {
            let memory = Memory::new();
            memory.put("/dir/secret", b"old").unwrap();
            let _ = memory.fail(after, 1);

            let fs = Filesystem::from(memory.clone());
            let result = write_secure(&fs, Path::new("/dir/secret"), b"new");
            let failed = memory.fail(0, 0);

            assert_eq!(fs.read_dir("/dir").unwrap().count(), 1, "{after}");
            assert_eq!(result.is_err(), failed, "{after}");

            if !failed {
                assert_eq!(fs.read("/dir/secret").unwrap(), b"new");
                break;
            }

            assert_eq!(fs.read("/dir/secret").unwrap(), b"old", "{after}");
            failures += 1;
        }

        // Creating it, writing to it and moving it.
        assert!(failures >= 3, "{failures}");
    }
}
