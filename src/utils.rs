#![cfg_attr(not(test), deny(clippy::disallowed_methods, clippy::disallowed_types))]

use std::path::Path;

use terrarium::Filesystem;

use crate::error::{Context, Message, Result};
use crate::tilde::Tilde;

/// Move a path from one location to another.
pub(crate) fn move_paths(fs: &Filesystem, from: &Path, to: &Path) -> Result<()> {
    tracing::debug!("moving {} -> {}", from.tilde(), to.tilde());

    if fs.exists(to) {
        match fs.remove_file(to) {
            Ok(()) => {
                tracing::debug!("Removed existing file: {}", to.tilde());
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::debug!("File not found, nothing to remove: {}", to.tilde());
            }
            Err(e) => return Err(e).with_context(|| Message::Path(to.to_owned())),
        }
    }

    if let Err(e) = fs.rename(from, to) {
        return Err(e).with_context(|| Message::MovingPath {
            from: from.to_owned(),
            to: to.to_owned(),
        });
    }

    Ok(())
}

/// Split a string before the first occurrence of `pat`.
pub(crate) fn split_before<'a>(string: &'a str, pat: &str) -> Option<(&'a str, &'a str)> {
    string.split_at_checked(string.find(pat)?)
}

/// Split a string after the first occurrence of `pat`.
pub(crate) fn split_after<'a>(string: &'a str, pat: &str) -> Option<(&'a str, &'a str)> {
    string.split_at_checked(string.find(pat)?.checked_add(pat.len())?)
}
