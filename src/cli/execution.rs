use std::io::{self, Write};
use std::path::Path;

use clap::{Parser, Subcommand};
use termcolor::{Color, ColorSpec, StandardStream, WriteColor};

use crate::cli::WithRepos;
use crate::error::{Context, Message, Result};
use crate::execution::{Execution, ExecutionSpec, ExecutionStore, ItemStatus, gc_all};
use crate::terminal;
use crate::tilde::Tilde;

#[derive(Debug, Parser)]
pub(crate) struct Opts {
    /// Continue the last (or specified) execution, re-running failed and
    /// pending repositories.
    #[arg(
        long = "continue",
        short = 'c',
        num_args = 0..=1,
        default_missing_value = "",
        value_name = "ID"
    )]
    pub(crate) continue_id: Option<String>,
    /// Allow a continued `kick sync --init` to overwrite files in existing
    /// directories, by giving the phrase which is asked for without this
    /// option, like `overwrite-3-directories`.
    #[arg(long, value_name = "WHAT", requires = "continue_id")]
    allow_dangerous: Option<String>,
    #[command(subcommand)]
    pub(crate) action: Option<Action>,
}

impl Opts {
    /// Returns `Some(id)` (where `id` is `None` for the latest execution) if
    /// this invocation asks to continue an execution.
    pub(crate) fn continue_target(&self) -> Option<Option<&str>> {
        if let Some(id) = &self.continue_id {
            return Some((!id.is_empty()).then_some(id.as_str()));
        }

        if let Some(Action::Continue { id, .. }) = &self.action {
            return Some(id.as_deref());
        }

        None
    }

    /// The phrase given to allow something dangerous while continuing.
    pub(crate) fn allow_dangerous(&self) -> Option<&str> {
        match &self.action {
            Some(Action::Continue {
                allow_dangerous: Some(phrase),
                ..
            }) => Some(phrase),
            _ => self.allow_dangerous.as_deref(),
        }
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum Action {
    /// List stored executions.
    #[command(alias = "list")]
    Ls,
    /// Show the details and recorded outcome of an execution (defaults to the
    /// most recent execution).
    Show {
        /// Execution ID (or unique prefix). Defaults to the most recent.
        id: Option<String>,
        /// Show captured stdout/stderr for succeeded repositories as well.
        #[arg(long, short = 'a')]
        all_output: bool,
    },
    /// Continue a failed or interrupted execution (defaults to the most recent
    /// execution), in the git worktree it was started from.
    Continue {
        /// Execution ID (or unique prefix). Defaults to the most recent.
        id: Option<String>,
        /// Allow a continued `kick sync --init` to overwrite files in existing
        /// directories, by giving the phrase which is asked for without this
        /// option, like `overwrite-3-directories`.
        #[arg(long, value_name = "WHAT")]
        allow_dangerous: Option<String>,
    },
    /// Garbage collect old executions and stale staged changes.
    Gc,
}

/// Handle read-only / store-only `kick execution` subcommands (`ls`, `show`,
/// `gc`).
pub(crate) fn entry_store(
    opts: &Opts,
    store: &ExecutionStore,
    state_base: Option<&Path>,
    verbose: u8,
) -> Result<()> {
    match &opts.action {
        None | Some(Action::Ls) => list_executions(store),
        Some(Action::Show { id, all_output }) => {
            let exec = store.load_or_latest(id.as_deref())?;
            show_execution(&exec, *all_output || verbose > 0)
        }
        Some(Action::Gc) => {
            let report = gc_all(store, state_base)?;
            println!(
                "Removed {} old execution(s) and {} stale staged change file(s)",
                report.removed_executions, report.removed_changes
            );
            Ok(())
        }
        Some(Action::Continue { .. }) => {
            unreachable!("continue is handled via continue_execution")
        }
    }
}

/// Resume an execution over its remaining (`Failed` / `Pending`) repos.
///
/// What was allowed when it was started isn't stored, so `allow_dangerous` has
/// to allow it again.
pub(crate) async fn continue_execution<'repo>(
    with_repos: &mut WithRepos<'repo>,
    store: &ExecutionStore,
    execution: &mut Execution,
    allow_dangerous: Option<&str>,
) -> Result<()> {
    let spec = execution.spec.clone();

    match &spec {
        ExecutionSpec::Run(run_spec) => {
            crate::cli::run::continue_plan(with_repos, run_spec, store, execution).await
        }
        ExecutionSpec::Sync(sync_spec) => {
            crate::cli::sync::continue_plan(
                with_repos,
                sync_spec,
                store,
                execution,
                allow_dangerous,
            )
            .await
        }
        ExecutionSpec::GithubAction(action_spec) => {
            crate::cli::github_action::continue_plan(with_repos, action_spec, store, execution)
                .await
        }
    }
}

fn list_executions(store: &ExecutionStore) -> Result<()> {
    let summaries = store.list()?;

    if summaries.is_empty() {
        println!("No executions found");
        return Ok(());
    }

    let mut o = StandardStream::stdout(terminal::color_choice());
    let id_width = summaries.iter().map(|s| s.id.len()).max().unwrap_or(0);

    let write = || -> io::Result<()> {
        for summary in summaries {
            let mut bold = ColorSpec::new();
            bold.set_bold(true);

            let mut dim = ColorSpec::new();
            dim.set_dimmed(true);

            let mut green = ColorSpec::new();
            green.set_fg(Some(Color::Green));

            let mut red = ColorSpec::new();
            red.set_fg(Some(Color::Red)).set_bold(true);

            let mut yellow = ColorSpec::new();
            yellow.set_fg(Some(Color::Yellow));

            o.set_color(&bold)?;
            write!(o, "{:<id_width$}", summary.id)?;
            o.reset()?;

            o.set_color(&dim)?;
            write!(o, "  {}  ", summary.created_local())?;
            o.reset()?;

            o.set_color(&green)?;
            write!(o, "{}/{} ok", summary.succeeded, summary.total)?;
            o.reset()?;

            if summary.failed > 0 {
                write!(o, ", ")?;
                o.set_color(&red)?;
                write!(o, "{} failed", summary.failed)?;
                o.reset()?;
            }

            if summary.pending > 0 {
                write!(o, ", ")?;
                o.set_color(&yellow)?;
                write!(o, "{} pending", summary.pending)?;
                o.reset()?;
            }

            writeln!(o, "  {}", summary.label)?;
        }

        Ok(())
    };

    write().context(Message::WritingOutput)
}

fn show_execution(exec: &Execution, show_all_output: bool) -> Result<()> {
    let mut o = StandardStream::stdout(terminal::color_choice());
    let (succeeded, failed, pending) = exec.counts();

    let mut bold = ColorSpec::new();
    bold.set_bold(true);

    let mut dim = ColorSpec::new();
    dim.set_dimmed(true);

    let mut green = ColorSpec::new();
    green.set_fg(Some(Color::Green)).set_bold(true);

    let mut red = ColorSpec::new();
    red.set_fg(Some(Color::Red)).set_bold(true);

    let mut yellow = ColorSpec::new();
    yellow.set_fg(Some(Color::Yellow)).set_bold(true);

    let mut write = || -> io::Result<()> {
        o.set_color(&bold)?;
        write!(o, "Execution {}", exec.id)?;
        o.reset()?;
        writeln!(o, "  ({})", exec.created_local())?;

        writeln!(o, "  Task:   {}", exec.label)?;
        writeln!(
            o,
            "  Root:   {}{}",
            exec.root.tilde(),
            if exec.global { " (global)" } else { "" }
        )?;

        if let Some(worktree) = &exec.worktree {
            let path = worktree.path.to_path(&exec.root);
            writeln!(o, "  Worktree: {}", path.tilde())?;
        }

        write!(o, "  Result: ")?;
        o.set_color(&green)?;
        write!(o, "{succeeded} succeeded")?;
        o.reset()?;
        if failed > 0 {
            write!(o, ", ")?;
            o.set_color(&red)?;
            write!(o, "{failed} failed")?;
            o.reset()?;
        }
        if pending > 0 {
            write!(o, ", ")?;
            o.set_color(&yellow)?;
            write!(o, "{pending} pending")?;
            o.reset()?;
        }
        writeln!(o, " ({} total)", exec.items.len())?;
        writeln!(o)?;

        let mut hidden_output = 0usize;

        for item in &exec.items {
            match item.status {
                ItemStatus::Succeeded => {
                    o.set_color(&green)?;
                    write!(o, "  ✓ ")?;
                    o.reset()?;
                }
                ItemStatus::Failed => {
                    o.set_color(&red)?;
                    write!(o, "  ✗ ")?;
                    o.reset()?;
                }
                ItemStatus::Pending => {
                    o.set_color(&yellow)?;
                    write!(o, "  ○ ")?;
                    o.reset()?;
                }
            }

            write!(o, "{}", item.display)?;

            if item.duration_ms > 0 {
                o.set_color(&dim)?;
                write!(o, " ({:.1}s)", item.duration_ms as f64 / 1000.0)?;
                o.reset()?;
            }

            if let Some(err) = &item.error {
                write!(o, " — ")?;
                o.set_color(&red)?;
                write!(o, "{err}")?;
                o.reset()?;
            }

            writeln!(o)?;

            let has_output = !item.stdout.is_empty() || !item.stderr.is_empty();
            if !has_output {
                continue;
            }

            if item.status == ItemStatus::Failed || show_all_output {
                if !item.stdout.is_empty() {
                    write_indented(&mut o, &item.stdout)?;
                }
                if !item.stderr.is_empty() {
                    write_indented(&mut o, &item.stderr)?;
                }
            } else {
                hidden_output += 1;
            }
        }

        if hidden_output > 0 {
            writeln!(o)?;
            o.set_color(&dim)?;
            writeln!(
                o,
                "  ({hidden_output} succeeded repo(s) have captured output; pass `--all-output` or `-V` to show)"
            )?;
            o.reset()?;
        }

        if exec.has_remaining() {
            writeln!(o)?;
            o.set_color(&dim)?;
            writeln!(
                o,
                "  Resume remaining repos with `kick execution --continue {}`",
                exec.id
            )?;
            o.reset()?;
        }

        Ok(())
    };

    write().context(Message::WritingOutput)
}

fn write_indented(o: &mut StandardStream, bytes: &[u8]) -> io::Result<()> {
    let text = String::from_utf8_lossy(bytes);
    for line in text.lines() {
        writeln!(o, "      {line}")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::{Action, Opts};

    #[test]
    fn parse_execution_subcommands_and_continue_flag() {
        let ls = Opts::try_parse_from(["execution"]).unwrap();
        assert!(ls.action.is_none());
        assert!(ls.continue_target().is_none());

        let show_latest = Opts::try_parse_from(["execution", "show"]).unwrap();
        assert!(matches!(
            show_latest.action,
            Some(Action::Show {
                id: None,
                all_output: false
            })
        ));

        let show_id = Opts::try_parse_from(["execution", "show", "20261130-130000-abcd"]).unwrap();
        assert!(matches!(
            show_id.action,
            Some(Action::Show {
                id: Some(ref id),
                all_output: false
            }) if id == "20261130-130000-abcd"
        ));

        let cont_latest = Opts::try_parse_from(["execution", "--continue"]).unwrap();
        assert_eq!(cont_latest.continue_target(), Some(None));

        let cont_id =
            Opts::try_parse_from(["execution", "--continue", "20261130-130000-abcd"]).unwrap();
        assert_eq!(
            cont_id.continue_target(),
            Some(Some("20261130-130000-abcd"))
        );

        let cont_sub = Opts::try_parse_from(["execution", "continue"]).unwrap();
        assert_eq!(cont_sub.continue_target(), Some(None));

        let phrase = "overwrite-1-directories";

        for args in [
            &["--continue", "--allow-dangerous", phrase][..],
            &["--allow-dangerous", phrase, "--continue"],
            &["continue", "--allow-dangerous", phrase],
        ] {
            let opts = Opts::try_parse_from(["execution"].iter().chain(args)).unwrap();
            assert_eq!(opts.continue_target(), Some(None));
            assert_eq!(opts.allow_dangerous(), Some(phrase));
        }

        assert_eq!(cont_sub.allow_dangerous(), None);
        assert!(Opts::try_parse_from(["execution", "--allow-dangerous", phrase]).is_err());
        assert!(Opts::try_parse_from(["execution", "ls", "--allow-dangerous", phrase]).is_err());

        let gc = Opts::try_parse_from(["execution", "gc"]).unwrap();
        assert!(matches!(gc.action, Some(Action::Gc)));
    }
}
