//! [<img alt="github" src="https://img.shields.io/badge/github-udoprog/kick-8da0cb?style=for-the-badge&logo=github" height="20">](https://github.com/udoprog/kick)
//! [<img alt="manual" src="https://img.shields.io/badge/manual-kick-b7410e?style=for-the-badge&logo=mdbook&logoColor=white" height="20">](https://udoprog.github.io/kick/#/manual/)
//!
//! Give your projects a good 🦶!
//!
//! kick is an omnibus project management tool. It keeps every one of your
//! repositories in shape, with a valid configuration, up-to-date dependencies and
//! a consistent style, and takes the chores around them off your hands, from
//! running CI on your own machine to cutting a release.
//!
//! * **No configuration needed.** Run it in any git repository. A `Kick.toml`
//!   only changes the defaults, and one in your home configuration applies to all
//!   of your projects.
//! * **Nothing happens behind your back.** Every change kick proposes is shown as
//!   a diff and staged for you to review, and only written with `--save`.
//! * **The README follows the docs.** It is generated from the crate
//!   documentation, with rustdoc links rendered as docs.rs links, so the two never
//!   disagree.
//! * **One command, every repo.** Check, upgrade or run any command over all of
//!   your repositories, or a selection by path, name or set, and retry just the
//!   ones that failed.
//! * **CI on your machine.** Run the jobs of your GitHub workflows locally, matrix
//!   included, and keep the actions they use up to date.
//! * **Ship it.** Bump versions, make release commits and tags, publish
//!   workspaces in dependency order, build zip, tar.gz, rpm, deb and msi packages,
//!   and install or deploy over ssh as a systemd service.
//!
//! **[Read the manual 📖][manual]**, which teaches kick one task at a time.
//!
//! <br>
//!
//! ## Getting started
//!
//! Install a prebuilt binary on Linux or macOS (see [Installing kick][installing]
//! for other ways):
//!
//! ```sh
//! curl -fsSL https://udoprog.github.io/kick/install.sh | sh
//! ```
//!
//! Then run it in any git repository:
//!
//! ```text
//! > kick check
//! ./README.md: Missing README
//! ./Cargo.toml:
//!   package.description: missing
//!   ...
//! ./Cargo.toml:
//! 1    [package]
//! 2    name = "hello"
//! 3    version = "0.1.0"
//!     ...
//!     +readme = "README.md"
//!     +repository = "https://github.com/example/hello"
//! ./README.md: New file
//!     +# hello
//!     +Say hello to the world.
//!     ...
//! INFO kick: Writing to /home/me/.local/state/kick/projects/%2Fhome%2Fme%2Fhello.gz, use `kick changes` to review it later
//! ```
//!
//! Nothing has been changed yet. Review what kick proposed with `kick changes`,
//! and apply it with `kick changes --save`, or run `kick check --save` to apply it
//! straight away. What kick reports but can't fix, like a missing description, is
//! up to you. [Your first check][first-check] walks through it.
//!
//! <br>
//!
//! ## Key concepts
//!
//! * **`Kick.toml`**: kick's configuration. The outermost `Kick.toml` above the
//!   current directory is the root of the project, which can declare any number of
//!   repositories, and `~/.config/kick/Kick.toml` holds your own defaults and
//!   projects. `kick inspect` shows what was loaded. See [Configuring a
//!   project][configuration] and the [`Kick.toml` reference][reference].
//! * **Staged changes**: proposed changes are kept outside of the project until
//!   you save them, and only saved if the files haven't changed since. See [Fixing
//!   what check finds][fixing].
//! * **Repos and sets**: every command runs over the selected repos, picked with
//!   `-p`, `-n` and `--all`, or with sets such as `bad` (where the last run
//!   failed) and `@dirty`, combined into expressions like `@all - @dirty`. See
//!   [Managing many repositories][many-repos] and [Repo sets][sets].
//! * **Wobbly versions**: packaging and release commands take a version like
//!   `1.2.3`, `nightly` or `%date`, or an expression such as
//!   `${{github.event.inputs.version}} || %date` picking the first which isn't
//!   empty. See the [wobbly version specification][wobbly-versions].
//!
//! [configuration]: https://udoprog.github.io/kick/#/manual/configuration
//! [first-check]: https://udoprog.github.io/kick/#/manual/first-check
//! [fixing]: https://udoprog.github.io/kick/#/manual/fixing
//! [installing]: https://udoprog.github.io/kick/#/manual/installing
//! [manual]: https://udoprog.github.io/kick/#/manual/
//! [many-repos]: https://udoprog.github.io/kick/#/manual/many-repos
//! [reference]: https://udoprog.github.io/kick/#/manual/reference/config
//! [sets]: https://udoprog.github.io/kick/#/manual/sets
//! [wobbly-versions]: https://udoprog.github.io/kick/#/manual/reference/wobbly-versions

#![allow(clippy::too_many_arguments)]
#![allow(clippy::type_complexity)]
#![warn(unreachable_pub)]

mod action;
mod actions;
mod cargo;
mod changes;
mod cli;
mod commands;
mod config;
mod ctxt;
mod deb;
mod edits;
mod env;
mod execution;
mod features;
mod file;
mod fs;
mod git_cache;
mod gix;
mod glob;
mod global;
mod interpolate;
mod keys;
mod model;
mod octokit;
mod overlay;
mod packaging;
mod process;
mod release;
mod repo_sets;
mod restore;
mod rstr;
mod shell;
mod system;
mod systemd;
mod templates;
mod tilde;
mod tui;
mod urls;
mod utils;
mod version_groups;
mod wix;
mod workflows;
mod workspace;
mod worktree;

use std::process::ExitCode;

use anyhow::Result;

/// The version of kick in use.
///
/// This can be overridden at build time through `KICK_BUILD_VERSION`. Note that
/// this is deliberately not `KICK_VERSION`, since that is the runtime version
/// specification and is commonly set globally in CI.
const VERSION: &str = const {
    match option_env!("KICK_BUILD_VERSION") {
        Some(version) => version,
        None => env!("CARGO_PKG_VERSION"),
    }
};

const OWNER: &str = "udoprog";
const REPO: &str = "kick";

/// Name of project configuration files.
const KICK_TOML: &str = "Kick.toml";

/// Name of the github token file.
const GITHUB_TOKEN: &str = ".github-token";

/// Default parallelism to use.
const PARALLELISM: usize = 8;

/// User agent to use for http requests.
static USER_AGENT: reqwest::header::HeaderValue =
    reqwest::header::HeaderValue::from_static("kick/0.0");

/// Entrypoint for the `kick` CLI.
#[tokio::main]
pub async fn main() -> Result<ExitCode> {
    cli::main().await
}
