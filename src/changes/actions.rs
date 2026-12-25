//! Applying the changes which do something other than writing files, which are
//! release commits and publishes, with the progress of each repo.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use fanfare::{Group, Scope, Task};
use relative_path::{RelativePath, RelativePathBuf};
use semver::Version;

use super::{
    AllowDirty, Change, ChangeWrapper, CommitLeft, NoVerify, ReleaseFiles, ReleaseLeft,
    ReleaseManifest, ReleasePackage, RepoMatcher, log_error, release_message,
};
use crate::cli::publish::{self, CargoPublish, CircularDev, ManifestBackup};
use crate::ctxt::Ctxt;
use crate::error::{Context, Error, Message, Result};
use crate::overlay;
use crate::process::{self, Command};

const CARGO_LOCK: &str = "Cargo.lock";

/// What cargo is needed for to publish a crate.
pub(super) trait Cargo {
    /// Build the trug module `name` in `dir` as `wasm`, and make sure that it
    /// is part of the package.
    fn build_trug_module(
        &mut self,
        scope: &Scope,
        dir: &Path,
        name: &str,
        wasm: &RelativePathBuf,
    ) -> Result<()>;

    /// Run a `cargo publish` command for the crate `name`.
    fn publish(&mut self, scope: &Scope, command: &mut Command, name: &str)
    -> Result<CargoPublish>;
}

/// The real thing.
pub(super) struct SystemCargo;

impl Cargo for SystemCargo {
    fn build_trug_module(
        &mut self,
        scope: &Scope,
        dir: &Path,
        name: &str,
        wasm: &RelativePathBuf,
    ) -> Result<()> {
        publish::build_trug_module(scope, dir, name, wasm)?;
        publish::check_trug_packaged(scope, dir, name, wasm)
    }

    fn publish(
        &mut self,
        scope: &Scope,
        command: &mut Command,
        name: &str,
    ) -> Result<CargoPublish> {
        publish::run_cargo_publish(scope, command, name)
    }
}

/// How publishing a crate went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Outcome {
    Published,
    DryRun,
    AlreadyPublished,
    /// A crate it depends on was not published.
    Blocked(String),
    /// Another crate in the repo has uncommitted changes.
    HeldBack(String),
    Interrupted,
    Failed(String),
}

/// What became of every crate, in the order they were published.
#[derive(Default)]
pub(super) struct Summary {
    /// The repo, the crate and how it went.
    crates: Vec<(String, String, Outcome)>,
}

impl Summary {
    pub(super) fn push(&mut self, repo: &str, name: String, outcome: Outcome) {
        self.crates.push((repo.to_owned(), name, outcome));
    }

    /// In a few words, what became of the crates of `repo`.
    fn describe(&self, repo: &str) -> Option<String> {
        let mut counts = [
            (0usize, "published"),
            (0, "checked"),
            (0, "already published"),
            (0, "failed"),
            (0, "not published"),
        ];

        for (_, _, outcome) in self.crates.iter().filter(|(r, _, _)| r == repo) {
            let what = match outcome {
                Outcome::Published => "published",
                Outcome::DryRun => "checked",
                Outcome::AlreadyPublished => "already published",
                Outcome::Failed(..) => "failed",
                Outcome::Blocked(..) | Outcome::HeldBack(..) | Outcome::Interrupted => {
                    "not published"
                }
            };

            for (count, _) in counts.iter_mut().filter(|(_, name)| *name == what) {
                *count = count.saturating_add(1);
            }
        }

        let counts = counts
            .iter()
            .filter(|(count, _)| *count > 0)
            .map(|(count, what)| format!("{count} {what}"))
            .collect::<Vec<_>>();

        (!counts.is_empty()).then(|| counts.join(", "))
    }

    /// Write what became of every crate, starting with those which did go out.
    pub(super) fn write<W>(&self, o: &mut W) -> std::io::Result<()>
    where
        W: ?Sized + Write,
    {
        type Filter = fn(&Outcome) -> bool;

        let groups: [(&str, Filter); 5] = [
            ("Published", |o| matches!(o, Outcome::Published)),
            ("Dry run succeeded for", |o| matches!(o, Outcome::DryRun)),
            ("Skipped, already published", |o| {
                matches!(o, Outcome::AlreadyPublished)
            }),
            ("Failed to publish", |o| matches!(o, Outcome::Failed(..))),
            ("Did not publish", |o| {
                matches!(
                    o,
                    Outcome::Blocked(..) | Outcome::HeldBack(..) | Outcome::Interrupted
                )
            }),
        ];

        for (title, filter) in groups {
            let crates = self
                .crates
                .iter()
                .filter(|(_, _, outcome)| filter(outcome))
                .collect::<Vec<_>>();

            if crates.is_empty() {
                continue;
            }

            let s = if crates.len() == 1 { "" } else { "s" };
            writeln!(o, "{title} ({} crate{s}):", crates.len())?;

            for (repo, name, outcome) in crates {
                write!(o, "  ")?;

                if !matches!(repo.as_str(), "" | ".") {
                    write!(o, "{repo}: ")?;
                }

                write!(o, "{name}")?;

                match outcome {
                    Outcome::Blocked(dep) => write!(o, ", since `{dep}` was not published")?,
                    Outcome::HeldBack(name) => write!(o, ", since `{name}` can't be published")?,
                    Outcome::Interrupted => write!(o, ", since kick was interrupted")?,
                    Outcome::Failed(reason) => write!(o, ", {reason}")?,
                    Outcome::Published | Outcome::DryRun | Outcome::AlreadyPublished => {}
                }

                writeln!(o)?;
            }
        }

        Ok(())
    }
}

/// The actions left in a repo.
struct RepoActions {
    /// Started along with the first of them.
    task: Option<Task>,
    remaining: usize,
    failed: bool,
    /// How many crates are dealt with, and how many there are.
    done: usize,
    crates: usize,
}

impl RepoActions {
    fn count(&self, done: usize) -> Option<(usize, usize)> {
        (self.crates > 1).then_some((done, self.crates))
    }
}

/// Run a step of `scope`, in which commands are shown.
///
/// Unlike [`Step::run`](fanfare::Step::run) it doesn't tell the error, since
/// [`apply_all`](super::apply_all) logs what an action failed with.
fn step<T>(scope: &Scope, name: &str, f: impl FnOnce(&Scope) -> Result<T>) -> Result<T> {
    let step = scope.step(name);

    let result = f(&step);

    if result.is_ok() {
        step.ok();
    } else {
        step.fail();
    }

    result
}

/// Run a part of publishing a crate, which goes on showing how many crates are
/// done.
fn part<T>(
    scope: &Scope,
    name: &str,
    count: Option<(usize, usize)>,
    f: impl FnOnce(&Scope) -> Result<T>,
) -> Result<T> {
    step(scope, name, |part| {
        show_count(part, count);
        f(part)
    })
}

fn show_count(scope: &Scope, count: Option<(usize, usize)>) {
    if let Some((done, total)) = count {
        scope.progress(done, total);
    }
}

/// A crate which has to be clean, since publishing it needs `--allow-dirty`
/// for what kick changes in it, and that also stops cargo from refusing any
/// other uncommitted change.
struct CleanCrate {
    /// The repo it is in.
    repo: String,
    name: String,
    manifest_dir: RelativePathBuf,
    path: PathBuf,
    trug_wasm: Option<RelativePathBuf>,
    /// How many release commits are made before it is published.
    releases: usize,
}

impl CleanCrate {
    fn new(cx: &Ctxt<'_>, repo: &str, change: &Change, releases: usize) -> Option<Self> {
        let Change::Publish {
            name,
            manifest_dir,
            allow_dirty,
            remove_dev,
            circular_dev,
            trug_wasm,
            ..
        } = change
        else {
            return None;
        };

        let changed = *remove_dev || !circular_dev.is_empty() || trug_wasm.is_some();

        if !changed || matches!(allow_dirty, Some(AllowDirty::Argument)) {
            return None;
        }

        Some(Self {
            repo: repo.to_owned(),
            name: name.clone(),
            manifest_dir: manifest_dir.clone(),
            path: cx.to_path(manifest_dir),
            trug_wasm: trug_wasm.clone(),
            releases,
        })
    }
}

/// Keeps uncommitted changes from being published.
#[derive(Default)]
struct Clean {
    crates: Vec<CleanCrate>,
    /// How many of `crates` were checked ahead of publishing anything.
    checked: usize,
    /// How many release commits were made, or failed to be.
    releases: usize,
    /// The crates which can't be published and why, until it has been told.
    refused: BTreeMap<RelativePathBuf, Error>,
    /// The first crate which can't be published in each repo.
    held_back: BTreeMap<String, String>,
    /// Lock files which publishing a crate changed, and what to.
    locks: BTreeMap<PathBuf, Vec<u8>>,
}

impl Clean {
    /// Check every crate which is published before the next release commit,
    /// unless they already are.
    ///
    /// Publishing can't be undone, so this is done before the first of them is.
    /// Those published after a release commit might only be clean once it is
    /// made.
    fn check_ahead(&mut self, scope: &Scope, cx: &Ctxt<'_>) {
        let crates = self.crates.get(self.checked..).unwrap_or_default();

        let count = crates
            .iter()
            .take_while(|c| c.releases <= self.releases)
            .count();

        if count == 0 {
            return;
        }

        let step = scope.step("checking crates for uncommitted changes");
        let mut refused = Vec::new();

        for c in crates.iter().take(count) {
            if let Err(error) = self.check(&step, cx, c) {
                refused.push((
                    c.repo.clone(),
                    c.name.clone(),
                    c.manifest_dir.clone(),
                    error,
                ));
            }
        }

        self.checked = self.checked.saturating_add(count);

        if refused.is_empty() {
            step.ok();
            return;
        }

        step.result(format!("{} of {count} can't be published", refused.len()));
        step.fail();

        for (repo, name, manifest_dir, error) in refused {
            self.held_back.entry(repo).or_insert(name);
            self.refused.insert(manifest_dir, error);
        }
    }

    fn get(&self, manifest_dir: &RelativePath) -> Option<&CleanCrate> {
        self.crates.iter().find(|c| c.manifest_dir == manifest_dir)
    }

    fn check(&self, scope: &Scope, cx: &Ctxt<'_>, c: &CleanCrate) -> Result<()> {
        let mut except = Vec::new();
        except.extend(c.trug_wasm.as_deref().map(RelativePath::as_str));

        if self.is_lock_ours(cx, &c.path.join(CARGO_LOCK)) {
            except.push(CARGO_LOCK);
        }

        publish::check_clean_except(scope, cx.require_git()?, &c.path, &c.name, &except)
            .with_context(|| Message::PublishNotPublishing {
                dir: cx.display(&c.manifest_dir).to_string(),
                name: c.name.clone(),
            })
    }

    /// If a lock file is as publishing a crate left it.
    fn is_lock_ours(&self, cx: &Ctxt<'_>, lock: &Path) -> bool {
        self.locks
            .get(lock)
            .is_some_and(|ours| cx.fs.read(lock).is_ok_and(|now| now == *ours))
    }

    /// Run `f`, which publishes the crate in `path`, noting which lock files
    /// it changes.
    ///
    /// Cargo updates the lock file of the workspace to what is in `Cargo.toml`
    /// while dev-dependencies are removed from it, which makes a crate at the
    /// root of the workspace dirty.
    fn noting_locks<T>(
        &mut self,
        scope: &Scope,
        cx: &Ctxt<'_>,
        path: &Path,
        f: impl FnOnce() -> T,
    ) -> T {
        let mut before = Vec::new();

        for c in self.crates.iter().filter(|c| path.starts_with(&c.path)) {
            let lock = c.path.join(CARGO_LOCK);

            let Ok(content) = cx.fs.read(&lock) else {
                continue;
            };

            // NB: Changes which were there to begin with are not ours, even if
            // cargo makes more of them.
            let clean = self.is_lock_ours(cx, &lock)
                || cx
                    .require_git()
                    .and_then(|git| git.is_path_dirty(scope, &c.path, CARGO_LOCK))
                    .is_ok_and(|dirty| !dirty);

            if clean {
                before.push((lock, content));
            }
        }

        let result = f();

        for (lock, before) in before {
            if let Ok(after) = cx.fs.read(&lock)
                && after != before
            {
                self.locks.insert(lock, after);
            }
        }

        result
    }
}

/// Applies actions for real, one after the other in the order they are given,
/// with a task for each repo.
pub(super) struct Actions<'a, 'cx, C> {
    cx: &'a Ctxt<'cx>,
    cargo: C,
    /// The files written by changes, and the repo they are in.
    files: Vec<(Option<usize>, PathBuf)>,
    matcher: &'a RepoMatcher,
    /// Not started if there is nothing to apply.
    group: Option<Group>,
    repos: BTreeMap<String, RepoActions>,
    clean: Clean,
    summary: Summary,
}

impl<'a, 'cx, C> Actions<'a, 'cx, C>
where
    C: Cargo,
{
    pub(super) fn new(
        scope: &Scope,
        cx: &'a Ctxt<'cx>,
        cargo: C,
        matcher: &'a RepoMatcher,
        changes: &[ChangeWrapper],
        files: Vec<(Option<usize>, PathBuf)>,
    ) -> Self {
        let mut repos = BTreeMap::<String, RepoActions>::new();
        let mut clean = Clean::default();
        let mut releases = 0usize;
        let mut dry_run = true;

        for change in changes {
            if change.written || !change.change.is_action() {
                continue;
            }

            let label = matcher.label(cx, &change.change);

            clean
                .crates
                .extend(CleanCrate::new(cx, &label, &change.change, releases));

            let repo = repos.entry(label).or_insert(RepoActions {
                task: None,
                remaining: 0,
                failed: false,
                done: 0,
                crates: 0,
            });

            repo.remaining = repo.remaining.saturating_add(1);

            match &change.change {
                Change::Publish { dry_run: dry, .. } => {
                    repo.crates = repo.crates.saturating_add(1);
                    dry_run &= dry;
                }
                _ => releases = releases.saturating_add(1),
            }
        }

        let label = match (releases, dry_run) {
            (1.., _) => "release",
            (0, true) => "publish --dry-run",
            (0, false) => "publish",
        };

        let group = (!repos.is_empty()).then(|| scope.group(label, repos.len()));

        Self {
            cx,
            cargo,
            files,
            matcher,
            group,
            repos,
            clean,
            summary: Summary::default(),
        }
    }

    /// Apply an action, unless `blocked` names a crate which it depends on that
    /// was not published.
    pub(super) fn apply(&mut self, change: &Change, blocked: Option<&str>) -> Result<()> {
        let label = self.matcher.label(self.cx, change);

        let not_to_apply = || -> Error {
            Message::ChangeNotToApply {
                change: change.to_string(),
            }
            .into()
        };

        let Some(mut repo) = self.repos.remove(&label) else {
            return Err(not_to_apply());
        };

        let task = match (repo.task.take(), &self.group) {
            (Some(task), _) => task,
            (None, Some(group)) => group.task(&label),
            (None, None) => return Err(not_to_apply()),
        };

        let result = {
            match change {
                Change::ReleaseCommit {
                    path,
                    version,
                    packages,
                    manifests,
                    ..
                } => {
                    self.clean.releases = self.clean.releases.saturating_add(1);
                    self.release(&task, path, version, packages, manifests)
                }
                Change::Publish {
                    name, manifest_dir, ..
                } => {
                    let count = repo.count(repo.done);
                    repo.done = repo.done.saturating_add(1);
                    let done = repo.count(repo.done);
                    let name = publish::crate_label(self.cx, self.matcher, name, manifest_dir);
                    self.publish(&task, &label, &name, change, blocked, count, done)
                }
                _ => Err(Message::ChangeNotAnAction {
                    change: change.to_string(),
                }
                .into()),
            }
        };

        repo.failed |= result.is_err();
        repo.remaining = repo.remaining.saturating_sub(1);

        if repo.remaining == 0 {
            super::finish_task(task, !repo.failed, self.summary.describe(&label));
        } else {
            repo.task = Some(task);
        }

        self.repos.insert(label, repo);
        result
    }

    /// Stop showing progress, returning what became of the crates.
    pub(super) fn finish(self) -> Summary {
        self.summary
    }

    fn release(
        &self,
        scope: &Scope,
        path: &RelativePath,
        version: &Version,
        packages: &[ReleasePackage],
        manifests: &[ReleaseManifest],
    ) -> Result<()> {
        let message = release_message(version, packages);
        let dir = self.cx.display(path);
        let rel = path;
        let path = self.cx.to_path(path);
        let git = self.cx.require_git()?;
        let repo = self.matcher.match_path(&overlay::key(self.cx.fs, &path));

        let tags = step(scope, "committing", |step| {
            step.result(format!("`{message}`"));

            let files = self
                .files
                .iter()
                .filter(|(index, _)| *index == repo)
                .map(|(_, path)| path.clone())
                .collect::<Vec<_>>();

            let release = ReleaseFiles::find(step, self.cx.fs, git, &path, &files)?;
            release.warn_left_out(&dir);

            let left = ReleaseLeft::find(
                step,
                self.cx,
                self.matcher,
                rel,
                version,
                packages,
                manifests,
                &release,
            )?;

            match left.commit {
                CommitLeft::Missing => {}
                CommitLeft::Made => {
                    step.result(format!("`{message}`, already made"));
                    return Ok(left.tags);
                }
                CommitLeft::Unneeded => {
                    step.result(if left.tags.is_empty() {
                        "nothing to commit, `HEAD` is already tagged"
                    } else {
                        "nothing to commit, tagging `HEAD`"
                    });
                    return Ok(left.tags);
                }
            }

            if release.commit.is_empty() {
                return Err(Message::ReleaseNoChangesToCommit {
                    dir: dir.to_string(),
                    message,
                }
                .into());
            }

            git.intend_to_add(step, &path, &release.untracked)?;
            git.commit_only(step, &path, &message, &release.commit)?;

            let count = release.commit.len();
            step.result(format!("`{message}`, {}", super::files(count)));
            Ok(left.tags)
        })?;

        for tag in tags {
            step(scope, "tagging", |step| {
                step.result(format!("`{tag}`"));
                git.tag(step, &path, &tag)
            })?;
        }

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn publish(
        &mut self,
        scope: &Scope,
        repo: &str,
        name: &str,
        change: &Change,
        blocked: Option<&str>,
        count: Option<(usize, usize)>,
        done: Option<(usize, usize)>,
    ) -> Result<()> {
        // What is left behind says how many are done including this one.
        let tell = |step: &Scope, what: Option<&str>| {
            let mut parts = Vec::new();
            parts.extend(done.map(|(done, total)| format!("{done}/{total}")));
            parts.extend(what.map(str::to_owned));

            if !parts.is_empty() {
                step.result(parts.join(" · "));
            }
        };

        if !self.cx.is_terminated() {
            self.clean.check_ahead(scope, self.cx);
        }

        let refused = match change {
            Change::Publish { manifest_dir, .. } => self.clean.refused.remove(manifest_dir),
            _ => None,
        };

        let mut outcome = None;

        let result = step(scope, &format!("publishing {name}"), |step| {
            show_count(step, count);
            tell(step, None);

            let skipped = if self.cx.is_terminated() {
                Some((
                    Outcome::Interrupted,
                    String::from("not published, since kick was interrupted"),
                ))
            } else if let Some(error) = refused {
                return Err(error);
            } else if let Some(name) = self.clean.held_back.get(repo) {
                Some((
                    Outcome::HeldBack(name.clone()),
                    format!("not published, since `{name}` can't be"),
                ))
            } else {
                blocked.map(|dep| {
                    (
                        Outcome::Blocked(dep.to_owned()),
                        format!("not published, since `{dep}` was not"),
                    )
                })
            };

            if let Some((skipped, reason)) = skipped {
                step.result(&reason);
                outcome = Some(skipped);
                return Err(Message::ReportedPublishSkipped {
                    name: name.to_owned(),
                    reason,
                }
                .into());
            }

            let published = publish_crate(
                step,
                self.cx,
                &mut self.cargo,
                &mut self.clean,
                change,
                count,
            )?;

            tell(
                step,
                Some(match &published {
                    Outcome::DryRun => "dry run succeeded",
                    Outcome::AlreadyPublished => "already published, skipped",
                    _ => "published",
                }),
            );

            outcome = Some(published);
            Ok(())
        });

        let outcome = match (&result, outcome) {
            (_, Some(outcome)) => outcome,
            (Err(error), None) => Outcome::Failed(error.to_string()),
            (Ok(()), None) => Outcome::Published,
        };

        self.summary.push(repo, name.to_owned(), outcome);
        result
    }
}

/// Publish a crate, as the step `scope`.
fn publish_crate(
    scope: &Scope,
    cx: &Ctxt<'_>,
    cargo: &mut impl Cargo,
    clean: &mut Clean,
    change: &Change,
    count: Option<(usize, usize)>,
) -> Result<Outcome> {
    let Change::Publish {
        name,
        dry_run,
        manifest_dir,
        args,
        no_verify,
        allow_dirty,
        remove_dev,
        circular_dev,
        depends_on: _,
        trug_wasm,
    } = change
    else {
        return Err(Message::ChangeNotAPublish {
            change: change.to_string(),
        }
        .into());
    };

    let dir = cx.display(manifest_dir);
    let path = cx.to_path(manifest_dir);

    publish::check_leftover_backup(&path)?;

    let mut allow_dirty = allow_dirty.clone();
    let rewrites_manifest = *remove_dev || !circular_dev.is_empty();

    // It was clean before anything was published, but that can take a while.
    if let Some(c) = clean.get(manifest_dir) {
        part(scope, "checking for uncommitted changes", count, |part| {
            clean.check(part, cx, c)
        })?;
    }

    if let Some(wasm) = trug_wasm {
        part(scope, "building trug module", count, |part| {
            clean.noting_locks(part, cx, &path, || {
                cargo.build_trug_module(part, &path, name, wasm)
            })?;
            part.result(wasm.as_str());
            Ok(())
        })
        .with_context(|| Message::PublishNotPublishing {
            dir: dir.to_string(),
            name: name.clone(),
        })?;

        if allow_dirty.is_none() {
            tracing::info!("{dir}: With `--allow-dirty` since the trug module {wasm} is rebuilt.");
            allow_dirty = Some(AllowDirty::TrugModule);
        }
    }

    let mut command = publish_command(no_verify.as_ref(), allow_dirty.as_ref(), *dry_run, args);
    command.stdin(Stdio::null()).current_dir(&path);

    let backup = if rewrites_manifest {
        part(scope, "removing dev-dependencies", count, |part| {
            remove_dev_dependencies(part, cx, manifest_dir, &path, *remove_dev, circular_dev)
        })?
    } else {
        None
    };

    let result = clean.noting_locks(scope, cx, &path, || {
        cargo.publish(scope, &mut command, name)
    });

    if let Some(mut backup) = backup {
        part(scope, "restoring Cargo.toml", count, |_| backup.restore()).with_context(|| {
            Message::PublishRestoreManifestFailed {
                dir: dir.to_string(),
            }
        })?;
    }

    let published = result?;

    // A real publish stops with an error when the version is already published,
    // which we treat as success so that a partially failed publish can be run
    // again. A dry run only warns about it and still packages the crate.
    if published.already_exists {
        if !*dry_run {
            return Ok(Outcome::AlreadyPublished);
        }

        tracing::warn!("{dir}: `{name}` is already published, a real publish would skip it");
    }

    if !published.status.success() {
        return Err(Message::ReportedStatus {
            status: process::describe_status(published.status),
        }
        .into());
    }

    Ok(if *dry_run {
        Outcome::DryRun
    } else {
        Outcome::Published
    })
}

fn publish_command(
    no_verify: Option<&NoVerify>,
    allow_dirty: Option<&AllowDirty>,
    dry_run: bool,
    args: &[OsString],
) -> Command {
    let mut command = Command::new("cargo");
    command.arg("publish");

    if no_verify.is_some() {
        command.arg("--no-verify");
    }

    if allow_dirty.is_some() {
        command.arg("--allow-dirty");
    }

    if dry_run {
        command.arg("--dry-run");
    }

    command.args(args);
    command
}

/// Returns `None` if there was nothing to remove.
fn remove_dev_dependencies(
    scope: &Scope,
    cx: &Ctxt<'_>,
    manifest_dir: &RelativePath,
    path: &Path,
    all: bool,
    circular: &[CircularDev],
) -> Result<Option<ManifestBackup>> {
    let cargo_toml = manifest_dir.join("Cargo.toml");

    let mut manifest = crate::cargo::open(cx, &cargo_toml)?
        .with_context(|| Message::MissingPath(cx.display(&cargo_toml).to_string()))?;

    let removed = publish::strip_dev_dependencies(cx.paths, &mut manifest, all, circular);

    if removed.is_empty() {
        return Ok(None);
    }

    let backup = ManifestBackup::replace(cx.fs, path, &manifest)?;
    scope.result(removed.join(", "));
    Ok(Some(backup))
}

/// Log a failure, unless the step it happened in already tells.
pub(super) fn log_action_error(scope: &Scope, error: &Error) {
    if error.is_reported() {
        tracing::debug!("{error}");
    } else {
        log_error(scope, "Failed to apply change", error);
    }
}
