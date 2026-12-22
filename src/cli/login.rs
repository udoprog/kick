use std::fs;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use crate::error::{Context, Error, Message, Result};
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

    let github_token = save(config, &line)?;
    writeln!(out, "Wrote {}", github_token.tilde()).context(Message::WritingOutput)?;
    Ok(())
}

/// Save the token which was entered, returning the path of its file.
fn save(config: &Path, line: &str) -> Result<PathBuf> {
    let token = line.trim();

    if token.is_empty() {
        return Err(Error::new(Message::EmptyGithubToken));
    }

    fs::create_dir_all(config).with_context(|| Message::CreatingDir(config.to_owned()))?;

    let path = config.join(GITHUB_TOKEN);
    crate::fs::write_secure(&path, token.as_bytes())?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::save;

    #[test]
    fn refuses_empty_token() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("kick");

        for line in ["", "\n", " \r\n"] {
            assert!(save(&config, line).is_err());
        }

        assert!(!config.exists());

        let path = save(&config, "a\n").unwrap();
        assert!(save(&config, "\n").is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), "a");
    }

    /// An existing file might not be writable by its owner.
    #[test]
    fn replaces_existing_token() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(crate::GITHUB_TOKEN);
        fs::write(&path, "").unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o500)).unwrap();
        }

        assert_eq!(save(dir.path(), " b \n").unwrap(), path);
        assert_eq!(fs::read_to_string(&path).unwrap(), "b");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }
}
