use std::fmt;

use relative_path::RelativePathBuf;

use crate::error::{Context, Message, Result};
use crate::rstr::{RStr, RString};

/// The name of an action taken apart, such as `actions/cache/restore@v4`.
#[derive(Clone, Copy)]
pub(super) struct Uses<'a> {
    pub(super) owner: &'a RStr,
    pub(super) repo: &'a RStr,
    /// The directory of the action, unless it is the root of the repo.
    path: Option<&'a RStr>,
    pub(super) version: &'a RStr,
}

impl<'a> Uses<'a> {
    pub(super) fn parse(uses: &'a RStr) -> Result<Self> {
        Self::split(uses).context(Message::ExpectedActionFormat)
    }

    fn split(uses: &'a RStr) -> Option<Self> {
        let (name, version) = uses.split_once('@')?;
        let (owner, rest) = name.split_once('/')?;

        let (repo, path) = match rest.split_once('/') {
            Some((repo, path)) => (repo, Some(path)),
            None => (rest, None),
        };

        // NB: These become directories in the cache, which they are not to
        // lead out of.
        let is_valid = |name: &str| !matches!(name, "" | "." | "..") && !name.contains('\\');

        let is_valid = !version.is_empty() && name.to_exposed().split('/').all(is_valid);

        is_valid.then_some(Self {
            owner,
            repo,
            path,
            version,
        })
    }

    /// Test if the action is in a directory of its repo rather than its root.
    pub(super) fn is_in_directory(&self) -> bool {
        self.path.is_some()
    }

    /// The repo of the action, like `owner/repo`.
    pub(super) fn repository(&self) -> RString {
        let mut repository = self.owner.to_owned();
        repository.push('/');
        repository.push_rstr(self.repo);
        repository
    }

    pub(super) fn to_action(self) -> ActionName {
        let owned = |s: &RStr| s.to_exposed().into_owned();

        ActionName {
            owner: owned(self.owner),
            repo: owned(self.repo),
            path: self.path.map(owned).unwrap_or_default().into(),
            version: owned(self.version),
        }
    }
}

/// The name of an action to fetch, which is shown as it was written.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct ActionName {
    pub(super) owner: String,
    pub(super) repo: String,
    /// The directory of the action, which is empty for the root of the repo.
    pub(super) path: RelativePathBuf,
    pub(super) version: String,
}

impl fmt::Display for ActionName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.owner, self.repo)?;

        if !self.path.as_str().is_empty() {
            write!(f, "/{}", self.path)?;
        }

        write!(f, "@{}", self.version)
    }
}

#[cfg(test)]
mod tests {
    use super::Uses;
    use crate::rstr::RStr;

    #[test]
    fn name_is_taken_apart() {
        for (name, repository, path) in [
            ("actions/cache@v4", "actions/cache", ""),
            ("actions/cache/restore@v4", "actions/cache", "restore"),
            ("me/repo/a/b@feature/c", "me/repo", "a/b"),
        ] {
            let uses = Uses::parse(RStr::new(name)).unwrap();
            assert!(uses.repository().str_eq(repository), "{name}");

            let action = uses.to_action();
            assert_eq!(action.path, path);
            assert_eq!(action.to_string(), name);
        }
    }

    #[test]
    fn other_names_are_refused() {
        for name in [
            "actions",
            "actions/cache",
            "cache@v4",
            "actions/cache@",
            "actions/cache/@v4",
            "actions//restore@v4",
            "actions/../../cache@v4",
            r"actions/..\cache@v4",
            "./path",
            "./path@v4",
            "docker://alpine:3",
            "docker://alpine@sha256:0",
        ] {
            assert!(Uses::parse(RStr::new(name)).is_err(), "{name}");
        }
    }
}
