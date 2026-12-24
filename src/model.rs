use std::collections::BTreeSet;
use std::env;
use std::fmt;
use std::ops::Deref;
use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};

use fanfare::Scope;
use musli::{Decode, Encode};
use relative_path::{RelativePath, RelativePathBuf};
use serde::{Deserialize, Serialize, Serializer};
use terrarium::Filesystem;
use url::Url;

use crate::cargo::RustVersion;
use crate::ctxt::Ctxt;
use crate::error::{Context, Error, Message, Result};
use crate::manifest::{Table, Value};
use crate::system::Git;
use crate::system::git::strip_git_suffix;
use crate::tilde::Tilde;
use crate::workspace::Crates;

/// Parameters particular to a given package.
///
/// Fields of the `[package]` section have the value they inherit from the
/// workspace, if any.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct PackageParams<'a> {
    pub(crate) name: &'a str,
    pub(crate) repo: Option<RepoPath<'a>>,
    pub(crate) version: Option<&'a str>,
    pub(crate) edition: Option<&'a str>,
    pub(crate) rust_version: Option<RustVersion>,
    pub(crate) description: Option<&'a str>,
    pub(crate) license: Option<&'a str>,
    pub(crate) readme: Option<&'a str>,
    pub(crate) repository: Option<&'a str>,
    pub(crate) homepage: Option<&'a str>,
    pub(crate) documentation: Option<&'a str>,
    pub(crate) authors: Vec<&'a str>,
    pub(crate) keywords: Vec<&'a str>,
    pub(crate) categories: Vec<&'a str>,
}

/// Global version parameters.
#[derive(Debug, Clone, Copy, Serialize)]
pub(crate) struct RenderRustVersions {
    pub(crate) rustc: Option<RustVersion>,
    pub(crate) edition_2018: RustVersion,
    pub(crate) edition_2021: RustVersion,
}

/// Global version parameters.
#[derive(Debug, Clone, Copy, Serialize)]
pub(crate) struct Random {
    /// A random minute.
    pub(crate) minute: u8,
    /// A random hour, ranging from 0 to 23.
    pub(crate) hour: u8,
    /// A random day of the week, ranging from 0 to 6.
    pub(crate) day: u8,
}

/// Parameters particular to a specific module.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct RepoParams<'a> {
    #[serde(rename = "package")]
    pub(crate) package_params: PackageParams<'a>,
    /// Globally known rust versions in use.
    pub(crate) rust_versions: RenderRustVersions,
    /// Some pseudo-random variables.
    pub(crate) random: Random,
    #[serde(flatten)]
    pub(crate) variables: Table,
}

impl RepoParams<'_> {
    /// The parameters as a table, without the ones which are not set.
    pub(crate) fn to_table(&self) -> Table {
        let PackageParams {
            name,
            repo,
            version,
            edition,
            rust_version,
            description,
            license,
            readme,
            repository,
            homepage,
            documentation,
            authors,
            keywords,
            categories,
        } = &self.package_params;

        let mut package = Table::new();
        package.insert("name", *name);

        for (key, value) in [
            ("repo", repo.map(|repo| repo.to_string())),
            ("version", version.map(str::to_owned)),
            ("edition", edition.map(str::to_owned)),
            ("rust_version", rust_version.map(|v| v.to_string())),
            ("description", description.map(str::to_owned)),
            ("license", license.map(str::to_owned)),
            ("readme", readme.map(str::to_owned)),
            ("repository", repository.map(str::to_owned)),
            ("homepage", homepage.map(str::to_owned)),
            ("documentation", documentation.map(str::to_owned)),
        ] {
            if let Some(value) = value {
                package.insert(key, value);
            }
        }

        package.insert("authors", authors.clone());
        package.insert("keywords", keywords.clone());
        package.insert("categories", categories.clone());

        let RenderRustVersions {
            rustc,
            edition_2018,
            edition_2021,
        } = self.rust_versions;

        let mut rust_versions = Table::new();

        if let Some(rustc) = rustc {
            rust_versions.insert("rustc", rustc.to_string());
        }

        rust_versions.insert("edition_2018", edition_2018.to_string());
        rust_versions.insert("edition_2021", edition_2021.to_string());

        let Random { minute, hour, day } = self.random;

        let random = Table::from([
            ("minute", Value::from(i64::from(minute))),
            ("hour", Value::from(i64::from(hour))),
            ("day", Value::from(i64::from(day))),
        ]);

        let mut table = Table::from([
            ("package", Value::from(package)),
            ("rust_versions", Value::from(rust_versions)),
            ("random", Value::from(random)),
        ]);

        for (key, value) in self.variables.iter() {
            table.insert(key, value.clone());
        }

        table
    }

    /// Get the current crate name.
    pub(crate) fn name(&self) -> &str {
        self.package_params.name
    }
}

/// Update parameters.
pub(crate) struct UpdateParams<'a> {
    pub(crate) license: Option<&'a str>,
    pub(crate) readme: Option<&'a str>,
    pub(crate) repository: Option<&'a str>,
    pub(crate) documentation: Option<&'a str>,
    /// Whether `documentation` replaces a different link which is already set.
    pub(crate) replace_documentation: bool,
    pub(crate) authors: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct RepoPath<'a> {
    pub(crate) owner: &'a str,
    pub(crate) name: &'a str,
}

impl fmt::Display for RepoPath<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.owner, self.name)
    }
}

impl Serialize for RepoPath<'_> {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_str(self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Encode, Decode)]
pub(crate) enum RepoSource {
    /// Module loaded from local .git
    Git,
    /// Module loaded from configuration.
    Config(RelativePathBuf),
    /// Module declared in the global configuration under the given
    /// `[repo."<key>"]` key.
    Global(String),
    /// Module discovered through the given `discover` entry in the global
    /// configuration.
    Discovered(String),
}

impl fmt::Display for RepoSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RepoSource::Git => write!(f, "git repo"),
            RepoSource::Config(path) => write!(f, "{path}"),
            RepoSource::Global(key) => write!(f, "{key} (global)"),
            RepoSource::Discovered(entry) => write!(f, "discovered in {entry} (global)"),
        }
    }
}

#[derive(Debug, Clone, Encode, Decode, Serialize, Deserialize)]
pub(crate) struct RepoRef {
    /// Path to module.
    path: RelativePathBuf,
    /// URL of module, if it has one.
    #[musli(with = musli::serde)]
    url: Option<Url>,
}

impl RepoRef {
    #[cfg(test)]
    pub(crate) fn for_test(path: &str, url: impl Into<Option<Url>>) -> Self {
        Self {
            path: RelativePathBuf::from(path),
            url: url.into(),
        }
    }

    pub(crate) fn path(&self) -> &RelativePath {
        &self.path
    }

    pub(crate) fn url(&self) -> Option<&Url> {
        self.url.as_ref()
    }

    /// URL of the repo without the `.git` suffix which remotes commonly have.
    ///
    /// Fetching should use [`RepoRef::url`], since some hosts need the suffix.
    pub(crate) fn web_url(&self) -> Option<Url> {
        let mut url = self.url.clone()?;
        strip_git_suffix(&mut url);
        Some(url)
    }

    pub(crate) fn push_url(&self) -> Option<String> {
        match self.url.as_ref()?.host_str() {
            Some("github.com") => self.github_push_url(),
            _ => None,
        }
    }

    fn github_push_url(&self) -> Option<String> {
        let url = self.web_url()?;

        if !matches!(url.scheme(), "https" | "http") {
            return None;
        }

        Some(format!(
            "git@github.com:{}.git",
            url.path().trim_matches('/')
        ))
    }

    pub(crate) fn repo(&self) -> Option<RepoPath<'_>> {
        let url = self.url.as_ref()?;

        let Some("github.com") = url.domain() else {
            return None;
        };

        let path = url.path().trim_matches('/');
        let (owner, name) = path.split_once('/')?;
        let name = name.strip_suffix(".git").unwrap_or(name);
        Some(RepoPath { owner, name })
    }

    /// Require that the workspace exists and can be opened.
    pub(crate) fn require_workspace(&self, cx: &Ctxt<'_>) -> Result<Crates> {
        let Some(workspace) = self.inner_workspace(cx)? else {
            return Err(Error::from(Message::RepoMissingWorkspace {
                path: self.path.to_string(),
            }));
        };

        Ok(workspace)
    }

    /// The name used to seed [`RepoRef::random`].
    ///
    /// This is the repository name from its URL, falling back to the last
    /// component of its path. It must not depend on where the repo is checked
    /// out or how it was resolved (a repo configured globally and checked from
    /// inside itself has the path `.`), since that would change the generated
    /// values, like the weekly cron schedule.
    fn seed_name(&self) -> &str {
        let name = self
            .url
            .as_ref()
            .and_then(|url| url.path_segments())
            .and_then(|mut segments| segments.rfind(|s| !s.is_empty()))
            .map(|s| s.strip_suffix(".git").unwrap_or(s))
            .filter(|s| !s.is_empty());

        if let Some(name) = name {
            return name;
        }

        self.path.file_name().unwrap_or_else(|| self.path.as_str())
    }

    /// Generate random variables which are consistent for a given repo name.
    pub(crate) fn random(&self) -> Random {
        use rand::prelude::*;

        let mut state = 0u64;

        for c in self.seed_name().chars() {
            state = state.wrapping_shl(11);
            state ^= c as u64;
        }

        let mut rng = rand::rngs::StdRng::seed_from_u64(state);

        Random {
            minute: rng.random_range(0..60),
            hour: rng.random_range(0..24),
            day: rng.random_range(0..7),
        }
    }

    /// Open the workspace to this symbolic module.
    fn inner_workspace(&self, cx: &Ctxt<'_>) -> Result<Option<Crates>> {
        crate::workspace::open(cx, self)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum State {
    /// The repository is pending.
    Pending = 0,
    /// The repository operation exited successfully.
    Success = 1,
    /// An error occured while processing the repository.
    Error = 2,
    /// The repository is disabled.
    Disabled = 3,
}

impl State {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Success,
            2 => Self::Error,
            3 => Self::Disabled,
            _ => Self::Pending,
        }
    }
}

struct RepoInner {
    /// Sources of module.
    sources: BTreeSet<RepoSource>,
    /// Interior module stuff.
    symbolic: RepoRef,
    /// Running the repo operation errored.
    state: AtomicU8,
    /// Initialized workspace, set once we've successfully tried to open it.
    crates: OnceLock<Option<Crates>>,
}

/// A git module.
#[derive(Clone)]
pub(crate) struct Repo {
    inner: Arc<RepoInner>,
}

impl fmt::Debug for Repo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Repo")
            .field("sources", &self.inner.sources)
            .field("symbolic", &self.inner.symbolic)
            .field("state", &self.state())
            .field("init", &self.inner.crates.get().is_some())
            .field("workspace", &self.inner.crates.get().map(Option::is_some))
            .finish()
    }
}

impl Repo {
    pub(crate) fn new(
        sources: impl IntoIterator<Item = RepoSource>,
        path: RelativePathBuf,
        url: impl Into<Option<Url>>,
    ) -> Self {
        Self {
            inner: Arc::new(RepoInner {
                sources: sources.into_iter().collect(),
                symbolic: RepoRef {
                    path,
                    url: url.into(),
                },
                state: AtomicU8::new(State::Pending as u8),
                crates: OnceLock::new(),
            }),
        }
    }

    /// The same module with the given url, whose workspace is not opened yet.
    pub(crate) fn with_url(&self, url: Url) -> Self {
        Self {
            inner: Arc::new(RepoInner {
                sources: self.inner.sources.clone(),
                symbolic: RepoRef {
                    path: self.inner.symbolic.path.clone(),
                    url: Some(url),
                },
                state: AtomicU8::new(self.state() as u8),
                crates: OnceLock::new(),
            }),
        }
    }

    /// Test if module is disabled.
    pub(crate) fn is_disabled(&self) -> bool {
        matches!(self.state(), State::Disabled)
    }

    /// Set if module is disabled.
    pub(crate) fn disable(&self) {
        self.inner
            .state
            .store(State::Disabled as u8, Ordering::Relaxed);
    }

    /// Set the repo as errored.
    pub(crate) fn set_error(&self) {
        self.inner
            .state
            .store(State::Error as u8, Ordering::Relaxed);
    }

    /// Set the repo as succeeded.
    pub(crate) fn set_success(&self) {
        self.inner
            .state
            .store(State::Success as u8, Ordering::Relaxed);
    }

    /// Test if module errored.
    pub(crate) fn state(&self) -> State {
        State::from_u8(self.inner.state.load(Ordering::Relaxed))
    }

    /// Iterate over the sources of a module.
    pub(crate) fn source_list(&self) -> impl Iterator<Item = &RepoSource> {
        self.inner.sources.iter()
    }

    /// Get the sources of a module.
    pub(crate) fn sources(&self) -> impl fmt::Display + '_ {
        struct DisplaySources<'a>(&'a BTreeSet<RepoSource>);

        impl fmt::Display for DisplaySources<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                let mut first = true;

                for source in self.0 {
                    if !first {
                        write!(f, ", ")?;
                    }

                    write!(f, "{source}")?;
                    first = false;
                }

                Ok(())
            }
        }

        DisplaySources(&self.inner.sources)
    }

    /// Try to get a workspace, if one is present in the module.
    #[tracing::instrument(skip_all, fields(sources = ?self.inner.sources, module = self.path().as_str()))]
    pub(crate) fn try_workspace(&self, cx: &Ctxt<'_>) -> Result<Option<&'_ Crates>> {
        self.init_workspace(cx)
    }

    /// Try to get a workspace, if one is present in the module.
    #[tracing::instrument(skip_all, fields(sources = ?self.inner.sources, module = self.path().as_str()))]
    pub(crate) fn workspace(&self, cx: &Ctxt<'_>) -> Result<&'_ Crates> {
        let Some(workspace) = self.init_workspace(cx)? else {
            return Err(Error::from(Message::MissingWorkspace));
        };

        Ok(workspace)
    }

    #[tracing::instrument(skip_all)]
    fn init_workspace(&self, cx: &Ctxt<'_>) -> Result<Option<&Crates>> {
        if let Some(crates) = self.inner.crates.get() {
            return Ok(crates.as_ref());
        }

        // Errors leave the cell unset so that opening is retried.
        let crates = self.inner_workspace(cx)?;

        if crates.is_none() {
            tracing::warn!("Missing workspace for module");
        }

        Ok(self.inner.crates.get_or_init(|| crates).as_ref())
    }
}

impl Deref for Repo {
    type Target = RepoRef;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.inner.symbolic
    }
}

#[tracing::instrument(skip_all, fields(root = ?root.tilde()))]
pub(crate) fn load_from_git(
    scope: &Scope,
    fs: &Filesystem,
    root: &Path,
    git: Option<&Git>,
) -> Result<Option<(RelativePathBuf, Option<Url>)>> {
    tracing::trace!("Trying to load from git");

    let git_path = root.join(".git");

    if fs.exists(&git_path) {
        let git = git.context(Message::NoWorkingGit)?;
        tracing::trace!("Using repository: {}", root.tilde());
        return Ok(Some(from_git(scope, git, root).with_context(|| {
            let root = crate::fs::absolute(fs, root).unwrap_or_else(|_| root.to_owned());
            Message::LoadingRepoFromGit(root)
        })?));
    }

    match url_from_github_action() {
        Ok(url) => {
            tracing::trace!("Using GitHub Actions URL: {url}");
            return Ok(Some((RelativePathBuf::from("."), Some(url))));
        }
        Err(error) => {
            tracing::trace!("Could not build repo from GitHub Actions");

            for error in error.chain() {
                tracing::trace!("Caused by: {error}");
            }
        }
    }

    Ok(None)
}

/// Process module information from a git repository.
fn from_git<P>(scope: &Scope, git: &Git, root: P) -> Result<(RelativePathBuf, Option<Url>)>
where
    P: AsRef<Path>,
{
    let url = git.remote_url(scope, root, "origin")?;
    Ok((RelativePathBuf::from("."), url))
}

fn url_from_github_action() -> Result<Url> {
    let server_url = env::var_os("GITHUB_SERVER_URL").context(Message::MissingGithubServerUrl)?;
    let server_url = server_url
        .to_str()
        .context(Message::InvalidGithubServerUrl)?;

    let repo = env::var_os("GITHUB_REPOSITORY").context(Message::MissingGithubRepository)?;
    let repo = repo.to_str().context(Message::InvalidGithubRepository)?;

    let mut url = Url::parse(server_url).context(Message::ParsingUrl)?;

    {
        let mut path = url
            .path_segments_mut()
            .map_err(|_| Error::from(Message::IllegalUrl))?;
        path.extend(repo.split('/'));
    }

    Ok(url)
}

#[cfg(test)]
mod tests {
    use url::Url;

    use super::RepoRef;

    fn repo(path: &str, url: &str) -> RepoRef {
        RepoRef::for_test(path, Url::parse(url).unwrap())
    }

    fn cron(repo: &RepoRef) -> String {
        let r = repo.random();
        format!("{} {} * * {}", r.minute, r.hour, r.day)
    }

    /// The seed must not depend on how the repo was resolved, so a repo
    /// checked from inside itself (path `.`) gets the same schedule as when it
    /// is checked from a project root.
    #[test]
    fn random_is_independent_of_path() {
        let url = "https://github.com/udoprog/nondestructive";

        for path in [
            ".",
            "",
            "nondestructive",
            "repos/nondestructive",
            "other/wt",
        ] {
            assert_eq!(cron(&repo(path, url)), "25 9 * * 3", "path {path:?}");
        }

        assert_eq!(
            cron(&repo(".", "https://github.com/udoprog/nondestructive.git")),
            "25 9 * * 3"
        );
        assert_eq!(
            cron(&repo(".", "https://github.com/udoprog/nondestructive/")),
            "25 9 * * 3"
        );
    }

    #[test]
    fn repo_strips_git_suffix() {
        for url in [
            "https://github.com/owner/name",
            "https://github.com/owner/name.git",
            "https://github.com/owner/name.git/",
        ] {
            let r = repo(".", url);
            let path = r.repo().unwrap();
            assert_eq!((path.owner, path.name), ("owner", "name"), "url {url:?}");
        }

        let url = crate::system::git::parse_url("git@github.com:owner/name.git").unwrap();
        let r = RepoRef::for_test(".", url);
        let path = r.repo().unwrap();
        assert_eq!((path.owner, path.name), ("owner", "name"));
    }

    #[test]
    fn web_url_strips_git_suffix() {
        for (url, expected) in [
            (
                "https://github.com/owner/name",
                "https://github.com/owner/name",
            ),
            (
                "https://github.com/owner/name.git",
                "https://github.com/owner/name",
            ),
            (
                "https://github.com/owner/name.git/",
                "https://github.com/owner/name",
            ),
            (
                "https://example.com/group/sub/name.git",
                "https://example.com/group/sub/name",
            ),
            (
                "https://github.com/owner/name.github.io",
                "https://github.com/owner/name.github.io",
            ),
        ] {
            let r = repo(".", url);
            assert_eq!(r.web_url().unwrap().as_str(), expected, "url {url:?}");
            assert_eq!(r.url().unwrap().as_str(), url);
        }

        assert!(RepoRef::for_test(".", None).web_url().is_none());
    }

    #[test]
    fn push_url_has_one_git_suffix() {
        for url in [
            "https://github.com/owner/name",
            "https://github.com/owner/name/",
            "https://github.com/owner/name.git",
            "https://github.com/owner/name.git/",
        ] {
            assert_eq!(
                repo(".", url).push_url().as_deref(),
                Some("git@github.com:owner/name.git"),
                "url {url:?}"
            );
        }
    }

    #[test]
    fn random_falls_back_to_path() {
        let r = repo("repos/nondestructive", "file:///");
        assert_eq!(r.seed_name(), "nondestructive");
        assert_eq!(cron(&r), "25 9 * * 3");
    }
}
