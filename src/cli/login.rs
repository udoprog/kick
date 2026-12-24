#![cfg_attr(not(test), deny(clippy::disallowed_methods, clippy::disallowed_types))]

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use crate::error::{Context, Error, Message, Result};
use clap::Parser;
use terrarium::Filesystem;

use crate::GITHUB_TOKEN;
use crate::ctxt::Ctxt;
use crate::env::GithubTokenSource;
use crate::tilde::Tilde;

const URL: &str = "https://github.com/settings/personal-access-tokens";

#[derive(Default, Debug, Parser)]
pub(crate) struct Opts {}

pub(crate) fn entry(fs: &Filesystem, cx: &mut Ctxt<'_>, _: &Opts) -> Result<()> {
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

    let github_token = save(fs, config, &line)?;
    writeln!(out, "Wrote {}", github_token.tilde()).context(Message::WritingOutput)?;
    Ok(())
}

/// Save the token which was entered, returning the path of its file.
fn save(fs: &Filesystem, config: &Path, line: &str) -> Result<PathBuf> {
    let token = line.trim();

    if token.is_empty() {
        return Err(Error::new(Message::EmptyGithubToken));
    }

    fs.create_dir_all(config)
        .with_context(|| Message::CreatingDir(config.to_owned()))?;

    let path = config.join(GITHUB_TOKEN);
    crate::fs::write_secure(fs, &path, token.as_bytes())?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use terrarium::{Filesystem, Memory};

    use super::save;

    #[test]
    fn refuses_empty_token() {
        let fs = Filesystem::from(Memory::new());
        let config = Path::new("/kick");

        for line in ["", "\n", " \r\n"] {
            assert!(save(&fs, config, line).is_err());
        }

        assert!(!fs.exists(config));

        let path = save(&fs, config, "a\n").unwrap();
        assert!(save(&fs, config, "\n").is_err());
        assert_eq!(fs.read_to_string(path).unwrap(), "a");
    }

    #[test]
    fn replaces_existing_token() {
        let fs = Filesystem::from(Memory::new());
        let config = Path::new("/kick");
        let path = config.join(crate::GITHUB_TOKEN);
        fs.create_dir_all(config).unwrap();
        fs.write(&path, "").unwrap();

        #[cfg(unix)]
        {
            use terrarium::Permissions;
            use terrarium::unix::PermissionsExt;
            fs.set_permissions(&path, Permissions::from_mode(0o500))
                .unwrap();
        }

        assert_eq!(save(&fs, config, " b \n").unwrap(), path);
        assert_eq!(fs.read_to_string(&path).unwrap(), "b");
        assert_eq!(fs.read_dir(config).unwrap().count(), 1);

        #[cfg(unix)]
        {
            use terrarium::unix::MetadataExt;
            assert_eq!(fs.metadata(&path).unwrap().mode() & 0o777, 0o600);
        }
    }
}
