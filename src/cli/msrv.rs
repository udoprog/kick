use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::process::Stdio;

use clap::Parser;
use fanfare::Scope;

use crate::cargo::rust_version::NO_PUBLISH_VERSION_OMIT;
use crate::cargo::{self, RustVersion};
use crate::changes::Change;
use crate::cli::WithRepos;
use crate::ctxt::Ctxt;
use crate::error::{Context, Error, Message, Result};
use crate::model::Repo;
use crate::process::Command;
use crate::restore::Restore;
use crate::tilde::Tilde;
use crate::tui;
use crate::utils::move_paths;

/// Oldest version where rust-version was introduced.
const RUST_VERSION_SUPPORTED: RustVersion = RustVersion::new(1, 56);
/// Oldest version to test by default.
const EARLIEST: RustVersion = RUST_VERSION_SUPPORTED;
/// Final fallback version to use if *nothing* else can be figured out.
const LATEST: RustVersion = RustVersion::new(1, 68);
/// Default command to build.
const DEFAULT_COMMAND: &[&str] = &["cargo", "build", "--all-features"];

#[derive(Default, Debug, Clone, Parser)]
pub(crate) struct Opts {
    /// Keep the existing Cargo.lock file. By default this is moved out of the
    /// way, to test that version selection selects a version of all
    /// dependencies which can compile.
    #[arg(long)]
    keep_cargo_lock: bool,
    /// Do not remove [dev-dependencies].
    #[arg(long)]
    no_remove_dev_dependencies: bool,
    /// By default, packages which are publish = false will not be built. This
    /// causes such packages to be included.
    #[arg(long)]
    include_no_publish: bool,
    /// Earliest minor version to test. Default: 2024.
    ///
    /// Supports the following special values, apart from minor version numbers:
    /// * 2024 - The first Rust version to support 2024 edition.
    /// * 2018 - The first Rust version to support 2018 edition.
    /// * 2021 - The first Rust version to support 2021 edition.
    /// * rust-version - The rust-version specified in the Cargo.toml of the
    ///   project. Note that the first version to support rust-version is 2021.
    /// * workspace - The first Rust version to support workspaces.
    /// * rustc - The version reported by your local rustc.
    #[arg(long)]
    earliest: Option<String>,
    /// Latest minor version to test. Default is rustc.
    ///
    /// Supports the following special values, apart from minor version numbers:
    /// * 2024 - The first Rust version to support 2024 edition.
    /// * 2018 - The first Rust version to support 2018 edition.
    /// * 2021 - The first Rust version to support 2021 edition.
    /// * rust-version - The rust-version specified in the Cargo.toml of the
    ///   project. Note that the first version to support rust-version is 2021.
    /// * workspace - The first Rust version to support workspaces.
    /// * rustc - The version reported by your local rustc.
    #[arg(long)]
    latest: Option<String>,
    /// Command to test with.
    ///
    /// This is run through rustup run <version> <command>, the default command
    /// is cargo build --all-features. The command will be run with the argument
    /// --manifest-path <path>, which will be the path to the Cargo.toml of the
    /// package being built.
    command: Vec<String>,
}

pub(crate) fn entry<'repo>(with_repos: &mut WithRepos<'repo>, opts: &Opts) -> Result<()> {
    with_repos.run(
        "find msrv",
        format_args!("msrv: {opts:?}"),
        |scope, cx, repo| {
            scope.activity("probing toolchains");
            msrv(scope, cx, repo, opts)
        },
    )?;

    Ok(())
}

#[tracing::instrument(skip_all)]
fn msrv(scope: &Scope, cx: &Ctxt<'_>, repo: &Repo, opts: &Opts) -> Result<()> {
    let crates = repo.workspace(cx)?;
    let manifest = crates.primary_package()?;
    let primary = manifest.ensure_package()?;

    let current_dir = cx.to_path(repo.path());
    let rust_version = primary.rust_version();

    let opts_earliest = parse_minor_version(cx, opts.earliest.as_deref(), rust_version.as_ref())?;
    let opts_latest = parse_minor_version(cx, opts.latest.as_deref(), rust_version.as_ref())?;

    let earliest = opts_earliest.or(rust_version).unwrap_or(EARLIEST);

    let latest = opts_latest
        .or(cx.rustc_version)
        .or(rust_version)
        .unwrap_or(LATEST)
        .max(earliest);

    let cargo_lock = cx.to_path(manifest.dir().join("Cargo.lock"));
    let cargo_lock_original = cargo_lock.with_extension("lock.original");

    tracing::debug!("Testing Rust {earliest}-{latest}");
    let mut candidates = Bisect::new(earliest, latest);

    let mut restore = Restore::default();

    let mut packages = Vec::new();

    for manifest in crates.packages() {
        let Some(p) = manifest.as_package() else {
            continue;
        };

        if !p.is_publish() && !opts.include_no_publish {
            continue;
        }

        packages.push((manifest, p));
    }

    while let Some(version) = candidates.current() {
        let version_string = version.to_string();

        let output = Command::new("rustup")
            .args(["run", &version_string, "rustc", "--version"])
            .lookup()
            .stdout(Stdio::null())
            .output()?;

        if !output.status.success() {
            scope
                .step(format!("installing Rust {version}"))
                .run(|step| {
                    let _bridge = tui::enter_scope(step);

                    let status = Command::new("rustup")
                        .args([
                            "toolchain",
                            "install",
                            "--profile",
                            "minimal",
                            &version_string,
                        ])
                        .stdin(Stdio::null())
                        .status_in_tui()?;

                    if !status.success() {
                        return Err(Error::new(Message::MsrvInstallFailed {
                            version: version.to_string(),
                        }));
                    }

                    Ok(())
                })?;
        }

        for manifest in crates.manifests() {
            let original = manifest.path().with_extension("toml.original");
            let original_path = cx.to_path(original);
            let manifest_path = cx.to_path(manifest.path());

            let mut manifest = manifest.clone();

            let mut save = false;

            if !opts.no_remove_dev_dependencies {
                tracing::debug!("{}: Removing dev-dependencies", manifest_path.tilde());
                save |= manifest.remove_all(cargo::DEV_DEPENDENCIES);
            }

            if let Some(mut package) = manifest.as_package_mut() {
                if !package.as_ref().is_publish() && version < NO_PUBLISH_VERSION_OMIT {
                    tracing::debug!(
                        "{}: Setting version = \"0.0.0\" (since publish = false and rust-version=\"{version}\" is less than {NO_PUBLISH_VERSION_OMIT})",
                        manifest_path.tilde()
                    );
                    save |= package.set_version("0.0.0");
                }

                if version < RUST_VERSION_SUPPORTED {
                    tracing::debug!(
                        "{}: Removing rust-version (since rust-version=\"{version}\" is less than {RUST_VERSION_SUPPORTED})",
                        manifest_path.tilde()
                    );
                    save |= package.remove_rust_version();
                } else {
                    tracing::debug!(
                        "{}: Setting rust-version=\"{version}\"",
                        manifest_path.tilde()
                    );
                    save |= package.set_rust_version(&version);
                }
            }

            if save {
                tracing::debug!("Saving {}", manifest.path());
                let content = manifest.to_toml_string().into_bytes();
                replace_temporarily(&mut restore, &manifest_path, &original_path, content)?;
            }
        }

        if !opts.keep_cargo_lock && cargo_lock.is_file() {
            move_aside(&mut restore, &cargo_lock, &cargo_lock_original)?;
        }

        let builds = try_version(scope, version, packages.len(), |step, index| {
            let Some((manifest, package)) = packages.get(index) else {
                return Ok(None);
            };

            let name = package.name()?;
            let manifest_path = cx.to_path(manifest.path());

            let mut rustup = Command::new("rustup");
            rustup.args(["run", &version_string, "--"]);

            if !opts.command.is_empty() {
                rustup.args(&opts.command[..]);
            } else {
                rustup.args(DEFAULT_COMMAND.iter().copied());
            }

            rustup.args([OsStr::new("--manifest-path"), manifest_path.as_os_str()]);
            rustup.current_dir(&current_dir);

            // What is printed is only shown with `--verbose`, since it is
            // expected for some versions to fail.
            let status = crate::cargo::runner::run_with(
                step,
                &mut rustup,
                crate::cargo::runner::RunOptions {
                    step_prefix: Some(name),
                    quiet: true,
                    ..Default::default()
                },
            )
            .context(Message::MsrvRustupRun)?
            .status;

            Ok((!status.success()).then(|| format!("{name} ({})", tui::describe_status(status))))
        })?;

        if builds {
            candidates.ok();
        } else {
            candidates.fail();
        }

        restore.restore()?;
    }

    let Some(version) = candidates.get() else {
        return Err(Error::new(Message::MsrvNotFound));
    };

    scope.result(format!("Rust {version}"));

    if version >= RUST_VERSION_SUPPORTED {
        cx.change(Change::SetRustVersion {
            repo: (**repo).clone(),
            version,
        })?;
    } else {
        cx.change(Change::RemoveRustVersion {
            repo: (**repo).clone(),
            version,
        })?;
    }

    Ok(())
}

/// Run `build` for each of `total` packages as a step which tells whether
/// `version` builds them. It returns a description of those which don't.
fn try_version(
    scope: &Scope,
    version: RustVersion,
    total: usize,
    mut build: impl FnMut(&Scope, usize) -> Result<Option<String>>,
) -> Result<bool> {
    let step = scope.step(format!("Rust {version}"));
    let mut failed = Vec::new();

    for index in 0..total {
        if total > 1 {
            step.progress(index, total);
        }

        match build(&step, index) {
            Ok(description) => failed.extend(description),
            Err(error) => {
                step.fail_with(&error);
                return Err(error);
            }
        }
    }

    if !failed.is_empty() {
        step.result(format!("does not build {}", failed.join(", ")));
        step.fail();
        return Ok(false);
    }

    step.result("builds");
    step.ok();
    Ok(true)
}

/// Move `path` aside to `original`, to be moved back by `restore`.
fn move_aside(restore: &mut Restore, path: &Path, original: &Path) -> Result<()> {
    check_leftover(path, original)?;
    move_paths(path, original)?;
    restore.insert(original, path);
    Ok(())
}

/// Replace `path` with `content` until restored, keeping the original at
/// `original`. It is only restored if `path` still has `content` by then.
fn replace_temporarily(
    restore: &mut Restore,
    path: &Path,
    original: &Path,
    content: Vec<u8>,
) -> Result<()> {
    check_leftover(path, original)?;
    move_paths(path, original)?;

    if let Err(error) = fs::write(path, &content) {
        if let Err(e) = move_paths(original, path) {
            tracing::error!("Failed to restore {}: {}", path.tilde(), e.display_chain());
        }

        return Err(error).with_context(|| Message::Path(path.to_owned()));
    }

    restore.insert_written(original, path, content);
    Ok(())
}

fn check_leftover(path: &Path, original: &Path) -> Result<()> {
    if original.exists() {
        return Err(Error::new(Message::MsrvLeftoverBackup {
            original: original.to_owned(),
            path: path.to_owned(),
        }));
    }

    Ok(())
}

fn parse_minor_version(
    cx: &Ctxt<'_>,
    string: Option<&str>,
    rust_version: Option<&RustVersion>,
) -> Result<Option<RustVersion>> {
    Ok(match string {
        Some("rustc") => cx.rustc_version,
        Some("2018") => Some(cargo::rust_version::EDITION_2018),
        Some("2021") => Some(cargo::rust_version::EDITION_2021),
        Some("2024") => Some(cargo::rust_version::EDITION_2024),
        Some("workspace") => Some(cargo::rust_version::WORKSPACE),
        Some("rust-version") => rust_version.copied(),
        Some(n) => Some(RustVersion::new(
            1,
            n.parse().context(Message::InvalidMinorVersion)?,
        )),
        None => None,
    })
}

struct Bisect {
    versions: HashMap<u64, bool>,
    earliest: u64,
    current: u64,
    latest: u64,
}

impl Bisect {
    fn new(earliest: RustVersion, latest: RustVersion) -> Self {
        Self {
            versions: HashMap::new(),
            earliest: earliest.minor,
            current: midpoint(earliest.minor, latest.minor),
            latest: latest.minor,
        }
    }

    /// Get the next version that needs to be tested.
    fn current(&self) -> Option<RustVersion> {
        if self.versions.contains_key(&self.current) {
            return None;
        }

        Some(RustVersion::new(1, self.current))
    }

    /// Return a successfully tested version.
    fn get(&self) -> Option<RustVersion> {
        if *self.versions.get(&self.current)? {
            return Some(RustVersion::new(1, self.current));
        }

        None
    }

    fn ok(&mut self) {
        self.versions.insert(self.current, true);
        self.latest = self.current;
        self.current = midpoint(self.earliest, self.latest);
    }

    fn fail(&mut self) {
        self.versions.insert(self.current, false);
        self.earliest = (self.current + 1).min(self.latest);
        self.current = midpoint(self.earliest, self.latest);
    }
}

fn midpoint(start: u64, end: u64) -> u64 {
    (start + (end - start) / 2).clamp(start, end)
}

#[cfg(test)]
mod tests;
