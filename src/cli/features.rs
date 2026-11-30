use anyhow::{Result, bail};
use clap::{Parser, Subcommand};

use crate::features;

#[derive(Debug, Parser)]
pub(crate) struct Opts {
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, Subcommand)]
enum Action {
    /// List all available features.
    #[command(alias = "list")]
    Ls,
    /// Show documentation and variables for a feature.
    Show {
        /// Feature identifier.
        id: String,
    },
}

pub(crate) fn entry(opts: &Opts) -> Result<()> {
    match &opts.action {
        Action::Ls => {
            let width = features::ALL
                .iter()
                .map(|f| f.id.len())
                .max()
                .unwrap_or(0);

            for feature in features::ALL {
                let state = if feature.default_enabled {
                    "on"
                } else {
                    "off"
                };
                println!("{:<width$}  [{state:<3}]  {}", feature.id, feature.summary);
            }
        }
        Action::Show { id } => {
            let Some(feature) = features::get(id) else {
                bail!(
                    "Unknown feature `{id}`, run `kick features ls` to list available features"
                );
            };

            let state = if feature.default_enabled {
                "enabled by default"
            } else {
                "disabled by default"
            };

            println!("{} ({state})", feature.id);
            println!();
            println!("{}", feature.summary);
            println!();
            println!("{}", feature.docs);
            println!();
            println!("Configuration:");
            println!("  Enable:  features = [\"+{}\"]", feature.id);
            println!("  Disable: features = [\"-{}\"]", feature.id);

            if !feature.vars.is_empty() {
                println!();
                println!("Variables ([feature.{}]):", feature.id);

                for var in feature.vars {
                    if var.values.is_empty() {
                        println!("  {} (default: `{}`)", var.name, var.default);
                    } else {
                        println!(
                            "  {} (default: `{}`, values: {})",
                            var.name,
                            var.default,
                            var.values
                                .iter()
                                .map(|v| format!("`{v}`"))
                                .collect::<Vec<_>>()
                                .join(", ")
                        );
                    }
                    println!("    {}", var.description);
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::{Action, Opts};

    #[test]
    fn parse_subcommands_and_aliases() {
        let ls = Opts::try_parse_from(["features", "ls"]).unwrap();
        assert!(matches!(ls.action, Action::Ls));

        let list = Opts::try_parse_from(["features", "list"]).unwrap();
        assert!(matches!(list.action, Action::Ls));

        let show = Opts::try_parse_from(["features", "show", "ci-feature-combos"]).unwrap();
        assert!(matches!(show.action, Action::Show { ref id } if id == "ci-feature-combos"));
    }
}
