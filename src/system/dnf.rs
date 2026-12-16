use std::path::PathBuf;
use std::process::Stdio;

use bstr::ByteSlice;
use bstr::io::BufReadExt;
use fanfare::Scope;

use crate::error::{Context, Message, Result};
use crate::process::Command;

#[derive(Debug)]
pub(crate) struct Dnf {
    pub(crate) path: PathBuf,
}

impl Dnf {
    #[inline]
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// Set up a command.
    pub(crate) fn list_installed(&self, scope: &Scope) -> Result<Vec<String>> {
        let mut out = Vec::new();

        let mut dnf = Command::new(&self.path);
        dnf.args(["list", "--installed"]).lookup();
        dnf.stdout(Stdio::piped());

        let output = dnf.output(scope)?.stdout;

        for line in output.byte_lines().skip(1) {
            let mut line = line.context(Message::DnfReadOutput)?;

            if line.is_empty() {
                continue;
            }

            let mut it = line.split_str(" ");
            let name = it.next().context(Message::DnfExpectedPackageName)?;

            let (name, _) = name
                .split_once_str(".")
                .context(Message::DnfIllegalPackageName)?;

            line.resize(name.len(), b' ');
            out.push(String::from_utf8(line).context(Message::DnfDecodeOutput)?);
        }

        Ok(out)
    }
}
