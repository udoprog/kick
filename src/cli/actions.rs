use std::io::{self, Write};

use clap::{Parser, Subcommand};

use crate::actions::latest;
use crate::cli::WithRepos;
use crate::error::{Context, Message, Result};

#[derive(Debug, Parser)]
pub(crate) struct Opts {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Look up the latest versions of the actions used by the workflows of
    /// each repo, through the cache.
    ///
    /// Prints the latest major (`vN`) and semver version of each action.
    /// Cached versions are looked up again once they are more than a day old.
    Latest(LatestOpts),
}

#[derive(Debug, Parser)]
struct LatestOpts {
    /// Look up every action again, however recently it was cached.
    #[arg(long)]
    refresh: bool,
}

pub(crate) fn entry(with_repos: &mut WithRepos<'_>, opts: &Opts) -> Result<()> {
    match &opts.command {
        Command::Latest(opts) => latest(with_repos, opts),
    }
}

fn latest(with_repos: &mut WithRepos<'_>, opts: &LatestOpts) -> Result<()> {
    let cx = &with_repos.cx;
    let versions = latest::latest_versions(with_repos.scope(), cx, cx.repos(), opts.refresh)?;

    for error in &versions.tally.unread {
        tracing::warn!("{error}");
    }

    let mut o = io::stdout().lock();

    let mut write = || -> io::Result<()> {
        for (name, used) in &versions.tally.actions {
            let used = used
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", ");

            write!(o, "{name}:")?;

            match versions.entries.get(name) {
                Some(entry) => {
                    let major = entry.latest.major.as_deref().unwrap_or("-");
                    let semver = entry.latest.semver.as_deref().unwrap_or("-");
                    let at = entry.fetched_at.format("%Y-%m-%d %H:%M UTC");
                    write!(o, " major {major}, semver {semver} (as of {at})")?;
                }
                None => {
                    write!(o, " unknown")?;
                }
            }

            if let Some(error) = versions.failed.get(name) {
                write!(o, ", lookup failed: {error}")?;
            }

            writeln!(o, ", used at {used}")?;
        }

        Ok(())
    };

    write().context(Message::WritingOutput)
}
