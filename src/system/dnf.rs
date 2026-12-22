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
        let mut dnf = Command::new(&self.path);
        dnf.args(["list", "--installed"]).lookup();
        dnf.stdout(Stdio::piped());

        parse_installed(&dnf.output(scope)?.stdout)
    }
}

/// Parse the names out of `dnf list --installed`, which are followed by an
/// architecture and may have dots of their own.
fn parse_installed(output: &[u8]) -> Result<Vec<String>> {
    let mut out = Vec::new();

    for line in output.byte_lines().skip(1) {
        let line = line.context(Message::DnfReadOutput)?;

        if line.is_empty() {
            continue;
        }

        let mut it = line.split_str(" ");
        let name = it.next().context(Message::DnfExpectedPackageName)?;

        let (name, _) = name
            .rsplit_once_str(".")
            .context(Message::DnfIllegalPackageName)?;

        out.push(String::from_utf8(name.to_vec()).context(Message::DnfDecodeOutput)?);
    }

    Ok(out)
}

#[test]
fn installed_names() {
    let output = b"Installed packages\n\
        aspnetcore-runtime-10.0.x86_64 10.0.1-1.fc45 updates\n\
        cairomm1.16.x86_64             1.18.0-15.fc45 fedora\n\
        \n\
        gcc.x86_64                     16.0.1-1.fc45 updates\n\
        tzdata.noarch                  2026a-1.fc45  updates\n";

    assert_eq!(
        parse_installed(output).unwrap(),
        ["aspnetcore-runtime-10.0", "cairomm1.16", "gcc", "tzdata"]
    );
    assert!(parse_installed(b"Installed packages\ngcc 1.0 updates\n").is_err());
}
