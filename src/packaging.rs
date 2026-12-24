use core::fmt;
use core::str::FromStr;

use std::collections::HashMap;
#[cfg(not(unix))]
use std::env::consts::EXE_EXTENSION;
use std::env::consts::EXE_SUFFIX;
use std::iter;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::error::{Context, Error, Message, Result};
use fanfare::Scope;
use relative_path::{RelativePath, RelativePathBuf};
use terrarium::{Filesystem, Metadata};

use crate::cargo;
use crate::config::PackageFile;
use crate::ctxt::Ctxt;
use crate::glob::Glob;
use crate::model::Repo;
use crate::tilde::Tilde;
use crate::workspace;

/// Filesystem mode for regular files.
const REGULAR_FILE: u16 = 0o100000;

/// Trait used for interacting with packagers.
pub(crate) trait Packager {
    /// The "default" binary location, which is a directory in the package.
    fn binary_dir(&self) -> &'static str;

    /// Whether paths which only differ in case are the same file once
    /// installed.
    fn ignores_case(&self) -> bool {
        false
    }

    /// Install a binary at `dest`, which is in the binary location. Binaries are
    /// assumed to be files that should have executable permissions.
    fn add_binary(&mut self, source: &Path, dest: &RelativePath) -> Result<()>;

    /// Install a single file.
    fn add_file(&mut self, file: &PackageFile, source: &Path, dest: &RelativePath) -> Result<()>;
}

/// Collect the files to install based on the repo configuration, listing them
/// if `verbose` is set.
pub(crate) fn install_files(
    scope: &Scope,
    packager: &mut dyn Packager,
    cx: &Ctxt<'_>,
    repo: &Repo,
    verbose: bool,
) -> Result<()> {
    scope.step("collecting files").run(|scope| {
        let (files, missing) = collect_files(scope, packager, cx, repo, verbose, |manifest_dir| {
            cargo::target_dir(scope, manifest_dir)
        })?;

        if missing > 0 {
            return Err(Message::PackagingErrors { missing }.into());
        }

        scope.result(match files {
            1 => "1 file".to_owned(),
            files => format!("{files} files"),
        });

        Ok::<_, Error>(())
    })
}

/// Returns how many files were added, and how many binaries are missing.
///
/// `target_dir` finds the directory cargo builds into when run in the given
/// directory.
fn collect_files(
    scope: &Scope,
    packager: &mut dyn Packager,
    cx: &Ctxt<'_>,
    repo: &Repo,
    verbose: bool,
    target_dir: impl FnOnce(&Path) -> PathBuf,
) -> Result<(usize, usize)> {
    let add = |path: &Path, dest: &dyn fmt::Display| {
        scope.activity(path.tilde());

        if verbose {
            let _logs = scope.span().entered();
            tracing::info!(target: "kick", "{} -> {dest}", path.tilde());
        }
    };

    let crates = repo.workspace(cx)?;

    let config = cx.config.package_binaries(repo);

    let mut dests = Destinations::new(packager.ignores_case());
    let mut files = 0usize;
    let mut missing = 0usize;

    if config.enabled.unwrap_or(false) {
        let release = target_dir(&workspace::manifest_dir(cx, repo)).join("release");

        for manifest in crates.packages() {
            for target in manifest.bin_targets(cx)? {
                let name = target.name;

                if config.exclude.contains(&name) {
                    tracing::debug!(?name, "Skipping excluded binary");
                    continue;
                }

                let path = release.join(format!("{name}{EXE_SUFFIX}"));

                if !cx.fs.is_file(&path) {
                    tracing::error!("Binary not found: {}", path.tilde());
                    missing = missing.saturating_add(1);
                    continue;
                }

                add(&path, &format_args!("binary `{name}`"));

                let dest =
                    RelativePath::new(packager.binary_dir()).join(format!("{name}{EXE_SUFFIX}"));

                let package = manifest.ensure_package()?.name()?;
                dests.insert(&dest, format!("the binary `{name}` of `{package}`"))?;

                packager
                    .add_binary(&path, &dest)
                    .with_context(|| Message::Path(path.clone()))?;

                files = files.saturating_add(1);
            }
        }
    }

    for file in cx.config.package_files(repo) {
        let from = cx.to_path(repo.path());

        let source = RelativePath::new(&file.source);
        let glob = Glob::new(cx.fs, &from, source)?;
        let mut matched = false;

        for source in glob.matcher() {
            let relative = source.with_context(|| Message::ListingDir(from.clone()))?;

            let Some(file_name) = relative.file_name() else {
                return Err(Message::DeployMissingFileName {
                    path: relative.to_string(),
                }
                .into());
            };

            let path = cx.to_path(repo.path().join(&relative));
            let dest = file_dest(&file.dest, file_name, glob.has_wildcard());

            add(&path, &dest);
            dests.insert(&dest, path.tilde().to_string())?;

            packager
                .add_file(file, &path, &dest)
                .with_context(|| Message::Path(path.clone()))?;

            files = files.saturating_add(1);
            matched = true;
        }

        if !matched {
            return Err(Message::PackageNoFilesMatched {
                pattern: file.source.to_string(),
            }
            .into());
        }
    }

    Ok((files, missing))
}

/// Something which is installed at a path of a package.
#[derive(Clone)]
struct Installed {
    dest: RelativePathBuf,
    what: String,
}

/// What is installed at each path of a package.
struct Destinations {
    ignore_case: bool,
    files: HashMap<String, Installed>,
    /// The first file in each directory, including those further down.
    directories: HashMap<String, Installed>,
}

impl Destinations {
    fn new(ignore_case: bool) -> Self {
        Self {
            ignore_case,
            files: HashMap::new(),
            directories: HashMap::new(),
        }
    }

    /// Add `what` at `dest`, which fails if there already is something there.
    /// One would otherwise replace the other when the package is installed.
    ///
    /// Also fails if a file would have to be a directory for another one, since
    /// such a package can't be installed.
    fn insert(&mut self, dest: &RelativePath, what: String) -> Result<()> {
        let dest = dest.normalize();

        let key = if self.ignore_case {
            dest.as_str().chars().flat_map(char::to_lowercase).collect()
        } else {
            dest.as_str().to_owned()
        };

        let new = Installed { dest, what };

        if let Some(first) = self.files.get(&key) {
            return Err(Message::PackageDuplicateDestination {
                dest: new.dest.into_string(),
                first: first.what.clone(),
                second: new.what,
            }
            .into());
        }

        if let Some(nested) = self.directories.get(&key) {
            return Err(file_and_directory(&new, nested));
        }

        let directories = iter::successors(RelativePath::new(&key).parent(), |dir| dir.parent())
            .take_while(|dir| !dir.as_str().is_empty());

        for dir in directories {
            if let Some(file) = self.files.get(dir.as_str()) {
                return Err(file_and_directory(file, &new));
            }

            self.directories
                .entry(dir.as_str().to_owned())
                .or_insert_with(|| new.clone());
        }

        self.files.insert(key, new);
        Ok(())
    }
}

/// The error for a `file` which is at the path of a directory that `nested` is
/// in.
fn file_and_directory(file: &Installed, nested: &Installed) -> Error {
    Message::PackageFileAndDirectory {
        dest: file.dest.to_string(),
        file: file.what.clone(),
        nested_dest: nested.dest.to_string(),
        nested: nested.what.clone(),
    }
    .into()
}

/// Where a file is installed, which is in the directory `dest` for a wildcard
/// or if `dest` ends with a `/` or has no file name, and otherwise at `dest`.
fn file_dest(dest: &RelativePath, file_name: &str, wildcard: bool) -> RelativePathBuf {
    if wildcard || dest.as_str().ends_with('/') || dest.file_name().is_none() {
        dest.join(file_name)
    } else {
        dest.to_owned()
    }
}

/// If a file installed at `dest` is configuration, which an upgrade should keep
/// if it was edited.
pub(crate) fn is_config(dest: &RelativePath) -> bool {
    dest.normalize().starts_with("etc")
}

/// Fold a description into a single line.
pub(crate) fn single_line(description: &str) -> String {
    let mut out = String::with_capacity(description.len());

    for word in description
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|word| !word.is_empty())
    {
        if !out.is_empty() {
            out.push(' ');
        }

        out.push_str(word);
    }

    out
}

/// Replace what a description of several lines can't have in a `.deb` or
/// `.rpm`, which is any control character besides line feeds and tabs.
pub(crate) fn multi_line(description: &str) -> String {
    description
        .replace("\r\n", "\n")
        .replace(|c: char| c.is_control() && !matches!(c, '\n' | '\t'), " ")
}

#[derive(Default, Clone, Copy)]
pub(crate) struct Mode {
    raw: u16,
}

impl Mode {
    /// The default executable mode.
    pub(crate) const EXECUTABLE: Self = Self { raw: 0o755 };

    /// The default read-write mode.
    #[cfg(any(test, not(unix)))]
    pub(crate) const READ_WRITE: Self = Self { raw: 0o644 };

    /// Check if the mode is executable.
    pub(crate) fn is_executable(self) -> bool {
        self.raw & 0o111 != 0
    }

    /// Coerce into a raw mode for unix regular files.
    pub(crate) fn regular_file(self) -> u16 {
        REGULAR_FILE | self.raw
    }

    /// Get as raw permissions without type information.
    pub(crate) fn permissions(self) -> u32 {
        self.raw as u32
    }
}

impl FromStr for Mode {
    type Err = Error;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        let raw = u16::from_str_radix(s, 8).with_context(|| Message::InvalidOctalMode {
            input: s.to_owned(),
        })?;

        if raw & 0o777 != raw {
            return Err(Message::InvalidFileModeBits {
                raw: u32::from(raw),
            }
            .into());
        }

        Ok(Self { raw })
    }
}

impl fmt::Debug for Mode {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:o}", self.raw)
    }
}

#[cfg(unix)]
fn infer_mode_from_meta(m: &Metadata, _: &Path) -> Result<(Mode, bool)> {
    use terrarium::unix::PermissionsExt;

    if !m.is_file() {
        return Err(Message::NotAFile.into());
    }
    let mode = m.permissions().mode() as u16;
    Ok((Mode { raw: mode & 0o777 }, mode & 0o111 != 0))
}

#[cfg(not(unix))]
fn infer_mode_from_meta(_: &Metadata, path: &Path) -> Result<(Mode, bool)> {
    if path.extension().and_then(|s| s.to_str()) == Some(EXE_EXTENSION) {
        Ok((Mode::EXECUTABLE, true))
    } else {
        Ok((Mode::READ_WRITE, false))
    }
}

/// Infer mode from path.
pub(crate) fn infer(fs: &Filesystem, path: &Path) -> Result<Infer> {
    infer_mode_inner(fs, path).with_context(|| Message::Path(path.to_owned()))
}

fn infer_mode_inner(fs: &Filesystem, path: &Path) -> Result<Infer> {
    let m = fs
        .metadata(path)
        .with_context(|| Message::ReadingMetadata(path.to_owned()))?;
    let (mode, is_exe) = infer_mode_from_meta(&m, path)?;

    Ok(Infer {
        mode,
        is_exe,
        size: m.len(),
        mtime: m.modified().ok().map(SystemTime::from),
    })
}

/// Inferred file information.
pub(crate) struct Infer {
    pub(crate) mode: Mode,
    pub(crate) is_exe: bool,
    pub(crate) size: u64,
    pub(crate) mtime: Option<SystemTime>,
}

#[cfg(test)]
mod tests;
