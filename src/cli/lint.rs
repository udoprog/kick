use crate::error::{Context, Message, Result};
use clap::{Parser, Subcommand};
use termcolor::{Color, ColorSpec, StandardStream, WriteColor};

use crate::{lints, terminal};

#[derive(Debug, Parser)]
pub(crate) struct Opts {
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, Subcommand)]
enum Action {
    /// List all available lints.
    #[command(alias = "list")]
    Ls,
    /// Show documentation and variables for a lint.
    Show {
        /// Lint identifier.
        id: String,
    },
}

pub(crate) fn entry(opts: &Opts) -> Result<()> {
    let mut o = StandardStream::stdout(terminal::color_choice());

    let lint = match &opts.action {
        Action::Ls => None,
        Action::Show { id } => match lints::get(id) {
            Some(lint) => Some(lint),
            None => {
                return Err(Message::UnknownLint {
                    name: id.to_owned(),
                }
                .into());
            }
        },
    };

    write_lint(&mut o, lint).context(Message::WritingOutput)
}

fn write_lint<W>(o: &mut W, lint: Option<&lints::Lint>) -> std::io::Result<()>
where
    W: ?Sized + WriteColor,
{
    let mut bold = ColorSpec::new();
    bold.set_bold(true);

    let mut heading = ColorSpec::new();
    heading.set_fg(Some(Color::Cyan)).set_bold(true);

    let mut green = ColorSpec::new();
    green.set_fg(Some(Color::Green));

    let mut dim = ColorSpec::new();
    dim.set_dimmed(true);

    match lint {
        None => {
            let width = lints::ALL.iter().map(|l| l.id.len()).max().unwrap_or(0);

            for lint in lints::ALL {
                o.set_color(&bold)?;
                write!(o, "{:<width$}", lint.id)?;
                o.reset()?;

                write!(o, "  ")?;
                if lint.default_enabled {
                    o.set_color(&green)?;
                    write!(o, "[on ]")?;
                } else {
                    o.set_color(&dim)?;
                    write!(o, "[off]")?;
                }
                o.reset()?;

                writeln!(o, "  {}", lint.summary)?;
            }
        }
        Some(lint) => {
            o.set_color(&bold)?;
            write!(o, "{}", lint.id)?;
            o.reset()?;

            write!(o, " ")?;
            if lint.default_enabled {
                o.set_color(&green)?;
                writeln!(o, "(enabled by default)")?;
            } else {
                o.set_color(&dim)?;
                writeln!(o, "(disabled by default)")?;
            }
            o.reset()?;

            writeln!(o)?;
            writeln!(o, "{}", lint.summary)?;
            writeln!(o)?;
            writeln!(o, "{}", lint.docs)?;
            writeln!(o)?;

            o.set_color(&heading)?;
            writeln!(o, "Configuration:")?;
            o.reset()?;
            writeln!(o, "  Enable:  lints = [\"+{}\"]", lint.id)?;
            writeln!(o, "  Disable: lints = [\"-{}\"]", lint.id)?;

            if !lint.vars.is_empty() {
                writeln!(o)?;
                o.set_color(&heading)?;
                writeln!(o, "Variables ([lint.{}]):", lint.id)?;
                o.reset()?;

                for var in lint.vars {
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
        let ls = Opts::try_parse_from(["lint", "ls"]).unwrap();
        assert!(matches!(ls.action, Action::Ls));

        let list = Opts::try_parse_from(["lint", "list"]).unwrap();
        assert!(matches!(list.action, Action::Ls));

        let show = Opts::try_parse_from(["lint", "show", "ci-feature-combos"]).unwrap();
        assert!(matches!(show.action, Action::Show { ref id } if id == "ci-feature-combos"));
    }
}
