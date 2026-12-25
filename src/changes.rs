use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt;
use std::io::{self, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use fanfare::{Scope, Task};
use musli::storage::Encoding;
use musli::{Decode, Encode};
use nondestructive::yaml;
use relative_path::{RelativePath, RelativePathBuf};
use semver::Version;
use similar::{ChangeTag, TextDiff};
use termcolor::{Color, ColorSpec, WriteColor};
use terrarium::Filesystem;

use crate::cargo::{Manifest, Package, RustVersion};
use crate::cli::check::cargo::CargoKey;
use crate::cli::check::ci::ActionExpected;
use crate::cli::publish::CircularDev;
use crate::commands::Colors;
use crate::config::Replaced;
use crate::ctxt::Ctxt;
use crate::edits::{self, Edits};
use crate::error::{Context, Error, Message, Result};
use crate::file::{File, LineColumn};
use crate::manifest::fix::UpdatedFile;
use crate::model::RepoRef;
use crate::overlay::{self, Expected, PendingWrite};
use crate::system::Git;
use crate::tilde::Tilde;
use crate::version_groups::{PackageVersion, package_version};
use crate::workspace::{CARGO_TOML, Crates};

use self::actions::{Actions, Cargo, SystemCargo};

mod actions;

const ENCODING: Encoding = Encoding::new();

/// Prefix of staged changes which record the checkout they were staged for
/// and the files they expect, which can never start a file holding only a
/// list of changes as written by older versions of kick.
const MAGIC: &[u8] = b"\0kick\x03";

/// Prefix of staged changes written by older versions of kick which record
/// the files they expect but not the checkout they were staged for.
const MAGIC_V2: &[u8] = b"\0kick\x02";

/// Changes staged in `changes.gz`.
#[derive(Default)]
pub(crate) struct Staged {
    /// The staged changes.
    pub(crate) changes: Vec<ChangeWrapper>,
    /// The content each file written by the changes is expected to have.
    pub(crate) expected: Vec<Expected>,
    /// The checkout the changes were staged for, `None` if staged by an older
    /// version of kick.
    pub(crate) target: Option<Target>,
    /// If the files written by the changes are verified against `expected`
    /// when loaded, which is not the case when staged by the oldest versions
    /// of kick.
    pub(crate) verified: bool,
}

/// The checkout staged changes are written into.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub(crate) struct Target {
    /// The canonical project root that paths of the changes are relative to.
    pub(crate) root: PathBuf,
    /// The canonical git worktree that the repo the changes were computed in
    /// is redirected to, if any.
    pub(crate) worktree: Option<PathBuf>,
}

impl Target {
    /// The target for the project at `root`, with paths of the repo being
    /// worked on redirected to the git worktree at `worktree`.
    pub(crate) fn new(fs: &Filesystem, root: &Path, worktree: Option<&Path>) -> Self {
        Self {
            root: canonicalize(fs, root),
            worktree: worktree.map(|path| canonicalize(fs, path)),
        }
    }

    /// The directory files are written into.
    fn checkout(&self) -> &Path {
        self.worktree.as_deref().unwrap_or(&self.root)
    }
}

fn canonicalize(fs: &Filesystem, path: &Path) -> PathBuf {
    fs.canonicalize(path).unwrap_or_else(|_| path.to_owned())
}

/// Canonicalize a path to a file which might not exist yet, nor the directories
/// it is in.
fn canonicalize_new(fs: &Filesystem, path: &Path) -> PathBuf {
    if let Ok(path) = fs.canonicalize(path) {
        return path;
    }

    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => canonicalize_new(fs, parent).join(name),
        _ => path.to_owned(),
    }
}

/// Where staged changes are kept for a project.
pub(crate) struct ChangesFile {
    pub(crate) fs: Filesystem,
    /// The file staged changes are written to.
    pub(crate) path: PathBuf,
    /// Where older versions of kick kept them, read while `path` does not
    /// exist and removed once kick next saves or clears staged changes.
    pub(crate) legacy: Option<PathBuf>,
    /// The checkout the changes are staged for.
    pub(crate) target: Target,
}

impl ChangesFile {
    /// Locate the staged changes for `target` under the user's state directory
    /// `state`, or the global repos' when `global` is set. `legacy` is the
    /// directory older versions of kick wrote them to.
    ///
    /// Changes staged in a git worktree are kept apart from those of the
    /// checkout it is a worktree of, since they are written into it.
    pub(crate) fn new(
        fs: &Filesystem,
        state: Option<&Path>,
        target: Target,
        global: bool,
        legacy: &Path,
    ) -> Self {
        let legacy = legacy.join("changes.gz");

        let Some(state) = state else {
            return Self {
                fs: fs.clone(),
                path: legacy,
                legacy: None,
                target,
            };
        };

        let path = match (&target.worktree, global) {
            (None, true) => state.join("global-changes.gz"),
            (None, false) => state
                .join("projects")
                .join(format!("{}.gz", escape_path(&target.root))),
            // NB: An escaped absolute path never starts with `global-`.
            (Some(worktree), true) => state
                .join("projects")
                .join(format!("global-{}.gz", escape_path(worktree))),
            (Some(worktree), false) => state
                .join("projects")
                .join(format!("{}.gz", escape_path(worktree))),
        };

        // Older versions of kick never kept changes apart for a worktree.
        let legacy = target.worktree.is_none().then_some(legacy);

        Self {
            fs: fs.clone(),
            path,
            legacy,
            target,
        }
    }

    /// Load staged changes, falling back to the legacy file.
    ///
    /// Errors if they were staged for a different checkout than this one, so
    /// that they are never written into a checkout they were not computed
    /// against.
    pub(crate) fn load(&self) -> Result<Option<Staged>> {
        let path = match &self.legacy {
            Some(legacy) if !self.fs.exists(&self.path) && self.fs.exists(legacy) => legacy,
            _ => &self.path,
        };

        let Some(staged) =
            load_changes(&self.fs, path).with_context(|| Message::Path(path.to_owned()))?
        else {
            return Ok(None);
        };

        if let Some(target) = &staged.target
            && *target != self.target
        {
            return Err(Message::ChangesStagedForOtherCheckout {
                path: path.to_owned(),
                staged: target.checkout().to_owned(),
                current: self.target.checkout().to_owned(),
            }
            .into());
        }

        Ok(Some(staged))
    }

    /// Save staged changes, removing the legacy file.
    pub(crate) fn save(&self, changes: &[ChangeWrapper], expected: &[Expected]) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            self.fs
                .create_dir_all(parent)
                .with_context(|| Message::CreatingDir(parent.to_owned()))?;
        }

        save_changes(&self.fs, changes, expected, &self.target, &self.path)
            .with_context(|| Message::Path(self.path.clone()))?;
        self.remove_legacy()
    }

    /// Remove any staged changes.
    pub(crate) fn clear(&self) -> Result<()> {
        remove_if_exists(&self.fs, &self.path)?;
        self.remove_legacy()
    }

    fn remove_legacy(&self) -> Result<()> {
        match &self.legacy {
            Some(legacy) => remove_if_exists(&self.fs, legacy),
            None => Ok(()),
        }
    }
}

fn remove_if_exists(fs: &Filesystem, path: &Path) -> Result<()> {
    match fs.remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| Message::RemovingFile(path.to_owned())),
    }
}

/// Escape a path into a single readable file name, percent-encoding every
/// byte other than ASCII alphanumerics, `-`, `.` and `_`.
pub(crate) fn escape_path(path: &Path) -> String {
    use std::fmt::Write as _;

    let path = path.to_string_lossy();
    let mut out = String::with_capacity(path.len());

    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_') {
            out.push(b as char);
        } else {
            _ = write!(out, "%{b:02X}");
        }
    }

    out
}

/// Load staged changes from the given path.
pub(crate) fn load_changes(fs: &Filesystem, path: &Path) -> Result<Option<Staged>> {
    use std::io::Read;

    use flate2::read::GzDecoder;

    let f = match fs.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| Message::ReadingChanges(path.to_owned())),
    };

    let mut encoder = GzDecoder::new(f);

    let mut buf = Vec::new();
    encoder
        .read_to_end(&mut buf)
        .with_context(|| Message::ReadingChanges(path.to_owned()))?;

    if let Some(rest) = buf.strip_prefix(MAGIC) {
        let StagedV3 {
            changes,
            expected,
            target,
        } = ENCODING
            .from_slice_traced(rest)
            .with_context(|| Message::DecodingChanges(path.to_owned()))?;

        return Ok(Some(Staged {
            changes,
            expected,
            target: Some(target),
            verified: true,
        }));
    }

    if let Some(rest) = buf.strip_prefix(MAGIC_V2) {
        let StagedV2 { changes, expected } = ENCODING
            .from_slice_traced(rest)
            .with_context(|| Message::DecodingChanges(path.to_owned()))?;

        return Ok(Some(Staged {
            changes,
            expected,
            target: None,
            verified: true,
        }));
    }

    let changes: Vec<ChangeWrapper> = ENCODING
        .from_slice_traced(&buf)
        .with_context(|| Message::DecodingChanges(path.to_owned()))?;

    tracing::warn!(
        "{}: staged by an older version of kick, files are not verified to be unchanged since then",
        path.tilde()
    );

    Ok(Some(Staged {
        changes,
        expected: Vec::new(),
        target: None,
        verified: false,
    }))
}

/// Staged changes as stored after [`MAGIC`].
#[derive(Decode)]
struct StagedV3 {
    changes: Vec<ChangeWrapper>,
    expected: Vec<Expected>,
    target: Target,
}

/// Staged changes as stored after [`MAGIC_V2`].
#[derive(Decode)]
struct StagedV2 {
    changes: Vec<ChangeWrapper>,
    expected: Vec<Expected>,
}

/// Save staged changes to the given path.
pub(crate) fn save_changes(
    fs: &Filesystem,
    changes: &[ChangeWrapper],
    expected: &[Expected],
    target: &Target,
    path: &Path,
) -> Result<()> {
    use flate2::Compression;
    use flate2::write::GzEncoder;

    #[derive(Encode)]
    struct StagedRef<'a> {
        changes: &'a [ChangeWrapper],
        expected: &'a [Expected],
        target: &'a Target,
    }

    let mut w = GzEncoder::new(Vec::new(), Compression::default());
    w.write_all(MAGIC)
        .with_context(|| Message::WritingChanges(path.to_owned()))?;
    ENCODING
        .to_writer(
            &mut w,
            &StagedRef {
                changes,
                expected,
                target,
            },
        )
        .with_context(|| Message::EncodingChanges(path.to_owned()))?;
    let content = w
        .finish()
        .with_context(|| Message::WritingChanges(path.to_owned()))?;

    overlay::write_atomic(fs, path, &content)
        .with_context(|| Message::WritingChanges(path.to_owned()))
}

/// Save staged changes as older versions of kick did, without the checkout
/// they were staged for.
#[cfg(test)]
pub(crate) fn save_changes_v2(
    fs: &Filesystem,
    changes: &[ChangeWrapper],
    expected: &[Expected],
    path: &Path,
) -> Result<()> {
    use flate2::Compression;
    use flate2::write::GzEncoder;

    #[derive(Encode)]
    struct StagedRef<'a> {
        changes: &'a [ChangeWrapper],
        expected: &'a [Expected],
    }

    let mut w = GzEncoder::new(Vec::new(), Compression::default());
    w.write_all(MAGIC_V2)
        .with_context(|| Message::WritingChanges(path.to_owned()))?;
    ENCODING
        .to_writer(&mut w, &StagedRef { changes, expected })
        .with_context(|| Message::EncodingChanges(path.to_owned()))?;
    let content = w
        .finish()
        .with_context(|| Message::WritingChanges(path.to_owned()))?;
    fs.write(path, content)
        .with_context(|| Message::WritingChanges(path.to_owned()))?;
    Ok(())
}

/// Matches normalized filesystem paths to their owning repository index in
/// `cx.repos()`, using longest-prefix matching.
pub(crate) struct RepoMatcher {
    dirs: Vec<(usize, PathBuf)>,
}

impl RepoMatcher {
    pub(crate) fn new(cx: &Ctxt<'_>) -> Self {
        let dirs = cx
            .repos()
            .enumerate()
            .map(|(idx, repo)| (idx, overlay::key(cx.fs, &cx.to_path(repo.path()))))
            .collect();

        Self { dirs }
    }

    fn len(&self) -> usize {
        self.dirs.len()
    }

    fn buckets(&self) -> Vec<Option<usize>> {
        let mut buckets: Vec<Option<usize>> = (0..self.len()).map(Some).collect();
        buckets.push(None);
        buckets
    }

    fn match_path(&self, path: &Path) -> Option<usize> {
        self.dirs
            .iter()
            .filter(|(_, dir)| path.starts_with(dir))
            .max_by_key(|(_, dir)| dir.components().count())
            .map(|(idx, _)| *idx)
    }

    pub(crate) fn match_rel(&self, cx: &Ctxt<'_>, path: &RelativePath) -> Option<usize> {
        self.match_path(&overlay::key(cx.fs, &cx.to_path(path)))
    }

    /// How the repo with the given index is named to the user.
    fn repo_label(&self, cx: &Ctxt<'_>, index: usize) -> Option<String> {
        let repo = cx.repos().nth(index)?;
        Some(label(cx.display(repo.path())))
    }

    /// How the repo an action is made in is named to the user. If it is not in
    /// one which is configured it is named by its own directory.
    fn label(&self, cx: &Ctxt<'_>, change: &Change) -> String {
        self.match_path(&change.repo_path(cx))
            .and_then(|index| self.repo_label(cx, index))
            .unwrap_or_else(|| match change {
                Change::ReleaseCommit { path, .. }
                | Change::Publish {
                    manifest_dir: path, ..
                } => label(cx.display(path)),
                _ => label(""),
            })
    }
}

fn label(path: impl fmt::Display) -> String {
    let path = path.to_string();

    if path.is_empty() {
        String::from(".")
    } else {
        path
    }
}

fn files(count: usize) -> String {
    let s = if count == 1 { "" } else { "s" };
    format!("{count} file{s}")
}

/// Report all warnings collected in `cx`, grouped per repo and by feature so
/// each feature's note is emitted once per repo.
#[cfg(test)]
pub(crate) fn report_warnings<W>(o: &mut W, cx: &Ctxt<'_>) -> Result<()>
where
    W: ?Sized + WriteColor,
{
    let matcher = RepoMatcher::new(cx);
    let warnings = cx.warnings();
    let mut emitted = false;

    for repo_idx in matcher.buckets() {
        let repo_warnings: Vec<&Warning> = warnings
            .iter()
            .filter(|w| matcher.match_rel(cx, w.path()) == repo_idx)
            .collect();

        if repo_warnings.is_empty() {
            continue;
        }

        if emitted {
            writeln!(o).context(Message::WritingOutput)?;
        }

        report_warning_slice(o, cx, &repo_warnings)?;
        emitted = true;
    }

    Ok(())
}

fn write_lint_note<W>(o: &mut W, lint_id: &str) -> io::Result<()>
where
    W: ?Sized + WriteColor,
{
    let mut note_label = ColorSpec::new();
    note_label.set_fg(Some(Color::Cyan)).set_bold(true);

    let mut dim = ColorSpec::new();
    dim.set_dimmed(true);

    o.set_color(&note_label)?;
    write!(o, "note")?;
    o.reset()?;
    write!(o, ": lint ")?;
    o.set_color(&note_label)?;
    write!(o, "`{lint_id}`")?;
    o.reset()?;
    o.set_color(&dim)?;
    writeln!(
        o,
        " — run `kick lint show {lint_id}` to configure or disable"
    )?;
    o.reset()?;
    Ok(())
}

fn report_warning_slice<W>(o: &mut W, cx: &Ctxt<'_>, warnings: &[&Warning]) -> Result<()>
where
    W: ?Sized + WriteColor,
{
    if warnings.is_empty() {
        return Ok(());
    }

    let mut groups: Vec<(&'static str, Vec<&Warning>)> = Vec::new();

    for &warning in warnings {
        let id = warning.lint();
        if let Some((_, list)) = groups.iter_mut().find(|(g, _)| *g == id) {
            list.push(warning);
        } else {
            groups.push((id, vec![warning]));
        }
    }

    for (idx, (lint_id, group)) in groups.into_iter().enumerate() {
        if idx > 0 {
            writeln!(o).context(Message::WritingOutput)?;
        }

        for warning in group {
            report_warning(o, cx, warning)?;
        }

        write_lint_note(o, lint_id).context(Message::WritingOutput)?;
    }

    Ok(())
}

fn write_warning_head<W>(
    o: &mut W,
    message: std::fmt::Arguments<'_>,
    location: std::fmt::Arguments<'_>,
) -> io::Result<()>
where
    W: ?Sized + WriteColor,
{
    let mut warn_label = ColorSpec::new();
    warn_label.set_fg(Some(Color::Yellow)).set_bold(true);

    let mut bold = ColorSpec::new();
    bold.set_bold(true);

    let mut arrow = ColorSpec::new();
    arrow.set_fg(Some(Color::Cyan)).set_bold(true);

    o.set_color(&warn_label)?;
    write!(o, "warning")?;
    o.reset()?;
    o.set_color(&bold)?;
    writeln!(o, ": {message}")?;
    o.reset()?;

    o.set_color(&arrow)?;
    write!(o, "  --> ")?;
    o.reset()?;
    writeln!(o, "{location}")?;
    Ok(())
}

fn write_snippet<W>(o: &mut W, text: &str) -> io::Result<()>
where
    W: ?Sized + WriteColor,
{
    let mut gutter = ColorSpec::new();
    gutter.set_fg(Some(Color::Cyan));

    for line in text.lines() {
        o.set_color(&gutter)?;
        write!(o, "   | ")?;
        o.reset()?;
        writeln!(o, "{line}")?;
    }

    Ok(())
}

fn write_help<W>(o: &mut W, help: std::fmt::Arguments<'_>) -> io::Result<()>
where
    W: ?Sized + WriteColor,
{
    let mut eq = ColorSpec::new();
    eq.set_fg(Some(Color::Cyan));

    let mut help_label = ColorSpec::new();
    help_label.set_fg(Some(Color::Green)).set_bold(true);

    o.set_color(&eq)?;
    write!(o, "  = ")?;
    o.set_color(&help_label)?;
    write!(o, "help")?;
    o.reset()?;
    writeln!(o, ": {help}")?;
    Ok(())
}

/// Report a single warning.
fn report_warning<W>(o: &mut W, cx: &Ctxt<'_>, warning: &Warning) -> Result<()>
where
    W: ?Sized + WriteColor,
{
    let loc = match warning {
        Warning::ToplevelHeadings {
            file,
            range,
            line_offset,
            ..
        }
        | Warning::MissingPreceedingBr {
            file,
            range,
            line_offset,
            ..
        } => Some(temporary_line_fix(file, range.start, *line_offset)?),
        _ => None,
    };

    write_warning(o, cx, warning, loc).context(Message::WritingOutput)
}

/// The location of a warning which can't be shown without one.
fn location<T>(loc: Option<T>) -> io::Result<T> {
    loc.ok_or_else(|| io::Error::other("the location of the warning is missing"))
}

fn write_warning<W>(
    o: &mut W,
    cx: &Ctxt<'_>,
    warning: &Warning,
    loc: Option<(usize, usize, &str)>,
) -> io::Result<()>
where
    W: ?Sized + WriteColor,
{
    match warning {
        Warning::MissingReadme { path } => {
            let path = cx.to_path(path);
            write_warning_head(
                o,
                format_args!("missing README"),
                format_args!("{}", path.tilde()),
            )?;
        }
        Warning::WrongWorkflowName {
            path,
            actual,
            expected,
        } => {
            let path = cx.to_path(path);
            write_warning_head(
                o,
                format_args!("wrong workflow name: `{actual}` (expected `{expected}`)"),
                format_args!("{}", path.tilde()),
            )?;
        }
        Warning::WorkflowNotUnderstood { path, error } => {
            let path = cx.to_path(path);
            write_warning_head(
                o,
                format_args!("workflow isn't understood, so its jobs aren't checked"),
                format_args!("{}", path.tilde()),
            )?;
            write_snippet(o, error)?;
        }
        Warning::WorkflowLeftOut { path, used } => {
            let path = cx.to_path(path);
            let used = used.file_name().unwrap_or(used.as_str());
            write_warning_head(
                o,
                format_args!("workflow isn't used, since there is also `{used}`"),
                format_args!("{}", path.tilde()),
            )?;
        }
        Warning::ToplevelHeadings { path, .. } => {
            let (line, column, string) = location(loc)?;
            let path = cx.to_path(path);
            write_warning_head(
                o,
                format_args!("doc comment has toplevel headings"),
                format_args!("{}:{line}:{column}", path.tilde()),
            )?;
            write_snippet(o, string)?;
        }
        Warning::MissingPreceedingBr { path, .. } => {
            let (line, column, string) = location(loc)?;
            let path = cx.to_path(path);
            write_warning_head(
                o,
                format_args!("missing preceding `<br>`"),
                format_args!("{}:{line}:{column}", path.tilde()),
            )?;
            write_snippet(o, string)?;
        }
        Warning::MissingFeature {
            path,
            feature,
            is_fixable,
        } => {
            let path = cx.to_path(path);
            write_warning_head(
                o,
                format_args!(
                    "workflow references unknown feature `{feature}` (not defined in `Cargo.toml`)"
                ),
                format_args!("{}", path.tilde()),
            )?;

            if *is_fixable {
                write_help(
                    o,
                    format_args!(
                        "remove `{feature}` from the workflow, or run `kick check -L ci-feature-exists-fix`"
                    ),
                )?;
            } else {
                write_help(o, format_args!("remove `{feature}` from the workflow"))?;
            }
        }
        Warning::NoFeatures { path } => {
            let path = cx.to_path(path);
            write_warning_head(
                o,
                format_args!("featured build used, but crate defines no features"),
                format_args!("{}", path.tilde()),
            )?;
            write_help(
                o,
                format_args!(
                    "remove `--all-features` and `--no-default-features` from the build commands"
                ),
            )?;
        }
        Warning::MissingEmptyFeatures {
            path,
            command,
            required_features,
        } => {
            let path = cx.to_path(path);
            if required_features.is_empty() {
                write_warning_head(
                    o,
                    format_args!("missing empty features `--lib` build"),
                    format_args!("{}", path.tilde()),
                )?;
                write_help(
                    o,
                    format_args!("add `cargo {command} --lib --no-default-features`"),
                )?;
            } else {
                let req = required_features.join(",");
                write_warning_head(
                    o,
                    format_args!("missing minimal features `--lib` build (required: `{req}`)"),
                    format_args!("{}", path.tilde()),
                )?;
                write_help(
                    o,
                    format_args!(
                        "add `cargo {command} --lib --no-default-features --features {req}`"
                    ),
                )?;
            }
        }
        Warning::MissingAllFeatures { path, command } => {
            let path = cx.to_path(path);
            write_warning_head(
                o,
                format_args!("missing all features `--lib` build"),
                format_args!("{}", path.tilde()),
            )?;
            write_help(
                o,
                format_args!("add `cargo {command} --lib --all-features`"),
            )?;
        }
        Warning::UncoveredFeatures {
            path,
            features,
            required_features,
            command,
        } => {
            let path = cx.to_path(path);
            let list = features
                .iter()
                .map(|f| format!("`{f}`"))
                .collect::<Vec<_>>()
                .join(", ");
            let req_prefix = if required_features.is_empty() {
                String::new()
            } else {
                format!("{},", required_features.join(","))
            };

            if let [feature] = features.as_slice() {
                write_warning_head(
                    o,
                    format_args!("feature not covered by `--lib` builds: {list}"),
                    format_args!("{}", path.tilde()),
                )?;
                write_help(
                    o,
                    format_args!(
                        "add `cargo {command} --lib --no-default-features --features {req_prefix}{feature}`"
                    ),
                )?;
            } else {
                write_warning_head(
                    o,
                    format_args!("features not covered by `--lib` builds: {list}"),
                    format_args!("{}", path.tilde()),
                )?;
                let matrix = features.join(", ");
                write_help(
                    o,
                    format_args!(
                        "add `cargo {command} --lib --no-default-features --features {req_prefix}${{{{ matrix.feature }}}}` with `feature: [{matrix}]`"
                    ),
                )?;
            }
        }
        Warning::MsrvBuildFlags {
            path,
            command,
            has_features,
        } => {
            let path = cx.to_path(path);
            let expected = if *has_features {
                "`--lib --all-features`"
            } else {
                "`--lib`"
            };
            write_warning_head(
                o,
                format_args!("MSRV build should use {expected}: `{command}`"),
                format_args!("{}", path.tilde()),
            )?;
            write_help(o, format_args!("update the MSRV build to pass {expected}"))?;
        }
        Warning::NonLibFeatureCombo {
            path,
            command,
            is_test,
        } => {
            let path = cx.to_path(path);
            if *is_test {
                write_warning_head(
                    o,
                    format_args!("tests run with feature combinations: `{command}`"),
                    format_args!("{}", path.tilde()),
                )?;
                write_help(
                    o,
                    format_args!(
                        "use `--all-features` for tests, and test feature combinations with `cargo check --lib`"
                    ),
                )?;
            } else {
                write_warning_head(
                    o,
                    format_args!("non-`--lib` build run with feature combinations: `{command}`"),
                    format_args!("{}", path.tilde()),
                )?;
                write_help(
                    o,
                    format_args!(
                        "use `--all-features` for non-`--lib` builds, or add `--lib` if testing feature combinations"
                    ),
                )?;
            }
        }
        Warning::NonLibMissingAllFeatures {
            path,
            command,
            is_test,
        } => {
            let path = cx.to_path(path);
            if *is_test {
                write_warning_head(
                    o,
                    format_args!("tests run without `--all-features`: `{command}`"),
                    format_args!("{}", path.tilde()),
                )?;
            } else {
                write_warning_head(
                    o,
                    format_args!("non-`--lib` build run without `--all-features`: `{command}`"),
                    format_args!("{}", path.tilde()),
                )?;
            }
            write_help(o, format_args!("add `--all-features`"))?;
        }
        Warning::ManualDenyWarnings { path, command } => {
            let path = cx.to_path(path);
            write_warning_head(
                o,
                format_args!("manual `-D warnings` flag in cargo command: `{command}`"),
                format_args!("{}", path.tilde()),
            )?;
            write_help(
                o,
                format_args!(
                    "remove `-D warnings` from the command and set `RUSTFLAGS: -D warnings` and `RUSTDOCFLAGS: -D warnings` in top-level `env:`"
                ),
            )?;
        }
        Warning::ActionMissingKey {
            path,
            key,
            expected,
            doc,
            actual,
        } => {
            let path = cx.to_path(path);
            write_warning_head(
                o,
                format_args!("{key}: action missing key, expected {expected}"),
                format_args!("{}", path.tilde()),
            )?;

            match actual {
                Some(value) => {
                    let value = doc.value(*value).to_string();
                    write_snippet(o, &format!("actual:\n{value}"))?;
                }
                None => {
                    write_snippet(o, "actual: *missing value*")?;
                }
            }
        }
        Warning::ActionExpectedEmptyMapping { path, key } => {
            let path = cx.to_path(path);
            write_warning_head(
                o,
                format_args!("{key}: action expected empty mapping"),
                format_args!("{}", path.tilde()),
            )?;
        }
    }

    Ok(())
}

/// Apply every action which has not been written yet using `apply`.
///
/// Changes which are not actions are skipped, since their files are saved by
/// [`apply_changes`] before any action runs.
///
/// Actions which apply successfully are marked as written when `save` is set.
/// A failing action is logged and the remaining actions are still applied, so
/// the ones which failed stay unwritten and are kept for `kick changes`.
///
/// If a crate in the same workspace which a crate depends on failed to publish,
/// `apply` is given its name and has to fail, since publishing the crate could
/// only fail too or pick up an older version from the registry.
///
/// Returns the number of actions which failed to apply.
pub(crate) fn apply_all(
    scope: &Scope,
    changes: &mut [ChangeWrapper],
    save: bool,
    mut apply: impl FnMut(&Change, Option<&str>) -> Result<()>,
) -> usize {
    let mut failed = 0usize;
    let mut failed_crates = Vec::<&str>::new();

    for change in changes.iter_mut() {
        if change.written || !change.change.is_action() {
            continue;
        }

        let blocked = match &change.change {
            Change::Publish { depends_on, .. } => depends_on
                .iter()
                .map(String::as_str)
                .find(|dep| failed_crates.contains(dep)),
            _ => None,
        };

        match apply(&change.change, blocked) {
            Ok(()) => {
                if save {
                    change.written = true;
                }
            }
            Err(error) => {
                failed = failed.saturating_add(1);

                if let Change::Publish { name, .. } = &change.change {
                    failed_crates.push(name);
                }

                actions::log_action_error(scope, &error);
            }
        }
    }

    failed
}

fn log_error(scope: &Scope, what: impl fmt::Display, error: &Error) {
    tracing::error!("{what}: {error}");

    for cause in error.chain().skip(1) {
        tracing::error!("Caused by: {cause}");
    }

    for hint in error.hints() {
        scope.hint(hint);
    }
}

/// Report, save and apply every staged change which has not been written yet.
///
/// Every pending file write is shown as a diff. When `save` is set, the files
/// are saved with [`overlay::commit`] before any action, like a release commit
/// or publish, is applied. Unless `partial` is set, nothing is saved and no
/// action is applied if any file fails to be saved.
///
/// Returns the number of changes which failed to apply.
pub(crate) fn apply_changes<W>(
    scope: &Scope,
    o: &mut W,
    cx: &Ctxt<'_>,
    save: bool,
    partial: bool,
) -> Result<usize>
where
    W: ?Sized + WriteColor,
{
    apply_changes_with(scope, o, cx, save, partial, SystemCargo)
}

fn apply_changes_with<W>(
    scope: &Scope,
    o: &mut W,
    cx: &Ctxt<'_>,
    save: bool,
    partial: bool,
    cargo: impl Cargo,
) -> Result<usize>
where
    W: ?Sized + WriteColor,
{
    let col = Colors::new();
    let matcher = RepoMatcher::new(cx);
    let buckets = matcher.buckets();
    let warnings = cx.warnings();
    let mut changes = cx.changes_mut();
    let writes = cx.overlay.pending();
    let mut failed = 0usize;
    let mut emitted_repo = false;

    for repo_idx in &buckets {
        let repo_warnings: Vec<&Warning> = warnings
            .iter()
            .filter(|w| matcher.match_rel(cx, w.path()) == *repo_idx)
            .collect();

        let repo_changes: Vec<&Change> = changes
            .iter()
            .filter(|c| !c.written && !c.change.is_action())
            .filter(|c| matcher.match_path(&c.change.repo_path(cx)) == *repo_idx)
            .map(|c| &c.change)
            .collect();

        let repo_writes: Vec<&PendingWrite> = writes
            .iter()
            .filter(|w| !w.is_unchanged())
            .filter(|w| matcher.match_path(&w.path) == *repo_idx)
            .collect();

        if repo_warnings.is_empty() && repo_changes.is_empty() && repo_writes.is_empty() {
            continue;
        }

        if emitted_repo && !repo_warnings.is_empty() {
            writeln!(o).context(Message::WritingOutput)?;
        }

        report_warning_slice(o, cx, &repo_warnings)?;

        let mut noted_lints: Vec<&str> = Vec::new();
        for warning in &repo_warnings {
            let id = warning.lint();
            if !noted_lints.contains(&id) {
                noted_lints.push(id);
            }
        }

        let mut change_lints: Vec<&str> = Vec::new();
        for change in &repo_changes {
            apply(o, cx, change, save).context(Message::WritingOutput)?;
            change.collect_lints(&mut change_lints);
        }

        for lint_id in change_lints {
            if !noted_lints.contains(&lint_id) {
                noted_lints.push(lint_id);
                write_lint_note(o, lint_id).context(Message::WritingOutput)?;
            }
        }

        for write in repo_writes {
            write_diff(o, &col, write).context(Message::WritingOutput)?;
        }

        emitted_repo = true;
    }

    drop(warnings);

    let mut files_saved = true;

    if save {
        let commit = save_files(scope, cx, &matcher, &writes, partial);

        for conflict in &commit.conflicts {
            tracing::error!("{conflict}");
        }

        for (path, error) in &commit.errors {
            log_error(
                scope,
                format_args!("{}: Failed to save", path.tilde()),
                error,
            );
        }

        for (path, error) in &commit.rollback_errors {
            log_error(
                scope,
                format_args!("{}: Failed to restore after a failed save", path.tilde()),
                error,
            );
        }

        files_saved = commit.is_complete();

        if !files_saved && !partial {
            tracing::error!(
                "Not saving any changes since not every file could be saved, use `--partial` to save what can be saved"
            );
        }

        for path in &commit.written {
            cx.overlay.saved(path);
        }

        let unsaved = cx
            .overlay
            .pending()
            .into_iter()
            .flat_map(|w| w.changes)
            .collect::<BTreeSet<_>>();

        for (index, change) in changes.iter_mut().enumerate() {
            if change.written || change.change.is_action() {
                continue;
            }

            if unsaved.contains(&index) {
                failed = failed.saturating_add(1);
            } else {
                change.written = true;
            }
        }
    }

    if !files_saved && !partial {
        let actions = changes
            .iter()
            .filter(|c| !c.written && c.change.is_action())
            .count();

        if actions > 0 {
            tracing::error!("Not applying {actions} action(s) since files failed to save");
            failed = failed.saturating_add(actions);
        }
    } else {
        // NB: This includes the files of changes saved by an earlier attempt
        // after which an action failed. Those which could not be saved now are
        // still pending.
        let files = changes
            .iter()
            .flat_map(|c| c.change.files(cx))
            .filter(|path| !save || !cx.overlay.is_pending(path))
            .map(|path| (matcher.match_path(&path), path))
            .collect::<Vec<_>>();

        if save {
            let mut actions = Actions::new(scope, cx, cargo, &matcher, &changes, files);

            failed =
                failed.saturating_add(apply_all(scope, &mut changes, save, |change, blocked| {
                    actions.apply(change, blocked)
                }));

            // NB: What was applied still has to be recorded after this.
            if let Err(error) = actions.finish().write(o).context(Message::WritingOutput) {
                log_error(scope, "Failed to tell what was published", &error);
            }
        } else {
            failed = failed.saturating_add(apply_all(scope, &mut changes, save, |change, _| {
                let repo = matcher.match_path(&change.repo_path(cx));

                let files = files
                    .iter()
                    .filter(|(index, _)| *index == repo)
                    .map(|(_, path)| path.clone())
                    .collect::<Vec<_>>();

                preview_action(scope, cx, &matcher, change, &files)
            }));
        }
    }

    Ok(failed)
}

/// Save files, showing how many were in each repo.
///
/// They are saved all at once, since none are if any of them can't be.
fn save_files(
    scope: &Scope,
    cx: &Ctxt<'_>,
    matcher: &RepoMatcher,
    writes: &[PendingWrite],
    partial: bool,
) -> overlay::Commit {
    let mut repos = BTreeMap::<Option<usize>, Vec<&Path>>::new();

    for write in writes.iter().filter(|w| !w.is_unchanged()) {
        repos
            .entry(matcher.match_path(&write.path))
            .or_default()
            .push(&write.path);
    }

    let group = (!repos.is_empty()).then(|| scope.group("saving files", repos.len()));

    let tasks = repos
        .into_iter()
        .filter_map(|(index, paths)| {
            let repo = index.and_then(|index| matcher.repo_label(cx, index));
            Some((group.as_ref()?.task(repo.unwrap_or_default()), paths))
        })
        .collect::<Vec<_>>();

    let commit = overlay::commit(cx.fs, writes, partial);

    for (task, paths) in tasks {
        let saved = paths
            .iter()
            .filter(|path| commit.written.iter().any(|written| written == *path))
            .count();

        let complete = saved == paths.len();

        let text = if complete {
            format!("{} saved", files(saved))
        } else {
            format!("{saved} of {} saved", files(paths.len()))
        };

        finish_task(task, complete, Some(text));
    }

    commit
}

/// End a task, saying what came out of it.
fn finish_task(task: Task, ok: bool, text: Option<String>) {
    if let Some(text) = text {
        task.result(text);
    }

    if ok {
        task.ok();
    } else {
        task.fail();
    }
}

/// Compute the file writes the given change results in.
///
/// Files are read through the overlay of the context, so a change sees the
/// pending writes of changes staged before it.
pub(crate) fn stage(cx: &Ctxt<'_>, change: &Change) -> Result<Vec<(PathBuf, Vec<u8>)>> {
    let mut writes = Vec::new();

    match change {
        Change::MissingWorkflow { id, path, repo } => {
            let path = cx.to_path(path);
            let workspace = repo.require_workspace(cx)?;
            let primary_package = workspace.primary_package()?.ensure_package()?;
            let params = cx.repo_params(&workspace, primary_package, repo)?;

            let Some(string) = cx.config.workflow(repo, id, params)? else {
                tracing::warn!(
                    "{}: workflows.{id}: Missing workflow template",
                    path.tilde()
                );
                return Ok(writes);
            };

            writes.push((path, string.into_bytes()));
        }
        Change::BadWorkflow {
            path, doc, edits, ..
        } => {
            if !edits.is_empty() {
                let path = cx.to_path(path);
                let doc = edited_workflow(&path, doc, edits)?;
                writes.push((path, doc.to_string().into_bytes()));
            }
        }
        Change::UpdateLib { path, lib: file } | Change::UpdateReadme { path, readme: file } => {
            writes.push((cx.to_path(path), file.as_str().as_bytes().to_vec()));
        }
        Change::CargoTomlIssues {
            path,
            cargo: Some(manifest),
            ..
        } => {
            writes.push((cx.to_path(path), manifest.to_toml_string().into_bytes()));
        }
        Change::CargoTomlIssues { cargo: None, .. } => {}
        Change::SetRustVersion { repo, version } => {
            for manifest in with_rust_version(&repo.require_workspace(cx)?, version)? {
                let path = cx.to_path(manifest.path());
                writes.push((path, manifest.to_toml_string().into_bytes()));
            }
        }
        Change::RemoveRustVersion { repo, .. } => {
            for manifest in without_rust_version(&repo.require_workspace(cx)?) {
                let path = cx.to_path(manifest.path());
                writes.push((path, manifest.to_toml_string().into_bytes()));
            }
        }
        Change::SavePackage { manifest } => {
            let path = cx.to_path(manifest.path());
            writes.push((path, manifest.to_toml_string().into_bytes()));
        }
        Change::Replace { replaced } => {
            let content = replaced
                .to_bytes()
                .with_context(|| Message::Path(replaced.path().to_owned()))?;
            writes.push((replaced.path().to_owned(), content));
        }
        Change::Upgrade { files, .. } => {
            for file in files {
                writes.push((cx.to_path(&file.path), file.content.clone()));
            }
        }
        Change::UpdateLock { path, content, .. } => {
            writes.push((cx.to_path(path), content.as_bytes().to_vec()));
        }
        Change::UpdateManifest { files, .. } => {
            for file in files {
                writes.push((file.path.clone(), file.content.as_bytes().to_vec()));
            }
        }
        Change::ReleaseCommit { .. } | Change::Publish { .. } => {}
    }

    Ok(writes)
}

/// The manifests which change when `version` is set as the `rust-version` of
/// every published package.
///
/// It is set in `[workspace.package]` for packages which inherit it.
fn with_rust_version(crates: &Crates, version: &RustVersion) -> Result<Vec<Manifest>> {
    let inherited = rust_version_workspaces(crates, |package| package.is_publish(crates));
    let mut changed = Vec::new();

    for (index, original) in crates.manifests().enumerate() {
        let mut manifest = original.clone();
        let mut modified = false;

        if inherited.get(&index).is_some_and(|v| v != &Some(*version)) {
            modified |= manifest.set_workspace_rust_version(version);
        }

        if let Some(package) = original.as_package()
            && package.is_publish(crates)
            && !package.inherits("rust-version")
            && package.rust_version(crates) != Some(*version)
        {
            let mut package = manifest.ensure_package_mut()?;
            package.sort_package_keys()?;
            modified |= package.set_rust_version(version);
        }

        if modified {
            changed.push(manifest);
        }
    }

    Ok(changed)
}

/// The manifests which change when `rust-version` is removed from every
/// package, and from the `[workspace.package]` of those which inherit it.
fn without_rust_version(crates: &Crates) -> Vec<Manifest> {
    let inherited = rust_version_workspaces(crates, |_| true);
    let mut changed = Vec::new();

    for (index, original) in crates.manifests().enumerate() {
        let mut manifest = original.clone();
        let mut modified = false;

        if inherited.contains_key(&index) {
            modified |= manifest.remove_workspace_rust_version();
        }

        if let Some(mut package) = manifest.as_package_mut() {
            modified |= package.remove_rust_version();
        }

        if modified {
            changed.push(manifest);
        }
    }

    changed
}

/// The index of the manifest of each workspace which a package matching
/// `filter` inherits its `rust-version` from, and the version it has there.
fn rust_version_workspaces(
    crates: &Crates,
    filter: impl Fn(Package<'_>) -> bool,
) -> BTreeMap<usize, Option<RustVersion>> {
    let mut workspaces = BTreeMap::new();

    for manifest in crates.packages() {
        let Some(package) = manifest.as_package() else {
            continue;
        };

        if package.inherits("rust-version")
            && filter(package)
            && let Some((index, _)) = crates.workspace_of(manifest.dir())
        {
            workspaces.insert(index, package.rust_version(crates));
        }
    }

    workspaces
}

/// Apply the edits of a bad workflow to its document.
pub(crate) fn edited_workflow(
    path: &Path,
    doc: &yaml::Document,
    edits: &Edits,
) -> Result<yaml::Document> {
    let mut doc = doc.clone();
    let root_id = doc.as_ref().id();
    let mut spaced_root_keys: Vec<&str> = Vec::new();

    for change in edits.changes() {
        match change {
            edits::Change::Insert { at, key, value, .. } => {
                let mut mapping = doc.value_mut(*at);

                if let Some(mut mapping) = mapping.as_mapping_mut() {
                    let at = mapping
                        .insert(key.clone(), yaml::Separator::Auto)
                        .as_ref()
                        .id();
                    value.replace(&mut doc, at);
                }
            }
            edits::Change::InsertBefore {
                at,
                before,
                key,
                value,
                ..
            } => {
                let is_root = *at == root_id;
                let mut mapping = doc.value_mut(*at);

                if let Some(mut mapping) = mapping.as_mapping_mut() {
                    let index = mapping
                        .as_ref()
                        .iter()
                        .position(|(k, _)| k == before.as_bytes());
                    let at = match index {
                        Some(index) => mapping
                            .insert_at(index, key.clone(), yaml::Separator::Auto)
                            .as_ref()
                            .id(),
                        None => mapping
                            .insert(key.clone(), yaml::Separator::Auto)
                            .as_ref()
                            .id(),
                    };
                    value.replace(&mut doc, at);
                    if is_root {
                        spaced_root_keys.push(key.as_str());
                    }
                }
            }
            edits::Change::Set { at, value, .. } => {
                value.replace(&mut doc, *at);
            }
            edits::Change::RemoveKey { mapping, key, .. } => {
                if let Some(mut m) = doc.value_mut(*mapping).into_mapping_mut()
                    && !m.remove(key)
                {
                    return Err(Message::RemovingYamlKey {
                        path: path.to_owned(),
                        key: key.to_owned(),
                    }
                    .into());
                }
            }
            edits::Change::Push { at, value, .. } => {
                if let Some(mut sequence) = doc.value_mut(*at).into_sequence_mut() {
                    let id = sequence.push(yaml::Separator::Auto).as_ref().id();
                    value.replace(&mut doc, id);
                }
            }
            edits::Change::RemoveItem { sequence, item, .. } => {
                let index = doc
                    .value(*sequence)
                    .as_sequence()
                    .and_then(|seq| seq.iter().position(|v| v.id() == *item));

                if let Some(index) = index
                    && let Some(mut seq) = doc.value_mut(*sequence).into_sequence_mut()
                {
                    seq.remove(index);
                }
            }
        }
    }

    if !spaced_root_keys.is_empty() {
        let mut text = doc.to_string();
        let mut changed = false;

        for key in spaced_root_keys {
            if ensure_blank_line_before_top_level_key(&mut text, key) {
                changed = true;
            }
        }

        if changed {
            doc =
                yaml::from_slice(text).with_context(|| Message::ReparsingYaml(path.to_owned()))?;
        }
    }

    Ok(doc)
}

/// Ensure a top-level YAML mapping key (`key:`) has an empty line before it
/// unless it is at the start of the document or already preceded by a blank
/// line.
fn ensure_blank_line_before_top_level_key(text: &mut String, key: &str) -> bool {
    let needle = format!("{key}:");
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };

    let mut offset = 0usize;
    let mut prev_line: Option<&str> = None;

    for line in text.split_inclusive('\n') {
        if line.starts_with(&needle) {
            if let Some(prev) = prev_line
                && !prev.trim().is_empty()
            {
                let Some((before, after)) = text.split_at_checked(offset) else {
                    return false;
                };

                *text = format!("{before}{eol}{after}");
                return true;
            }
            return false;
        }
        prev_line = Some(line);
        offset = offset.saturating_add(line.len());
    }

    false
}

/// Report a single change, and apply it if it is an action.
///
/// The files changes write are saved by [`apply_changes`], so for those this
/// only reports what they are about.
fn apply<W>(o: &mut W, cx: &Ctxt<'_>, change: &Change, save: bool) -> io::Result<()>
where
    W: ?Sized + WriteColor,
{
    match change {
        Change::MissingWorkflow { path, .. } => {
            let path = cx.to_path(path);
            writeln!(o, "{}: Missing workflow", path.tilde())?;
        }
        Change::BadWorkflow {
            path,
            edits,
            errors,
            ..
        } => {
            let path = cx.to_path(path);
            let mut lint_color = ColorSpec::new();
            lint_color.set_fg(Some(Color::Cyan));

            for change in edits.changes() {
                let lint = change.lint().unwrap_or(crate::lints::CI);
                write!(o, "{}: ", path.tilde())?;
                o.set_color(&lint_color)?;
                write!(o, "[{lint}]")?;
                o.reset()?;
                writeln!(o, " {}", change.reason())?;
            }

            for change in errors {
                match change {
                    WorkflowError::Error { name, reason } => {
                        write!(o, "{}: ", path.tilde())?;
                        o.set_color(&lint_color)?;
                        write!(o, "[{}]", crate::lints::CI)?;
                        o.reset()?;
                        writeln!(o, " {name}: {reason}")?;
                    }
                }
            }
        }
        Change::UpdateLib { .. } | Change::UpdateReadme { .. } | Change::UpdateManifest { .. } => {}
        Change::CargoTomlIssues { path, issues, .. } => {
            let path = cx.to_path(path);

            writeln!(o, "{}:", path.tilde())?;

            for issue in issues {
                writeln!(o, "  {issue}")?;
            }
        }
        Change::SetRustVersion { repo, version } => {
            if save {
                tracing::info!(
                    path = %cx.display(repo.path()),
                    "Setting rust version: Rust {version}"
                );
            } else {
                tracing::info!(
                    path = %cx.display(repo.path()),
                    "Would set rust version: Rust {version}"
                );
            }
        }
        Change::RemoveRustVersion { repo, version } => {
            if save {
                tracing::info!(
                    path = %cx.display(repo.path()),
                    "Clearing rust version: Rust {version}"
                );
            } else {
                tracing::info!(
                    path = %cx.display(repo.path()),
                    "Would clear rust version: Rust {version}"
                );
            }
        }
        Change::SavePackage { .. } => {}
        Change::Upgrade { path, .. } => {
            if save {
                tracing::info!(path = %cx.display(path), "Saving upgraded dependencies");
            } else {
                tracing::info!(path = %cx.display(path), "Would save upgraded dependencies");
            }
        }
        Change::UpdateLock { path, packages, .. } => {
            let packages = packages.join(", ");

            if save {
                tracing::info!(path = %cx.display(path), "Updating versions of {packages}");
            } else {
                tracing::info!(path = %cx.display(path), "Would update versions of {packages}");
            }
        }
        Change::Replace { replaced } => {
            tracing::info!(
                "{}: version replacement: {}",
                replaced.path().tilde(),
                replaced.replacement()
            );
        }
        // NB: Applied once files are saved.
        Change::ReleaseCommit { .. } | Change::Publish { .. } => {}
    }

    Ok(())
}

/// Report what an action would do.
///
/// The `files` are those written by the staged changes to the same repo, which
/// is what a release commit is made of.
fn preview_action(
    scope: &Scope,
    cx: &Ctxt<'_>,
    matcher: &RepoMatcher,
    change: &Change,
    files: &[PathBuf],
) -> Result<()> {
    match change {
        Change::ReleaseCommit {
            path,
            version,
            packages,
            manifests,
            ..
        } => {
            let message = release_message(version, packages);
            let dir = cx.display(path);

            let release = cx
                .require_git()
                .and_then(|git| ReleaseFiles::find(scope, cx.fs, git, &cx.to_path(path), files));

            let left = match release {
                Ok(release) => {
                    release.warn_left_out(&dir);
                    ReleaseLeft::find(
                        scope, cx, matcher, path, version, packages, manifests, &release,
                    )?
                }
                Err(error) => {
                    tracing::warn!(
                        "{dir}: Could not tell what would be left out of the commit: {}",
                        error.display_chain()
                    );

                    ReleaseLeft {
                        commit: CommitLeft::Missing,
                        tags: release_tags(version, packages),
                    }
                }
            };

            match left.commit {
                CommitLeft::Missing => tracing::info!("Would make commit `{message}`"),
                CommitLeft::Made => tracing::info!("Commit `{message}` is already made"),
                CommitLeft::Unneeded if left.tags.is_empty() => {
                    tracing::info!("Nothing to commit, and `HEAD` is already tagged");
                }
                CommitLeft::Unneeded => {
                    tracing::info!("Nothing to commit, would tag `HEAD`");
                }
            }

            for tag in left.tags {
                tracing::info!("Would make tag `{tag}`");
            }
        }
        Change::Publish {
            name,
            manifest_dir,
            no_verify,
            allow_dirty,
            remove_dev,
            circular_dev,
            trug_wasm,
            ..
        } => {
            let dir = cx.display(manifest_dir);

            tracing::info!("{dir}: would publish: {name}");

            if let Some(no_verify) = no_verify {
                match no_verify {
                    NoVerify::Argument => {
                        tracing::info!("{dir}: With `--no-verify` due to argument.");
                    }
                    NoVerify::Circular => {
                        tracing::info!("{dir}: With `--no-verify` due to circular dependency.");
                    }
                };
            }

            if let Some(allow_dirty) = allow_dirty {
                match allow_dirty {
                    AllowDirty::DevDependency => {
                        tracing::info!(
                            "{dir}: With `--allow-dirty` due to `--remove-dev`, if nothing is uncommitted."
                        );
                    }
                    AllowDirty::CircularDevDependency => {
                        tracing::info!(
                            "{dir}: With `--allow-dirty` since circular dev-dependencies are removed, if nothing is uncommitted."
                        );
                    }
                    AllowDirty::Argument => {
                        tracing::info!("{dir}: With `--allow-dirty` due to argument.");
                    }
                    AllowDirty::TrugModule => {
                        tracing::info!(
                            "{dir}: With `--allow-dirty` since the trug module is rebuilt."
                        );
                    }
                }
            }

            if let Some(wasm) = trug_wasm {
                tracing::info!("{dir}: Would build trug module: {wasm}");

                if allow_dirty.is_none() {
                    tracing::info!(
                        "{dir}: Would pass `--allow-dirty` since the trug module {wasm} is rebuilt, if nothing else is uncommitted."
                    );
                }
            }

            if *remove_dev {
                tracing::info!("{dir}: Would remove all dev-dependencies due to `--remove-dev`.");
            }

            for dev in circular_dev {
                tracing::info!(
                    "{dir}: Would remove {dev}, since `{}` is published later.",
                    dev.package
                );
            }
        }
        _ => {}
    }

    Ok(())
}

/// Temporary line comment fix which adjusts the line and column.
pub(crate) fn temporary_line_fix(
    file: &File,
    pos: usize,
    line_offset: usize,
) -> Result<(usize, usize, &str)> {
    let (LineColumn { line, column }, string) = file.line_column(pos)?;
    let line = line_offset.saturating_add(line);
    let column = column.saturating_add(4);
    Ok((line, column, string))
}

macro_rules! cargo_issues {
    ($f:ident, $($issue:ident $({ $($field:ident: $ty:ty),* $(,)? })? => $description:expr),* $(,)?) => {
        #[derive(Clone, Encode, Decode)]
        pub(crate) enum CargoIssue {
            $($issue $({$($field: $ty),*})?,)*
        }

        impl fmt::Display for CargoIssue {
            fn fmt(&self, $f: &mut fmt::Formatter<'_>) -> fmt::Result {
                match self {
                    $(#[allow(unused_variables)] CargoIssue::$issue $({ $($field),* })? => $description,)*
                }
            }
        }
    }
}

cargo_issues! {
    f,
    MissingPackageLicense => write!(f, "package.license: missing"),
    WrongPackageLicense => write!(f, "package.license: wrong"),
    MissingPackageReadme => write!(f, "package.readme: missing"),
    WrongPackageReadme => write!(f, "package.readme: wrong"),
    MissingPackageRepository => write!(f, "package.repository: missing"),
    WrongPackageRepository => write!(f, "package.repository: wrong"),
    RedundantPackageHomepage => write!(f, "package.homepage: redundant with package.repository"),
    MissingPackageDocumentation => write!(f, "package.documentation: missing"),
    WrongPackageDocumentation => write!(f, "package.documentation: wrong"),
    PackageDescription => write!(f, "package.description: missing"),
    PackageCategories => write!(f, "package.categories: missing"),
    PackageCategoriesNotSorted => write!(f, "package.categories: not sorted"),
    PackageKeywords => write!(f, "package.keywords: missing"),
    PackageKeywordsNotSorted => write!(f, "package.keywords: not sorted"),
    PackageAuthorsEmpty => write!(f, "authors: empty"),
    PackageDependenciesEmpty => write!(f, "dependencies: empty"),
    PackageDevDependenciesEmpty => write!(f, "dev-dependencies: empty"),
    PackageBuildDependenciesEmpty => write!(f, "build-dependencies: empty"),
    VersionGroupMismatch { actual: String, expected: String } => {
        write!(f, "package.version: {actual} does not match version group, expected {expected}")
    },
    VersionGroupInheritedMismatch { actual: String, expected: String } => {
        write!(f, "package.version: inherited workspace version {actual} does not match version group, expected {expected} (update `[workspace.package] version`)")
    },
    NoPublishVersion => write!(f, "package.version: non-empty while package.publish = false (Supported since Rust 1.75)"),
    KeysNotSorted { expected: Vec<CargoKey>, actual: Vec<CargoKey> } => {
        write!(f, "[package] keys out-of-order, expected: {expected:?}")
    },
    Inherited { issue: String } => write!(f, "{issue} in `[workspace.package]`"),
}

impl CargoIssue {
    /// The issue for a field which is inherited from `[workspace.package]`,
    /// where kick doesn't fix it.
    pub(crate) fn inherited(self) -> Self {
        CargoIssue::Inherited {
            issue: self.to_string(),
        }
    }

    /// The lint which found the issue, if it belongs to one.
    fn lint(&self) -> Option<&'static str> {
        match self {
            CargoIssue::MissingPackageDocumentation | CargoIssue::WrongPackageDocumentation => {
                Some(crate::lints::CARGO_DOCUMENTATION)
            }
            _ => None,
        }
    }

    /// Whether kick fixes the issue in the staged `Cargo.toml`, as opposed to
    /// only reporting it.
    pub(crate) fn is_fixable(&self) -> bool {
        !matches!(
            self,
            CargoIssue::PackageDescription
                | CargoIssue::PackageCategories
                | CargoIssue::PackageKeywords
                | CargoIssue::VersionGroupInheritedMismatch { .. }
                | CargoIssue::Inherited { .. }
        )
    }
}

/// Count the problems reported which no staged change fixes, and which are
/// left for the user to fix by hand.
///
/// Changes which are staged but not saved are not counted, see
/// [`Ctxt::can_save`].
pub(crate) fn unfixed_problems(cx: &Ctxt<'_>) -> usize {
    let changes = cx.changes();
    let mut count = 0usize;

    for warning in cx.warnings().iter() {
        // A missing readme is fixed by generating it.
        if let Warning::MissingReadme { path } = warning
            && changes
                .iter()
                .any(|c| matches!(&c.change, Change::UpdateReadme { path: p, .. } if p == path))
        {
            continue;
        }

        count = count.saturating_add(1);
    }

    for change in changes.iter() {
        match &change.change {
            Change::CargoTomlIssues { issues, .. } => {
                count =
                    count.saturating_add(issues.iter().filter(|issue| !issue.is_fixable()).count());
            }
            Change::BadWorkflow { errors, .. } => {
                count = count.saturating_add(errors.len());
            }
            _ => {}
        }
    }

    count
}

/// A simple workflow change.
#[derive(Clone, Encode, Decode)]
pub(crate) enum WorkflowError {
    /// Deny use of the specific action.
    Error { name: String, reason: String },
}

pub(crate) enum Warning {
    MissingReadme {
        path: RelativePathBuf,
    },
    WrongWorkflowName {
        path: RelativePathBuf,
        actual: String,
        expected: String,
    },
    WorkflowNotUnderstood {
        path: RelativePathBuf,
        error: String,
    },
    ToplevelHeadings {
        path: RelativePathBuf,
        file: Arc<File>,
        range: Range<usize>,
        line_offset: usize,
    },
    MissingPreceedingBr {
        path: RelativePathBuf,
        file: Arc<File>,
        range: Range<usize>,
        line_offset: usize,
    },
    MissingFeature {
        path: RelativePathBuf,
        feature: String,
        /// If `ci-feature-exists-fix` removes the feature.
        is_fixable: bool,
    },
    NoFeatures {
        path: RelativePathBuf,
    },
    MissingEmptyFeatures {
        path: RelativePathBuf,
        command: &'static str,
        required_features: Vec<String>,
    },
    MissingAllFeatures {
        path: RelativePathBuf,
        command: &'static str,
    },
    UncoveredFeatures {
        path: RelativePathBuf,
        features: Vec<String>,
        required_features: Vec<String>,
        command: &'static str,
    },
    MsrvBuildFlags {
        path: RelativePathBuf,
        command: String,
        has_features: bool,
    },
    NonLibFeatureCombo {
        path: RelativePathBuf,
        command: String,
        is_test: bool,
    },
    NonLibMissingAllFeatures {
        path: RelativePathBuf,
        command: String,
        is_test: bool,
    },
    ManualDenyWarnings {
        path: RelativePathBuf,
        command: String,
    },
    ActionMissingKey {
        path: RelativePathBuf,
        key: Box<str>,
        expected: ActionExpected,
        doc: yaml::Document,
        actual: Option<yaml::Id>,
    },
    ActionExpectedEmptyMapping {
        path: RelativePathBuf,
        key: Box<str>,
    },
    WorkflowLeftOut {
        path: RelativePathBuf,
        /// The file with the same id which is used instead.
        used: RelativePathBuf,
    },
}

impl Warning {
    pub(crate) fn path(&self) -> &RelativePath {
        match self {
            Warning::MissingReadme { path }
            | Warning::WrongWorkflowName { path, .. }
            | Warning::WorkflowNotUnderstood { path, .. }
            | Warning::WorkflowLeftOut { path, .. }
            | Warning::ToplevelHeadings { path, .. }
            | Warning::MissingPreceedingBr { path, .. }
            | Warning::MissingFeature { path, .. }
            | Warning::NoFeatures { path }
            | Warning::MissingEmptyFeatures { path, .. }
            | Warning::MissingAllFeatures { path, .. }
            | Warning::UncoveredFeatures { path, .. }
            | Warning::MsrvBuildFlags { path, .. }
            | Warning::NonLibFeatureCombo { path, .. }
            | Warning::NonLibMissingAllFeatures { path, .. }
            | Warning::ManualDenyWarnings { path, .. }
            | Warning::ActionMissingKey { path, .. }
            | Warning::ActionExpectedEmptyMapping { path, .. } => path,
        }
    }

    pub(crate) fn lint(&self) -> &'static str {
        use crate::lints;

        match self {
            Warning::MissingReadme { .. }
            | Warning::ToplevelHeadings { .. }
            | Warning::MissingPreceedingBr { .. } => lints::README,
            Warning::WrongWorkflowName { .. }
            | Warning::WorkflowNotUnderstood { .. }
            | Warning::WorkflowLeftOut { .. }
            | Warning::ActionMissingKey { .. }
            | Warning::ActionExpectedEmptyMapping { .. } => lints::CI,
            Warning::MissingFeature { .. } | Warning::NoFeatures { .. } => lints::CI_FEATURE_EXISTS,
            Warning::MissingEmptyFeatures { .. }
            | Warning::MissingAllFeatures { .. }
            | Warning::UncoveredFeatures { .. }
            | Warning::MsrvBuildFlags { .. } => lints::CI_FEATURE_COMBOS,
            Warning::NonLibFeatureCombo { .. } => lints::CI_NON_LIB_FEATURE_COMBOS,
            Warning::NonLibMissingAllFeatures { .. } => lints::CI_NON_LIB_ALL_FEATURES,
            Warning::ManualDenyWarnings { .. } => lints::CI_NO_MANUAL_DENY_WARNINGS,
        }
    }
}

#[derive(Clone, Encode, Decode)]
pub(crate) enum NoVerify {
    Argument,
    Circular,
}

#[derive(Clone, Encode, Decode)]
pub(crate) enum AllowDirty {
    DevDependency,
    Argument,
    CircularDevDependency,
    TrugModule,
}

/// A single change.
#[derive(Clone, Encode, Decode)]
pub(crate) struct ChangeWrapper {
    /// The kind of change.
    pub(crate) change: Change,
    /// Whether the change has been applied or not.
    pub(crate) written: bool,
}

/// A change to be applied.
#[derive(Clone, Encode, Decode)]
pub(crate) enum Change {
    MissingWorkflow {
        id: String,
        path: RelativePathBuf,
        repo: RepoRef,
    },
    BadWorkflow {
        path: RelativePathBuf,
        doc: yaml::Document,
        edits: Edits,
        errors: Vec<WorkflowError>,
    },
    UpdateLib {
        path: RelativePathBuf,
        lib: Arc<File>,
    },
    UpdateReadme {
        path: RelativePathBuf,
        readme: Arc<File>,
    },
    CargoTomlIssues {
        path: RelativePathBuf,
        cargo: Option<Manifest>,
        issues: Vec<CargoIssue>,
    },
    /// Set rust version for the given repo.
    SetRustVersion { repo: RepoRef, version: RustVersion },
    /// Remove rust version from the given repo.
    RemoveRustVersion { repo: RepoRef, version: RustVersion },
    /// Save a package.
    SavePackage {
        /// Save the given package.
        manifest: Manifest,
    },
    Replace {
        /// A cached replacement.
        replaced: Replaced,
    },
    ReleaseCommit {
        /// Perform a release commit.
        path: RelativePathBuf,
        /// Version to commit when no packages are named.
        #[musli(with = musli::serde)]
        version: Version,
        /// The packages released, when the release was limited to some
        /// crates. Each is named in the commit message and gets its own tag.
        ///
        /// Left out of the encoding when empty, so changes staged before it
        /// existed still load and encode the same.
        #[musli(default, skip_encoding_if = Vec::is_empty)]
        packages: Vec<ReleasePackage>,
        /// The manifests of every crate released. If the commit `HEAD` is at
        /// already has their versions, it is tagged without making another.
        ///
        /// This and `tag_only` are left out of the encoding like `packages`.
        #[musli(default, skip_encoding_if = Vec::is_empty)]
        manifests: Vec<ReleaseManifest>,
        /// If there was nothing to commit when the release was staged. This
        /// only describes the change, it is found out again when applied.
        #[musli(default, skip_encoding_if = is_false)]
        tag_only: bool,
    },
    /// Perform a publish action somewhere.
    Publish {
        /// Name of the crate being published.
        name: String,
        /// Directory to publish.
        manifest_dir: RelativePathBuf,
        /// Whether we perform a dry run or not.
        dry_run: bool,
        /// Whether --no-verify should be passed and the cause fo passing it.
        no_verify: Option<NoVerify>,
        /// Whether --allow-dirty should be passed.
        allow_dirty: Option<AllowDirty>,
        /// Whether dev dependencies should be removed.
        remove_dev: bool,
        /// Extra arguments.
        args: Vec<OsString>,
        /// Dev-dependencies to remove since they refer to crates which are
        /// published later.
        circular_dev: Vec<CircularDev>,
        /// Crates in the same workspace which this crate depends on. If
        /// publishing any of them fails, this crate is not published.
        depends_on: Vec<String>,
        /// The prebuilt wasm of a trug module, relative to the crate root,
        /// which is rebuilt before publishing.
        #[musli(default, skip_encoding_if = Option::is_none)]
        trug_wasm: Option<RelativePathBuf>,
    },
    /// Files changed by `cargo upgrade` in a repo.
    Upgrade {
        /// The path of the repo.
        path: RelativePathBuf,
        /// The files changed by the upgrade.
        files: Vec<UpgradedFile>,
    },
    /// Update the versions of workspace packages in a `Cargo.lock`, so that
    /// it matches their manifests after a version change.
    UpdateLock {
        /// The path of the `Cargo.lock`.
        path: RelativePathBuf,
        /// The names of the packages whose versions are updated.
        packages: Vec<String>,
        /// The updated content of the `Cargo.lock`.
        content: String,
    },
    /// Update a configuration file to the latest version, along with the
    /// templates it refers to.
    UpdateManifest {
        /// The path of the configuration file.
        path: RelativePathBuf,
        /// The files changed by the update.
        files: Vec<UpdatedFile>,
    },
}

/// A package named by a release commit.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub(crate) struct ReleasePackage {
    /// The name of the package.
    pub(crate) name: String,
    /// The version it is released as.
    #[musli(with = musli::serde)]
    pub(crate) version: Version,
}

/// The manifest of a crate which is released.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub(crate) struct ReleaseManifest {
    /// The path of the manifest.
    pub(crate) path: RelativePathBuf,
    /// The path of the workspace manifest, if the version is inherited from it.
    pub(crate) workspace: Option<RelativePathBuf>,
    /// The version the crate is released as.
    #[musli(with = musli::serde)]
    pub(crate) version: Version,
}

impl ReleaseManifest {
    /// Test if the crate has the version it is released as in the commit
    /// `HEAD` is at, for the repo in `path`.
    ///
    /// A manifest which can't be made sense of doesn't have it.
    fn is_in_head(
        &self,
        scope: &Scope,
        cx: &Ctxt<'_>,
        git: &Git,
        path: &RelativePath,
    ) -> Result<bool> {
        let open = |manifest: &RelativePath| -> Result<Option<Manifest>> {
            let content = git.head_file(scope, cx.to_path(path), &path.relative(manifest))?;
            Ok(content.and_then(|content| Manifest::parse(manifest, &content).ok()))
        };

        let workspace = match &self.workspace {
            Some(workspace) => open(workspace)?.and_then(|manifest| {
                Version::parse(manifest.as_workspace()?.package_version()?).ok()
            }),
            None => None,
        };

        let Some(manifest) = open(&self.path)? else {
            return Ok(false);
        };

        let version = manifest
            .as_package()
            .and_then(|package| package_version(package, workspace.as_ref()).ok());

        Ok(version.as_ref().and_then(PackageVersion::version) == Some(&self.version))
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// The message of a release commit: `Release <version>`, or with packages
/// `Release <package>-<version>, ..`.
fn release_message(version: &Version, packages: &[ReleasePackage]) -> String {
    if packages.is_empty() {
        return format!("Release {version}");
    }

    let mut message = String::from("Release ");

    for (index, package) in packages.iter().enumerate() {
        if index > 0 {
            message.push_str(", ");
        }

        message.push_str(&release_tag(package));
    }

    message
}

/// The tags of a release commit: the bare `<version>`, or with packages one
/// `<package>-<version>` for each.
fn release_tags(version: &Version, packages: &[ReleasePackage]) -> Vec<String> {
    if packages.is_empty() {
        return vec![version.to_string()];
    }

    packages.iter().map(release_tag).collect()
}

fn release_tag(package: &ReleasePackage) -> String {
    format!("{}-{}", package.name, package.version)
}

/// If the commit of a release is yet to be made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommitLeft {
    /// It is yet to be made.
    Missing,
    /// It is already made, and is what `HEAD` is at.
    Made,
    /// There is nothing to commit, since the commit `HEAD` is at has every
    /// version of the release.
    Unneeded,
}

/// What is left to make of a release.
#[derive(Debug, PartialEq, Eq)]
struct ReleaseLeft {
    /// The commit which is tagged.
    commit: CommitLeft,
    /// The tags which are yet to be made.
    tags: Vec<String>,
}

impl ReleaseLeft {
    /// Find what is left to make of the release in `path`, where `files` are
    /// those which would be committed.
    ///
    /// It is an error if any of the tags exist, except for those of `HEAD` when
    /// that is what is tagged: either a release commit which has already been
    /// made, since making the tags of one can fail and is then picked up from
    /// there, or one where the `manifests` already have the released versions.
    #[allow(clippy::too_many_arguments)]
    fn find(
        scope: &Scope,
        cx: &Ctxt<'_>,
        matcher: &RepoMatcher,
        path: &RelativePath,
        version: &Version,
        packages: &[ReleasePackage],
        manifests: &[ReleaseManifest],
        files: &ReleaseFiles,
    ) -> Result<Self> {
        let git = cx.require_git()?;
        let dir = cx.to_path(path);
        let repo = matcher.match_path(&overlay::key(cx.fs, &dir));
        let message = release_message(version, packages);

        let mut tags = release_tags(version, packages);
        let mut existing = git.existing_tags(scope, &dir, &tags)?;

        // The version is not in place while a file is yet to be saved, or one
        // of the released manifests is not as it is in the commit.
        let has_modified_manifest = if files.left_out.is_empty() {
            false
        } else if manifests.is_empty() {
            files
                .left_out
                .iter()
                .any(|path| RelativePath::new(path).file_name() == Some(CARGO_TOML))
        } else {
            let root = canonicalize(cx.fs, &git.toplevel(scope, &dir)?);
            let mut modified = false;

            for manifest in manifests
                .iter()
                .flat_map(|m| std::iter::once(&m.path).chain(m.workspace.as_ref()))
            {
                let abs = canonicalize_new(cx.fs, &cx.to_path(manifest));
                let Some(rel) = abs
                    .strip_prefix(&root)
                    .ok()
                    .and_then(|p| RelativePathBuf::from_path(p).ok())
                else {
                    modified = true;
                    break;
                };

                if files.left_out.iter().any(|p| RelativePath::new(p) == rel) {
                    modified = true;
                    break;
                }
            }

            modified
        };

        let in_place = files.commit.is_empty()
            && !has_modified_manifest
            && !cx
                .overlay
                .pending()
                .iter()
                .any(|w| !w.is_unchanged() && matcher.match_path(&w.path) == repo);

        let commit = if !in_place {
            CommitLeft::Missing
        } else if git.head_subject(scope, &dir)?.as_deref() == Some(message.as_str()) {
            CommitLeft::Made
        } else if is_released_in_head(scope, cx, git, path, manifests)? {
            CommitLeft::Unneeded
        } else {
            CommitLeft::Missing
        };

        if commit != CommitLeft::Missing {
            let made = git.head_tags(scope, &dir)?;
            tags.retain(|tag| !made.contains(tag));
            existing.retain(|tag| !made.contains(tag));
        }

        if !existing.is_empty() {
            return Err(Error::new(Message::ReleaseTagsExist {
                dir: label(cx.display(path)),
                message,
                tags: existing
                    .iter()
                    .map(|tag| format!("`{tag}`"))
                    .collect::<Vec<_>>()
                    .join(", "),
            }));
        }

        Ok(Self { commit, tags })
    }
}

/// Test if the commit `HEAD` is at has the versions of all `manifests`. Without
/// any there is nothing to go by, so it does not.
fn is_released_in_head(
    scope: &Scope,
    cx: &Ctxt<'_>,
    git: &Git,
    path: &RelativePath,
    manifests: &[ReleaseManifest],
) -> Result<bool> {
    for manifest in manifests {
        if !manifest.is_in_head(scope, cx, git, path)? {
            return Ok(false);
        }
    }

    Ok(!manifests.is_empty())
}

/// Fail if the release can't be tagged with the changes staged so far.
///
/// Returns `true` if there is nothing to commit, so that `HEAD` is tagged.
///
/// This leaves it to making the commit to fail without a git repository.
pub(crate) fn check_release_tags(
    scope: &Scope,
    cx: &Ctxt<'_>,
    path: &RelativePath,
    version: &Version,
    packages: &[ReleasePackage],
    manifests: &[ReleaseManifest],
) -> Result<bool> {
    let Some(git) = cx.system.git.first() else {
        return Ok(false);
    };

    let dir = cx.to_path(path);

    if !git.is_work_tree(scope, &dir)? {
        return Ok(false);
    }

    let files = ReleaseFiles::find(scope, cx.fs, git, &dir, &[])?;
    let matcher = RepoMatcher::new(cx);
    let left = ReleaseLeft::find(
        scope, cx, &matcher, path, version, packages, manifests, &files,
    )?;
    Ok(left.commit != CommitLeft::Missing)
}

/// The modified tracked files of a repo a release commit is made in, relative
/// to the root of its checkout.
#[derive(Debug, PartialEq, Eq)]
struct ReleaseFiles {
    /// The files which are committed.
    commit: Vec<String>,
    /// The files in `commit` which git does not track yet.
    untracked: Vec<String>,
    /// The files which are not committed, since kick did not write them.
    left_out: Vec<String>,
    /// The files kick writes which are not committed, since git ignores them.
    /// This doesn't mention any `Cargo.lock`.
    ignored: Vec<String>,
}

impl ReleaseFiles {
    /// Tell the `files` written by kick from everything else which is
    /// modified or staged in the checkout `dir` is in.
    ///
    /// The files may be yet to be written, in which case those which are new
    /// are only looked at to tell if they are ignored.
    fn find(
        scope: &Scope,
        fs: &Filesystem,
        git: &Git,
        dir: &Path,
        files: &[PathBuf],
    ) -> Result<Self> {
        let root = canonicalize(fs, &git.toplevel(scope, dir)?);

        let files = files
            .iter()
            .filter_map(|path| {
                // NB: Files are written through symbolic links, so it is what
                // they point to which is modified.
                let path = canonicalize_new(fs, path);
                RelativePathBuf::from_path(path.strip_prefix(&root).ok()?).ok()
            })
            .collect::<BTreeSet<_>>();

        let (mut commit, left_out): (Vec<_>, Vec<_>) = git
            .modified_paths(scope, dir)?
            .into_iter()
            .partition(|path| files.contains(RelativePath::new(path)));

        // NB: A submodule with files written by kick is itself modified, and
        // git refuses to look at paths inside of it.
        let rest = files
            .iter()
            .filter(|path| !commit.iter().any(|p| path.as_str() == p))
            .filter(|path| !left_out.iter().any(|p| path.starts_with(p)))
            .map(|path| path.as_str())
            .collect::<Vec<_>>();

        let untracked = git.untracked_paths(scope, &root, &rest)?;
        let mut ignored = git.ignored_paths(scope, &root, &rest)?;
        // NB: Libraries often ignore theirs, so there is nothing odd about it.
        ignored.retain(|path| RelativePath::new(path).file_name() != Some("Cargo.lock"));
        commit.extend(untracked.iter().cloned());

        Ok(Self {
            commit,
            untracked,
            left_out,
            ignored,
        })
    }

    fn warn_left_out(&self, dir: &impl fmt::Display) {
        if !self.left_out.is_empty() {
            tracing::warn!(
                "{dir}: Leaving modified files which kick did not write out of the commit: {}",
                self.left_out.join(", ")
            );
        }

        if !self.ignored.is_empty() {
            tracing::warn!(
                "{dir}: Leaving files which git ignores out of the commit: {}",
                self.ignored.join(", ")
            );
        }
    }
}

/// A file with the content an upgrade gave it.
#[derive(Clone, Encode, Decode)]
pub(crate) struct UpgradedFile {
    pub(crate) path: RelativePathBuf,
    pub(crate) content: Vec<u8>,
}

impl Change {
    /// Test if the change is an action which runs after files are saved,
    /// rather than one which writes files.
    pub(crate) fn is_action(&self) -> bool {
        matches!(self, Change::ReleaseCommit { .. } | Change::Publish { .. })
    }

    /// Normalized filesystem path used to associate this change with its repo.
    fn repo_path(&self, cx: &Ctxt<'_>) -> PathBuf {
        match self {
            Change::MissingWorkflow { path, .. }
            | Change::BadWorkflow { path, .. }
            | Change::UpdateLib { path, .. }
            | Change::UpdateReadme { path, .. }
            | Change::CargoTomlIssues { path, .. }
            | Change::ReleaseCommit { path, .. }
            | Change::Upgrade { path, .. }
            | Change::UpdateLock { path, .. }
            | Change::UpdateManifest { path, .. } => overlay::key(cx.fs, &cx.to_path(path)),
            Change::SetRustVersion { repo, .. } | Change::RemoveRustVersion { repo, .. } => {
                overlay::key(cx.fs, &cx.to_path(repo.path()))
            }
            Change::SavePackage { manifest } => overlay::key(cx.fs, &cx.to_path(manifest.path())),
            Change::Replace { replaced } => overlay::key(cx.fs, replaced.path()),
            Change::Publish { manifest_dir, .. } => overlay::key(cx.fs, &cx.to_path(manifest_dir)),
        }
    }

    /// The normalized paths of the files this change writes, whether or not it
    /// has been written.
    fn files(&self, cx: &Ctxt<'_>) -> Vec<PathBuf> {
        let file = |path: &RelativePath| vec![overlay::key(cx.fs, &cx.to_path(path))];

        match self {
            Change::BadWorkflow { edits, .. } if edits.is_empty() => Vec::new(),
            Change::CargoTomlIssues { cargo: None, .. } => Vec::new(),
            Change::MissingWorkflow { path, .. }
            | Change::BadWorkflow { path, .. }
            | Change::UpdateLib { path, .. }
            | Change::UpdateReadme { path, .. }
            | Change::CargoTomlIssues { path, .. }
            | Change::UpdateLock { path, .. } => file(path),
            Change::SavePackage { manifest } => file(manifest.path()),
            Change::Replace { replaced } => vec![overlay::key(cx.fs, replaced.path())],
            Change::Upgrade { files, .. } => files.iter().flat_map(|f| file(&f.path)).collect(),
            Change::UpdateManifest { files, .. } => {
                files.iter().map(|f| overlay::key(cx.fs, &f.path)).collect()
            }
            // NB: Which manifests these write can't be told once they are
            // written. They are never staged along with a release commit, which
            // is all this is used for.
            Change::SetRustVersion { .. } | Change::RemoveRustVersion { .. } => Vec::new(),
            Change::ReleaseCommit { .. } | Change::Publish { .. } => Vec::new(),
        }
    }

    /// Collect kick lint IDs responsible for this change (deduplicated).
    fn collect_lints<'a>(&'a self, out: &mut Vec<&'a str>) {
        let mut push = |id: &'a str| {
            if !out.contains(&id) {
                out.push(id);
            }
        };

        match self {
            Change::MissingWorkflow { .. } => push(crate::lints::CI),
            Change::BadWorkflow { edits, errors, .. } => {
                for edit in edits.changes() {
                    push(edit.lint().unwrap_or(crate::lints::CI));
                }
                if !errors.is_empty() {
                    push(crate::lints::CI);
                }
            }
            Change::UpdateLib { .. } | Change::UpdateReadme { .. } => push(crate::lints::README),
            Change::UpdateManifest { .. } => push(crate::lints::CONFIG),
            Change::CargoTomlIssues { issues, .. } => {
                for lint in issues.iter().filter_map(CargoIssue::lint) {
                    push(lint);
                }
            }
            _ => {}
        }
    }
}

impl fmt::Display for Change {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Change::MissingWorkflow { id, path, .. } => {
                write!(f, "Missing workflow `{id}` in `{path}`")
            }
            Change::BadWorkflow { path, .. } => {
                write!(f, "Bad workflow `{path}`")
            }
            Change::UpdateLib { path, .. } => {
                write!(f, "Update lib `{path}`")
            }
            Change::UpdateReadme { path, .. } => {
                write!(f, "Update readme `{path}`")
            }
            Change::CargoTomlIssues { path, issues, .. } => {
                write!(f, "{path}: {}", issues.len())
            }
            Change::SetRustVersion { repo, version } => {
                write!(f, "{}: Set rust version to {version}", repo.path())
            }
            Change::RemoveRustVersion { repo, version } => {
                write!(f, "{}: Remove rust version {version}", repo.path())
            }
            Change::SavePackage { manifest } => {
                write!(f, "Save package `{}`", manifest.path())
            }
            Change::Replace { replaced } => {
                write!(f, "Replace `{}`", replaced.path().tilde())
            }
            Change::ReleaseCommit {
                path,
                version,
                packages,
                tag_only: true,
                ..
            } => {
                let tags = release_tags(version, packages)
                    .iter()
                    .map(|tag| format!("`{tag}`"))
                    .collect::<Vec<_>>()
                    .join(", ");

                write!(f, "{path}: Tag `HEAD` as {tags}")
            }
            Change::ReleaseCommit {
                path,
                version,
                packages,
                ..
            } => {
                write!(
                    f,
                    "{path}: Release commit `{}`",
                    release_message(version, packages)
                )
            }
            Change::Publish { name, .. } => {
                write!(f, "Publish `{name}`")
            }
            Change::Upgrade { path, files } => {
                write!(f, "{path}: Upgrade dependencies in {} file(s)", files.len())
            }
            Change::UpdateLock { path, packages, .. } => {
                write!(f, "{path}: Update versions of {}", packages.join(", "))
            }
            Change::UpdateManifest { path, .. } => {
                write!(f, "Update configuration `{path}`")
            }
        }
    }
}

/// Write the diff of a pending file write.
fn write_diff<W>(o: &mut W, col: &Colors, write: &PendingWrite) -> io::Result<()>
where
    W: ?Sized + WriteColor,
{
    let original = write.original.as_deref().unwrap_or_default();

    if write.original.is_none() {
        writeln!(o, "{}: New file", write.display.tilde())?;
    } else {
        writeln!(o, "{}:", write.display.tilde())?;
    }

    let original = String::from_utf8_lossy(original);
    let content = String::from_utf8_lossy(&write.content);
    diff(o, &original, &content, col)?;
    Ok(())
}

fn diff<W>(o: &mut W, source: &str, val: &str, col: &Colors) -> io::Result<()>
where
    W: ?Sized + WriteColor,
{
    let diff = TextDiff::from_lines(source, val);

    for (idx, group) in diff.grouped_ops(3).iter().enumerate() {
        if idx > 0 {
            writeln!(o, "{:-^1$}", "-", 80)?;
        }

        for op in group {
            for change in diff.iter_inline_changes(op) {
                let (sign, color) = match change.tag() {
                    ChangeTag::Delete => ("-", &col.red),
                    ChangeTag::Insert => ("+", &col.green),
                    ChangeTag::Equal => (" ", &col.dim),
                };

                o.set_color(color)?;

                write!(o, "{}", Line(change.old_index()))?;
                write!(o, "{sign}")?;

                for (_, value) in change.iter_strings_lossy() {
                    write!(o, "{value}")?;
                }

                o.reset()?;

                if change.missing_newline() {
                    writeln!(o)?;
                }
            }
        }
    }

    Ok(())
}

struct Line(Option<usize>);

impl fmt::Display for Line {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self.0 {
            None => write!(f, "    "),
            Some(idx) => write!(f, "{:<4}", idx.saturating_add(1)),
        }
    }
}

#[cfg(test)]
mod staging_tests;

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::io::Write;
    use std::path::Path;

    use crate::error::Message;
    use fanfare::testing::Recorder;
    use relative_path::RelativePathBuf;
    use semver::Version;
    use terrarium::{Filesystem, Memory};

    use super::{
        AllowDirty, Change, ChangeWrapper, ChangesFile, ENCODING, Expected, NoVerify,
        ReleaseManifest, ReleasePackage, Target, apply_all, escape_path, load_changes,
        release_message, release_tags, save_changes, save_changes_v2, with_rust_version,
        without_rust_version,
    };
    use crate::cargo::{Manifest, RustVersion};
    use crate::workspace::Crates;

    fn change(path: &str, written: bool) -> ChangeWrapper {
        ChangeWrapper {
            change: Change::ReleaseCommit {
                path: RelativePathBuf::from(path),
                version: Version::new(1, 0, 0),
                packages: Vec::new(),
                manifests: Vec::new(),
                tag_only: false,
            },
            written,
        }
    }

    fn path(change: &Change) -> &str {
        match change {
            Change::ReleaseCommit { path, .. } => path.as_str(),
            _ => unreachable!(),
        }
    }

    fn package(name: &str, version: &str) -> ReleasePackage {
        ReleasePackage {
            name: name.to_owned(),
            version: Version::parse(version).unwrap(),
        }
    }

    #[test]
    fn release_commit_without_packages() {
        let version = Version::new(0, 2, 0);
        assert_eq!(release_message(&version, &[]), "Release 0.2.0");
        assert_eq!(release_tags(&version, &[]), ["0.2.0"]);
    }

    #[test]
    fn release_commit_names_packages() {
        let version = Version::new(0, 2, 1);
        let packages = [package("foo", "0.2.1"), package("bar", "0.3.0-alpha.1")];

        assert_eq!(
            release_message(&version, &packages[..1]),
            "Release foo-0.2.1"
        );
        assert_eq!(release_tags(&version, &packages[..1]), ["foo-0.2.1"]);

        assert_eq!(
            release_message(&version, &packages),
            "Release foo-0.2.1, bar-0.3.0-alpha.1"
        );
        assert_eq!(
            release_tags(&version, &packages),
            ["foo-0.2.1", "bar-0.3.0-alpha.1"]
        );

        let change = Change::ReleaseCommit {
            path: RelativePathBuf::from("crates/foo"),
            version: version.clone(),
            packages: packages.to_vec(),
            manifests: Vec::new(),
            tag_only: false,
        };

        assert_eq!(
            change.to_string(),
            "crates/foo: Release commit `Release foo-0.2.1, bar-0.3.0-alpha.1`"
        );

        let change = Change::ReleaseCommit {
            path: RelativePathBuf::from("crates/foo"),
            version,
            packages: packages.to_vec(),
            manifests: Vec::new(),
            tag_only: true,
        };

        assert_eq!(
            change.to_string(),
            "crates/foo: Tag `HEAD` as `foo-0.2.1`, `bar-0.3.0-alpha.1`"
        );
    }

    #[test]
    fn release_commit_packages_round_trip() {
        let manifests = vec![
            ReleaseManifest {
                path: RelativePathBuf::from("crates/foo/Cargo.toml"),
                workspace: None,
                version: Version::new(0, 2, 1),
            },
            ReleaseManifest {
                path: RelativePathBuf::from("crates/foo-macros/Cargo.toml"),
                workspace: Some(RelativePathBuf::from("Cargo.toml")),
                version: Version::new(0, 2, 1),
            },
        ];

        let changes = vec![ChangeWrapper {
            change: Change::ReleaseCommit {
                path: RelativePathBuf::from("crates/foo"),
                version: Version::new(0, 2, 1),
                packages: vec![package("foo", "0.2.1"), package("foo-macros", "0.2.1")],
                manifests: manifests.clone(),
                tag_only: true,
            },
            written: false,
        }];

        let bytes = ENCODING.to_vec(&changes).unwrap();
        let decoded: Vec<ChangeWrapper> = ENCODING.from_slice(&bytes).unwrap();

        let Change::ReleaseCommit {
            packages,
            manifests: decoded_manifests,
            tag_only,
            ..
        } = &decoded[0].change
        else {
            panic!("expected a release commit");
        };

        assert_eq!(*decoded_manifests, manifests);
        assert!(*tag_only);

        assert_eq!(
            packages,
            &[package("foo", "0.2.1"), package("foo-macros", "0.2.1")]
        );
    }

    #[test]
    fn publish_trug_wasm_round_trip() {
        let mut changes = vec![publish("a", &[])];

        if let Change::Publish {
            trug_wasm,
            allow_dirty,
            ..
        } = &mut changes[0].change
        {
            *trug_wasm = Some(RelativePathBuf::from("trug/module.wasm"));
            *allow_dirty = Some(AllowDirty::TrugModule);
        }

        let bytes = ENCODING.to_vec(&changes).unwrap();
        let decoded: Vec<ChangeWrapper> = ENCODING.from_slice(&bytes).unwrap();

        let Change::Publish {
            trug_wasm,
            allow_dirty,
            ..
        } = &decoded[0].change
        else {
            panic!("expected a publish");
        };

        assert_eq!(
            trug_wasm.as_deref(),
            Some(relative_path::RelativePath::new("trug/module.wasm"))
        );
        assert!(matches!(allow_dirty, Some(AllowDirty::TrugModule)));
    }

    #[test]
    fn apply_all_counts_failures_and_continues() {
        let mut changes = [
            change("ok", false),
            change("readonly", false),
            change("already", true),
            change("after", false),
        ];

        let mut seen = Vec::new();

        let failed = apply_all(&Recorder::new(), &mut changes, true, |change, _| {
            let path = path(change);
            seen.push(path.to_owned());

            if path == "readonly" {
                return Err(Message::WritingFile(std::path::PathBuf::from(path)).into());
            }

            Ok(())
        });

        assert_eq!(failed, 1);
        // Already written changes are skipped, and a failure does not stop the
        // remaining changes from being applied.
        assert_eq!(seen, ["ok", "readonly", "after"]);
        let written = changes.iter().map(|c| c.written).collect::<Vec<_>>();
        // The failed change stays unwritten so it is saved for later.
        assert_eq!(written, [true, false, true, true]);
    }

    fn publish(name: &str, depends_on: &[&str]) -> ChangeWrapper {
        ChangeWrapper {
            change: Change::Publish {
                name: name.to_owned(),
                manifest_dir: RelativePathBuf::from(name),
                dry_run: false,
                no_verify: None,
                allow_dirty: None,
                remove_dev: false,
                args: Vec::new(),
                circular_dev: Vec::new(),
                depends_on: depends_on.iter().map(|d| d.to_string()).collect(),
                trug_wasm: None,
            },
            written: false,
        }
    }

    #[test]
    fn apply_all_skips_dependents_of_failed_publish() {
        let mut changes = [
            publish("core", &[]),
            publish("other", &[]),
            publish("lib", &["core"]),
            publish("web", &["lib", "other"]),
            publish("unrelated", &["other"]),
        ];

        let mut seen = Vec::new();
        let mut skipped = Vec::new();

        let failed = apply_all(&Recorder::new(), &mut changes, true, |change, blocked| {
            let Change::Publish { name, .. } = change else {
                unreachable!();
            };

            if let Some(dep) = blocked {
                skipped.push((name.clone(), dep.to_owned()));
                return Err(Message::ReportedPublishSkipped {
                    name: name.clone(),
                    reason: String::from("skipped"),
                }
                .into());
            }

            seen.push(name.clone());

            if name == "core" {
                return Err(Message::ReportedPublishSkipped {
                    name: name.clone(),
                    reason: String::from("failed to publish"),
                }
                .into());
            }

            Ok(())
        });

        // `lib` depends on `core` and `web` transitively, so neither is
        // attempted.
        assert_eq!(seen, ["core", "other", "unrelated"]);
        assert_eq!(
            skipped,
            [("lib", "core"), ("web", "lib")].map(|(a, b)| (a.to_owned(), b.to_owned()))
        );
        assert_eq!(failed, 3);
        let written = changes.iter().map(|c| c.written).collect::<Vec<_>>();
        assert_eq!(written, [false, true, false, false, true]);
    }

    #[test]
    fn apply_all_skips_file_changes() {
        let mut changes = [
            ChangeWrapper {
                change: Change::SavePackage {
                    manifest: Manifest::parse_for_test("Cargo.toml", "[package]\n").unwrap(),
                },
                written: false,
            },
            change("action", false),
        ];

        let mut seen = 0;

        let failed = apply_all(&Recorder::new(), &mut changes, true, |_, _| {
            seen += 1;
            Ok(())
        });

        assert_eq!((failed, seen), (0, 1));
        let written = changes.iter().map(|c| c.written).collect::<Vec<_>>();
        assert_eq!(written, [false, true]);
    }

    #[test]
    fn apply_all_without_save_writes_nothing() {
        let mut changes = [change("a", false), change("b", false)];
        let failed = apply_all(&Recorder::new(), &mut changes, false, |_, _| Ok(()));
        assert_eq!(failed, 0);
        assert!(changes.iter().all(|c| !c.written));
    }

    /// `sample_changes` as encoded by musli 0.1.8. The representation of
    /// changes.gz must not change, or existing staged changes stop loading.
    const FIXTURE: &[u8] = &[
        3, 2, 0, 9, 2, 0, 8, 99, 114, 97, 116, 101, 115, 47, 97, 1, 19, 49, 46, 50, 46, 51, 45, 97,
        108, 112, 104, 97, 46, 49, 43, 98, 117, 105, 108, 100, 1, 1, 2, 0, 7, 1, 0, 2, 0, 19, 99,
        114, 97, 116, 101, 115, 47, 97, 47, 67, 97, 114, 103, 111, 46, 116, 111, 109, 108, 1, 46,
        91, 112, 97, 99, 107, 97, 103, 101, 93, 10, 110, 97, 109, 101, 32, 61, 32, 34, 97, 34, 32,
        35, 32, 110, 97, 109, 101, 10, 118, 101, 114, 115, 105, 111, 110, 32, 61, 32, 34, 49, 46,
        50, 46, 51, 34, 10, 1, 0, 2, 0, 10, 9, 0, 1, 97, 1, 8, 99, 114, 97, 116, 101, 115, 47, 97,
        2, 1, 3, 1, 1, 4, 1, 2, 5, 1, 6, 1, 0, 8, 45, 45, 108, 111, 99, 107, 101, 100, 7, 0, 8, 1,
        1, 98, 1, 0,
    ];

    fn sample_changes() -> Vec<ChangeWrapper> {
        vec![
            ChangeWrapper {
                change: Change::ReleaseCommit {
                    path: RelativePathBuf::from("crates/a"),
                    version: Version::parse("1.2.3-alpha.1+build").unwrap(),
                    packages: Vec::new(),
                    manifests: Vec::new(),
                    tag_only: false,
                },
                written: true,
            },
            ChangeWrapper {
                change: Change::SavePackage {
                    manifest: Manifest::parse_for_test(
                        "crates/a/Cargo.toml",
                        "[package]\nname = \"a\" # name\nversion = \"1.2.3\"\n",
                    )
                    .unwrap(),
                },
                written: false,
            },
            ChangeWrapper {
                change: Change::Publish {
                    name: "a".to_owned(),
                    manifest_dir: RelativePathBuf::from("crates/a"),
                    dry_run: true,
                    no_verify: Some(NoVerify::Circular),
                    allow_dirty: Some(AllowDirty::CircularDevDependency),
                    remove_dev: true,
                    args: vec![OsString::from("--locked")],
                    circular_dev: Vec::new(),
                    depends_on: vec!["b".to_owned()],
                    trug_wasm: None,
                },
                written: false,
            },
        ]
    }

    fn write_gz(fs: &Filesystem, path: &Path, bytes: &[u8]) {
        use flate2::Compression;
        use flate2::write::GzEncoder;

        let mut w = GzEncoder::new(Vec::new(), Compression::default());
        w.write_all(bytes).unwrap();
        fs.write(path, w.finish().unwrap()).unwrap();
    }

    fn bad_workflow_sample() -> Vec<ChangeWrapper> {
        let doc = nondestructive::yaml::from_slice(
            "name: CI\non:\n  push: {}\njobs:\n  test:\n    runs-on: ubuntu-latest # os\n    steps:\n      - uses: actions/checkout@v3\n        with: { x: 1.5 }\n      - run: ~\n",
        )
        .unwrap();
        let root = doc.as_ref().id();
        let mut edits = crate::edits::Edits::default();
        edits.set(root, "reason", "value");
        edits.insert(
            root,
            "ins",
            "key".to_owned(),
            crate::edits::Value::String("v".to_owned()),
        );
        edits.remove_key(root, "rm", "name".to_owned());

        vec![ChangeWrapper {
            change: Change::BadWorkflow {
                path: RelativePathBuf::from(".github/workflows/ci.yml"),
                doc,
                edits,
                errors: vec![super::WorkflowError::Error {
                    name: "n".to_owned(),
                    reason: "r".to_owned(),
                }],
            },
            written: false,
        }]
    }

    #[test]
    fn bad_workflow_round_trips() {
        let changes = bad_workflow_sample();
        let bytes = ENCODING.to_vec(&changes).unwrap();
        let decoded: Vec<ChangeWrapper> = ENCODING.from_slice(&bytes).unwrap();

        let (
            Change::BadWorkflow {
                doc: expected,
                edits: expected_edits,
                ..
            },
            Change::BadWorkflow { doc, edits, .. },
        ) = (&changes[0].change, &decoded[0].change)
        else {
            panic!("expected BadWorkflow");
        };

        assert_eq!(doc.to_string(), expected.to_string());
        assert_eq!(doc.as_ref().id(), expected.as_ref().id());
        assert_eq!(edits.changes().count(), expected_edits.changes().count());

        let edit = |doc: &nondestructive::yaml::Document| {
            let mut doc = doc.clone();
            let mut root = doc.as_mut().into_mapping_mut().unwrap();
            root.insert("added", nondestructive::yaml::Separator::Auto)
                .set_string("value");
            assert!(root.remove("name"));
            doc.to_string()
        };

        assert_eq!(edit(doc), edit(expected));
    }

    #[test]
    fn edited_workflow_pushes_and_removes_sequence_items() {
        let doc = nondestructive::yaml::from_slice(
            b"jobs:\n  msrv:\n    steps:\n    - run: cargo build --lib\n    - run: cargo test --no-default-features\n",
        )
        .unwrap();

        let steps = doc
            .as_ref()
            .as_mapping()
            .unwrap()
            .get("jobs")
            .unwrap()
            .as_mapping()
            .unwrap()
            .get("msrv")
            .unwrap()
            .as_mapping()
            .unwrap()
            .get("steps")
            .unwrap()
            .as_sequence()
            .unwrap();
        let steps_id = steps.id();
        let second_step_id = steps.get(1).unwrap().id();

        let mut edits = crate::edits::Edits::default();
        edits.remove_item(steps_id, second_step_id, "remove redundant step");
        edits.push(
            steps_id,
            "add all-features step",
            crate::edits::Value::Mapping(vec![(
                "run".into(),
                crate::edits::Value::String("cargo build --lib --all-features".into()),
            )]),
        );

        let updated = super::edited_workflow(Path::new("ci.yml"), &doc, &edits).unwrap();
        let out = updated.to_string();
        assert!(out.contains("cargo build --lib\n"));
        assert!(!out.contains("cargo test --no-default-features"));
        assert!(out.contains("cargo build --lib --all-features"));
    }

    #[test]
    fn changes_encoding_is_stable() {
        assert_eq!(ENCODING.to_vec(&sample_changes()).unwrap(), FIXTURE);
    }

    #[test]
    fn load_changes_reads_existing_file() {
        let fs = Filesystem::from(Memory::new());
        let dir = Path::new("/dir");
        fs.create_dir_all(dir).unwrap();
        let path = dir.join("changes.gz");
        write_gz(&fs, &path, FIXTURE);

        let staged = load_changes(&fs, &path).unwrap().unwrap();
        assert!(staged.expected.is_empty());
        let changes = staged.changes;
        assert_eq!(ENCODING.to_vec(&changes).unwrap(), FIXTURE);

        let Change::SavePackage { manifest } = &changes[1].change else {
            panic!("expected SavePackage");
        };

        assert_eq!(
            manifest.to_toml_string(),
            "[package]\nname = \"a\" # name\nversion = \"1.2.3\"\n"
        );
    }

    #[test]
    fn save_changes_records_expected_files() {
        let fs = Filesystem::from(Memory::new());
        let dir = Path::new("/dir");
        fs.create_dir_all(dir).unwrap();
        let path = dir.join("changes.gz");

        let expected = vec![
            Expected {
                path: dir.join("Cargo.toml"),
                original: Some(b"[package]\n".to_vec()),
            },
            Expected {
                path: dir.join("new.yml"),
                original: None,
            },
        ];

        let target = Target::new(&fs, dir, None);
        save_changes(&fs, &sample_changes(), &expected, &target, &path).unwrap();

        let staged = load_changes(&fs, &path).unwrap().unwrap();
        assert_eq!(staged.expected, expected);
        assert_eq!(staged.target, Some(target));
        assert!(staged.verified);

        save_changes_v2(&fs, &sample_changes(), &expected, &path).unwrap();
        let staged = load_changes(&fs, &path).unwrap().unwrap();
        assert_eq!(staged.expected, expected);
        assert_eq!(staged.target, None);
        assert!(staged.verified);
        assert_eq!(ENCODING.to_vec(&staged.changes).unwrap(), FIXTURE);
    }

    #[test]
    fn escape_path_is_one_readable_name() {
        assert_eq!(
            escape_path(Path::new("/home/me/my repo.d/a-b_c")),
            "%2Fhome%2Fme%2Fmy%20repo.d%2Fa-b_c"
        );
        assert_eq!(escape_path(Path::new("/a%2Fb")), "%2Fa%252Fb");
    }

    #[test]
    fn changes_file_is_kept_per_project() {
        let fs = Filesystem::from(Memory::new());
        let dir = Path::new("/dir");
        fs.create_dir_all(dir).unwrap();
        let state = dir.join("state");
        let a = dir.join("a");
        let b = dir.join("b");
        fs.create_dir_all(&a).unwrap();
        fs.create_dir_all(&b).unwrap();

        let wt = a.join("wt");
        fs.create_dir_all(&wt).unwrap();

        let target = |root: &Path| Target::new(&fs, root, None);
        let fa = ChangesFile::new(&fs, Some(&state), target(&a), false, &a);
        let fb = ChangesFile::new(&fs, Some(&state), target(&b), false, &b);
        let global = ChangesFile::new(&fs, Some(&state), target(&a), true, &state);

        assert_eq!(fa.path.parent().unwrap(), state.join("projects"));
        assert_ne!(fa.path, fb.path);
        assert_eq!(global.path, state.join("global-changes.gz"));
        assert_eq!(fa.legacy.as_deref(), Some(&*a.join("changes.gz")));

        // Changes staged in a worktree are kept apart from its main checkout.
        let in_wt = Target::new(&fs, &a, Some(&wt));
        let fw = ChangesFile::new(&fs, Some(&state), in_wt.clone(), false, &a);
        let global_wt = ChangesFile::new(&fs, Some(&state), in_wt, true, &state);

        assert_eq!(fw.path.parent().unwrap(), state.join("projects"));
        assert_ne!(fw.path, fa.path);
        assert_ne!(fw.path, global_wt.path);
        assert_ne!(global_wt.path, global.path);
        assert!(fw.legacy.is_none());
        assert!(global_wt.legacy.is_none());

        let without = ChangesFile::new(&fs, None, target(&a), false, &a);
        assert_eq!(without.path, a.join("changes.gz"));
        assert!(without.legacy.is_none());
    }

    #[test]
    fn changes_staged_for_another_checkout_are_refused() {
        let fs = Filesystem::from(Memory::new());
        let dir = Path::new("/dir");
        fs.create_dir_all(dir).unwrap();
        let state = dir.join("state");
        let root = dir.join("project");
        let wt = root.join("wt");
        fs.create_dir_all(&wt).unwrap();

        let in_wt = ChangesFile::new(
            &fs,
            Some(&state),
            Target::new(&fs, &root, Some(&wt)),
            false,
            &root,
        );
        in_wt.save(&sample_changes(), &[]).unwrap();
        assert!(in_wt.load().unwrap().is_some());

        // Moved to where the main checkout keeps its changes.
        let main = ChangesFile::new(
            &fs,
            Some(&state),
            Target::new(&fs, &root, None),
            false,
            &root,
        );
        fs.create_dir_all(main.path.parent().unwrap()).unwrap();
        fs.rename(&in_wt.path, &main.path).unwrap();

        let error = main.load().err().unwrap().to_string();
        assert!(error.contains("Changes were staged for"), "{error}");
    }

    #[test]
    fn changes_file_moves_legacy_changes() {
        let fs = Filesystem::from(Memory::new());
        let dir = Path::new("/dir");
        fs.create_dir_all(dir).unwrap();
        let state = dir.join("state");
        let root = dir.join("project");
        fs.create_dir_all(&root).unwrap();
        let legacy = root.join("changes.gz");
        write_gz(&fs, &legacy, FIXTURE);

        let file = ChangesFile::new(
            &fs,
            Some(&state),
            Target::new(&fs, &root, None),
            false,
            &root,
        );
        let staged = file.load().unwrap().unwrap();
        assert_eq!(ENCODING.to_vec(&staged.changes).unwrap(), FIXTURE);

        file.save(&staged.changes, &staged.expected).unwrap();
        assert!(fs.is_file(&file.path));
        assert!(!fs.exists(&legacy));

        let staged = file.load().unwrap().unwrap();
        assert_eq!(ENCODING.to_vec(&staged.changes).unwrap(), FIXTURE);

        write_gz(&fs, &legacy, FIXTURE);
        file.clear().unwrap();
        assert!(!fs.exists(&file.path));
        assert!(!fs.exists(&legacy));
        assert!(file.load().unwrap().is_none());
    }

    #[test]
    fn load_changes_reports_field_path() {
        let fs = Filesystem::from(Memory::new());
        let dir = Path::new("/dir");
        fs.create_dir_all(dir).unwrap();
        let path = dir.join("changes.gz");
        write_gz(&fs, &path, &FIXTURE[..FIXTURE.len() - 4]);

        let error = load_changes(&fs, &path).err().unwrap();
        let cause = error.root_cause().to_string();
        assert!(cause.starts_with("[2].change"), "{cause}");
        assert!(cause.contains("(at byte"), "{cause}");
    }

    /// A save which fails leaves what was staged before as it was.
    #[test]
    fn failing_to_save_keeps_staged_changes() {
        for after in 0.. {
            let memory = Memory::new();
            let fs = Filesystem::from(memory.clone());
            let dir = Path::new("/dir");
            fs.create_dir_all(dir).unwrap();
            let path = dir.join("changes.gz");
            let target = Target::new(&fs, dir, None);
            save_changes(&fs, &sample_changes(), &[], &target, &path).unwrap();

            let _ = memory.fail(after, 1);
            let result = save_changes(&fs, &[], &[], &target, &path);
            let failed = memory.fail(0, 0);

            assert_eq!(result.is_err(), failed, "{after}");
            assert_eq!(fs.read_dir(dir).unwrap().count(), 1, "{after}");

            let staged = load_changes(&fs, &path).unwrap().unwrap();
            let expected = if failed { sample_changes() } else { Vec::new() };
            assert_eq!(
                ENCODING.to_vec(&staged.changes).unwrap(),
                ENCODING.to_vec(&expected).unwrap(),
                "{after}"
            );

            if !failed {
                break;
            }
        }
    }

    /// What is staged is only removed from where older versions of kick kept it
    /// once it is saved.
    #[test]
    fn failing_to_save_keeps_legacy_changes() {
        for after in 0.. {
            let memory = Memory::new();
            let fs = Filesystem::from(memory.clone());
            let state = Path::new("/state");
            let root = Path::new("/project");
            let legacy = root.join("changes.gz");
            fs.create_dir_all(root).unwrap();
            write_gz(&fs, &legacy, FIXTURE);

            let target = Target::new(&fs, root, None);
            let file = ChangesFile::new(&fs, Some(state), target, false, root);

            let _ = memory.fail(after, 1);
            let result = file.save(&[], &[]);
            let failed = memory.fail(0, 0);

            assert_eq!(result.is_err(), failed, "{after}");
            assert_eq!(fs.exists(&legacy), failed, "{after}");

            // The new changes are in place once written, which is also so if
            // removing the legacy file is what failed.
            let saved = fs.exists(&file.path);
            let staged = file.load().unwrap().unwrap();
            assert_eq!(staged.verified, saved, "{after}");

            let expected = if saved { Vec::new() } else { sample_changes() };
            assert_eq!(
                ENCODING.to_vec(&staged.changes).unwrap(),
                ENCODING.to_vec(&expected).unwrap(),
                "{after}"
            );

            let files = fs
                .read_dir(file.path.parent().unwrap())
                .map_or(0, |dir| dir.count());
            assert_eq!(files, usize::from(saved), "{after}");

            if !failed {
                assert!(saved);
                break;
            }
        }
    }

    /// Changes are kept for the canonical root, however it is reached.
    #[test]
    fn target_follows_symbolic_links() {
        let fs = Filesystem::from(Memory::new());
        fs.create_dir_all("/real/wt").unwrap();
        fs.symlink("/real", "/link").unwrap();

        let target = Target::new(&fs, Path::new("/link"), Some(Path::new("/link/wt")));
        let real = fs.canonicalize("/real").unwrap();
        assert_eq!(target.worktree, Some(real.join("wt")));
        assert_eq!(target.root, real);
        assert_eq!(
            super::canonicalize_new(&fs, Path::new("/link/new/file.txt")),
            real.join("new/file.txt")
        );

        let missing = Target::new(&fs, Path::new("/missing"), None);
        assert_eq!(missing.root, Path::new("/missing"));
    }

    fn crates(manifests: &[(&str, &str)]) -> Crates {
        let manifests = manifests
            .iter()
            .map(|(path, toml)| Manifest::parse_for_test(path, toml).unwrap())
            .collect();

        Crates::from_manifests_for_test(manifests)
    }

    fn texts(manifests: &[Manifest]) -> Vec<(&str, String)> {
        manifests
            .iter()
            .map(|m| (m.path().as_str(), m.to_toml_string()))
            .collect()
    }

    const WORKSPACE: &str = "[workspace]\n\n[workspace.package]\nrust-version = \"1.70\"\n";
    const INHERITED: &str = "[package]\nname = \"a\"\nrust-version.workspace = true\n";

    #[test]
    fn rust_version_is_set_where_it_is_defined() {
        let version = RustVersion::new(1, 80);
        let own = "[package]\nname = \"b\"\nrust-version = \"1.70\"\n";
        let missing = "[package]\nname = \"c\"\n";
        let unpublished = "[package]\nname = \"d\"\nrust-version = \"1.70\"\npublish = false\n";

        let changed = with_rust_version(
            &crates(&[
                ("Cargo.toml", WORKSPACE),
                ("a/Cargo.toml", INHERITED),
                ("b/Cargo.toml", own),
                ("c/Cargo.toml", missing),
                ("d/Cargo.toml", unpublished),
            ]),
            &version,
        )
        .unwrap();

        assert_eq!(
            texts(&changed),
            [
                ("Cargo.toml", WORKSPACE.replace("1.70", "1.80")),
                ("b/Cargo.toml", own.replace("1.70", "1.80")),
                (
                    "c/Cargo.toml",
                    format!("{missing}rust-version = \"1.80\"\n")
                ),
            ]
        );

        // The value in the workspace is left alone if no crate inherits it.
        let changed = with_rust_version(
            &crates(&[("Cargo.toml", WORKSPACE), ("b/Cargo.toml", own)]),
            &version,
        )
        .unwrap();
        assert_eq!(
            texts(&changed),
            [("b/Cargo.toml", own.replace("1.70", "1.80"))]
        );

        // Nothing changes if it is already set.
        let unchanged = crates(&[("Cargo.toml", WORKSPACE), ("a/Cargo.toml", INHERITED)]);
        let changed = with_rust_version(&unchanged, &RustVersion::new(1, 70)).unwrap();
        assert!(changed.is_empty());
    }

    /// The root of a workspace can be a package too, with both changes made in
    /// the same manifest.
    #[test]
    fn rust_version_is_set_in_root_package_and_workspace() {
        let root = format!("[package]\nname = \"root\"\nrust-version = \"1.70\"\n\n{WORKSPACE}");
        let crates = crates(&[("Cargo.toml", &root), ("a/Cargo.toml", INHERITED)]);

        let changed = with_rust_version(&crates, &RustVersion::new(1, 80)).unwrap();
        assert_eq!(
            texts(&changed),
            [("Cargo.toml", root.replace("1.70", "1.80"))]
        );
    }

    #[test]
    fn rust_version_is_removed_where_it_is_defined() {
        let changed = without_rust_version(&crates(&[
            ("Cargo.toml", WORKSPACE),
            ("a/Cargo.toml", INHERITED),
        ]));

        let [workspace, package] = &changed[..] else {
            panic!("expected both manifests to change");
        };

        assert!(!workspace.to_toml_string().contains("rust-version"));
        assert_eq!(package.to_toml_string(), "[package]\nname = \"a\"\n");

        // The value in the workspace is left alone if no crate inherits it.
        let changed = without_rust_version(&crates(&[
            ("Cargo.toml", WORKSPACE),
            ("b/Cargo.toml", "[package]\nname = \"b\"\n"),
        ]));
        assert!(changed.is_empty());
    }
}
