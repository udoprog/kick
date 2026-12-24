//! The user-global kick configuration.
//!
//! This is a `Kick.toml` stored in kick's user configuration directory, such as
//! `~/.config/kick/Kick.toml` on Linux. It has the same schema as a project
//! `Kick.toml` and is loaded after every project `Kick.toml` as the least
//! specific layer.
//!
//! Every `*.toml` file under the `user.d/` directory next to it, in nested
//! sub-directories too, is loaded after it as a further global layer, sorted
//! by its path relative to `user.d/`. Later files are more specific.
//!
//! Every directory `repos.d/<name>/` next to it which holds a `Kick.toml` is a
//! further configuration repo, loaded after the files above. Each is loaded
//! like the top-level configuration: its `Kick.toml` followed by the files
//! under its own `user.d/`. Repos are loaded by ascending `priority`, an
//! optional top-level integer in the repo's `Kick.toml` which defaults to `0`,
//! and by `<name>` among repos of the same priority. Hidden directories and
//! directories without a `Kick.toml` are skipped. This allows splitting the
//! global configuration over several version-controlled repositories.
//!
//! Paths in them may be absolute, start with `~/`, or be relative in which case
//! they are resolved against the directory holding the file which sets them,
//! just like relative paths in a project `Kick.toml`. The exception is relative
//! `[repo."<path>"]` keys, which are resolved against the `root` set in the
//! machine-local [`CONFIG_TOML`], and are an error without one. Environment
//! variables are interpolated in them as described in [`crate::interpolate`].
//!
//! A top-level `discover` list in any of these files names directories whose
//! direct children are projects if they hold a `Kick.toml`. A discovered
//! project is treated as if it was declared in the file which found it, unless
//! a `[repo."<path>"]` section names it. Hidden directories, linked git
//! worktrees and the configuration directories themselves are never discovered.
//!
//! Inside of a project, a `[repo."<path>"]` section applies to the project
//! root or the repo of the project it resolves to, over the rest of the global
//! configuration and under the project's own. Other sections are ignored.

#![cfg_attr(not(test), deny(clippy::disallowed_methods, clippy::disallowed_types))]

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::io;
use std::path::{Component, Path, PathBuf};

use crate::error::{Context, Message, Result};
use nondestructive::toml::{Document, Entry, Table, TableMut};
use relative_path::RelativePathBuf;
use terrarium::Filesystem;

use crate::interpolate;
use crate::manifest::{self, ManifestVersion};
use crate::overlay;
use crate::tilde::Tilde;
use crate::worktree;

/// The directory next to the global `Kick.toml` holding further global
/// configuration files.
pub(crate) const USER_D: &str = "user.d";

/// The directory next to the global `Kick.toml` holding further global
/// configuration repos.
pub(crate) const REPOS_D: &str = "repos.d";

/// The top-level key in the `Kick.toml` of a configuration repo under
/// `repos.d/` which orders it among the other repos.
pub(crate) const PRIORITY: &str = "priority";

/// The top-level key listing directories to discover projects in.
pub(crate) const DISCOVER: &str = "discover";

/// A project found through [`DISCOVER`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Discovered {
    /// The directory of the project. If a `[repo."<key>"]` section names it,
    /// this is spelled as the section resolves.
    pub(crate) dir: PathBuf,
    /// The entry which found the project, as written.
    pub(crate) entry: String,
    /// The configuration file holding the entry.
    pub(crate) file: PathBuf,
    /// Whether a `[repo."<key>"]` section names the project, with or without a
    /// url. The section then decides which configuration applies to it.
    pub(crate) has_section: bool,
}

impl Discovered {
    /// Describe the entry which found the project and the file holding it.
    pub(crate) fn describe(&self, home: &Path) -> String {
        format!(
            "`{DISCOVER} = [\"{}\"]` in {}",
            self.entry,
            display(home, &self.file)
        )
    }
}

/// A configuration repo under `repos.d/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConfigRepo {
    /// The name of the repo, which is the name of its directory.
    pub(crate) name: String,
    /// The priority of the repo, repos with a higher priority are loaded
    /// later and so are more specific.
    pub(crate) priority: i64,
    /// The path of the repo's `Kick.toml`.
    pub(crate) path: PathBuf,
    /// The `*.toml` files under the repo's `user.d/`, in load order.
    pub(crate) user_d: Vec<PathBuf>,
}

impl fmt::Display for ConfigRepo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{REPOS_D}/{}, priority {}", self.name, self.priority)
    }
}

impl ConfigRepo {
    /// The repo's configuration files in load order.
    pub(crate) fn files(&self) -> impl Iterator<Item = &Path> {
        [self.path.as_path()]
            .into_iter()
            .chain(self.user_d.iter().map(PathBuf::as_path))
    }
}

/// The user-global configuration.
#[derive(Debug, Clone)]
pub(crate) struct Global {
    /// The filesystem the configuration is on.
    pub(crate) fs: Filesystem,
    /// The path of the global `Kick.toml`, or of the single file this layer
    /// is loaded from.
    pub(crate) path: PathBuf,
    /// The home directory, which a leading `~` expands to.
    pub(crate) home: PathBuf,
    /// Whether the global configuration provides the repos kick acts on. This
    /// is the case when kick runs outside of any project.
    pub(crate) provides_repos: bool,
    /// The `*.toml` files under `user.d/`, in load order.
    pub(crate) user_d: Vec<PathBuf>,
    /// The configuration repos under `repos.d/`, in load order.
    pub(crate) repos: Vec<ConfigRepo>,
    /// The configuration repo under `repos.d/` this layer belongs to, if it is
    /// one of the files of a repo.
    pub(crate) repo: Option<ConfigRepo>,
    /// The sync root directory from `config.toml` (or legacy `repos.toml`), if
    /// configured. Relative `[repo."<path>"]` keys resolve against it.
    pub(crate) root: Option<PathBuf>,
    /// The path of the top-level machine-local `config.toml`.
    pub(crate) config_toml_path: PathBuf,
    /// The projects found through [`DISCOVER`] in any of the files, each only
    /// once. Empty in a single [`layer`][Self::layer].
    pub(crate) discovered: Vec<Discovered>,
}

impl Global {
    /// The global configuration at `path`, discovering the files under the
    /// `user.d/` directory and the repos under the `repos.d/` directory next
    /// to it.
    pub(crate) fn new(fs: &Filesystem, path: &Path, home: &Path, provides_repos: bool) -> Self {
        let dir = config_dir(path, home);
        let user_d = user_d_files(fs, &dir.join(USER_D));
        let repos = config_repos(fs, &dir.join(REPOS_D));
        let root = read_sync_root(fs, dir, home);
        let config_toml_path = dir.join(CONFIG_TOML);

        let mut global = Self {
            fs: fs.clone(),
            path: path.to_owned(),
            home: home.to_owned(),
            provides_repos,
            user_d,
            repos,
            repo: None,
            root,
            config_toml_path,
            discovered: Vec::new(),
        };

        global.discovered = global.discover();
        global
    }

    /// Find the projects in the directories named by [`DISCOVER`].
    ///
    /// Directories are told apart by their canonical path. One found by more
    /// than one file belongs to the last of them in load order.
    fn discover(&self) -> Vec<Discovered> {
        let mut found = BTreeMap::new();

        for layer in self.layers() {
            let mut in_layer = BTreeMap::new();

            for entry in discover_entries(&self.fs, &layer.path) {
                // NB: Errors are reported when the configuration is loaded.
                let Ok(parent) = resolve_config(&self.home, layer.dir(), &entry, interpolate::env)
                else {
                    continue;
                };

                for dir in project_dirs(&self.fs, &parent) {
                    let Ok(canonical) = self.fs.canonicalize(&dir) else {
                        continue;
                    };

                    in_layer.entry(canonical).or_insert_with(|| Discovered {
                        dir,
                        entry: entry.clone(),
                        file: layer.path.clone(),
                        has_section: false,
                    });
                }
            }

            found.extend(in_layer);
        }

        if found.is_empty() {
            return Vec::new();
        }

        // The configuration directories hold a `Kick.toml` too.
        for dir in self.files().filter_map(Path::parent) {
            if let Ok(dir) = self.fs.canonicalize(dir) {
                found.remove(&dir);
            }
        }

        for layer in self.layers() {
            for key in repo_sections(&self.fs, &layer.path).keys() {
                let Ok(dir) = layer.resolve_repo(key) else {
                    continue;
                };

                if let Ok(canonical) = self.fs.canonicalize(&dir)
                    && let Some(discovered) = found.get_mut(&canonical)
                {
                    discovered.dir = dir;
                    discovered.has_section = true;
                }
            }
        }

        found.into_values().collect()
    }

    /// Every global configuration file in load order, from least to most
    /// specific: the global `Kick.toml`, the files under `user.d/`, and then
    /// the files of each repo under `repos.d/`.
    pub(crate) fn files(&self) -> impl Iterator<Item = &Path> {
        [self.path.as_path()]
            .into_iter()
            .chain(self.user_d.iter().map(PathBuf::as_path))
            .chain(self.repos.iter().flat_map(ConfigRepo::files))
    }

    /// The layer of the global configuration loaded from the file at `path`,
    /// which relative paths in it are resolved against.
    pub(crate) fn layer(&self, path: &Path) -> Self {
        Self {
            fs: self.fs.clone(),
            path: path.to_owned(),
            home: self.home.clone(),
            provides_repos: self.provides_repos,
            user_d: Vec::new(),
            repos: Vec::new(),
            repo: self.repo_of(path).cloned(),
            root: self.root.clone(),
            config_toml_path: self.config_toml_path.clone(),
            discovered: Vec::new(),
        }
    }

    /// The configuration repo under `repos.d/` which the file at `path`
    /// belongs to, if any.
    pub(crate) fn repo_of(&self, path: &Path) -> Option<&ConfigRepo> {
        self.repos.iter().find(|r| r.files().any(|f| f == path))
    }

    /// Whether this layer is the `Kick.toml` of a configuration repo under
    /// `repos.d/`, in which the `priority` key is accepted.
    pub(crate) fn repo_root(&self) -> bool {
        self.repo.as_ref().is_some_and(|r| r.path == self.path)
    }

    /// Every layer of the global configuration in load order.
    pub(crate) fn layers(&self) -> impl Iterator<Item = Self> {
        self.files().map(|path| self.layer(path))
    }

    /// Test if `path` is, or would be, a global configuration file: the global
    /// `Kick.toml`, a `*.toml` file under `user.d/` which is not hidden, or
    /// one of the files of a repo under `repos.d/`.
    pub(crate) fn loads(&self, path: &Path) -> bool {
        let path = normalize(path);

        if path == normalize(&self.path) || self.files().any(|f| same_path(&self.fs, f, &path)) {
            return true;
        }

        let dir = normalize(self.dir());

        if in_user_d(&dir, &path) {
            return true;
        }

        // A file of a configuration repo under `repos.d/` which is either
        // missing or has not been created yet.
        let Ok(rest) = path.strip_prefix(dir.join(REPOS_D)) else {
            return false;
        };

        let mut components = rest.components();

        let Some(Component::Normal(name)) = components.next() else {
            return false;
        };

        if name.to_string_lossy().starts_with('.') {
            return false;
        }

        let repo = dir.join(REPOS_D).join(name);
        components.as_path() == Path::new(KICK_TOML) || in_user_d(&repo, &path)
    }

    /// Test if any global configuration file declares or discovers a repo kick
    /// can act on.
    pub(crate) fn declares_repos(&self) -> bool {
        !self.discovered.is_empty()
            || self
                .files()
                .any(|path| !declared_repos(&self.fs, path).is_empty())
    }

    /// The directories of the repos which the global configuration files
    /// declare with a `url`, or discover.
    pub(crate) fn repo_dirs(&self) -> Vec<PathBuf> {
        self.layers()
            .flat_map(|layer| {
                declared_repos(&self.fs, &layer.path)
                    .into_iter()
                    .filter_map(move |key| layer.resolve_repo(&key).ok())
            })
            .chain(self.discovered.iter().map(|d| d.dir.clone()))
            .collect()
    }

    /// The project discovered at `dir`, if any.
    pub(crate) fn discovered_at(&self, dir: &Path) -> Option<&Discovered> {
        let dir = normalize(dir);
        self.discovered
            .iter()
            .find(|d| same_path(&self.fs, &d.dir, &dir))
    }

    /// Test if any `[repo."<key>"]` section resolves to `dir`, with or without
    /// a url.
    pub(crate) fn has_section_for(&self, dir: &Path) -> bool {
        self.layers().any(|layer| {
            repo_sections(&self.fs, &layer.path).keys().any(|key| {
                layer
                    .repo_path(dir, key)
                    .is_ok_and(|path| path.normalize().as_str().is_empty())
            })
        })
    }

    /// The path of the global configuration as it is shown to the user, with
    /// the home directory abbreviated to `~`.
    pub(crate) fn display_path(&self) -> String {
        display(&self.home, &self.path)
    }

    /// The directory holding the global `Kick.toml`, which relative paths in
    /// it are resolved against.
    pub(crate) fn dir(&self) -> &Path {
        config_dir(&self.path, &self.home)
    }

    /// Resolve a path-valued setting from the global configuration,
    /// interpolating `~` and environment variables in it. A relative path is
    /// resolved against the directory holding the global `Kick.toml`.
    #[cfg(test)]
    pub(crate) fn resolve(&self, value: &str) -> Result<PathBuf, interpolate::Error> {
        resolve_config(&self.home, self.dir(), value, interpolate::env)
    }

    /// Resolve a `[repo."<key>"]` key from the global configuration.
    ///
    /// Keys that expand to an absolute path (including `~/...`) are used
    /// directly. Relative keys resolve against `root` configured in
    /// `config.toml`, and fail if `root` is not configured.
    pub(crate) fn resolve_repo(&self, key: &str) -> Result<PathBuf, ResolveRepoError> {
        resolve_repo_path(
            &self.home,
            self.root.as_deref(),
            &self.config_toml(),
            key,
            interpolate::env,
        )
    }

    /// Resolve the `[repo."<key>"]` key of a repo declared in the global
    /// configuration to a path relative to `root`.
    pub(crate) fn repo_path(
        &self,
        root: &Path,
        key: &str,
    ) -> Result<RelativePathBuf, ResolveRepoError> {
        Ok(relative_to(&self.fs, root, &self.resolve_repo(key)?))
    }
}

/// Error raised when resolving a `[repo."<key>"]` key in the global
/// configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ResolveRepoError {
    /// Failed to interpolate `~` or environment variables in the key.
    Interpolate(interpolate::Error),
    /// The key is relative, but no `root` is configured in `config.toml`.
    MissingRoot { key: String, config_toml: String },
}

impl From<interpolate::Error> for ResolveRepoError {
    fn from(error: interpolate::Error) -> Self {
        Self::Interpolate(error)
    }
}

impl fmt::Display for ResolveRepoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Interpolate(error) => error.fmt(f),
            Self::MissingRoot { key, config_toml } => write!(
                f,
                "relative path `{key}` requires `root` to be configured in {config_toml}; set it with `kick config root <path>`"
            ),
        }
    }
}

impl std::error::Error for ResolveRepoError {}

/// The machine-local file next to the global `Kick.toml` holding settings such
/// as the default configuration repo and the sync root directory.
pub(crate) const CONFIG_TOML: &str = "config.toml";

/// The current schema version written to [`CONFIG_TOML`] in `<major>.<minor>`
/// format.
pub(crate) const CONFIG_VERSION: &str = "1.0";

/// Legacy name for [`CONFIG_TOML`], read as a fallback when `config.toml` does
/// not exist.
pub(crate) const REPOS_TOML: &str = "repos.toml";

/// The key in `config.toml` holding the schema version (`<major>.<minor>`).
const VERSION: &str = "version";

/// The key in `config.toml` naming the default configuration repo.
const DEFAULT: &str = "default";

/// The key in `config.toml` naming the root directory relative repository
/// paths resolve against.
const ROOT: &str = "root";

/// The id naming the top-level global configuration, as opposed to a repo
/// under `repos.d/`. Hidden directories are never repos, so it can't clash.
pub(crate) const TOP_LEVEL_ID: &str = ".";

/// A place global configuration is stored in: the top-level configuration
/// directory, or a configuration repo under `repos.d/`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Location<'a> {
    global: &'a Global,
    repo: Option<&'a ConfigRepo>,
}

impl<'a> Location<'a> {
    /// The id of the location, as given to `--id`.
    pub(crate) fn id(&self) -> &'a str {
        match self.repo {
            Some(repo) => &repo.name,
            None => TOP_LEVEL_ID,
        }
    }

    /// The configuration repo of the location, if it is one.
    pub(crate) fn repo(&self) -> Option<&'a ConfigRepo> {
        self.repo
    }

    /// The `Kick.toml` of the location.
    pub(crate) fn kick_toml(&self) -> &'a Path {
        match self.repo {
            Some(repo) => &repo.path,
            None => &self.global.path,
        }
    }

    /// The directory of the location.
    pub(crate) fn dir(&self) -> &'a Path {
        config_dir(self.kick_toml(), &self.global.home)
    }

    /// The configuration files of the location in load order.
    pub(crate) fn files(&self) -> Vec<&'a Path> {
        match self.repo {
            Some(repo) => repo.files().collect(),
            None => [self.global.path.as_path()]
                .into_iter()
                .chain(self.global.user_d.iter().map(PathBuf::as_path))
                .collect(),
        }
    }

    /// Test if `path` is, or would be, a configuration file of this location:
    /// its `Kick.toml` or a `*.toml` file under its `user.d/`.
    pub(crate) fn owns(&self, path: &Path) -> bool {
        let path = normalize(path);
        path == normalize(self.kick_toml()) || in_user_d(&normalize(self.dir()), &path)
    }

    /// Describe the location for messages.
    pub(crate) fn describe(&self) -> String {
        let home = &self.global.home;

        match self.repo {
            Some(repo) => format!("repo `{}` ({})", repo.name, display(home, self.dir())),
            None => format!(
                "{} and {}",
                display(home, &self.global.path),
                display(home, &self.dir().join(USER_D))
            ),
        }
    }
}

impl Global {
    /// Every location of the global configuration in load order, starting
    /// with the top-level one.
    pub(crate) fn locations(&self) -> impl Iterator<Item = Location<'_>> {
        [None]
            .into_iter()
            .chain(self.repos.iter().map(Some))
            .map(|repo| Location { global: self, repo })
    }

    /// The location named by `id`: [`TOP_LEVEL_ID`] or the name of a repo
    /// under `repos.d/`.
    pub(crate) fn location(&self, id: &str) -> Result<Location<'_>> {
        if let Some(location) = self.locations().find(|l| l.id() == id) {
            return Ok(location);
        }

        let ids = self.locations().map(|l| l.id()).collect::<Vec<_>>();

        Err(Message::NoConfigRepo {
            id: id.to_owned(),
            dir: display(&self.home, &self.dir().join(REPOS_D)),
            available: ids.join(", "),
        }
        .into())
    }

    /// The location of the configuration file at `path`, if any.
    pub(crate) fn location_of(&self, path: &Path) -> Option<Location<'_>> {
        // Repos are checked first, since `repos.d/` is under the top-level
        // directory.
        let mut locations = self.locations().collect::<Vec<_>>();
        locations.reverse();
        locations.into_iter().find(|l| l.owns(path))
    }

    /// The path of the machine-local `config.toml`.
    pub(crate) fn config_toml(&self) -> PathBuf {
        if self.config_toml_path.as_os_str().is_empty() {
            self.dir().join(CONFIG_TOML)
        } else {
            self.config_toml_path.clone()
        }
    }

    /// The path of the machine-local configuration file to read: `config.toml`
    /// if it exists, otherwise the legacy `repos.toml` if it exists, otherwise
    /// `config.toml`.
    fn local_config_path(&self) -> PathBuf {
        let path = self.config_toml();

        if self.fs.exists(&path) {
            return path;
        }

        let legacy = self.dir().join(REPOS_TOML);

        if self.fs.exists(&legacy) {
            legacy
        } else {
            path
        }
    }

    /// Read the machine-local `config.toml` (falling back to `repos.toml`),
    /// returning `None` if neither exists.
    fn read_local_config(&self) -> Result<Option<(PathBuf, manifest::Table)>> {
        let path = self.local_config_path();

        let string = match self.fs.read_to_string(&path) {
            Ok(string) => string,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| Message::ReadingFile(path)),
        };

        let table =
            manifest::parse_table(&string).with_context(|| Message::ParsingFile(path.clone()))?;

        if let Some(version) = table.get(VERSION) {
            let Some(version) = version.as_str() else {
                return Err(Message::ConfigKeyMustBeString { path, key: VERSION }.into());
            };

            let parsed = version.parse::<ManifestVersion>().with_context(|| {
                Message::ConfigInvalidVersion {
                    path: path.clone(),
                    key: VERSION,
                    version: version.to_owned(),
                }
            })?;

            if parsed.major() != 1 {
                return Err(Message::ConfigUnsupportedVersion {
                    path,
                    key: VERSION,
                    version: version.to_owned(),
                }
                .into());
            }
        }

        Ok(Some((path, table)))
    }

    /// The id of the default location set in `config.toml` (or legacy
    /// `repos.toml`), if any.
    pub(crate) fn configured_default(&self) -> Result<Option<String>> {
        let Some((path, table)) = self.read_local_config()? else {
            return Ok(None);
        };

        match table.get(DEFAULT) {
            None => Ok(None),
            Some(manifest::Value::String(name)) => Ok(Some(name.clone())),
            Some(_) => Err(Message::ConfigKeyMustBeString { path, key: DEFAULT }.into()),
        }
    }

    /// The raw `root` directory configured in `config.toml` (or legacy
    /// `repos.toml`), if any.
    pub(crate) fn configured_root(&self) -> Result<Option<String>> {
        let Some((path, table)) = self.read_local_config()? else {
            return Ok(None);
        };

        match table.get(ROOT) {
            None => Ok(None),
            Some(manifest::Value::String(root)) => Ok(Some(root.clone())),
            Some(_) => Err(Message::ConfigKeyMustBeString { path, key: ROOT }.into()),
        }
    }

    /// The location configuration is written to by default.
    ///
    /// This is the one named by `default` in `config.toml`, else the top-level
    /// configuration if its `Kick.toml` exists or there are no repos, else the
    /// repo named `default`, else the only repo.
    pub(crate) fn default_location(&self) -> Result<Location<'_>> {
        if let Some(id) = self.configured_default()? {
            return self
                .location(&id)
                .with_context(|| Message::ConfigMissingDefaultRepo {
                    key: DEFAULT,
                    path: self.local_config_path(),
                });
        }

        if self.fs.is_file(&self.path) || self.repos.is_empty() {
            return self.location(TOP_LEVEL_ID);
        }

        if let Ok(location) = self.location(DEFAULT) {
            return Ok(location);
        }

        if let [repo] = self.repos.as_slice() {
            return Ok(Location {
                global: self,
                repo: Some(repo),
            });
        }

        let names = self
            .repos
            .iter()
            .map(|r| r.name.as_str())
            .collect::<Vec<_>>();

        Err(Message::NoDefaultConfigRepo {
            names: names.join(", "),
            config_toml: self.config_toml(),
        }
        .into())
    }
}

impl Global {
    /// Set the id of the default location in `config.toml` to `id`, or remove
    /// the setting if `None`, keeping anything else in the file.
    ///
    /// The file is created if missing. The id is not checked against the
    /// locations which exist.
    pub(crate) fn set_default(&self, id: Option<&str>) -> Result<()> {
        self.set_local_key(DEFAULT, id)
    }

    /// Set the sync `root` directory in `config.toml` to `root`, or remove the
    /// setting if `None`, keeping anything else in the file.
    pub(crate) fn set_root(&self, root: Option<&str>) -> Result<()> {
        self.set_local_key(ROOT, root)
    }

    fn set_local_key(&self, key: &str, value: Option<&str>) -> Result<()> {
        let read_path = self.local_config_path();
        let write_path = if value.is_some() {
            self.config_toml()
        } else {
            read_path.clone()
        };

        let string = match self.fs.read_to_string(&read_path) {
            Ok(string) => string,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if value.is_none() {
                    return Ok(());
                }

                String::new()
            }
            Err(e) => return Err(e).with_context(|| Message::ReadingFile(read_path)),
        };

        let mut doc = nondestructive::toml::from_slice(&string)
            .with_context(|| Message::ParsingFile(read_path.clone()))?;

        let mut root = doc
            .as_mut()
            .into_table_mut()
            .with_context(|| Message::FileNotTable(read_path))?;

        match value {
            Some(value) => {
                if !root.contains_key(VERSION) {
                    root.insert_string(VERSION, CONFIG_VERSION);
                }

                set_string(&mut root, key, value);
            }
            None => {
                if !root.remove(key) {
                    return Ok(());
                }
            }
        }

        if let Some(parent) = write_path.parent() {
            self.fs
                .create_dir_all(parent)
                .with_context(|| Message::CreatingDir(parent.to_owned()))?;
        }

        overlay::write_atomic(&self.fs, &write_path, doc.to_string().as_bytes())
    }
}

/// Set `key` in `table` to the string `value`, replacing its value in place if
/// it is already set so it keeps its place and the comments around it.
fn set_string(table: &mut nondestructive::toml::TableMut<'_>, key: &str, value: &str) {
    match table.get_mut(key) {
        Some(mut existing) => existing.set_string(value),
        None => table.insert_string(key, value),
    }
}

/// Read and resolve the `root` setting from `dir/config.toml` (falling back to
/// `dir/repos.toml`), returning `None` if missing or invalid.
fn read_sync_root(fs: &Filesystem, dir: &Path, home: &Path) -> Option<PathBuf> {
    let path = {
        let p = dir.join(CONFIG_TOML);
        if fs.exists(&p) {
            p
        } else {
            dir.join(REPOS_TOML)
        }
    };

    let string = fs.read_to_string(path).ok()?;
    let table = manifest::parse_table(&string).ok()?;
    let root = table.get(ROOT)?.as_str()?;
    resolve_config(home, home, root, interpolate::env).ok()
}

/// Resolve a `[repo."<key>"]` key in the global configuration.
///
/// Keys expanding to an absolute path (including `~/...`) are returned
/// directly. Relative keys resolve against `root`, or return
/// [`ResolveRepoError::MissingRoot`] when `root` is `None`.
pub(crate) fn resolve_repo_path(
    home: &Path,
    root: Option<&Path>,
    config_toml: &Path,
    value: &str,
    lookup: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Result<PathBuf, ResolveRepoError> {
    let path = interpolate::path(value, Some(home), lookup)?;

    if path.is_absolute() {
        return Ok(normalize(&path));
    }

    let Some(root) = root else {
        return Err(ResolveRepoError::MissingRoot {
            key: value.to_owned(),
            config_toml: display(home, config_toml),
        });
    };

    Ok(normalize(&root.join(path)))
}

/// Check that `name` can name a configuration repo under `repos.d/`: a plain
/// directory name which is not hidden.
pub(crate) fn check_repo_name(name: &str) -> Result<()> {
    let mut components = Path::new(name).components();

    let plain = matches!(components.next(), Some(Component::Normal(..)))
        && components.next().is_none()
        && !name.contains(['/', '\\']);

    if !plain || name.starts_with('.') {
        return Err(Message::InvalidConfigRepoName {
            name: name.to_owned(),
        }
        .into());
    }

    Ok(())
}

/// The name of the configuration file of a configuration repo.
const KICK_TOML: &str = "Kick.toml";

/// Test if `path` is a `*.toml` file under the `user.d/` directory of `dir`,
/// which is not hidden.
fn in_user_d(dir: &Path, path: &Path) -> bool {
    let Ok(rest) = path.strip_prefix(dir.join(USER_D)) else {
        return false;
    };

    path.extension().is_some_and(|e| e == "toml")
        && rest.components().all(|c| match c {
            Component::Normal(name) => !name.to_string_lossy().starts_with('.'),
            _ => false,
        })
}

/// Find the configuration repos in the `repos.d` directory `dir`, in load
/// order: by ascending priority, then by name.
///
/// A repo is a directory which is not hidden and which holds a `Kick.toml`.
/// Symbolic links are followed. A missing directory has no repos, and errors
/// reading one are logged and otherwise ignored. A priority which cannot be
/// read counts as `0`, the error is reported when the configuration is
/// loaded.
pub(crate) fn config_repos(fs: &Filesystem, dir: &Path) -> Vec<ConfigRepo> {
    let entries = match fs.read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => {
            if e.kind() != io::ErrorKind::NotFound {
                tracing::warn!("Reading {}: {e}", dir.tilde());
            }

            return Vec::new();
        }
    };

    let mut repos = Vec::new();

    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                tracing::warn!("Reading {}: {e}", dir.tilde());
                continue;
            }
        };

        let name = entry.file_name().to_string_lossy().into_owned();

        if name.starts_with('.') {
            continue;
        }

        let repo = entry.path();
        let path = repo.join(KICK_TOML);

        // NB: Follows symbolic links.
        if !fs.metadata(&repo).is_ok_and(|m| m.is_dir())
            || !fs.metadata(&path).is_ok_and(|m| m.is_file())
        {
            continue;
        }

        repos.push(ConfigRepo {
            priority: read_priority(fs, &path),
            user_d: user_d_files(fs, &repo.join(USER_D)),
            name,
            path,
        });
    }

    repos.sort_by(|a, b| (a.priority, &a.name).cmp(&(b.priority, &b.name)));
    repos
}

/// Read the `priority` of the configuration repo whose `Kick.toml` is at
/// `path`, defaulting to `0`.
fn read_priority(fs: &Filesystem, path: &Path) -> i64 {
    let Ok(string) = fs.read_to_string(path) else {
        return 0;
    };

    let Ok(table) = manifest::parse_table(&string) else {
        return 0;
    };

    table
        .get(PRIORITY)
        .and_then(|p| p.as_integer())
        .unwrap_or_default()
}

/// The directory holding the configuration file at `path`, falling back to
/// `home` if it has none.
fn config_dir<'a>(path: &'a Path, home: &'a Path) -> &'a Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => home,
    }
}

/// Resolve a path-valued setting read from configuration.
///
/// `~` and environment variables are interpolated as described in
/// [`crate::interpolate`], after which an absolute path is used as-is and
/// anything else is resolved against `base`.
pub(crate) fn resolve_config(
    home: &Path,
    base: &Path,
    value: &str,
    lookup: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Result<PathBuf, interpolate::Error> {
    let path = interpolate::path(value, Some(home), lookup)?;

    let path = if path.is_absolute() {
        path
    } else {
        base.join(path)
    };

    Ok(normalize(&path))
}

/// Resolve a path given on the command line.
///
/// No environment variables are interpolated, since the shell has already
/// done so. A path starting with `~/` (or which is exactly `~`) is resolved against
/// `home`, an absolute path is used as-is, and anything else is resolved
/// against `base`.
pub(crate) fn resolve(home: &Path, base: &Path, value: &str) -> PathBuf {
    let path = if value == "~" {
        home.to_owned()
    } else if let Some(rest) = value.strip_prefix("~/") {
        home.join(rest)
    } else {
        let path = Path::new(value);

        if path.is_absolute() {
            path.to_owned()
        } else {
            base.join(path)
        }
    };

    normalize(&path)
}

/// Lexically normalize a path, removing `.` components and resolving `..`
/// components where possible.
pub(crate) fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();

    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(
                    out.components().next_back(),
                    Some(Component::Normal(..)) | None
                ) && out.pop()
                {
                    continue;
                }

                if !out.has_root() {
                    out.push(c);
                }
            }
            c => out.push(c),
        }
    }

    out
}

/// Express the absolute `path` relative to `root`, using `..` components if
/// it is not inside of `root`.
///
/// If only one of them is absolute, the other is resolved against the current
/// directory first, since the root of a project is typically relative to it
/// (such as `.`).
pub(crate) fn relative_to(fs: &Filesystem, root: &Path, path: &Path) -> RelativePathBuf {
    let (root, path) = if root.is_absolute() != path.is_absolute() {
        (absolute(fs, root), absolute(fs, path))
    } else {
        (normalize(root), normalize(path))
    };

    let mut root_c = root.components().peekable();
    let mut path_c = path.components().peekable();

    while let (Some(a), Some(b)) = (root_c.peek(), path_c.peek()) {
        if a != b {
            break;
        }

        root_c.next();
        path_c.next();
    }

    let mut out = RelativePathBuf::new();

    for _ in root_c {
        out.push("..");
    }

    for c in path_c {
        out.push(c.as_os_str().to_string_lossy().as_ref());
    }

    out
}

/// Make `path` absolute against the current directory and normalize it.
fn absolute(fs: &Filesystem, path: &Path) -> PathBuf {
    normalize(&crate::fs::absolute(fs, path).unwrap_or_else(|_| path.to_owned()))
}

/// Display `path`, abbreviating the home directory to `~`.
pub(crate) fn display(home: &Path, path: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => String::from("~"),
        Ok(rest) => format!("~/{}", to_slashes(rest)),
        Err(..) => path.display().to_string(),
    }
}

/// The key a directory is registered under in the global configuration: a
/// path relative to `root` if `root` is configured and `path` is inside it,
/// else a path starting with `~/` if it is inside of the home directory,
/// otherwise the absolute path. It is escaped, since keys are interpolated.
pub(crate) fn repo_storage_key(home: &Path, root: Option<&Path>, path: &Path) -> String {
    let path = normalize(path);

    if let Some(root) = root
        && let Ok(rest) = path.strip_prefix(normalize(root))
        && !rest.as_os_str().is_empty()
    {
        return interpolate::escape(&to_slashes(rest));
    }

    storage_key(home, &path)
}

/// A directory as it is stored in the global configuration: a path starting
/// with `~/` if it is inside of the home directory, otherwise the absolute
/// path. It is escaped, since it is interpolated when it is read.
pub(crate) fn storage_key(home: &Path, path: &Path) -> String {
    interpolate::escape(&display(&normalize(home), &normalize(path)))
}

fn to_slashes(path: &Path) -> String {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// Find the `*.toml` files under the `user.d` directory `dir`, recursively,
/// sorted by their path relative to it.
///
/// Hidden files and directories (such as `.git`) are skipped. Symbolic links
/// are followed, but a directory is only visited once so link loops end. A
/// missing directory has no files, and errors reading one are logged and
/// otherwise ignored.
pub(crate) fn user_d_files(fs: &Filesystem, dir: &Path) -> Vec<PathBuf> {
    fn visit(
        fs: &Filesystem,
        root: &Path,
        dir: &Path,
        seen: &mut HashSet<PathBuf>,
        out: &mut Vec<(PathBuf, PathBuf)>,
    ) {
        let Ok(canonical) = fs.canonicalize(dir) else {
            return;
        };

        if !seen.insert(canonical) {
            return;
        }

        let entries = match fs.read_dir(dir) {
            Ok(entries) => entries,
            Err(e) => {
                if e.kind() != io::ErrorKind::NotFound {
                    tracing::warn!("Reading {}: {e}", dir.tilde());
                }

                return;
            }
        };

        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    tracing::warn!("Reading {}: {e}", dir.tilde());
                    continue;
                }
            };

            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }

            let path = entry.path();

            // NB: Follows symbolic links.
            let Ok(metadata) = fs.metadata(&path) else {
                continue;
            };

            if metadata.is_dir() {
                visit(fs, root, &path, seen, out);
            } else if metadata.is_file() && path.extension().is_some_and(|e| e == "toml") {
                let relative = path.strip_prefix(root).unwrap_or(&path).to_owned();
                out.push((relative, path));
            }
        }
    }

    let mut out = Vec::new();
    visit(fs, dir, dir, &mut HashSet::new(), &mut out);
    out.sort();
    out.into_iter().map(|(_, path)| path).collect()
}

/// The `[repo."<path>"]` keys in the global configuration at `path` which
/// declare a `url`, and so are repos kick can act on.
///
/// Errors reading or parsing the file are ignored here, they are reported when
/// the configuration is loaded.
pub(crate) fn declared_repos(fs: &Filesystem, path: &Path) -> Vec<String> {
    repo_sections(fs, path)
        .into_iter()
        .filter(|(_, v)| {
            let url = v.as_table().and_then(|v| v.get("url"));
            url.is_some_and(|url| url.as_str().is_some())
        })
        .map(|(k, _)| k)
        .collect()
}

/// The `[repo."<key>"]` sections in the configuration file at `path`, empty if
/// it can't be read.
fn repo_sections(fs: &Filesystem, path: &Path) -> manifest::Table {
    match read_table(fs, path).remove("repo") {
        Some(manifest::Value::Table(repos)) => repos,
        _ => manifest::Table::new(),
    }
}

/// The [`DISCOVER`] entries in the configuration file at `path`, empty if it
/// can't be read.
fn discover_entries(fs: &Filesystem, path: &Path) -> Vec<String> {
    let Some(manifest::Value::Array(entries)) = read_table(fs, path).remove(DISCOVER) else {
        return Vec::new();
    };

    entries
        .into_iter()
        .filter_map(|entry| match entry {
            manifest::Value::String(entry) => Some(entry),
            _ => None,
        })
        .collect()
}

/// The contents of the configuration file at `path`, empty if it can't be read
/// or parsed.
fn read_table(fs: &Filesystem, path: &Path) -> manifest::Table {
    fs.read_to_string(path)
        .ok()
        .and_then(|string| manifest::parse_table(&string).ok())
        .unwrap_or_default()
}

/// The direct children of `dir` which hold a `Kick.toml`, sorted by name with
/// symbolic links last.
///
/// Hidden directories and linked git worktrees are skipped. A missing `dir` is
/// not an error, since the configuration may be shared between machines.
fn project_dirs(fs: &Filesystem, dir: &Path) -> Vec<PathBuf> {
    let entries = match fs.read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => {
            if e.kind() != io::ErrorKind::NotFound {
                tracing::warn!("Discovering projects in {}: {e}", dir.tilde());
            }

            return Vec::new();
        }
    };

    let mut out = Vec::new();

    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                tracing::warn!("Discovering projects in {}: {e}", dir.tilde());
                continue;
            }
        };

        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }

        let path = entry.path();

        if fs.is_file(path.join(KICK_TOML)) && !worktree::is_linked(fs, &path) {
            let symlink = entry.file_type().is_ok_and(|t| t.is_symlink());
            out.push((symlink, path));
        }
    }

    out.sort();
    out.into_iter().map(|(_, path)| path).collect()
}

/// A project registered in the global configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Project {
    /// The `[repo."<key>"]` key the project is registered under.
    pub(crate) key: String,
    /// The resolved path of the project, or the error raised resolving its key.
    pub(crate) path: Result<PathBuf, ResolveRepoError>,
    /// The url of the project, if any.
    pub(crate) url: Option<String>,
}

/// Edits the projects registered in a global configuration file, preserving
/// its formatting and comments.
pub(crate) struct Projects {
    fs: Filesystem,
    path: PathBuf,
    home: PathBuf,
    root: Option<PathBuf>,
    config_toml: PathBuf,
    doc: Document,
}

impl Projects {
    /// Open the global configuration at `path`. A missing file is treated as
    /// empty.
    #[cfg(test)]
    pub(crate) fn open(fs: &Filesystem, path: &Path, home: &Path) -> Result<Self> {
        let config_toml = config_dir(path, home).join(CONFIG_TOML);
        Self::open_with_root(fs, path, home, None, &config_toml)
    }

    /// Open a global configuration file using `global`'s home directory,
    /// configured sync `root`, and `config.toml` path.
    pub(crate) fn open_global(path: &Path, global: &Global) -> Result<Self> {
        Self::open_with_root(
            &global.fs,
            path,
            &global.home,
            global.root.as_deref(),
            &global.config_toml(),
        )
    }

    /// Open the global configuration at `path` with an optional sync `root`
    /// directory used to resolve relative `[repo."<key>"]` keys.
    pub(crate) fn open_with_root(
        fs: &Filesystem,
        path: &Path,
        home: &Path,
        root: Option<&Path>,
        config_toml: &Path,
    ) -> Result<Self> {
        let string = match fs.read_to_string(path) {
            Ok(string) => string,
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e).with_context(|| Message::ReadingFile(path.to_owned())),
        };

        // A new file uses the latest version.
        let string = match string.trim().is_empty() {
            true => manifest::fix::with_version(&string),
            false => string,
        };

        let doc = nondestructive::toml::from_slice(&string)
            .with_context(|| Message::ParsingFile(path.to_owned()))?;

        Ok(Self {
            fs: fs.clone(),
            path: path.to_owned(),
            home: home.to_owned(),
            root: root.map(Path::to_owned),
            config_toml: config_toml.to_owned(),
            doc,
        })
    }

    /// List registered projects in the order they are declared. Relative keys
    /// are resolved against the configured sync `root` (failing if none is
    /// set).
    pub(crate) fn list(&self) -> Vec<Project> {
        let Some(repos) = self.repos() else {
            return Vec::new();
        };

        repos
            .iter()
            .map(|(key, value)| Project {
                key: key.to_owned(),
                path: resolve_repo_path(
                    &self.home,
                    self.root.as_deref(),
                    &self.config_toml,
                    key,
                    interpolate::env,
                ),
                url: value
                    .as_table()
                    .and_then(|t| t.get("url"))
                    .and_then(|u| u.as_str())
                    .map(str::to_owned),
            })
            .collect()
    }

    /// The path of the configuration file.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// The version of the configuration file.
    pub(crate) fn version(&self) -> Result<ManifestVersion> {
        ManifestVersion::of(&self.doc).with_context(|| Message::Path(self.path.clone()))
    }

    /// Find a registered project by its resolved path, or else by its key.
    pub(crate) fn find(&self, key: Option<&str>, path: &Path) -> Option<Project> {
        let path = normalize(path);

        let list = self.list();

        // NB: A key can be spelled like the path of another project, since `$`
        // is escaped in it.
        let index = list
            .iter()
            .position(|p| p.path.as_ref().is_ok_and(|p| same_path(&self.fs, p, &path)))
            .or_else(|| list.iter().position(|p| key == Some(p.key.as_str())))?;

        list.into_iter().nth(index)
    }

    /// Test if the settings of the project registered under `key` are read
    /// differently depending on the version of the file.
    pub(crate) fn depends_on_version(&self, key: &str) -> bool {
        self.doc
            .as_ref()
            .as_table()
            .and_then(|root| root.get("repo")?.as_table()?.get(key)?.as_table())
            .is_some_and(|table| manifest::fix::depends_on_version(&table))
    }

    /// Add the latest version to a file which only has comments, since nothing in
    /// it depends on the version.
    pub(crate) fn version_if_empty(&mut self) -> Result<()> {
        if self
            .doc
            .as_ref()
            .as_table()
            .is_some_and(|root| root.iter().next().is_none())
        {
            let string = manifest::fix::with_version_below(&self.doc.to_string());
            self.doc = nondestructive::toml::from_slice(&string)
                .with_context(|| Message::ParsingFile(self.path.clone()))?;
        }

        Ok(())
    }

    /// Register the directory at `path` with the given `url`, returning the
    /// key it was registered under.
    pub(crate) fn add(&mut self, path: &Path, url: &str) -> Result<String> {
        if let Some(existing) = self.find(None, path) {
            return Err(Message::ProjectAlreadyRegistered {
                path: path.to_owned(),
                key: existing.key,
                config: self.path.clone(),
            }
            .into());
        }

        self.version_if_empty()?;

        let key = repo_storage_key(&self.home, self.root.as_deref(), path);
        let mut repos =
            repos_mut(&mut self.doc, &self.path, true)?.context(Message::GlobalRepoNotTable)?;
        repos.insert_table(&key).insert_string("url", url);
        Ok(key)
    }

    /// Remove the project registered under the key `raw` or at the resolved
    /// `path`, returning the removed project.
    pub(crate) fn remove(&mut self, raw: &str, path: &Path) -> Result<Project> {
        let Some(project) = self.find(Some(raw), path) else {
            return Err(Message::ProjectNotRegistered {
                path: path.to_owned(),
                config: self.path.clone(),
                suggest_add: false,
            }
            .into());
        };

        if let Some(mut repos) = repos_mut(&mut self.doc, &self.path, false)? {
            repos.remove(&project.key);
        }

        Ok(project)
    }

    /// Remove the project registered under `key` and return its entry, with
    /// all the text written for it, so it can be inserted into another
    /// configuration file without losing settings or comments.
    pub(crate) fn take_entry(&mut self, key: &str) -> Result<Entry> {
        self.repo_table(key)?;

        repos_mut(&mut self.doc, &self.path, false)?
            .and_then(|mut repos| repos.take_entry(key))
            .context(Message::MissingProject)
    }

    /// Insert a project entry taken from another configuration file under
    /// `key`, preserving its settings and comments.
    pub(crate) fn insert_entry(&mut self, key: &str, entry: &Entry) -> Result<()> {
        let mut repos = repos_mut(&mut self.doc, &self.path, true)?
            .with_context(|| Message::RepoNotTableIn(self.path.clone()))?;

        repos
            .insert_entry(key, entry)
            .with_context(|| Message::InsertingRepoEntry {
                key: key.to_owned(),
                config: self.path.clone(),
            })
    }

    /// Register the project registered under `key` at the directory `path`
    /// instead, returning its new key.
    ///
    /// The project keeps its settings, its place in the file and the comments
    /// around it.
    pub(crate) fn rename(&mut self, key: &str, path: &Path) -> Result<String> {
        if let Some(existing) = self.find(None, path) {
            return Err(Message::ProjectAlreadyRegistered {
                path: path.to_owned(),
                key: existing.key,
                config: self.path.clone(),
            }
            .into());
        }

        let new = repo_storage_key(&self.home, self.root.as_deref(), path);
        self.repo_table(key)?;

        let renamed = repos_mut(&mut self.doc, &self.path, false)?
            .is_some_and(|mut repos| repos.rename(key, &new));

        if !renamed {
            return Err(Message::RenameRepoFailed {
                key: key.to_owned(),
                new,
                config: self.path.clone(),
            }
            .into());
        }

        Ok(new)
    }

    /// Find the project registered under the key `raw` or at the resolved
    /// `path`, failing with an error which points at `kick config add` if
    /// there is none.
    pub(crate) fn get(&self, raw: Option<&str>, path: &Path) -> Result<Project> {
        match self.find(raw, path) {
            Some(project) => Ok(project),
            None => Err(Message::ProjectNotRegistered {
                path: path.to_owned(),
                config: self.path.clone(),
                suggest_add: true,
            }
            .into()),
        }
    }

    /// The settings of the project registered under `key`, which is the body
    /// of its `[repo."<key>"]` table, as TOML. The headers of its sub-tables
    /// are written relative to it, such as `[workflows.ci]`.
    pub(crate) fn settings(&self, key: &str) -> Result<String> {
        let table = self.repo_table(key)?;

        if !table.contains_key("repo")
            && let Some(body) = table.body()
            && let Some(settings) = relative_body(&body, key)
        {
            return Ok(settings);
        }

        copy_entries(&table)
    }

    /// Replace the settings of the project registered under `key` with
    /// `settings`, which is the body of its `[repo."<key>"]` table as TOML
    /// as given by [`Projects::settings`].
    ///
    /// The table keeps its place and the comments in front of its header,
    /// and the rest of the configuration is left untouched. Nothing is
    /// changed on errors.
    pub(crate) fn set_settings(&mut self, key: &str, settings: &str) -> Result<()> {
        let edited =
            nondestructive::toml::from_slice(settings).context(Message::ParsingSettings)?;
        let has_body = self.repo_table(key)?.body().is_some();
        let repos = self.repos().context(Message::MissingRepoTable)?;
        let has_headers = has_headers(&repos, key);
        let index = repos
            .iter()
            .position(|(k, _)| k == key)
            .unwrap_or(usize::MAX);

        let mut doc = self.doc.clone();
        let mut repos = repos_mut(&mut doc, &self.path, false)?
            .with_context(|| Message::RepoNotTableIn(self.path.clone()))?;

        // Replace the body of a `[repo."<key>"]` table in place, or else the
        // whole entry, as an inline table if it is written as key-value lines
        // and as a `[repo."<key>"]` table otherwise.
        let replaced = if has_body {
            absolute_body(&edited, key).and_then(|body| {
                repos
                    .get_mut(key)
                    .and_then(|value| value.into_table_mut())
                    .context(Message::MissingProject)?
                    .replace_body(&body)
                    .context(Message::EditingSettings)?;
                Ok(())
            })
        } else if !has_headers {
            inline_entry(&edited).and_then(|entry| {
                repos
                    .insert_entry_at(index, key, &entry)
                    .context(Message::EditingSettings)
            })
        } else {
            Err(Message::NoBodyToReplace.into())
        };

        if replaced.is_err() {
            repos
                .insert_entry_at(index, key, &header_entry(&edited, key)?)
                .context(Message::EditingSettings)?;
        }

        self.doc = doc;
        Ok(())
    }

    /// The `repo` table, if any.
    fn repos(&self) -> Option<Table<'_>> {
        self.doc.as_ref().as_table()?.get("repo")?.as_table()
    }

    /// The table of the project registered under `key`.
    fn repo_table(&self, key: &str) -> Result<Table<'_>> {
        let value = self.repos().and_then(|r| r.get(key)).with_context(|| {
            Message::ProjectKeyNotRegistered {
                key: key.to_owned(),
                config: self.path.clone(),
            }
        })?;

        value
            .as_table()
            .with_context(|| Message::ProjectEntryNotTable {
                key: key.to_owned(),
                config: self.path.clone(),
            })
    }

    /// Write the configuration back to disk, creating its directory if
    /// needed.
    pub(crate) fn save(&self) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            self.fs
                .create_dir_all(parent)
                .with_context(|| Message::CreatingDir(parent.to_owned()))?;
        }

        overlay::write_atomic(&self.fs, &self.path, self.doc.to_string().as_bytes())
    }
}

/// The `repo` table of `doc`, which is read from `path`. If there is none, it
/// is added as an implicit table if `create` is set, so that only the
/// headers of the projects inserted into it are written.
fn repos_mut<'a>(doc: &'a mut Document, path: &Path, create: bool) -> Result<Option<TableMut<'a>>> {
    let mut root = doc
        .as_mut()
        .into_table_mut()
        .with_context(|| Message::FileNotTable(path.to_owned()))?;

    if !root.contains_key("repo") {
        if !create {
            return Ok(None);
        }

        root.insert_implicit_table("repo");
    }

    let repos = root
        .get_into_mut("repo")
        .and_then(|value| value.into_table_mut())
        .with_context(|| Message::RepoNotTableIn(path.to_owned()))?;

    Ok(Some(repos))
}

/// Rewrite `body`, the body of the `[repo."<key>"]` table as given by
/// [`Table::body`], so that the headers of its sub-tables are relative to
/// it. `None` if the body cannot be rewritten.
fn relative_body(body: &str, key: &str) -> Option<String> {
    let mut doc = nondestructive::toml::from_slice(body).ok()?;
    let mut root = doc.as_mut().into_table_mut()?;

    if !root.contains_key("repo") {
        return Some(doc.to_string());
    }

    let entries = {
        let repos = root.get_mut("repo")?.into_table_mut()?;

        if repos.len() != 1 {
            return None;
        }

        let mut table = repos.get_into_mut(key)?.into_table_mut()?;
        let keys = table
            .as_ref()
            .iter()
            .map(|(k, _)| k.to_owned())
            .collect::<Vec<_>>();

        keys.into_iter()
            .map(|k| table.take_entry(&k).map(|entry| (k, entry)))
            .collect::<Option<Vec<_>>>()?
    };

    root.remove("repo");

    for (k, entry) in &entries {
        root.insert_entry(k, entry).ok()?;
    }

    Some(doc.to_string())
}

/// Rewrite `settings`, the settings of the project registered under `key` as
/// given by [`Projects::settings`], into the body of its `[repo."<key>"]`
/// table, with the headers of its sub-tables written in full.
fn absolute_body(settings: &Document, key: &str) -> Result<String> {
    let table = settings
        .as_ref()
        .as_table()
        .context(Message::SettingsNotTable)?;

    let headers = table
        .iter()
        .map(|(k, _)| k)
        .filter(|k| has_headers(&table, k))
        .map(str::to_owned)
        .collect::<Vec<_>>();

    if headers.is_empty() {
        return Ok(settings.to_string());
    }

    // A setting named `repo` is in the way of the path of the headers.
    if table.contains_key("repo") {
        return Err(Message::RepoSettingConflict.into());
    }

    let mut doc = settings.clone();

    {
        let mut root = doc
            .as_mut()
            .into_table_mut()
            .context(Message::MissingRootTable)?;

        let entries = headers
            .iter()
            .map(|k| {
                root.take_entry(k)
                    .context(Message::MissingSetting)
                    .map(|e| (k, e))
            })
            .collect::<Result<Vec<_>>>()?;

        let mut repos = root.insert_implicit_table("repo");
        let mut new = repos.insert_implicit_table(key);

        for (k, entry) in &entries {
            new.insert_entry(k, entry)
                .context(Message::EditingSettings)?;
        }
    }

    Ok(doc.to_string())
}

/// The entry of a `[repo."<key>"]` table holding `settings`, written in full.
/// Blank lines between its key-value lines are not kept.
fn header_entry(settings: &Document, key: &str) -> Result<Entry> {
    let settings = settings
        .as_ref()
        .as_table()
        .context(Message::SettingsNotTable)?;

    let mut doc = nondestructive::toml::from_slice("").context(Message::EditingSettings)?;

    {
        let mut root = doc
            .as_mut()
            .into_table_mut()
            .context(Message::MissingRootTable)?;
        let mut repos = root.insert_implicit_table("repo");
        let mut table = repos.insert_table(key);

        for (k, _) in settings.iter() {
            let entry = settings.copy_entry(k).context(Message::MissingSetting)?;
            table
                .insert_entry(k, &entry)
                .context(Message::EditingSettings)?;
        }
    }

    doc.as_ref()
        .as_table()
        .and_then(|r| r.get("repo"))
        .and_then(|r| r.as_table())
        .and_then(|r| r.copy_entry(key))
        .context(Message::MissingSettings)
}

/// The entry of an inline table holding `settings`, without their comments.
fn inline_entry(settings: &Document) -> Result<Entry> {
    let settings = settings
        .as_ref()
        .as_table()
        .context(Message::SettingsNotTable)?;

    let mut doc = nondestructive::toml::from_slice("").context(Message::EditingSettings)?;

    {
        let mut root = doc
            .as_mut()
            .into_table_mut()
            .context(Message::MissingRootTable)?;
        let mut table = root.insert_inline_table("settings");

        for (k, _) in settings.iter() {
            let entry = settings.copy_entry(k).context(Message::MissingSetting)?;
            table
                .insert_entry(k, &entry)
                .context(Message::EditingSettings)?;
        }
    }

    doc.as_ref()
        .as_table()
        .and_then(|r| r.copy_entry("settings"))
        .context(Message::MissingSettings)
}

/// Test if the entry at `key` in `table` is written with `[header]` sections
/// rather than as key-value lines.
fn has_headers(table: &Table<'_>, key: &str) -> bool {
    let Some(entry) = table.copy_entry(key) else {
        return false;
    };

    let Ok(mut doc) = nondestructive::toml::from_slice("") else {
        return false;
    };

    let Some(mut root) = doc.as_mut().into_table_mut() else {
        return false;
    };

    if root.insert_entry(key, &entry).is_err() {
        return false;
    }

    doc.to_string()
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .is_some_and(|line| line.starts_with('['))
}

/// The entries of `table` copied into a new document, with headers relative
/// to it.
fn copy_entries(table: &Table<'_>) -> Result<String> {
    let mut doc = nondestructive::toml::from_slice("").context(Message::EditingSettings)?;

    {
        let mut root = doc
            .as_mut()
            .into_table_mut()
            .context(Message::MissingRootTable)?;

        for (k, _) in table.iter() {
            let entry = table.copy_entry(k).context(Message::MissingSetting)?;
            root.insert_entry(k, &entry)
                .context(Message::EditingSettings)?;
        }
    }

    Ok(doc.to_string())
}

/// Test if two normalized paths refer to the same directory.
fn same_path(fs: &Filesystem, a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }

    match (fs.canonicalize(a), fs.canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;
    use std::path::Path;

    use terrarium::{Filesystem, Memory};

    use super::{
        Global, Projects, config_repos, declared_repos, display, normalize, relative_to, resolve,
        user_d_files,
    };
    use crate::testing::memory;

    #[test]
    fn resolves_paths() {
        let home = Path::new("/home/user");
        let cwd = Path::new("/work/dir");

        assert_eq!(resolve(home, home, "~"), Path::new("/home/user"));
        assert_eq!(
            resolve(home, home, "~/projects/a"),
            Path::new("/home/user/projects/a")
        );
        assert_eq!(
            resolve(home, home, "projects/a"),
            Path::new("/home/user/projects/a")
        );
        assert_eq!(resolve(home, home, "/opt/a"), Path::new("/opt/a"));
        assert_eq!(resolve(home, cwd, "a/./b/../c"), Path::new("/work/dir/a/c"));
        assert_eq!(resolve(home, cwd, ".."), Path::new("/work"));
    }

    #[test]
    fn normalizes() {
        assert_eq!(normalize(Path::new("/a/../../b")), Path::new("/b"));
        assert_eq!(normalize(Path::new("a/../../b")), Path::new("../b"));
    }

    #[test]
    fn relative_paths() {
        let (fs, dir) = memory();
        let current = dir.join("current");
        fs.create_dir_all(&current).unwrap();
        fs.set_current_dir(&current).unwrap();

        let home = Path::new("/home/user");
        assert_eq!(
            relative_to(&fs, home, Path::new("/home/user/projects/a")),
            "projects/a"
        );
        assert_eq!(relative_to(&fs, home, Path::new("/home/user")), "");
        assert_eq!(relative_to(&fs, home, Path::new("/opt/a")), "../../opt/a");
        assert_eq!(relative_to(&fs, home, Path::new("/home/other")), "../other");

        // A relative root is resolved against the current directory.
        assert_eq!(relative_to(&fs, Path::new("."), &current), "");
        assert_eq!(
            relative_to(&fs, Path::new("."), &current.join("a/b")),
            "a/b"
        );
        assert_eq!(relative_to(&fs, Path::new(".."), &current), "current");
    }

    #[test]
    fn displays_paths() {
        let home = Path::new("/home/user");
        assert_eq!(display(home, Path::new("/home/user/a/b")), "~/a/b");
        assert_eq!(display(home, Path::new("/home/user")), "~");
        assert_eq!(display(home, Path::new("/opt/a")), "/opt/a");
    }

    #[test]
    fn add_list_remove_round_trip() {
        let (fs, dir) = memory();
        let home = dir.join("home");
        let config = dir.join("config/kick/Kick.toml");
        let project = home.join("projects/a");
        fs.create_dir_all(&project).unwrap();

        let mut projects = Projects::open(&fs, &config, &home).unwrap();
        assert!(projects.list().is_empty());

        let key = projects
            .add(&project, "https://example.com/a")
            .expect("added");
        assert_eq!(key, "~/projects/a");

        let key = projects
            .add(Path::new("/opt/b"), "https://example.com/b")
            .unwrap();
        assert_eq!(key, "/opt/b");

        // Duplicates are refused, however they are spelled.
        assert!(
            projects
                .add(&home.join("projects/./a"), "https://example.com/a")
                .is_err()
        );

        projects.save().unwrap();

        let written = fs.read_to_string(&config).unwrap();
        assert!(written.contains("[repo.\"~/projects/a\"]"), "{written}");
        assert!(!written.contains("[repo]\n"), "{written}");

        let mut projects = Projects::open(&fs, &config, &home).unwrap();
        let list = projects.list();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].key, "~/projects/a");
        assert_eq!(list[0].path, Ok(project.clone()));
        assert_eq!(list[0].url.as_deref(), Some("https://example.com/a"));
        assert_eq!(list[1].path, Ok(Path::new("/opt/b").to_owned()));

        assert_eq!(
            declared_repos(&fs, &config),
            vec![String::from("~/projects/a"), String::from("/opt/b")]
        );

        // Remove by path.
        let removed = projects.remove("ignored", &project).unwrap();
        assert_eq!(removed.key, "~/projects/a");

        // Remove by key.
        let removed = projects.remove("/opt/b", Path::new("/nope")).unwrap();
        assert_eq!(removed.key, "/opt/b");

        assert!(projects.remove("/opt/b", Path::new("/opt/b")).is_err());
        projects.save().unwrap();
        assert!(
            Projects::open(&fs, &config, &home)
                .unwrap()
                .list()
                .is_empty()
        );
    }

    #[test]
    fn dollar_in_paths() {
        let (fs, dir) = memory();
        let home = dir.join("home");
        let config = dir.join("config/kick/Kick.toml");
        let root = home.join("$root");
        fs.create_dir_all(config.parent().unwrap()).unwrap();

        let global = Global::new(&fs, &config, &home, false);
        let stored = super::storage_key(&home, &root);
        assert_eq!(stored, "~/$$root");
        global.set_root(Some(&stored)).unwrap();

        let global = Global::new(&fs, &config, &home, false);
        assert_eq!(global.root.as_deref(), Some(root.as_path()));

        let paths = [
            (root.join("a$b"), "a$$b"),
            (home.join("a$b"), "~/a$$b"),
            (Path::new("/opt/a$b").to_owned(), "/opt/a$$b"),
            (Path::new("/opt/a$$b").to_owned(), "/opt/a$$$$b"),
        ];

        let mut projects = Projects::open_global(&config, &global).unwrap();

        for (path, key) in &paths {
            assert_eq!(projects.add(path, "https://example.com").unwrap(), *key);
            assert!(projects.add(path, "https://example.com").is_err());
        }

        projects.save().unwrap();

        let mut projects = Projects::open_global(&config, &global).unwrap();
        let list = projects.list();
        assert_eq!(list.len(), paths.len());

        for (project, (path, _)) in list.iter().zip(&paths) {
            assert_eq!(project.path.as_ref(), Ok(path));
        }

        // This is the path of one project and the key of another.
        let removed = projects
            .remove("/opt/a$$b", Path::new("/opt/a$$b"))
            .unwrap();
        assert_eq!(removed.key, "/opt/a$$$$b");

        let key = projects.rename("~/a$$b", &home.join("$c")).unwrap();
        assert_eq!(key, "~/$$c");
    }

    #[test]
    fn relative_keys_require_root() {
        let (fs, dir) = memory();
        let home = dir.join("home");
        let config = dir.join("config/kick/Kick.toml");
        fs.create_dir_all(config.parent().unwrap()).unwrap();

        fs.write(
            &config,
            "[repo.\"projects/a\"]\nurl = \"https://example.com/a\"\n\n[repo.\"~/b\"]\nurl = \"https://example.com/b\"\n",
        )
        .unwrap();

        // Without `root` configured, relative keys error while `~/` keys work.
        let list = Projects::open(&fs, &config, &home).unwrap().list();
        assert_eq!(list.len(), 2);
        assert!(matches!(
            list[0].path,
            Err(super::ResolveRepoError::MissingRoot { .. })
        ));
        assert_eq!(list[1].path, Ok(home.join("b")));

        // With `root` configured in `config.toml`, relative keys resolve against `root`.
        let config_toml = dir.join("config/kick/config.toml");
        fs.write(&config_toml, "version = \"1.0\"\nroot = \"~/repo\"\n")
            .unwrap();
        let global = Global::new(&fs, &config, &home, false);
        let list = Projects::open_global(&config, &global).unwrap().list();
        assert_eq!(list[0].path, Ok(home.join("repo/projects/a")));
        assert_eq!(list[1].path, Ok(home.join("b")));
    }

    #[test]
    fn config_toml_version_validation() {
        let (fs, dir) = memory();
        let home = dir.join("home");
        let config = dir.join("config/kick/Kick.toml");
        let config_toml = dir.join("config/kick/config.toml");
        fs.create_dir_all(config.parent().unwrap()).unwrap();

        let global = Global::new(&fs, &config, &home, false);
        global.set_root(Some("~/repo")).unwrap();
        let content = fs.read_to_string(&config_toml).unwrap();
        assert!(content.contains("version = \"1.0\""), "{content}");
        assert!(content.contains("root = \"~/repo\""), "{content}");

        // Valid 1.x version.
        fs.write(&config_toml, "version = \"1.2\"\nroot = \"~/repo\"\n")
            .unwrap();
        assert_eq!(global.configured_root().unwrap().as_deref(), Some("~/repo"));

        // Unsupported major version.
        fs.write(&config_toml, "version = \"2.0\"\n").unwrap();
        let err = global.configured_root().unwrap_err().to_string();
        assert!(err.contains("unsupported `version`"), "{err}");

        // Invalid format.
        fs.write(&config_toml, "version = \"1\"\n").unwrap();
        let err = format!("{:#}", global.configured_root().unwrap_err());
        assert!(err.contains("<major>.<minor>"), "{err}");
    }

    #[test]
    fn config_toml_edits_preserve_comments() {
        let (fs, dir) = memory();
        let home = dir.join("home");
        let config = dir.join("config/kick/Kick.toml");
        let config_toml = dir.join("config/kick/config.toml");
        fs.create_dir_all(config.parent().unwrap()).unwrap();

        let before = concat!(
            "# Local settings\n",
            "version = \"1.0\"\n",
            "root  =  \"~/old\"   # where repos live\n",
            "\n",
            "# trailing comment\n",
        );
        fs.write(&config_toml, before).unwrap();

        let global = Global::new(&fs, &config, &home, false);

        global.set_root(Some("~/repo")).unwrap();
        assert_eq!(
            fs.read_to_string(&config_toml).unwrap(),
            before.replace("~/old", "~/repo")
        );

        global.set_default(Some("work")).unwrap();
        assert_eq!(
            fs.read_to_string(&config_toml).unwrap(),
            concat!(
                "# Local settings\n",
                "version = \"1.0\"\n",
                "root  =  \"~/repo\"   # where repos live\n",
                "default  =  \"work\"\n",
                "\n",
                "# trailing comment\n",
            )
        );

        global.set_default(None).unwrap();
        assert_eq!(
            fs.read_to_string(&config_toml).unwrap(),
            before.replace("~/old", "~/repo")
        );

        // Unsetting a key which is not set leaves the file alone.
        global.set_default(None).unwrap();
        assert_eq!(
            fs.read_to_string(&config_toml).unwrap(),
            before.replace("~/old", "~/repo")
        );
    }

    #[test]
    fn edits_preserve_comments() {
        let (fs, dir) = memory();
        let home = dir.join("home");
        let config = dir.join("Kick.toml");

        fs.write(
            &config,
            "# My settings\nlicense = \"MIT\" # keep this\n\n[repo.\"~/a\"]\n# the a project\nurl = \"https://example.com/a\"\n",
        )
        .unwrap();

        let mut projects = Projects::open(&fs, &config, &home).unwrap();
        projects
            .add(&home.join("b"), "https://example.com/b")
            .unwrap();
        projects.save().unwrap();

        let written = fs.read_to_string(&config).unwrap();
        assert!(written.starts_with("# My settings\nlicense = \"MIT\" # keep this\n"));
        assert!(written.contains("# the a project\n"));
        assert!(written.contains("[repo.\"~/b\"]\nurl = \"https://example.com/b\"\n"));
    }

    #[test]
    fn edits_project_settings() {
        let (fs, dir) = memory();
        let home = dir.join("home");
        let config = dir.join("Kick.toml");

        let before = concat!(
            "# My settings\n",
            "license = \"MIT\" # keep this\n",
            "\n",
            "# The a project\n",
            "[repo.\"~/a\"]\n",
            "# its url\n",
            "url = \"https://example.com/a\"\n",
            "branch = \"main\"\n",
            "\n",
            "[repo.\"~/a\".workflows.ci]\n",
            "name = \"CI\"\n",
            "\n",
            "# The b project\n",
            "[repo.\"~/b\"]\n",
            "url = \"https://example.com/b\" # b url\n",
        );

        fs.write(&config, before).unwrap();

        let mut projects = Projects::open(&fs, &config, &home).unwrap();
        let project = projects.get(None, &home.join("a")).unwrap();
        assert_eq!(project.key, "~/a");

        let settings = projects.settings("~/a").unwrap();
        assert_eq!(
            settings,
            concat!(
                "# its url\n",
                "url = \"https://example.com/a\"\n",
                "branch = \"main\"\n",
                "\n",
                "[workflows.ci]\n",
                "name = \"CI\"\n",
            )
        );

        // Writing back the settings unchanged leaves the file untouched.
        projects.set_settings("~/a", &settings).unwrap();
        projects.save().unwrap();
        assert_eq!(fs.read_to_string(&config).unwrap(), before);

        let edited = concat!(
            "# its new url\n",
            "url = \"https://example.com/a2\"\n",
            "\n",
            "[workflows.ci]\n",
            "name = \"CI\"\n",
            "\n",
            "[workflows.weekly]\n",
            "disable = true\n",
        );

        projects.set_settings("~/a", edited).unwrap();
        projects.save().unwrap();

        assert_eq!(
            fs.read_to_string(&config).unwrap(),
            concat!(
                "# My settings\n",
                "license = \"MIT\" # keep this\n",
                "\n",
                "# The a project\n",
                "[repo.\"~/a\"]\n",
                "# its new url\n",
                "url = \"https://example.com/a2\"\n",
                "\n",
                "[repo.\"~/a\".workflows.ci]\n",
                "name = \"CI\"\n",
                "\n",
                "[repo.\"~/a\".workflows.weekly]\n",
                "disable = true\n",
                "\n",
                "# The b project\n",
                "[repo.\"~/b\"]\n",
                "url = \"https://example.com/b\" # b url\n",
            )
        );

        let list = Projects::open(&fs, &config, &home).unwrap().list();
        assert_eq!(list[0].url.as_deref(), Some("https://example.com/a2"));
        assert_eq!(list[1].url.as_deref(), Some("https://example.com/b"));
    }

    #[test]
    fn edits_inline_project_settings() {
        let (fs, dir) = memory();
        let home = dir.join("home");
        let config = dir.join("Kick.toml");

        fs.write(
            &config,
            "repo = { \"~/a\" = { url = \"https://example.com/a\" } }\n",
        )
        .unwrap();

        let mut projects = Projects::open(&fs, &config, &home).unwrap();
        let settings = projects.settings("~/a").unwrap();
        assert_eq!(settings, "url = \"https://example.com/a\"\n");

        projects
            .set_settings("~/a", "url = \"https://example.com/a2\"\n")
            .unwrap();
        let list = projects.list();
        assert_eq!(list[0].url.as_deref(), Some("https://example.com/a2"));
    }

    #[test]
    fn edits_dotted_project_settings() {
        let (fs, dir) = memory();
        let home = dir.join("home");
        let config = dir.join("Kick.toml");

        fs.write(&config, "[repo]\n\"~/a\".url = \"https://example.com/a\"\n")
            .unwrap();

        let mut projects = Projects::open(&fs, &config, &home).unwrap();
        let settings = projects.settings("~/a").unwrap();
        assert_eq!(settings, "url = \"https://example.com/a\"\n");

        projects
            .set_settings(
                "~/a",
                "url = \"https://example.com/a2\"\nbranch = \"main\"\n",
            )
            .unwrap();
        projects.save().unwrap();

        let list = Projects::open(&fs, &config, &home).unwrap().list();
        assert_eq!(list[0].url.as_deref(), Some("https://example.com/a2"));
    }

    #[test]
    fn edits_project_settings_with_repo_key() {
        let (fs, dir) = memory();
        let home = dir.join("home");
        let config = dir.join("Kick.toml");

        fs.write(
            &config,
            "[repo.\"~/a\"]\nurl = \"https://example.com/a\"\nrepo = 1\n\n[repo.\"~/a\".env]\nx = 1\n",
        )
        .unwrap();

        let mut projects = Projects::open(&fs, &config, &home).unwrap();
        let settings = projects.settings("~/a").unwrap();
        assert_eq!(
            settings,
            "url = \"https://example.com/a\"\nrepo = 1\n\n[env]\nx = 1\n"
        );

        projects.set_settings("~/a", &settings).unwrap();
        projects.save().unwrap();

        let written = fs.read_to_string(&config).unwrap();
        let table = crate::manifest::parse_table(&written).unwrap();
        let a = &table["repo"]["~/a"];
        assert_eq!(a["url"].as_str(), Some("https://example.com/a"));
        assert_eq!(a["repo"].as_integer(), Some(1));
        assert_eq!(a["env"]["x"].as_integer(), Some(1));
    }

    #[test]
    fn renames_project_in_place() {
        let (fs, dir) = memory();
        let home = dir.join("home");
        let config = dir.join("Kick.toml");

        let before = concat!(
            "# The a project\n",
            "[repo.\"~/a\"] # a\n",
            "url = \"https://example.com/a\"\n",
            "\n",
            "[repo.\"~/a\".env]\n",
            "x = 1\n",
            "\n",
            "[repo.\"~/c\"]\n",
            "url = \"https://example.com/c\"\n",
        );

        fs.write(&config, before).unwrap();

        let mut projects = Projects::open(&fs, &config, &home).unwrap();
        assert_eq!(projects.rename("~/a", &home.join("b")).unwrap(), "~/b");
        assert!(projects.rename("~/missing", &home.join("d")).is_err());
        assert!(projects.rename("~/b", &home.join("c")).is_err());
        projects.save().unwrap();

        assert_eq!(
            fs.read_to_string(&config).unwrap(),
            before.replace("~/a", "~/b")
        );
    }

    #[test]
    fn moves_entries_between_files() {
        let (fs, dir) = memory();
        let home = dir.join("home");
        let from = dir.join("From.toml");
        let to = dir.join("To.toml");

        fs.write(
            &from,
            concat!(
                "[repo.\"~/a\"]\n",
                "url = \"https://example.com/a\"\n",
                "\n",
                "# The b project\n",
                "[repo.\"~/b\"] # b\n",
                "url = \"https://example.com/b\"\n",
                "\n",
                "[repo.\"~/b\".env]\n",
                "x = 1\n",
            ),
        )
        .unwrap();

        fs.write(&to, "# Config.\n").unwrap();

        let mut src = Projects::open(&fs, &from, &home).unwrap();
        let mut dst = Projects::open(&fs, &to, &home).unwrap();
        let entry = src.take_entry("~/b").unwrap();
        assert!(src.take_entry("~/b").is_err());
        dst.insert_entry("~/b", &entry).unwrap();
        src.save().unwrap();
        dst.save().unwrap();

        assert_eq!(
            fs.read_to_string(&from).unwrap(),
            "[repo.\"~/a\"]\nurl = \"https://example.com/a\"\n"
        );

        assert_eq!(
            fs.read_to_string(&to).unwrap(),
            concat!(
                "# Config.\n",
                "\n",
                "# The b project\n",
                "[repo.\"~/b\"] # b\n",
                "url = \"https://example.com/b\"\n",
                "\n",
                "[repo.\"~/b\".env]\n",
                "x = 1\n",
            )
        );
    }

    #[test]
    fn rejects_invalid_project_settings() {
        let (fs, dir) = memory();
        let home = dir.join("home");
        let config = dir.join("Kick.toml");
        let before = "[repo.\"~/a\"]\nurl = \"https://example.com/a\"\n";
        fs.write(&config, before).unwrap();

        let mut projects = Projects::open(&fs, &config, &home).unwrap();
        assert!(projects.set_settings("~/a", "url = ").is_err());
        assert!(projects.set_settings("~/missing", "").is_err());
        projects.save().unwrap();
        assert_eq!(fs.read_to_string(&config).unwrap(), before);

        // Unregistered projects point at `kick config add`.
        let error = projects.get(None, &home.join("b")).unwrap_err();
        assert!(
            error.hints().iter().any(|h| h.contains("kick config add")),
            "{error} (hints: {:?})",
            error.hints()
        );
        assert!(projects.get(Some("~/a"), Path::new("/nope")).is_ok());
    }

    #[test]
    fn finds_user_d_files() {
        let (fs, dir) = memory();
        let user_d = dir.join("user.d");

        assert!(user_d_files(&fs, &user_d).is_empty());

        fs.create_dir_all(user_d.join("b/nested")).unwrap();
        fs.create_dir_all(user_d.join(".git")).unwrap();
        fs.write(user_d.join("z.toml"), "").unwrap();
        fs.write(user_d.join("b/nested/x.toml"), "").unwrap();
        fs.write(user_d.join("b/a.toml"), "").unwrap();
        fs.write(user_d.join("b/notes.md"), "").unwrap();
        fs.write(user_d.join(".hidden.toml"), "").unwrap();
        fs.write(user_d.join(".git/config.toml"), "").unwrap();

        #[cfg(unix)]
        fs.symlink(&user_d, user_d.join("b/loop")).unwrap();

        assert_eq!(
            user_d_files(&fs, &user_d),
            [
                user_d.join("b/a.toml"),
                user_d.join("b/nested/x.toml"),
                user_d.join("z.toml"),
            ]
        );
    }

    #[test]
    fn loads_global_files() {
        let (fs, dir) = memory();
        let home = dir.join("home");
        let kick = dir.join("kick");
        let config = kick.join("Kick.toml");
        fs.create_dir_all(kick.join("user.d/private")).unwrap();
        fs.write(kick.join("user.d/private/a.toml"), "").unwrap();

        let global = Global::new(&fs, &config, &home, false);
        assert_eq!(
            global.files().map(Path::to_owned).collect::<Vec<_>>(),
            [config.clone(), kick.join("user.d/private/a.toml")]
        );

        assert!(global.loads(&config));
        assert!(global.loads(&kick.join("user.d/private/a.toml")));
        assert!(global.loads(&kick.join("user.d/new/b.toml")));
        assert!(!global.loads(&kick.join("user.d/.git/b.toml")));
        assert!(!global.loads(&kick.join("user.d/b.txt")));
        assert!(!global.loads(&kick.join("other.toml")));
        assert!(!global.loads(&kick.join("user.d/../other.toml")));
    }

    #[test]
    fn finds_config_repos() {
        let (fs, dir) = memory();
        let repos_d = dir.join("repos.d");

        assert!(config_repos(&fs, &repos_d).is_empty());

        let write = |path: &str, contents: &str| {
            let path = repos_d.join(path);
            fs.create_dir_all(path.parent().unwrap()).unwrap();
            fs.write(path, contents).unwrap();
        };

        write("b/Kick.toml", "");
        write("a/Kick.toml", "");
        write("c/Kick.toml", "priority = -1\n");
        write("d/Kick.toml", "priority = 2\n");
        write("d/user.d/x.toml", "");
        write("e/Kick.toml", "priority = \"high\"\n");
        write("f/Kick.toml", "not = toml = at all");
        write("no-config/user.d/x.toml", "");
        write(".hidden/Kick.toml", "");
        write("file.toml", "");

        let repos = config_repos(&fs, &repos_d);

        assert_eq!(
            repos
                .iter()
                .map(|r| (r.name.as_str(), r.priority))
                .collect::<Vec<_>>(),
            [("c", -1), ("a", 0), ("b", 0), ("e", 0), ("f", 0), ("d", 2)]
        );

        let d = &repos[5];
        assert_eq!(d.path, repos_d.join("d/Kick.toml"));
        assert_eq!(d.user_d, [repos_d.join("d/user.d/x.toml")]);
    }

    #[test]
    fn picks_default_location() {
        let (fs, dir) = memory();
        let home = dir.join("home");
        let kick = dir.join("kick");
        let config = kick.join("Kick.toml");

        let write = |path: &str, contents: &str| {
            let path = kick.join(path);
            fs.create_dir_all(path.parent().unwrap()).unwrap();
            fs.write(path, contents).unwrap();
        };

        let default = || {
            Global::new(&fs, &config, &home, false)
                .default_location()
                .map(|l| l.id().to_owned())
        };

        // Nothing at all: the top-level configuration, which is created.
        assert_eq!(default().unwrap(), ".");

        // The only repo.
        write("repos.d/work/Kick.toml", "");
        assert_eq!(default().unwrap(), "work");

        // Several, without one named `default`.
        write("repos.d/private/Kick.toml", "");
        let error = default().unwrap_err();
        assert!(error.to_string().contains("private, work"), "{error}");
        assert!(
            error.hints().iter().any(|h| h.contains("--id")),
            "{error} (hints: {:?})",
            error.hints()
        );

        write("repos.d/default/Kick.toml", "");
        assert_eq!(default().unwrap(), "default");

        // The top-level Kick.toml exists.
        write("Kick.toml", "");
        assert_eq!(default().unwrap(), ".");

        // Set in repos.toml.
        write("repos.toml", "default = \"private\"\n");
        assert_eq!(default().unwrap(), "private");

        write("repos.toml", "default = \".\"\n");
        assert_eq!(default().unwrap(), ".");

        write("repos.toml", "default = \"missing\"\n");
        let error = default().unwrap_err().display_chain().to_string();
        assert!(
            error.contains("names a missing configuration repo"),
            "{error}"
        );

        write("repos.toml", "default = 1\n");
        let error = default().unwrap_err().display_chain().to_string();
        assert!(error.contains("must be a string"), "{error}");

        write("repos.toml", "");
        assert_eq!(default().unwrap(), ".");
    }

    #[test]
    fn finds_location_of_file() {
        let (fs, dir) = memory();
        let kick = dir.join("kick");
        let repo = kick.join("repos.d/work/Kick.toml");
        fs.create_dir_all(repo.parent().unwrap()).unwrap();
        fs.write(&repo, "").unwrap();

        let global = Global::new(&fs, &kick.join("Kick.toml"), &dir, false);
        let id = |path: &str| global.location_of(&kick.join(path)).map(|l| l.id());

        assert_eq!(id("Kick.toml"), Some("."));
        assert_eq!(id("user.d/a/b.toml"), Some("."));
        assert_eq!(id("repos.d/work/Kick.toml"), Some("work"));
        assert_eq!(id("repos.d/work/user.d/x.toml"), Some("work"));
        assert_eq!(id("repos.d/work/other.toml"), None);
        assert_eq!(id("other.toml"), None);
    }

    #[test]
    fn loads_config_repo_files() {
        let (fs, dir) = memory();
        let home = dir.join("home");
        let kick = dir.join("kick");
        let config = kick.join("Kick.toml");
        let repos_d = kick.join("repos.d");

        fs.create_dir_all(kick.join("user.d")).unwrap();
        fs.write(kick.join("user.d/a.toml"), "").unwrap();
        fs.create_dir_all(repos_d.join("one/user.d")).unwrap();
        fs.write(repos_d.join("one/Kick.toml"), "priority = 1\n")
            .unwrap();
        fs.write(repos_d.join("one/user.d/x.toml"), "").unwrap();
        fs.create_dir_all(repos_d.join("two")).unwrap();
        fs.write(repos_d.join("two/Kick.toml"), "").unwrap();

        let global = Global::new(&fs, &config, &home, false);

        assert_eq!(
            global.files().map(Path::to_owned).collect::<Vec<_>>(),
            [
                config.clone(),
                kick.join("user.d/a.toml"),
                repos_d.join("two/Kick.toml"),
                repos_d.join("one/Kick.toml"),
                repos_d.join("one/user.d/x.toml"),
            ]
        );

        // Only the `Kick.toml` of a repo accepts a priority, and relative
        // paths resolve against the directory of the file setting them.
        let layers = global.layers().collect::<Vec<_>>();
        assert_eq!(
            layers.iter().map(|l| l.repo_root()).collect::<Vec<_>>(),
            [false, false, true, true, false]
        );
        assert_eq!(layers[3].resolve("x").unwrap(), repos_d.join("one/x"));

        assert!(global.loads(&repos_d.join("one/Kick.toml")));
        assert!(global.loads(&repos_d.join("one/user.d/x.toml")));
        assert!(global.loads(&repos_d.join("new/Kick.toml")));
        assert!(global.loads(&repos_d.join("new/user.d/sub/y.toml")));
        assert!(!global.loads(&repos_d.join(".hidden/Kick.toml")));
        assert!(!global.loads(&repos_d.join("one/other.toml")));
        assert!(!global.loads(&repos_d.join("one/user.d/.git/y.toml")));
        assert!(!global.loads(&repos_d.join("Kick.toml")));
    }

    #[cfg(unix)]
    #[test]
    fn finds_linked_config_repos() {
        let (fs, dir) = memory();
        let repos_d = dir.join("repos.d");
        let elsewhere = dir.join("elsewhere");

        fs.create_dir_all(&repos_d).unwrap();
        fs.create_dir_all(elsewhere.join("user.d")).unwrap();
        fs.write(elsewhere.join("Kick.toml"), "priority = 3\n")
            .unwrap();
        fs.write(elsewhere.join("user.d/a.toml"), "").unwrap();
        fs.symlink(&elsewhere, repos_d.join("linked")).unwrap();
        fs.symlink(dir.join("missing"), repos_d.join("broken"))
            .unwrap();

        let repos = config_repos(&fs, &repos_d);
        assert_eq!(repos.len(), 1, "{repos:?}");

        // Its paths are those of the link.
        assert_eq!(repos[0].name, "linked");
        assert_eq!(repos[0].priority, 3);
        assert_eq!(repos[0].path, repos_d.join("linked/Kick.toml"));
        assert_eq!(repos[0].user_d, [repos_d.join("linked/user.d/a.toml")]);
    }

    #[cfg(unix)]
    #[test]
    fn discovers_linked_project_once() {
        let (fs, dir) = memory();
        let config = dir.join("kick/Kick.toml");
        let home = dir.join("home");
        let project = home.join("repo/project");
        let link = home.join("repo/a-link");

        fs.create_dir_all(config.parent().unwrap()).unwrap();
        fs.write(&config, "discover = [\"~/repo\"]\n").unwrap();
        fs.create_dir_all(&project).unwrap();
        fs.write(project.join("Kick.toml"), "").unwrap();
        fs.symlink(&project, &link).unwrap();

        // The directory is preferred over the link which is sorted before it.
        let global = Global::new(&fs, &config, &home, true);
        assert_eq!(global.repo_dirs(), std::slice::from_ref(&project));
        assert!(global.discovered_at(&project).is_some());
        assert!(global.discovered_at(&link).is_some());
        assert!(global.discovered_at(&home).is_none());
    }

    #[test]
    fn unreadable_files_are_not_missing() {
        let memory = Memory::new();
        let fs = Filesystem::from(memory.clone());
        let home = Path::new("/home");
        let config = Path::new("/kick/Kick.toml");

        let global = Global::new(&fs, config, home, true);
        assert_eq!(global.configured_default().unwrap(), None);
        assert!(Projects::open(&fs, config, home).unwrap().list().is_empty());

        fs.create_dir_all("/kick").unwrap();
        fs.write(config, "[repo.\"~/a\"]\n").unwrap();
        fs.write("/kick/config.toml", "default = \"a\"\n").unwrap();

        let _ = memory.fail_reads(0, 1, ErrorKind::PermissionDenied);
        let error = global.configured_default().unwrap_err();
        assert!(error.to_string().contains("config.toml"), "{error}");
        assert_eq!(global.configured_default().unwrap().as_deref(), Some("a"));

        let _ = memory.fail_reads(0, 1, ErrorKind::PermissionDenied);
        let error = Projects::open(&fs, config, home).err().unwrap();
        assert!(error.to_string().contains("Kick.toml"), "{error}");
        assert_eq!(Projects::open(&fs, config, home).unwrap().list().len(), 1);

        // Nothing is written over a file which can't be read.
        let _ = memory.fail_reads(0, 1, ErrorKind::PermissionDenied);
        assert!(global.set_default(Some("b")).is_err());
        assert_eq!(global.configured_default().unwrap().as_deref(), Some("a"));
    }
}
