//! [<img alt="github" src="https://img.shields.io/badge/github-udoprog/kick-8da0cb?style=for-the-badge&logo=github" height="20">](https://github.com/udoprog/kick)
//! [<img alt="site" src="https://img.shields.io/badge/site-kick-e78ac3?style=for-the-badge" height="20">](https://udoprog.github.io/kick/)
//! [<img alt="manual" src="https://img.shields.io/badge/manual-kick-b7410e?style=for-the-badge&logo=mdbook&logoColor=white" height="20">](https://udoprog.github.io/kick/#/manual/)
//!
//! Give your projects a good 🦶!
//!
//! kick is a command-line tool for maintaining Rust repositories. It checks and
//! updates repository files, runs GitHub Actions workflows locally, runs
//! commands across multiple repositories, and handles versioning, packaging,
//! and deployment.
//!
//! * **No configuration needed.** Run kick in any git repository using its
//!   built-in defaults. Add a `Kick.toml` only when you want to override a
//!   default, or keep shared defaults in your global configuration file.
//! * **Changes are staged first.** Every edit kick proposes is shown as a diff
//!   and saved outside the repository for you to review. Files are only
//!   modified when you pass `--save`.
//! * **README generated from crate docs.** `README.md` is generated from your
//!   crate's top-level documentation comments, with rustdoc item links
//!   rewritten to docs.rs URLs so the two stay in sync.
//! * **One command across many repos.** Check, upgrade, or run shell commands
//!   across multiple repositories at once. Filter by path, name, or saved repo
//!   groups, and retry just the ones that failed.
//! * **Run GitHub workflows locally.** Run jobs from `.github/workflows` on
//!   your own machine, including matrix combinations, and update pinned GitHub
//!   Actions versions automatically.
//! * **Version, package, and deploy.** Bump versions, tag releases, and publish
//!   workspace crates in dependency order. Build `zip`, `tar.gz`, `rpm`, `deb`,
//!   `msi`, and `msix` packages, or deploy binaries over SSH with systemd.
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
//! warning: missing README
//!   --> ./README.md
//! note: lint `readme` — run `kick lint show readme` to configure or disable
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
//!     +
//!     +Say hello to the world.
//!     ...
//! ✓   0.0s kick check .
//!     info Writing to ~/.local/state/kick/projects/%2Fhome%2Fme%2Fhello.gz, use `kick changes` to review it later
//! ```
//!
//! Nothing has been changed yet. Review what kick proposed with `kick changes`,
//! and apply it with `kick changes --save`, or run `kick check --save` to apply
//! changes right away. Anything kick reports but cannot fix automatically, like
//! a missing description, is left for you to edit. [Your first
//! check][first-check] walks through it.
//!
//! <br>
//!
//! ## Key concepts
//!
//! * **`Kick.toml`**: kick's configuration file. The outermost `Kick.toml`
//!   (closest to the filesystem root above the current directory) is the root of
//!   the project and can declare any number of repositories.
//!   `~/.config/kick/Kick.toml` holds your global defaults and projects. Run
//!   `kick inspect` to see what was loaded. See [Configuring a
//!   project][configuration] and the [`Kick.toml` reference][reference].
//! * **Staged changes**: proposed edits are stored outside the repository until
//!   you save them, and kick refuses to overwrite any file modified in the
//!   meantime. See [Fixing what check finds][fixing].
//! * **Repos and sets**: every command runs over the selected repositories,
//!   picked with `-p`, `-n`, and `--all`, or with repo sets such as `bad`
//!   (where the last run failed) and `@dirty` (uncommitted changes), combined
//!   into expressions like `@all - @dirty`. See [Managing many
//!   repositories][many-repos] and [Repo sets][sets].
//! * **Wobbly versions**: flexible version strings for packaging and release
//!   commands—either a literal like `1.2.3`, `nightly`, or `%date`, or a
//!   fallback expression like `${{github.event.inputs.version}} || %date` that
//!   picks the first non-empty value. See the [wobbly version
//!   specification][wobbly-versions].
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
#![cfg_attr(
    test,
    allow(
        clippy::arithmetic_side_effects,
        clippy::disallowed_methods,
        clippy::disallowed_types,
        clippy::string_slice,
        clippy::unreachable
    )
)]

mod action;
mod actions;
mod cargo;
mod changes;
mod cli;
mod commands;
mod config;
mod ctxt;
mod edits;
mod env;
mod error;
mod execution;
mod file;
mod fs;
mod git_cache;
mod gix;
mod glob;
mod global;
mod interpolate;
mod keys;
mod lints;
mod manifest;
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
mod terminal;
#[cfg(test)]
mod testing;
mod tilde;
mod urls;
mod utils;
mod version_groups;
mod workflows;
mod workspace;
mod worktree;

use std::process::ExitCode;

use terrarium::{Filesystem, Real};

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
pub async fn main() -> ExitCode {
    let opts = cli::parse();
    #[allow(
        clippy::disallowed_types,
        reason = "main makes the filesystem which is passed down"
    )]
    let fs = Filesystem::from(Real::new());

    let app = fanfare::App::builder("kick")
        .flags(opts.flags())
        .errors(error::errors())
        .start();

    app.run_async(async |scope| {
        let interrupt = scope.interrupt();
        cli::entry(&scope, &fs, opts, interrupt).await
    })
    .await
}
