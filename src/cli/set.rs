use clap::{Parser, Subcommand};
use fanfare::Scope;
use relative_path::RelativePathBuf;

use super::{RepoOptions, Set, SetOp, SetOperations, evaluate_sets};
use crate::ctxt::Ctxt;
use crate::error::{Error, Message, Result};
use crate::git_cache::GitCache;
use crate::repo_sets::{RepoSets, SetKind, validate_name};
use crate::tilde::Tilde;

#[derive(Debug, Parser)]
pub(crate) struct Opts {
    #[command(subcommand)]
    pub(crate) action: Action,
}

impl Opts {
    pub(crate) fn repo(&self) -> Option<&RepoOptions> {
        match &self.action {
            Action::Create { repo, .. }
            | Action::Add { repo, .. }
            | Action::Remove { repo, .. } => Some(repo),
            Action::Ls
            | Action::Show { .. }
            | Action::Rm { .. }
            | Action::Mv { .. }
            | Action::Edit { .. } => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn is_edit(&self) -> bool {
        matches!(self.action, Action::Edit { .. })
    }

    pub(crate) fn is_show(&self) -> bool {
        matches!(self.action, Action::Show { .. })
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum Action {
    /// List all available persistent and temporary sets.
    #[command(alias = "list")]
    Ls,
    /// Print the repositories selected by a set expression.
    ///
    /// The expression uses the same grammar as `--set`, like `core`,
    /// `'@all - core'` or `'good & @dirty'`. A plain set name prints the set
    /// in its stored order.
    Show {
        /// Set expression to show.
        expr: String,
        /// Fetch the latest updates from remotes before evaluating `@outdated`.
        #[arg(long)]
        fetch: bool,
    },
    /// Create a persistent set from the selected repositories.
    Create {
        /// Name of the persistent set to create.
        name: String,
        /// Overwrite an existing persistent set.
        #[arg(long, short = 'f')]
        force: bool,
        #[command(flatten)]
        repo: RepoOptions,
    },
    /// Add the selected repositories to a persistent set.
    Add {
        /// Name of the persistent set to update.
        name: String,
        /// Create the persistent set if it does not exist yet.
        #[arg(long)]
        create: bool,
        #[command(flatten)]
        repo: RepoOptions,
    },
    /// Remove the selected repositories from a persistent set.
    Remove {
        /// Name of the persistent set to update.
        name: String,
        #[command(flatten)]
        repo: RepoOptions,
    },
    /// Delete a persistent or temporary set.
    #[command(alias = "delete")]
    Rm {
        /// Name of the set to delete.
        name: String,
    },
    /// Rename a persistent set.
    #[command(alias = "rename")]
    Mv {
        /// Existing persistent set name.
        old: String,
        /// New persistent set name.
        new: String,
    },
    /// Open a persistent set file in `$VISUAL` or `$EDITOR`.
    Edit {
        /// Name of the persistent set to edit.
        name: String,
    },
}

pub(crate) fn entry(
    scope: &Scope,
    cx: &Ctxt<'_>,
    sets: &mut RepoSets,
    opts: &Opts,
    parallelism: usize,
) -> Result<()> {
    match &opts.action {
        Action::Ls => {
            let summaries = sets.list()?;

            if summaries.is_empty() {
                println!("No sets found");
                return Ok(());
            }

            let name_width = summaries.iter().map(|s| s.name.len()).max().unwrap_or(0);

            for summary in summaries {
                let count = plural(summary.count, "repo", "repos");
                let mut details = Vec::new();

                if summary.kind == SetKind::Temporary {
                    if let Some(latest) = summary.latest {
                        details.push(latest.format("%Y-%m-%d %H:%M:%S").to_string());
                    }

                    if summary.snapshots > 0 {
                        details.push(plural(summary.snapshots, "snapshot", "snapshots"));
                    }
                }

                if summary.shadowed {
                    details.push(String::from("shadowed by persistent set"));
                }

                if details.is_empty() {
                    println!(
                        "{:<name_width$}  {:<10}  {count}",
                        summary.name, summary.kind
                    );
                } else {
                    println!(
                        "{:<name_width$}  {:<10}  {count} ({})",
                        summary.name,
                        summary.kind,
                        details.join(", ")
                    );
                }
            }
        }
        Action::Show { expr, fetch } => {
            let ops = expr.parse::<SetOperations>()?;

            // A plain set name prints the set in its stored order.
            if let [(SetOp::Add, Set::Named(name))] = ops.sets.as_slice() {
                validate_name(name)?;

                let Some((_, set)) = sets.load_with_kind(name)? else {
                    return Err(Error::new(Message::SetNotFound {
                        name: name.to_owned(),
                    }));
                };

                for repo in set.iter() {
                    println!("{repo}");
                }

                return Ok(());
            }

            let mut git_cache =
                GitCache::new(scope, cx.repos, cx.paths, cx.system, *fetch, parallelism);
            let selected = evaluate_sets(
                cx.fs,
                &[ops],
                cx.config,
                cx.paths,
                cx.repos,
                sets,
                &mut git_cache,
                true,
            )?;

            for repo in cx.repos {
                if selected.contains(repo.path()) {
                    println!("{}", repo.path());
                }
            }
        }
        Action::Create { name, force, .. } => {
            let repos: Vec<RelativePathBuf> = cx.repos().map(|r| r.path().to_owned()).collect();
            let path = sets.create_persistent(name, &repos, *force)?;
            let count = plural(repos.len(), "repo", "repos");
            println!(
                "Created persistent set `{name}` with {count} ({})",
                path.tilde()
            );
        }
        Action::Add { name, create, .. } => {
            let repos: Vec<RelativePathBuf> = cx.repos().map(|r| r.path().to_owned()).collect();
            let (added, path) = sets.add_persistent(name, &repos, *create)?;
            let count = plural(added, "repo", "repos");
            println!(
                "Added {count} to persistent set `{name}` ({})",
                path.tilde()
            );
        }
        Action::Remove { name, .. } => {
            let repos: Vec<RelativePathBuf> = cx.repos().map(|r| r.path().to_owned()).collect();
            let (removed, path) = sets.remove_persistent(name, &repos)?;
            let count = plural(removed, "repo", "repos");
            println!(
                "Removed {count} from persistent set `{name}` ({})",
                path.tilde()
            );
        }
        Action::Rm { name } => {
            let kind = sets.delete(name)?;
            println!("Deleted {kind} set `{name}`");
        }
        Action::Mv { old, new } => {
            let path = sets.rename_persistent(old, new)?;
            println!(
                "Renamed persistent set `{old}` to `{new}` ({})",
                path.tilde()
            );
        }
        Action::Edit { name } => {
            let path = sets.persistent_path_for_edit(name)?;
            crate::cli::config::run_editor(scope, &path)?;
        }
    }

    Ok(())
}

fn plural(count: usize, singular: &str, plural: &str) -> String {
    if count == 1 {
        format!("{count} {singular}")
    } else {
        format!("{count} {plural}")
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::{Action, Opts};

    #[test]
    fn parse_subcommands_and_aliases() {
        let ls = Opts::try_parse_from(["set", "ls"]).unwrap();
        assert!(matches!(ls.action, Action::Ls));
        assert!(ls.repo().is_none());

        let list = Opts::try_parse_from(["set", "list"]).unwrap();
        assert!(matches!(list.action, Action::Ls));

        let show = Opts::try_parse_from(["set", "show", "core"]).unwrap();
        assert!(matches!(show.action, Action::Show { ref expr, fetch: false } if expr == "core"));
        assert!(show.repo().is_none());
        assert!(show.is_show());
        assert!(!ls.is_show());

        let show = Opts::try_parse_from(["set", "show", "--fetch", "@all - core"]).unwrap();
        assert!(
            matches!(show.action, Action::Show { ref expr, fetch: true } if expr == "@all - core")
        );

        let create =
            Opts::try_parse_from(["set", "create", "core", "--force", "--set", "bad"]).unwrap();
        assert!(matches!(
            create.action,
            Action::Create { ref name, force: true, .. } if name == "core"
        ));
        assert!(create.repo().is_some());

        let add =
            Opts::try_parse_from(["set", "add", "core", "--create", "-p", "repos/a"]).unwrap();
        assert!(matches!(
            add.action,
            Action::Add { ref name, create: true, .. } if name == "core"
        ));
        assert!(add.repo().is_some());

        let remove = Opts::try_parse_from(["set", "remove", "core", "-n", "kick"]).unwrap();
        assert!(matches!(remove.action, Action::Remove { ref name, .. } if name == "core"));
        assert!(remove.repo().is_some());

        let del = Opts::try_parse_from(["set", "rm", "bad"]).unwrap();
        assert!(matches!(del.action, Action::Rm { ref name } if name == "bad"));
        assert!(del.repo().is_none());

        let del_alias = Opts::try_parse_from(["set", "delete", "bad"]).unwrap();
        assert!(matches!(del_alias.action, Action::Rm { ref name } if name == "bad"));

        let mv = Opts::try_parse_from(["set", "mv", "old", "new"]).unwrap();
        assert!(matches!(
            mv.action,
            Action::Mv { ref old, ref new } if old == "old" && new == "new"
        ));
        assert!(mv.repo().is_none());

        let mv_alias = Opts::try_parse_from(["set", "rename", "old", "new"]).unwrap();
        assert!(matches!(
            mv_alias.action,
            Action::Mv { ref old, ref new } if old == "old" && new == "new"
        ));

        let edit = Opts::try_parse_from(["set", "edit", "core"]).unwrap();
        assert!(edit.is_edit());
        assert!(edit.repo().is_none());
    }
}
