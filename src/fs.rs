use std::fmt;
use std::fs;
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use crate::error::{Context, Error, Message, Result};

/// The mode of a file with secrets.
#[cfg(unix)]
const MODE: u32 = 0o600;

#[must_use]
pub(crate) enum FileIssue {
    #[cfg_attr(not(unix), allow(dead_code))]
    Mode,
    Error(io::Error),
}

impl FileIssue {
    pub(crate) fn fix(&self, p: impl AsRef<Path>) -> Result<()> {
        let p = p.as_ref();

        match self {
            Self::Mode => {
                let m = fs::metadata(p).with_context(|| Message::ReadingMetadata(p.to_owned()))?;

                #[cfg(not(unix))]
                {
                    _ = m;
                }

                #[cfg(unix)]
                {
                    let mut perm = m.permissions();
                    perm.set_mode(MODE);
                    fs::set_permissions(p, perm)
                        .with_context(|| Message::SettingPermissions(p.to_owned()))?;
                }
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
pub(crate) fn test_secure(path: impl AsRef<Path>) -> Vec<FileIssue> {
    let mut issues = Vec::new();

    match fs::metadata(path) {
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
pub(crate) fn write_secure(path: &Path, content: &[u8]) -> Result<()> {
    let path = match fs::canonicalize(path) {
        Ok(path) => path,
        Err(e) if e.kind() == io::ErrorKind::NotFound => path.to_owned(),
        Err(e) => return Err(e).with_context(|| Message::CanonicalizingPath(path.to_owned())),
    };

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));

    let mut builder = tempfile::Builder::new();
    builder.prefix(".kick-");

    #[cfg(unix)]
    builder.permissions(fs::Permissions::from_mode(MODE));

    let mut file = builder
        .tempfile_in(parent)
        .with_context(|| Message::CreatingTempFile(parent.to_owned()))?;

    file.write_all(content)
        .with_context(|| Message::WritingFile(path.clone()))?;
    file.as_file()
        .sync_all()
        .with_context(|| Message::SyncingFile(path.clone()))?;
    file.persist(&path)
        .map_err(|e| e.error)
        .with_context(|| Message::PersistingFile(path.clone()))?;
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt;

    use super::{test_secure, write_secure};

    #[test]
    fn fixes_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret");
        assert!(test_secure(&path).is_empty());

        write_secure(&path, b"a").unwrap();
        assert!(test_secure(&path).is_empty());

        fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
        let issues = test_secure(&path);
        assert_eq!(issues.len(), 1);

        for issue in issues {
            issue.fix(&path).unwrap();
        }

        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(test_secure(&path).is_empty());
    }
}
