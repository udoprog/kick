use std::path::{Path, PathBuf};

use fanfare::Scope;

use crate::config::Distribution;
use crate::error::{Context, Error, Message, Result};
use crate::process::Command;

#[derive(Debug)]
pub(crate) struct Wsl {
    pub(crate) path: PathBuf,
}

impl Wsl {
    #[inline]
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// Set up a WSL shell command.
    pub(crate) fn shell(&self, dir: impl AsRef<Path>, dist: Distribution) -> Command {
        let mut command = Command::new(&self.path);
        command.args(["--shell-type", "login"]);

        if dist != Distribution::Other {
            let dist = dist.to_string();
            command.args(["-d", &dist]);
        }

        command.current_dir(dir);
        command
    }

    /// List all WSL distributions.
    pub(crate) fn list(&self, scope: &Scope) -> Result<Vec<String>> {
        let output = Command::new(&self.path)
            .args(["--list", "--quiet"])
            .lookup()
            .output(scope)?;

        if !output.status.success() {
            return Err(Error::from(Message::CommandStatus(output.status)));
        }

        let string = decode_utf16(&output.stdout)?;
        Ok(string
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect())
    }
}

fn decode_utf16(bytes: &[u8]) -> Result<String> {
    let it = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&[a, b]| u16::from_ne_bytes([a, b]));

    let mut string = String::with_capacity(bytes.len() / 2);

    for c in char::decode_utf16(it) {
        string.push(c.context(Message::WslDecodeUtf16)?);
    }

    Ok(string)
}
