use std::collections::{BTreeSet, HashMap};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use clap::Parser;
use fanfare::Scope;
use relative_path::RelativePath;
use terrarium::Filesystem;

use crate::cargo::rust_version::NO_PUBLISH_VERSION_OMIT;
use crate::cargo::{self, Manifest, RustVersion};
use crate::changes::Change;
use crate::cli::WithRepos;
use crate::ctxt::{Ctxt, Paths};
use crate::error::{Context, Error, Message, Result};
use crate::model::Repo;
use crate::process::{self, Command};
use crate::restore::Restore;
use crate::tilde::Tilde;
use crate::utils::move_paths;
use crate::workspace::Crates;

/// Oldest version where rust-version was introduced.
const RUST_VERSION_SUPPORTED: RustVersion = RustVersion::new(1, 56);
/// Oldest version to test by default.
const EARLIEST: RustVersion = RUST_VERSION_SUPPORTED;
/// Final fallback version to use if *nothing* else can be figured out.
const LATEST: RustVersion = RustVersion::new(1, 68);
/// The name of the lock file cargo keeps next to a workspace root.
const CARGO_LOCK: &str = "Cargo.lock";
/// Default command to build.
const DEFAULT_COMMAND: &[&str] = &["cargo", "build", "--all-features"];

#[derive(Default, Debug, Clone, Parser)]
pub(crate) struct Opts {
    /// Keep the existing Cargo.lock file. By default the one of the workspace
    /// is moved out of the way, to test that version selection selects a
    /// version of all dependencies which can compile.
    #[arg(long)]
    keep_cargo_lock: bool,
    /// Do not remove [dev-dependencies].
    #[arg(long)]
    no_remove_dev_dependencies: bool,
    /// By default, packages which are publish = false will not be built. This
    /// causes such packages to be included.
    #[arg(long)]
    include_no_publish: bool,
    /// Earliest minor version to test. Default is the rust-version of the
    /// project if it has one, else 2021.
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
    let rust_version = primary.rust_version(crates);

    let opts_earliest = parse_minor_version(cx, opts.earliest.as_deref(), rust_version.as_ref())?;
    let opts_latest = parse_minor_version(cx, opts.latest.as_deref(), rust_version.as_ref())?;

    let earliest = opts_earliest.or(rust_version).unwrap_or(EARLIEST);

    let latest = opts_latest
        .or(cx.rustc_version)
        .or(rust_version)
        .unwrap_or(LATEST)
        .max(earliest);

    tracing::debug!("Testing Rust {earliest}-{latest}");
    let mut candidates = Bisect::new(earliest, latest);

    let mut restore = Restore::new(cx.fs);

    let mut packages = Vec::new();

    for manifest in crates.packages() {
        let Some(p) = manifest.as_package() else {
            continue;
        };

        if !p.is_publish(crates) && !opts.include_no_publish {
            continue;
        }

        packages.push((manifest, p));
    }

    let cargo_locks = if opts.keep_cargo_lock {
        BTreeSet::new()
    } else {
        let manifests = packages.iter().map(|&(manifest, _)| manifest);
        cargo_locks(cx.fs, cx.paths, repo.path(), crates, manifests)
    };

    while let Some(version) = candidates.current() {
        let version_string = version.to_string();

        let output = Command::new("rustup")
            .args(["run", &version_string, "rustc", "--version"])
            .lookup()
            .stdout(Stdio::null())
            .output(scope)?;

        if !output.status.success() {
            scope
                .step(format!("installing Rust {version}"))
                .run(|step| {
                    let status = Command::new("rustup")
                        .args([
                            "toolchain",
                            "install",
                            "--profile",
                            "minimal",
                            &version_string,
                        ])
                        .stdin(Stdio::null())
                        .status_captured(step)?;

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
                if !package.as_ref().is_publish(crates) && version < NO_PUBLISH_VERSION_OMIT {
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
                replace_temporarily(cx.fs, &mut restore, &manifest_path, &original_path, content)?;
            }
        }

        for path in cargo_locks.iter().filter(|path| cx.fs.is_file(path)) {
            move_aside(
                cx.fs,
                &mut restore,
                path,
                &path.with_extension("lock.original"),
            )?;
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

            Ok((!status.success())
                .then(|| format!("{name} ({})", process::describe_status(status))))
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

/// The paths of the `Cargo.lock` files Cargo uses for the given packages of
/// the repo in `repo`, one for each workspace they are in.
fn cargo_locks<'a>(
    fs: &Filesystem,
    paths: Paths<'_>,
    repo: &RelativePath,
    crates: &Crates,
    packages: impl IntoIterator<Item = &'a Manifest>,
) -> BTreeSet<PathBuf> {
    let mut locks = BTreeSet::new();

    for manifest in packages {
        let root = crates
            .workspace_of(manifest.dir())
            .and_then(|(index, _)| crates.manifests().nth(index));

        let path = match root {
            Some(root) => paths.to_path(root.dir().join(CARGO_LOCK)),
            // The package might be in a workspace which isn't loaded.
            None => closest_lock(fs, paths, repo, manifest.dir())
                .unwrap_or_else(|| paths.to_path(manifest.dir().join(CARGO_LOCK))),
        };

        locks.insert(path);
    }

    locks
}

/// The lock file in `dir`, or the closest parent with one in the repo.
fn closest_lock(
    fs: &Filesystem,
    paths: Paths<'_>,
    repo: &RelativePath,
    dir: &RelativePath,
) -> Option<PathBuf> {
    let repo = repo.normalize();
    let dir = dir.normalize();
    let mut current = Some(dir.as_relative_path());

    while let Some(dir) = current.filter(|dir| dir.starts_with(&repo)) {
        let path = paths.to_path(dir.join(CARGO_LOCK));

        if fs.is_file(&path) {
            return Some(path);
        }

        current = dir.parent();
    }

    None
}

/// Move `path` aside to `original`, to be moved back by `restore`.
fn move_aside(fs: &Filesystem, restore: &mut Restore, path: &Path, original: &Path) -> Result<()> {
    check_leftover(fs, path, original)?;
    move_paths(fs, path, original)?;
    restore.insert(original, path);
    Ok(())
}

/// Replace `path` with `content` until restored, keeping the original at
/// `original`. It is only restored if `path` still has `content` by then.
fn replace_temporarily(
    fs: &Filesystem,
    restore: &mut Restore,
    path: &Path,
    original: &Path,
    content: Vec<u8>,
) -> Result<()> {
    check_leftover(fs, path, original)?;
    move_paths(fs, path, original)?;

    if let Err(error) = fs.write(path, &content) {
        if let Err(e) = move_paths(fs, original, path) {
            tracing::error!("Failed to restore {}: {}", path.tilde(), e.display_chain());
        }

        return Err(error).with_context(|| Message::Path(path.to_owned()));
    }

    restore.insert_written(original, path, content);
    Ok(())
}

fn check_leftover(fs: &Filesystem, path: &Path, original: &Path) -> Result<()> {
    if fs.exists(original) {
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
            current: u64::midpoint(earliest.minor, latest.minor),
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
        self.current = u64::midpoint(self.earliest, self.latest);
    }

    fn fail(&mut self) {
        self.versions.insert(self.current, false);
        self.earliest = self.current.saturating_add(1).min(self.latest);
        self.current = u64::midpoint(self.earliest, self.latest);
    }
}

#[cfg(test)]
mod tests;
