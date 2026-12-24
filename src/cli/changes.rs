use std::collections::HashSet;
use std::io::Write;
use std::path::PathBuf;

use crate::error::{Context, Message, Result};
use clap::Parser;

use crate::changes::{Change, ChangesFile};
use crate::ctxt::Ctxt;
use crate::overlay;
use crate::tilde::Tilde;

#[derive(Default, Debug, Clone, Parser)]
pub(crate) struct Opts {
    /// List affected files instead of showing diffs.
    #[arg(long, conflicts_with = "repos")]
    pub(crate) files: bool,
    /// List affected repositories instead of showing diffs.
    #[arg(long, conflicts_with = "files")]
    pub(crate) repos: bool,
    /// Allow staged publishes from more than one repo to be applied with
    /// --save, by giving the phrase which is asked for without this option,
    /// like `publish-3-repos`.
    #[arg(long, value_name = "WHAT")]
    pub(crate) allow_dangerous: Option<String>,
}

impl Opts {
    /// Returns whether this invocation only lists affected files or repos.
    #[inline]
    pub(crate) fn is_listing(&self) -> bool {
        self.files || self.repos
    }
}

pub(crate) fn entry(cx: &Ctxt<'_>, changes: &ChangesFile) -> Result<()> {
    let Some(staged) = changes.load()? else {
        return Ok(());
    };

    for expected in staged.expected {
        cx.overlay.expect(expected);
    }

    for change in staged.changes {
        let what = change.change.to_string();
        cx.stage(change)
            .with_context(|| Message::StagingChange { what })?;
    }

    // NB: Every file the changes write was recorded when they were staged, a
    // file which was not means that they are being written somewhere else
    // than where they were computed, such as into the main checkout of a git
    // worktree they were staged in by an older version of kick.
    let unexpected = cx.overlay.unexpected();

    if staged.verified && !unexpected.is_empty() {
        let files = unexpected
            .iter()
            .map(|p| p.tilde().to_string())
            .collect::<Vec<_>>()
            .join(", ");

        return Err(Message::ChangesUnexpectedFiles {
            path: changes.path.clone(),
            files,
        }
        .into());
    }

    Ok(())
}

/// Write the list of files affected by staged changes, one per line.
pub(crate) fn list_files<W>(o: &mut W, cx: &Ctxt<'_>) -> Result<()>
where
    W: ?Sized + Write,
{
    for write in cx.overlay.pending() {
        if !write.is_unchanged() {
            writeln!(o, "{}", write.display.tilde()).context(Message::WritingOutput)?;
        }
    }

    Ok(())
}

/// Write the list of repositories affected by staged changes, one per line.
pub(crate) fn list_repos<W>(o: &mut W, cx: &Ctxt<'_>) -> Result<()>
where
    W: ?Sized + Write,
{
    let mut affected_paths: Vec<PathBuf> = cx
        .overlay
        .pending()
        .into_iter()
        .filter(|w| !w.is_unchanged())
        .map(|w| w.path)
        .collect();

    for change in cx.changes().iter() {
        if change.written {
            continue;
        }

        match &change.change {
            Change::ReleaseCommit { path, .. } => {
                affected_paths.push(overlay::key(cx.fs, &cx.to_path(path)));
            }
            Change::Publish { manifest_dir, .. } => {
                affected_paths.push(overlay::key(cx.fs, &cx.to_path(manifest_dir)));
            }
            _ => {}
        }
    }

    if affected_paths.is_empty() {
        return Ok(());
    }

    let repo_dirs: Vec<(usize, PathBuf)> = cx
        .repos()
        .enumerate()
        .map(|(idx, repo)| (idx, overlay::key(cx.fs, &cx.to_path(repo.path()))))
        .collect();

    let mut matched = HashSet::new();

    for path in &affected_paths {
        let best = repo_dirs
            .iter()
            .filter(|(_, dir)| path.starts_with(dir))
            .max_by_key(|(_, dir)| dir.components().count());

        if let Some((idx, _)) = best {
            matched.insert(*idx);
        }
    }

    for (idx, repo) in cx.repos().enumerate() {
        if !matched.contains(&idx) {
            continue;
        }

        let display = cx.display(repo.path()).to_string();
        if display.is_empty() {
            writeln!(o, ".").context(Message::WritingOutput)?;
        } else {
            writeln!(o, "{display}").context(Message::WritingOutput)?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::Opts;

    #[test]
    fn parse_changes_opts() {
        let default = Opts::try_parse_from(["changes"]).unwrap();
        assert!(!default.is_listing());

        let files = Opts::try_parse_from(["changes", "--files"]).unwrap();
        assert!(files.files);
        assert!(!files.repos);
        assert!(files.is_listing());

        let repos = Opts::try_parse_from(["changes", "--repos"]).unwrap();
        assert!(!repos.files);
        assert!(repos.repos);
        assert!(repos.is_listing());

        assert!(Opts::try_parse_from(["changes", "--files", "--repos"]).is_err());
    }
}
