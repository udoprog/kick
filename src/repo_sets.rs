#![cfg_attr(not(test), deny(clippy::disallowed_methods, clippy::disallowed_types))]

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use crate::error::{Context, Error, Message, Result};
use chrono::{DateTime, Local, NaiveDateTime};
use relative_path::{RelativePath, RelativePathBuf};
use terrarium::{File, Filesystem, OpenOptions};

use crate::model::Repo;
use crate::tilde::Tilde;

/// Date format for temporary set snapshots.
const DATE_FORMAT: &str = "%y%m%d%H%M%S";
/// Number of rolling timestamped snapshots retained per temporary set.
const PRUNE: usize = 3;

/// The group of repos which have a primary `Cargo.toml`.
pub(crate) const RUST_GROUP: &str = "rust";

/// A built-in set which is computed when it is used, like `@all`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SpecialSet {
    All,
    Dirty,
    Outdated,
    Cached,
    Unreleased,
}

impl SpecialSet {
    pub(crate) const ALL: [Self; 5] = [
        Self::All,
        Self::Dirty,
        Self::Outdated,
        Self::Cached,
        Self::Unreleased,
    ];

    /// The name of the set, without its `@` prefix.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Dirty => "dirty",
            Self::Outdated => "outdated",
            Self::Cached => "cached",
            Self::Unreleased => "unreleased",
        }
    }

    pub(crate) fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|set| set.name() == name)
    }
}

/// Test if a character can be part of a name in a set expression.
pub(crate) fn is_expression_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Validate the name of a group, which is used as `@<name>` in set expressions.
pub(crate) fn validate_group_name(name: &str) -> Result<()> {
    if name.is_empty() || !name.chars().all(is_expression_char) {
        return Err(Error::from(Message::InvalidGroupName {
            name: name.to_owned(),
        }));
    }

    if SpecialSet::from_name(name).is_some() {
        return Err(Error::from(Message::ReservedGroupName {
            name: name.to_owned(),
        }));
    }

    Ok(())
}

/// Distinguishes durable persistent sets from ephemeral temporary run sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum SetKind {
    Persistent,
    Temporary,
}

impl fmt::Display for SetKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Persistent => f.write_str("persistent"),
            Self::Temporary => f.write_str("temporary"),
        }
    }
}

/// Summary of an available set for listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SetSummary {
    pub(crate) name: String,
    pub(crate) kind: SetKind,
    pub(crate) count: usize,
    pub(crate) snapshots: usize,
    pub(crate) latest: Option<NaiveDateTime>,
    pub(crate) shadowed: bool,
}

/// Validate a set name for safety and syntax.
pub(crate) fn validate_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(Error::from(Message::EmptySetName));
    }

    if name.starts_with('@') {
        return Err(Error::from(Message::SetNameStartsWithAt {
            name: name.to_owned(),
        }));
    }

    if name == "."
        || name.contains("..")
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return Err(Error::from(Message::InvalidSetName {
            name: name.to_owned(),
        }));
    }

    Ok(())
}

/// Validate the name of a set which is to be created, which set expressions
/// have to be able to refer to.
pub(crate) fn validate_new_name(name: &str) -> Result<()> {
    validate_name(name)?;

    if !name.chars().all(is_expression_char) {
        return Err(Error::from(Message::UnusableSetName {
            name: name.to_owned(),
        }));
    }

    Ok(())
}

/// Check whether a set name is reserved for temporary runs.
pub(crate) fn is_reserved_name(name: &str) -> bool {
    matches!(name, "good" | "bad")
}

/// Validate a name for a persistent set, which might already exist.
pub(crate) fn validate_persistent_name(name: &str) -> Result<()> {
    validate_name(name)?;

    if is_reserved_name(name) {
        return Err(Error::from(Message::ReservedSetName {
            name: name.to_owned(),
        }));
    }

    Ok(())
}

/// Collection of persistent and temporary repo sets.
#[derive(Debug)]
pub(crate) struct RepoSets {
    fs: Filesystem,
    persistent_dir: PathBuf,
    temporary_dir: PathBuf,
    persistent: BTreeMap<String, PathBuf>,
    temporary: BTreeMap<String, Known>,
    updates: Vec<(String, RepoSet, String)>,
}

impl RepoSets {
    /// Locate the temporary sets directory for a project or global repos,
    /// mirroring [`crate::changes::ChangesFile::new`].
    pub(crate) fn temporary_dir(
        fs: &Filesystem,
        state: Option<&Path>,
        root: &Path,
        global: bool,
        persistent_dir: &Path,
    ) -> PathBuf {
        let Some(state) = state else {
            return persistent_dir.join("tmp");
        };

        if global {
            state.join("sets").join("global")
        } else {
            let root = fs.canonicalize(root).unwrap_or_else(|_| root.to_owned());
            state
                .join("sets")
                .join("projects")
                .join(crate::changes::escape_path(&root))
        }
    }

    /// Load persistent and temporary sets from the given directories.
    #[tracing::instrument(level = "trace", ret, skip_all)]
    pub(crate) fn new<P, T>(fs: &Filesystem, persistent_dir: P, temporary_dir: T) -> Result<Self>
    where
        P: AsRef<Path>,
        T: AsRef<Path>,
    {
        let persistent_dir = persistent_dir.as_ref();
        let temporary_dir = temporary_dir.as_ref();

        let mut sets = Self {
            fs: fs.clone(),
            persistent_dir: persistent_dir.into(),
            temporary_dir: temporary_dir.into(),
            persistent: BTreeMap::default(),
            temporary: BTreeMap::default(),
            updates: Vec::default(),
        };

        sets.scan_persistent()?;
        sets.scan_temporary()?;
        Ok(sets)
    }

    fn scan_persistent(&mut self) -> Result<()> {
        let dir = match self.fs.read_dir(&self.persistent_dir) {
            Ok(dir) => dir,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e).with_context(|| Message::Path(self.persistent_dir.clone())),
        };

        for e in dir {
            let e = e.with_context(|| Message::Path(self.persistent_dir.clone()))?;
            let path = e.path();

            if !e.file_type().is_ok_and(|ft| ft.is_file()) {
                continue;
            }

            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };

            if name.starts_with('.') {
                continue;
            }

            self.persistent.insert(name.to_owned(), path);
        }

        Ok(())
    }

    fn scan_temporary(&mut self) -> Result<()> {
        let dir = match self.fs.read_dir(&self.temporary_dir) {
            Ok(dir) => dir,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e).with_context(|| Message::Path(self.temporary_dir.clone())),
        };

        for e in dir {
            let e = e.with_context(|| Message::Path(self.temporary_dir.clone()))?;
            let path = e.path();

            if !e.file_type().is_ok_and(|ft| ft.is_file()) {
                continue;
            }

            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };

            if name.starts_with('.') {
                continue;
            }

            let (id, date, path) = 'out: {
                if let Some((id, tail)) = name.rsplit_once('-')
                    && let Ok(date) = NaiveDateTime::parse_from_str(tail, DATE_FORMAT)
                {
                    let base = path.with_file_name(id);
                    break 'out (id, Some(date), base);
                }

                (name, None, path.clone())
            };

            let known = self
                .temporary
                .entry(id.to_owned())
                .or_insert_with(|| Known::new(path.clone()));

            known.base |= date.is_none();
            known.dates.extend(date);
        }

        Ok(())
    }

    /// Test if there is a set with the given name.
    pub(crate) fn contains(&self, id: &str) -> bool {
        self.persistent.contains_key(id) || self.temporary.contains_key(id)
    }

    /// Find the file of a persistent set, whatever its name.
    fn find_persistent(&self, name: &str) -> Option<PathBuf> {
        if let Some(path) = self.persistent.get(name) {
            return Some(path.clone());
        }

        // NB: Hidden files are not sets, but it used to be possible to create
        // sets with such names.
        if !name.starts_with('.') || validate_name(name).is_err() {
            return None;
        }

        let path = self.persistent_dir.join(name);
        self.fs.is_file(&path).then_some(path)
    }

    /// List all available persistent and temporary sets.
    pub(crate) fn list(&self) -> Result<Vec<SetSummary>> {
        let mut summaries = Vec::new();

        for (name, path) in &self.persistent {
            let count = load_file(&self.fs, path)?.map_or(0, |s| s.len());
            summaries.push(SetSummary {
                name: name.clone(),
                kind: SetKind::Persistent,
                count,
                snapshots: 0,
                latest: None,
                shadowed: false,
            });
        }

        for (name, known) in &self.temporary {
            let path = temporary_read_path(name, known)?;
            let count = load_file(&self.fs, &path)?.map_or(0, |s| s.len());
            summaries.push(SetSummary {
                name: name.clone(),
                kind: SetKind::Temporary,
                count,
                snapshots: known.dates.len(),
                latest: known.dates.last().copied(),
                shadowed: self.persistent.contains_key(name),
            });
        }

        summaries.sort_by(|a, b| a.name.cmp(&b.name).then(a.kind.cmp(&b.kind)));
        Ok(summaries)
    }

    /// Load a set by name, preferring persistent sets over temporary sets.
    pub(crate) fn load(&self, id: &str) -> Result<Option<RepoSet>> {
        Ok(self.load_with_kind(id)?.map(|(_, set)| set))
    }

    /// Load a set by name along with its kind, preferring persistent sets over
    /// temporary sets.
    pub(crate) fn load_with_kind(&self, id: &str) -> Result<Option<(SetKind, RepoSet)>> {
        if let Some(path) = self.persistent.get(id)
            && let Some(set) = load_file(&self.fs, path)?
        {
            return Ok(Some((SetKind::Persistent, set)));
        }

        if let Some(known) = self.temporary.get(id) {
            let path = temporary_read_path(id, known)?;
            if let Some(set) = load_file(&self.fs, &path)? {
                return Ok(Some((SetKind::Temporary, set)));
            }
        }

        Ok(None)
    }

    /// Create a persistent set from the given repo paths.
    pub(crate) fn create_persistent(
        &mut self,
        name: &str,
        repos: &[RelativePathBuf],
        force: bool,
    ) -> Result<PathBuf> {
        validate_persistent_name(name)?;
        validate_new_name(name)?;

        let path = self.persistent_dir.join(name);

        if !force && (self.persistent.contains_key(name) || self.fs.exists(&path)) {
            return Err(Error::from(Message::PersistentSetAlreadyExists {
                name: name.to_owned(),
                can_force: true,
            }));
        }

        let mut seen = HashSet::new();
        let mut lines = Vec::new();

        for repo in repos {
            if seen.insert(repo.as_relative_path()) {
                lines.push(repo.as_str().to_owned());
            }
        }

        write_lines(&self.fs, &self.persistent_dir, &path, &lines)?;
        self.persistent.insert(name.to_owned(), path.clone());
        Ok(path)
    }

    /// Add repos to an existing persistent set (or create it when `create` is
    /// set), preserving existing comments, blank lines, and ordering.
    pub(crate) fn add_persistent(
        &mut self,
        name: &str,
        repos: &[RelativePathBuf],
        create: bool,
    ) -> Result<(usize, PathBuf)> {
        validate_persistent_name(name)?;

        let Some(path) = self.persistent.get(name).cloned() else {
            validate_new_name(name)?;

            if create {
                let mut seen = HashSet::new();
                let count = repos
                    .iter()
                    .filter(|r| seen.insert(r.as_relative_path()))
                    .count();
                let path = self.create_persistent(name, repos, false)?;
                return Ok((count, path));
            }

            return Err(Error::from(Message::PersistentSetNotFound {
                name: name.to_owned(),
                can_create: true,
            }));
        };

        let existing = load_file(&self.fs, &path)?.unwrap_or_default();
        let mut lines = existing.raw;
        let mut present: HashSet<RelativePathBuf> = existing.order.into_iter().collect();
        let mut added = 0usize;

        for repo in repos {
            if present.insert(repo.clone()) {
                lines.push(repo.as_str().to_owned());
                added = added.saturating_add(1);
            }
        }

        write_lines(&self.fs, &self.persistent_dir, &path, &lines)?;
        Ok((added, path))
    }

    /// Remove repos from an existing persistent set, preserving comments,
    /// blank lines, and the ordering of remaining entries.
    pub(crate) fn remove_persistent(
        &mut self,
        name: &str,
        repos: &[RelativePathBuf],
    ) -> Result<(usize, PathBuf)> {
        validate_persistent_name(name)?;

        let Some(path) = self.persistent.get(name).cloned() else {
            return Err(Error::from(Message::PersistentSetNotFound {
                name: name.to_owned(),
                can_create: false,
            }));
        };

        let existing = load_file(&self.fs, &path)?.unwrap_or_default();
        let to_remove: HashSet<&RelativePath> =
            repos.iter().map(|r| r.as_relative_path()).collect();
        let mut lines = Vec::with_capacity(existing.raw.len());
        let mut removed = 0usize;

        for line in existing.raw {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                lines.push(line);
                continue;
            }

            if to_remove.contains(RelativePath::new(trimmed)) {
                removed = removed.saturating_add(1);
            } else {
                lines.push(line);
            }
        }

        write_lines(&self.fs, &self.persistent_dir, &path, &lines)?;
        Ok((removed, path))
    }

    /// Delete a persistent or temporary set. If both exist with the same name,
    /// the persistent set is deleted (matching lookup precedence).
    pub(crate) fn delete(&mut self, name: &str) -> Result<SetKind> {
        if let Some(path) = self.find_persistent(name) {
            remove_if_exists(&self.fs, &path)?;
            self.persistent.remove(name);
            return Ok(SetKind::Persistent);
        }

        if let Some(known) = self.temporary.remove(name) {
            remove_if_exists(&self.fs, &known.path)?;

            for date in &known.dates {
                let snapshot = self
                    .temporary_dir
                    .join(format!("{name}-{}", date.format(DATE_FORMAT)));
                remove_if_exists(&self.fs, &snapshot)?;
            }

            return Ok(SetKind::Temporary);
        }

        validate_name(name)?;

        Err(Error::from(Message::SetNotFound {
            name: name.to_owned(),
        }))
    }

    /// Rename a persistent set. Any existing name can be renamed, so that sets
    /// which can't be referred to can be given one which can.
    pub(crate) fn rename_persistent(&mut self, old: &str, new: &str) -> Result<PathBuf> {
        validate_persistent_name(new)?;
        validate_new_name(new)?;

        let Some(old_path) = self.find_persistent(old) else {
            validate_name(old)?;

            if self.temporary.contains_key(old) {
                return Err(Error::from(Message::CannotRenameTemporarySet {
                    old: old.to_owned(),
                    new: new.to_owned(),
                }));
            }

            return Err(Error::from(Message::PersistentSetNotFound {
                name: old.to_owned(),
                can_create: false,
            }));
        };

        let new_path = self.persistent_dir.join(new);

        if self.persistent.contains_key(new) || self.fs.exists(&new_path) {
            return Err(Error::from(Message::PersistentSetAlreadyExists {
                name: new.to_owned(),
                can_force: false,
            }));
        }

        self.fs
            .rename(&old_path, &new_path)
            .with_context(|| Message::MovingPath {
                from: old_path.clone(),
                to: new_path.clone(),
            })?;
        self.persistent.remove(old);
        self.persistent.insert(new.to_owned(), new_path.clone());
        Ok(new_path)
    }

    /// Return the path to a persistent set file for editing, creating the
    /// persistent sets directory if needed.
    pub(crate) fn persistent_path_for_edit(&mut self, name: &str) -> Result<PathBuf> {
        validate_persistent_name(name)?;

        if !self.persistent.contains_key(name) {
            validate_new_name(name)?;
        }

        if !self.fs.is_dir(&self.persistent_dir) {
            self.fs
                .create_dir_all(&self.persistent_dir)
                .with_context(|| Message::Path(self.persistent_dir.clone()))?;
        }

        Ok(self.persistent_dir.join(name))
    }

    /// Queue a temporary set update to be written on [`Self::commit`].
    pub(crate) fn save_temporary<D>(&mut self, id: &str, set: RepoSet, hint: &D)
    where
        D: ?Sized + fmt::Display,
    {
        self.updates.push((id.into(), set, hint.to_string()));
    }

    /// Commit queued temporary set updates with timestamped snapshots and pruning.
    pub(crate) fn commit(&mut self) -> Result<()> {
        fn write_set(
            set: &RepoSet,
            hint: &str,
            now: DateTime<Local>,
            mut f: File,
        ) -> io::Result<()> {
            writeln!(f, "# {hint}")?;
            writeln!(f, "# date: {now}")?;

            for line in &set.raw {
                writeln!(f, "{line}")?;
            }

            for repo in &set.added {
                writeln!(f, "{repo}")?;
            }

            f.flush()?;
            Ok(())
        }

        let now = Local::now();
        let timestamp = now.naive_local().format(DATE_FORMAT).to_string();

        for (id, set, hint) in self.updates.drain(..) {
            tracing::trace!(?id, ?timestamp, "Saving temporary set");

            let base_path = self.temporary_dir.join(&id);

            let paths = [
                base_path.clone(),
                self.temporary_dir.join(format!("{id}-{timestamp}")),
            ];

            let known = self
                .temporary
                .entry(id.clone())
                .or_insert_with(|| Known::new(base_path));
            known.base = true;
            known.dates.insert(now.naive_local());

            for path in paths {
                if !self.fs.is_dir(&self.temporary_dir) {
                    self.fs
                        .create_dir_all(&self.temporary_dir)
                        .with_context(|| Message::Path(self.temporary_dir.clone()))?;
                }

                let f = match create_file(&self.fs, &path) {
                    Ok(file) => file,
                    Err(e) => return Err(e).with_context(|| Message::Path(path.clone())),
                };

                write_set(&set, &hint, now, f).with_context(|| Message::Path(path.clone()))?;
            }
        }

        // Prune old temporary snapshots.
        for (id, known) in &mut self.temporary {
            while known.dates.len() > PRUNE {
                let Some(date) = known.dates.pop_first() else {
                    continue;
                };

                let path = self
                    .temporary_dir
                    .join(format!("{id}-{}", date.format(DATE_FORMAT)));
                tracing::trace!(
                    path = path.tilde().to_string(),
                    "Removing old temporary set"
                );
                let _ = self.fs.remove_file(&path);
            }
        }

        Ok(())
    }
}

fn temporary_read_path(id: &str, known: &Known) -> Result<PathBuf> {
    let mut path = known.path.clone();

    if !known.base {
        let latest = known
            .dates
            .last()
            .with_context(|| Message::MissingLatestSet { id: id.to_owned() })?;

        path.set_file_name(format!("{id}-{}", latest.format(DATE_FORMAT)));
    }

    Ok(path)
}

fn load_file(fs: &Filesystem, path: &Path) -> Result<Option<RepoSet>> {
    let file = match fs.open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| Message::Path(path.to_owned())),
    };

    let mut set = RepoSet::default();
    let reader = BufReader::new(file);

    for (n, line) in reader.lines().enumerate() {
        let line = line.with_context(|| Message::Path(path.to_owned()))?;
        set.raw.push(line.clone());

        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        let repo = RelativePathBuf::from(trimmed);
        if set.repos.insert(repo.clone(), n).is_none() {
            set.order.push(repo);
        }
    }

    Ok(Some(set))
}

/// Create a file, or empty the one which is there.
fn create_file(fs: &Filesystem, path: &Path) -> io::Result<File> {
    fs.open_with(
        path,
        OpenOptions::new().write(true).create(true).truncate(true),
    )
}

fn write_lines(fs: &Filesystem, dir: &Path, path: &Path, lines: &[String]) -> Result<()> {
    if !fs.is_dir(dir) {
        fs.create_dir_all(dir)
            .with_context(|| Message::Path(dir.to_owned()))?;
    }

    let mut f = create_file(fs, path).with_context(|| Message::Path(path.to_owned()))?;

    for line in lines {
        writeln!(f, "{line}").with_context(|| Message::Path(path.to_owned()))?;
    }

    f.flush().with_context(|| Message::Path(path.to_owned()))?;
    Ok(())
}

fn remove_if_exists(fs: &Filesystem, path: &Path) -> Result<()> {
    match fs.remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| Message::Path(path.to_owned())),
    }
}

#[derive(Debug)]
struct Known {
    /// Indicates if there is a base set.
    base: bool,
    /// Base path of the set.
    path: PathBuf,
    /// Known dates.
    dates: BTreeSet<NaiveDateTime>,
}

impl Known {
    fn new(path: PathBuf) -> Self {
        Self {
            base: false,
            path,
            dates: BTreeSet::default(),
        }
    }
}

/// A set of loaded repos.
#[derive(Default, Debug, Clone)]
pub(crate) struct RepoSet {
    raw: Vec<String>,
    repos: HashMap<RelativePathBuf, usize>,
    order: Vec<RelativePathBuf>,
    added: BTreeSet<RelativePathBuf>,
}

impl RepoSet {
    /// Add the given repo to the set.
    pub(crate) fn insert(&mut self, repo: &Repo) {
        self.insert_path(repo.path().to_owned());
    }

    /// Add the given repo path to the set.
    pub(crate) fn insert_path(&mut self, path: RelativePathBuf) {
        if !self.repos.contains_key(&path) {
            self.added.insert(path);
        }
    }

    /// Number of unique repos in the set.
    pub(crate) fn len(&self) -> usize {
        self.order.len().saturating_add(self.added.len())
    }

    /// Iterate over all repos in the set in deterministic order.
    pub(crate) fn iter(&self) -> impl Iterator<Item = &RelativePath> {
        self.order
            .iter()
            .chain(self.added.iter())
            .map(|p| p.as_relative_path())
    }

    /// Iterate over all repos in the set.
    pub(crate) fn into_iter(self) -> impl Iterator<Item = RelativePathBuf> {
        self.order.into_iter().chain(self.added)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use relative_path::RelativePathBuf;
    use terrarium::{Filesystem, Memory};

    use super::{
        RepoSet, RepoSets, SetKind, is_reserved_name, validate_name, validate_new_name,
        validate_persistent_name,
    };

    #[test]
    fn name_validation_and_reserved() {
        assert!(validate_name("core").is_ok());
        assert!(validate_name("my_set_1").is_ok());
        assert!(validate_name("good").is_ok());
        assert!(validate_name("bad").is_ok());

        assert!(validate_name("").is_err());
        assert!(validate_name("@all").is_err());
        assert!(validate_name("a/b").is_err());
        assert!(validate_name("a\\b").is_err());
        assert!(validate_name("..").is_err());
        assert!(validate_name("a..b").is_err());
        assert!(validate_name(".").is_err());

        assert!(is_reserved_name("good"));
        assert!(is_reserved_name("bad"));
        assert!(!is_reserved_name("core"));

        assert!(validate_persistent_name("good").is_err());
        assert!(validate_persistent_name("bad").is_err());
        assert!(validate_persistent_name("core").is_ok());
    }

    #[test]
    fn persistent_and_temporary_storage_separation_and_precedence() {
        let fs = Filesystem::from(Memory::new());
        let persistent_dir = Path::new("/persistent");
        let temporary_dir = Path::new("/temporary");

        let mut sets = RepoSets::new(&fs, persistent_dir, temporary_dir).unwrap();

        let mut tmp_set = RepoSet::default();
        tmp_set.insert_path(RelativePathBuf::from("repos/tmp_only"));
        sets.save_temporary("bad", tmp_set.clone(), "run failed");
        sets.save_temporary("shared", tmp_set, "remaining");
        sets.commit().unwrap();

        // Temporary sets land in temporary_dir with snapshots; persistent_dir stays clean.
        assert!(!fs.exists(persistent_dir));
        assert!(fs.is_file(temporary_dir.join("bad")));
        assert!(fs.is_file(temporary_dir.join("shared")));
        let bad_snapshots: Vec<_> = fs
            .read_dir(temporary_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with("bad-"))
            .collect();
        assert_eq!(bad_snapshots.len(), 1);

        // Creating persistent set writes a plain file without snapshots.
        sets.create_persistent(
            "shared",
            &[RelativePathBuf::from("repos/persistent_only")],
            false,
        )
        .unwrap();
        assert!(fs.is_file(persistent_dir.join("shared")));
        let p_entries: Vec<_> = fs.read_dir(persistent_dir).unwrap().collect();
        assert_eq!(p_entries.len(), 1);
        assert_eq!(
            fs.read_to_string(persistent_dir.join("shared")).unwrap(),
            "repos/persistent_only\n"
        );

        // Reload and verify lookup precedence: persistent wins over temporary.
        let sets = RepoSets::new(&fs, persistent_dir, temporary_dir).unwrap();
        let (kind, loaded) = sets.load_with_kind("shared").unwrap().unwrap();
        assert_eq!(kind, SetKind::Persistent);
        let repos: Vec<_> = loaded.into_iter().collect();
        assert_eq!(repos, vec![RelativePathBuf::from("repos/persistent_only")]);

        let (kind, loaded) = sets.load_with_kind("bad").unwrap().unwrap();
        assert_eq!(kind, SetKind::Temporary);
        let repos: Vec<_> = loaded.into_iter().collect();
        assert_eq!(repos, vec![RelativePathBuf::from("repos/tmp_only")]);

        let list = sets.list().unwrap();
        assert_eq!(list.len(), 3);
        assert!(
            list.iter()
                .any(|s| s.name == "shared" && s.kind == SetKind::Persistent && !s.shadowed)
        );
        assert!(
            list.iter()
                .any(|s| s.name == "shared" && s.kind == SetKind::Temporary && s.shadowed)
        );
        assert!(
            list.iter()
                .any(|s| s.name == "bad" && s.kind == SetKind::Temporary && !s.shadowed)
        );
    }

    #[test]
    fn comment_and_blank_line_preserving_add_and_remove() {
        let fs = Filesystem::from(Memory::new());
        let persistent_dir = Path::new("/persistent");
        let temporary_dir = Path::new("/temporary");

        fs.create_dir_all(persistent_dir).unwrap();
        fs.write(
            persistent_dir.join("core"),
            "# Core repositories\n\nrepos/alpha\n# keep this note\nrepos/beta\n",
        )
        .unwrap();

        let mut sets = RepoSets::new(&fs, persistent_dir, temporary_dir).unwrap();

        // Load skips comments and blank lines.
        let loaded = sets.load("core").unwrap().unwrap();
        let repos: Vec<_> = loaded.into_iter().collect();
        assert_eq!(
            repos,
            vec![
                RelativePathBuf::from("repos/alpha"),
                RelativePathBuf::from("repos/beta"),
            ]
        );

        // Add skips existing and appends new while preserving comments/blank lines.
        let (added, _) = sets
            .add_persistent(
                "core",
                &[
                    RelativePathBuf::from("repos/beta"),
                    RelativePathBuf::from("repos/gamma"),
                ],
                false,
            )
            .unwrap();
        assert_eq!(added, 1);
        assert_eq!(
            fs.read_to_string(persistent_dir.join("core")).unwrap(),
            "# Core repositories\n\nrepos/alpha\n# keep this note\nrepos/beta\nrepos/gamma\n"
        );

        // Remove drops matching entries and preserves comments/blank lines/order.
        let (removed, _) = sets
            .remove_persistent("core", &[RelativePathBuf::from("repos/alpha")])
            .unwrap();
        assert_eq!(removed, 1);
        assert_eq!(
            fs.read_to_string(persistent_dir.join("core")).unwrap(),
            "# Core repositories\n\n# keep this note\nrepos/beta\nrepos/gamma\n"
        );
    }

    #[test]
    fn new_names_can_be_used_in_expressions() {
        for name in ["core", "my_set_1", "good", "A"] {
            validate_new_name(name).unwrap();
        }

        let fs = Filesystem::from(Memory::new());
        let persistent_dir = Path::new("/persistent");
        let mut sets = RepoSets::new(&fs, persistent_dir, Path::new("/temporary")).unwrap();
        sets.create_persistent("core", &[], false).unwrap();

        for name in ["", "my-set", "a b", "x+y", ".foo", "@a", "å"] {
            assert!(validate_new_name(name).is_err(), "{name}");
            assert!(sets.create_persistent(name, &[], false).is_err(), "{name}");
            assert!(sets.create_persistent(name, &[], true).is_err(), "{name}");
            assert!(sets.add_persistent(name, &[], true).is_err(), "{name}");
            assert!(sets.rename_persistent("core", name).is_err(), "{name}");
            assert!(sets.persistent_path_for_edit(name).is_err(), "{name}");
        }

        assert_eq!(fs.read_dir(persistent_dir).unwrap().count(), 1);
    }

    /// Sets which were created before their names were checked.
    #[test]
    fn existing_names_can_be_renamed_and_deleted() {
        let fs = Filesystem::from(Memory::new());
        let persistent_dir = Path::new("/persistent");
        fs.create_dir_all(persistent_dir).unwrap();

        for name in ["my-set", "x+y", ".foo", ".bar", "bad"] {
            fs.write(persistent_dir.join(name), "repos/a\n").unwrap();
        }

        let mut sets = RepoSets::new(&fs, persistent_dir, Path::new("/temporary")).unwrap();

        let repo = RelativePathBuf::from("repos/b");
        assert_eq!(sets.add_persistent("my-set", &[repo], false).unwrap().0, 1);
        sets.persistent_path_for_edit("my-set").unwrap();

        for (old, new) in [("my-set", "my_set"), (".foo", "foo"), ("bad", "failed")] {
            sets.rename_persistent(old, new).unwrap();
            assert!(sets.load(new).unwrap().is_some(), "{new}");
            assert!(sets.rename_persistent(old, "other").is_err(), "{old}");
        }

        for name in ["x+y", ".bar"] {
            assert_eq!(sets.delete(name).unwrap(), SetKind::Persistent);
            assert!(sets.delete(name).is_err(), "{name}");
        }

        assert!(sets.delete("../persistent/foo").is_err());
        assert_eq!(fs.read_dir(persistent_dir).unwrap().count(), 3);
    }

    #[test]
    fn delete_and_rename() {
        let fs = Filesystem::from(Memory::new());
        let persistent_dir = Path::new("/persistent");
        let temporary_dir = Path::new("/temporary");

        let mut sets = RepoSets::new(&fs, persistent_dir, temporary_dir).unwrap();
        sets.create_persistent("alpha", &[RelativePathBuf::from("repos/a")], false)
            .unwrap();

        // Duplicate create fails without force, succeeds with force.
        assert!(sets.create_persistent("alpha", &[], false).is_err());
        sets.create_persistent("alpha", &[RelativePathBuf::from("repos/b")], true)
            .unwrap();

        // Rename to reserved name fails.
        assert!(sets.rename_persistent("alpha", "bad").is_err());

        // Rename to valid name succeeds.
        sets.rename_persistent("alpha", "beta").unwrap();
        assert!(!fs.exists(persistent_dir.join("alpha")));
        assert!(fs.is_file(persistent_dir.join("beta")));

        // Delete persistent set.
        assert_eq!(sets.delete("beta").unwrap(), SetKind::Persistent);
        assert!(!fs.exists(persistent_dir.join("beta")));

        // Save and delete temporary set (removes base + snapshots).
        let mut tmp = RepoSet::default();
        tmp.insert_path(RelativePathBuf::from("repos/a"));
        sets.save_temporary("bad", tmp, "failed");
        sets.commit().unwrap();
        assert_eq!(sets.delete("bad").unwrap(), SetKind::Temporary);
        let remaining: Vec<_> = fs.read_dir(temporary_dir).unwrap().collect();
        assert!(remaining.is_empty());
    }
}
