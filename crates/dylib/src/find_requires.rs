use std::borrow::Cow;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use bstr::ByteSlice;

use crate::error::{Context, Error, Message, Result};

const FIND_REQUIRES: &str = "/usr/lib/rpm/find-requires";

/// Return whether `/usr/lib/rpm/find-requires` is installed and executable.
#[allow(clippy::disallowed_methods, reason = "the program is started")]
pub fn detect() -> bool {
    let Ok(m) = fs::metadata(FIND_REQUIRES) else {
        return false;
    };

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        if m.permissions().mode() & 0o111 == 0 {
            tracing::warn!("Found {FIND_REQUIRES}, but it's not executable");
            return false;
        }
    }

    #[cfg(not(unix))]
    let _ = m;

    true
}

pub(crate) fn find(exe: impl AsRef<Path>) -> Result<Vec<String>> {
    let exe = exe.as_ref();

    let mut child = Command::new(FIND_REQUIRES)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context(Message::Spawning {
            program: FIND_REQUIRES,
        })?;

    if let Some(mut stdin) = child.stdin.take() {
        let executable = as_bytes(exe);
        stdin
            .write_all(executable.as_ref())
            .context(Message::WritingInput {
                program: FIND_REQUIRES,
            })?;
        stdin.write_all(b"\n").context(Message::WritingInput {
            program: FIND_REQUIRES,
        })?;
    }

    let output = child.wait_with_output().context(Message::Waiting {
        program: FIND_REQUIRES,
    })?;
    if !output.status.success() {
        return Err(Error::from(Message::CommandExited {
            program: FIND_REQUIRES,
            status: output.status,
        }));
    }

    let mut set = Vec::new();
    for line in output.stdout.split(|&b| b == b'\n') {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        set.push(
            String::from_utf8(line.to_vec()).context(Message::DecodingOutput {
                program: FIND_REQUIRES,
            })?,
        );
    }

    Ok(set)
}

#[cfg(unix)]
fn as_bytes(path: &Path) -> Cow<'_, [u8]> {
    use std::os::unix::ffi::OsStrExt;
    Cow::Borrowed(path.as_os_str().as_bytes())
}

#[cfg(not(unix))]
fn as_bytes(path: &Path) -> Cow<'_, [u8]> {
    Cow::Owned(path.as_os_str().to_string_lossy().into_owned().into_bytes())
}
