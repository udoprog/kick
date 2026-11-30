use std::io::Write;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use termcolor::{Color, ColorSpec, StandardStream, WriteColor};

use crate::{features, tui};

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
    let mut o = StandardStream::stdout(tui::color_choice());

    let mut bold = ColorSpec::new();
    bold.set_bold(true);

    let mut heading = ColorSpec::new();
    heading.set_fg(Some(Color::Cyan)).set_bold(true);

    let mut green = ColorSpec::new();
    green.set_fg(Some(Color::Green));

    let mut dim = ColorSpec::new();
    dim.set_dimmed(true);

    match &opts.action {
        Action::Ls => {
            let width = features::ALL.iter().map(|f| f.id.len()).max().unwrap_or(0);

            for feature in features::ALL {
                o.set_color(&bold)?;
                write!(o, "{:<width$}", feature.id)?;
                o.reset()?;

                write!(o, "  ")?;
                if feature.default_enabled {
                    o.set_color(&green)?;
                    write!(o, "[on ]")?;
                } else {
                    o.set_color(&dim)?;
                    write!(o, "[off]")?;
                }
                o.reset()?;

                writeln!(o, "  {}", feature.summary)?;
            }
        }
        Action::Show { id } => {
            let Some(feature) = features::get(id) else {
                bail!("Unknown feature `{id}`, run `kick features ls` to list available features");
            };

            o.set_color(&bold)?;
            write!(o, "{}", feature.id)?;
            o.reset()?;

            write!(o, " ")?;
            if feature.default_enabled {
                o.set_color(&green)?;
                writeln!(o, "(enabled by default)")?;
            } else {
                o.set_color(&dim)?;
                writeln!(o, "(disabled by default)")?;
            }
            o.reset()?;

            writeln!(o)?;
            writeln!(o, "{}", feature.summary)?;
            writeln!(o)?;
            writeln!(o, "{}", feature.docs)?;
            writeln!(o)?;

            o.set_color(&heading)?;
            writeln!(o, "Configuration:")?;
            o.reset()?;
            writeln!(o, "  Enable:  features = [\"+{}\"]", feature.id)?;
            writeln!(o, "  Disable: features = [\"-{}\"]", feature.id)?;

            if !feature.vars.is_empty() {
                writeln!(o)?;
                o.set_color(&heading)?;
                writeln!(o, "Variables ([feature.{}]):", feature.id)?;
                o.reset()?;

                for var in feature.vars {
                    write!(o, "  ")?;
                    o.set_color(&bold)?;
                    write!(o, "{}", var.name)?;
                    o.reset()?;

                    o.set_color(&dim)?;
                    if var.values.is_empty() {
                        writeln!(o, " (default: `{}`)", var.default)?;
                    } else {
                        writeln!(
                            o,
                            " (default: `{}`, values: {})",
                            var.default,
                            var.values
                                .iter()
                                .map(|v| format!("`{v}`"))
                                .collect::<Vec<_>>()
                                .join(", ")
                        )?;
                    }
                    o.reset()?;
                    writeln!(o, "    {}", var.description)?;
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
