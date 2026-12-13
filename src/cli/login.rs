use std::fs;
use std::io::{BufRead, Write};

use crate::error::{Context, Message, Result};
use clap::Parser;

use crate::GITHUB_TOKEN;
use crate::ctxt::Ctxt;
use crate::env::GithubTokenSource;
use crate::tilde::Tilde;

const URL: &str = "https://github.com/settings/personal-access-tokens";

#[derive(Default, Debug, Parser)]
pub(crate) struct Opts {}

pub(crate) fn entry(cx: &mut Ctxt<'_>, _: &Opts) -> Result<()> {
    let out = std::io::stdout();
    let input = std::io::stdin();

    let mut out = out.lock();
    let mut input = input.lock();

    if cx.github_auth().is_some() {
        writeln!(out, "Github authentication is already available")
            .context(Message::WritingOutput)?;

        if cx.git_credentials.is_some() {
            writeln!(out, "Fetched authentication from git credentials manager")
                .context(Message::WritingOutput)?;
        }

        for token in &cx.env.github_tokens {
            match &token.source {
                GithubTokenSource::Environment => {
                    writeln!(out, "Found github token from environment GITHUB_TOKEN")
                        .context(Message::WritingOutput)?;
                }
                GithubTokenSource::CommandLine => {
                    writeln!(out, "Found github token from command line argument")
                        .context(Message::WritingOutput)?;
                }
                GithubTokenSource::Path(path) => {
                    writeln!(out, "Found github token from path: {}", path.tilde())
                        .context(Message::WritingOutput)?;
                }
            }
        }

        return Ok(());
    }

    let config = cx.paths.config.context(Message::MissingConfigPath)?;

    writeln!(
        out,
        "Navigate to Github ({URL}) and generate a new token, paste it below:"
    )
    .context(Message::WritingOutput)?;

    let mut line = String::new();
    input.read_line(&mut line).context(Message::ReadingInput)?;

    let line = line.trim();

    fs::create_dir_all(config).with_context(|| Message::CreatingDir(config.to_owned()))?;

    let github_token = config.join(GITHUB_TOKEN);

    (|| -> std::io::Result<()> {
        let mut f = fs::File::create(&github_token)?;
        let mut p = f.metadata()?.permissions();
        crate::fs::set_secure(&mut p);
        f.set_permissions(p)?;
        f.write_all(line.as_bytes())?;
        Ok(())
    })()
    .with_context(|| Message::WritingFile(github_token.clone()))?;

    writeln!(out, "Wrote {}", github_token.tilde()).context(Message::WritingOutput)?;
    Ok(())
}
