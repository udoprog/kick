use std::collections::{HashSet, VecDeque};
use std::io;
use std::ops::Deref;
use std::path::PathBuf;

use relative_path::{RelativePath, RelativePathBuf};

use crate::cargo::{self, Manifest, WorkspaceTable};
use crate::ctxt::Ctxt;
use crate::error::{Context, Error, Message, Result};
use crate::glob::Glob;
use crate::model::RepoRef;

/// The default name of a cargo manifest `Cargo.toml`.
pub(crate) const CARGO_TOML: &str = "Cargo.toml";

/// The directory cargo is run in, which is where `cargo_toml` points to if it
/// is set.
pub(crate) fn manifest_dir(cx: &Ctxt<'_>, repo: &RepoRef) -> PathBuf {
    let path = match cx
        .config
        .cargo_toml(repo)
        .and_then(|manifest| manifest.parent())
    {
        Some(dir) => repo.path().join(dir),
        None => repo.path().to_owned(),
    };

    cx.to_path(path)
}

/// Load a workspace starting at the given path.
#[tracing::instrument(skip_all)]
pub(crate) fn open(cx: &Ctxt<'_>, repo: &RepoRef) -> Result<Option<Crates>> {
    tracing::trace!("Opening workspace");

    let manifest_path = cx.config.manifest_path(repo);

    let configured = cx.config.name(repo);

    let primary_package = match configured.or(repo.repo().map(|repo| repo.name)) {
        Some(name) => Some(Box::from(name)),
        None => dir_name(cx, repo.path()),
    };

    let Some(manifest) = cargo::open(cx, &manifest_path)? else {
        return Ok(None);
    };

    // Directories which have been queued, so that each is only loaded once.
    let mut visited = HashSet::from([manifest.dir().normalize()]);

    // Manifests to load, with the index of the workspace each is a member of.
    let mut queue = VecDeque::from([(manifest, None)]);

    let mut manifests = Vec::new();
    let mut workspaces = Vec::new();
    let mut packages = Vec::new();

    while let Some((manifest, workspace)) = queue.pop_front() {
        tracing::trace!(path = ?manifest.path(), "Processing manifest");

        let index = manifests.len();

        if manifest.is_package() {
            packages.push(index);
        }

        let is_workspace = manifest.as_workspace().is_some();

        if is_workspace {
            workspaces.push(index);
        }

        let workspace = if is_workspace { Some(index) } else { workspace };
        manifests.push(manifest);

        let Some(manifest) = manifests.get(index) else {
            continue;
        };

        // Without a workspace, a package stands on its own.
        let Some(root) = workspace.and_then(|index| manifests.get(index)) else {
            continue;
        };

        let mut members = Vec::new();

        if is_workspace {
            members.extend(expand_members(cx, root)?);
        }

        members.extend(path_members(root, manifest));

        for manifest_dir in members {
            if !visited.insert(manifest_dir.normalize()) {
                tracing::trace!(?manifest_dir, "Already loaded");
                continue;
            }

            let manifest_path = manifest_dir.join(CARGO_TOML);

            let manifest = cargo::open(cx, &manifest_path)
                .with_context(|| Message::RelativePath(manifest_path.to_string()))?
                .with_context(|| Message::WorkspaceMissingManifest {
                    path: manifest_path.to_string(),
                })?;

            queue.push_back((manifest, workspace));
        }
    }

    Ok(Some(Crates {
        primary_package,
        is_primary_configured: configured.is_some(),
        manifests,
        packages,
        workspaces,
    }))
}

/// The directories which match `members` in the workspace of `root`, without
/// those it excludes.
fn expand_members(cx: &Ctxt<'_>, root: &Manifest) -> Result<Vec<RelativePathBuf>> {
    let mut output = Vec::new();

    let Some(workspace) = root.as_workspace() else {
        return Ok(output);
    };

    for path in workspace.members() {
        // Glob from the manifest directory as resolved by the context, so
        // that a repo redirected to a worktree is expanded in the worktree.
        let manifest_dir = cx.to_path(root.dir());

        let mut paths = Glob::new(cx.fs, &manifest_dir, path)?
            .matcher()
            .collect::<io::Result<Vec<_>>>()
            .with_context(|| Message::ListingDir(manifest_dir.clone()))?;

        // As in Cargo, a pattern which matches nothing is the path itself, so
        // that a directory with a `[` in its name can be written as it is.
        if paths.is_empty() {
            paths.push(path.to_owned());
        }

        for path in paths {
            if workspace.is_excluded(&path) {
                continue;
            }

            let path = root.dir().join(path);

            if !cx.fs.is_dir(cx.to_path(&path)) {
                continue;
            }

            output.push(path);
        }
    }

    Ok(output)
}

/// The directories of the path dependencies of `manifest` which are members of
/// the workspace of `root`, as Cargo makes those inside of its directory which
/// aren't excluded.
fn path_members(root: &Manifest, manifest: &Manifest) -> Vec<RelativePathBuf> {
    let Some(workspace) = root.as_workspace() else {
        return Vec::new();
    };

    let root_dir = root.dir().normalize();

    manifest
        .path_dependencies(root)
        .into_iter()
        .filter_map(|dir| {
            let dir = dir.normalize();
            let path = dir.strip_prefix(&root_dir).ok()?;

            if path.starts_with(relative_path::Component::ParentDir) || workspace.is_excluded(path)
            {
                return None;
            }

            Some(root.dir().join(path))
        })
        .collect()
}

#[derive(Debug)]
pub(crate) struct Crates {
    primary_package: Option<Box<str>>,
    /// Whether the name of the primary package is configured, rather than
    /// guessed from the repo.
    is_primary_configured: bool,
    /// List of loaded packages and their associated manifests.
    manifests: Vec<Manifest>,
    /// Index of manifests which have a package declaration in them.
    packages: Vec<usize>,
    /// Index of manifests which have a workspace declaration in them.
    workspaces: Vec<usize>,
}

impl Crates {
    /// Construct a workspace out of already loaded manifests for testing.
    #[cfg(test)]
    pub(crate) fn from_manifests_for_test(manifests: Vec<Manifest>) -> Self {
        let packages = (0..manifests.len())
            .filter(|&i| manifests[i].is_package())
            .collect();
        let workspaces = (0..manifests.len())
            .filter(|&i| manifests[i].as_workspace().is_some())
            .collect();

        Self {
            primary_package: None,
            is_primary_configured: false,
            manifests,
            packages,
            workspaces,
        }
    }

    /// Test if this is a single crate workspace.
    pub(crate) fn is_single_crate(&self) -> bool {
        self.packages.len() == 1
    }

    /// Iterate over manifest in the workspace.
    pub(crate) fn manifests(&self) -> impl Iterator<Item = &Manifest> {
        self.manifests.iter()
    }

    /// Iterate over manifest workspaces.
    pub(crate) fn workspaces(&self) -> impl Iterator<Item = (usize, WorkspaceTable<'_>)> {
        self.workspaces
            .iter()
            .flat_map(|&i| Some((i, self.manifests.get(i)?.as_workspace()?)))
    }

    /// Find the workspace which a package in `dir` belongs to, with the index
    /// of its manifest in [`Crates::manifests`].
    ///
    /// Like in Cargo this is the closest one in `dir` or a parent of it. The
    /// members of a workspace can also be outside of its directory, in which
    /// case it is the first one.
    pub(crate) fn workspace_of(&self, dir: &RelativePath) -> Option<(usize, WorkspaceTable<'_>)> {
        let dir = dir.normalize();
        let mut closest = None;

        for &index in &self.workspaces {
            let Some(manifest) = self.manifests.get(index) else {
                continue;
            };

            let parent = manifest.dir().normalize();

            if !dir.starts_with(&parent) {
                continue;
            }

            let depth = parent.components().count();

            if closest.is_none_or(|(d, _)| depth > d) {
                closest = Some((depth, index));
            }
        }

        let Some((_, index)) = closest else {
            return self.workspaces().next();
        };

        Some((index, self.manifests.get(index)?.as_workspace()?))
    }

    /// Iterate over manifest packages.
    pub(crate) fn packages(&self) -> impl Iterator<Item = &Manifest> {
        self.packages.iter().flat_map(|&i| self.manifests.get(i))
    }

    /// Find the primary crate in the workspace.
    ///
    /// This is its only package, else the one with the name of the project,
    /// else the one in its root unless another name is configured.
    pub(crate) fn primary_package(&self) -> Result<&Manifest> {
        // Single package, easy to determine primary package.
        if let &[index] = &self.packages[..] {
            let manifest = self
                .manifests
                .get(index)
                .context(Message::WorkspaceMissingPackage)?;

            return Ok(manifest);
        }

        // Find a package which matches the name of the project.
        if let Some(name) = &self.primary_package {
            for &index in &self.packages {
                let manifest = self
                    .manifests
                    .get(index)
                    .context(Message::WorkspaceMissingPackage)?;

                let Some(package) = manifest.as_package() else {
                    continue;
                };

                if package.name()? == name.as_ref() {
                    return Ok(manifest);
                }
            }
        }

        if !self.is_primary_configured
            && let Some(root) = self.manifests.first()
            && root.is_package()
        {
            return Ok(root);
        }

        let mut names = Vec::with_capacity(self.manifests.len());

        for manifest in &self.manifests {
            if let Some(package) = manifest.as_package() {
                names.push(package.name()?);
            }
        }

        Err(Error::from(Message::WorkspaceAmbiguousPrimary {
            candidates: names.join(", "),
        }))
    }
}

/// The last component of the repo's directory, which for the repo at the root
/// is the last component of the root.
fn dir_name(cx: &Ctxt<'_>, path: &RelativePath) -> Option<Box<str>> {
    if let Some(name) = path.normalize().file_name() {
        return Some(Box::from(name));
    }

    let root = cx.fs.canonicalize(cx.paths.root).ok()?;
    Some(Box::from(root.file_name()?.to_str()?))
}

/// A value fetched from a package that keeps track of where it is defined.
pub(crate) struct PackageValue<T> {
    /// The workspace package that the name came from. This will be useful once
    /// we start editing things.
    #[allow(unused)]
    workspace: Option<usize>,
    value: T,
}

impl<T> PackageValue<T> {
    /// Construct a value that is directly related to the current package.
    pub(crate) fn new(value: T) -> Self {
        Self {
            workspace: None,
            value,
        }
    }

    /// Construct a value from a workspace configuration.
    pub(crate) fn workspace(workspace: usize, value: T) -> Self {
        Self {
            workspace: Some(workspace),
            value,
        }
    }

    /// Convert into its inner value.
    pub(crate) fn into_value(self) -> T {
        self.value
    }
}

impl<T> Deref for PackageValue<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.value
    }
}

#[cfg(test)]
mod tests {
    use crate::cargo::Manifest;
    use crate::model::RepoRef;
    use crate::system::git::parse_url;
    use crate::testing::with_repo;

    use super::Crates;

    #[test]
    fn primary_package_from_git_suffixed_remote() {
        let package = |dir: &str, name: &str| {
            Manifest::parse_for_test(
                &format!("{dir}/Cargo.toml"),
                &format!("[package]\nname = \"{name}\"\n"),
            )
            .unwrap()
        };

        let repo = RepoRef::for_test(
            ".",
            parse_url("git@github.com:udoprog/characterize.git").unwrap(),
        );

        let mut crates = Crates::from_manifests_for_test(vec![
            package("api", "api"),
            package("characterize", "characterize"),
            package("web", "web"),
        ]);
        crates.primary_package = repo.repo().map(|repo| repo.name.into());

        let primary = crates.primary_package().unwrap();
        assert_eq!(
            primary.as_package().unwrap().name().unwrap(),
            "characterize"
        );
    }

    #[test]
    fn package_inherits_from_closest_workspace() {
        let workspace = |path: &str, license: &str| {
            Manifest::parse_for_test(
                path,
                &format!("[workspace]\n[workspace.package]\nlicense = \"{license}\"\n"),
            )
            .unwrap()
        };

        let package = |path: &str| {
            Manifest::parse_for_test(path, "[package]\nlicense.workspace = true\n").unwrap()
        };

        let crates = Crates::from_manifests_for_test(vec![
            workspace("repo/Cargo.toml", "outer"),
            workspace("repo/crates/nested/Cargo.toml", "inner"),
            package("repo/crates/a/Cargo.toml"),
            package("repo/crates/nested/b/Cargo.toml"),
            package("outside/Cargo.toml"),
        ]);

        let licenses = crates
            .packages()
            .map(|manifest| manifest.as_package().unwrap().license(&crates).unwrap());

        assert_eq!(licenses.collect::<Vec<_>>(), ["outer", "inner", "outer"]);
    }

    /// The directories which `manifest` adds to the workspace of `root`.
    fn path_members(root: &str, path: &str, manifest: &str) -> Vec<String> {
        let root = Manifest::parse_for_test("repo/Cargo.toml", root).unwrap();
        let manifest = Manifest::parse_for_test(path, manifest).unwrap();

        super::path_members(&root, &manifest)
            .into_iter()
            .map(|dir| dir.into_string())
            .collect()
    }

    #[test]
    fn path_dependencies_are_members() {
        let root = r#"
            [workspace]
            exclude = ["excluded"]

            [workspace.dependencies]
            shared = { path = "crates/shared" }
            unused = { path = "crates/unused" }
            registry = "1"
        "#;

        let members = path_members(
            root,
            "repo/crates/a/Cargo.toml",
            r#"
            [dependencies]
            normal = { path = "../normal", version = "0.1.0" }
            optional = { path = "../optional", optional = true }
            nested = { path = "nested" }
            shared.workspace = true
            registry.workspace = true
            serde = "1"
            excluded = { path = "../../excluded/b" }
            outside = { path = "../../../outside" }
            absolute = { path = "/absolute" }

            [dev-dependencies]
            dev = { path = "../dev" }

            [build-dependencies]
            build = { path = "../build" }

            [target.'cfg(windows)'.dependencies]
            windows = { path = "../windows" }
            "#,
        );

        assert_eq!(
            members,
            [
                "repo/crates/normal",
                "repo/crates/optional",
                "repo/crates/a/nested",
                "repo/crates/shared",
                "repo/crates/dev",
                "repo/crates/build",
                "repo/crates/windows",
            ]
        );
    }

    #[test]
    fn root_dependencies_outside_of_the_project() {
        let root = Manifest::parse_for_test(
            "Cargo.toml",
            "[workspace]\n[dependencies]\na = { path = \"../a\" }\nb = { path = \"./b\" }\n",
        )
        .unwrap();

        assert_eq!(super::path_members(&root, &root), ["b"]);
    }

    /// The packages in a workspace with the given `members`.
    fn members(members: &str) -> crate::error::Result<Vec<String>> {
        let root = format!("[workspace]\nmembers = {members}\n");
        let package = |name: &str| format!("[package]\nname = \"{name}\"\n");
        let names = ["lib1", "lib2", "libx", "lib10", "odd"].map(package);

        let files = [
            ("Cargo.toml", root.as_str()),
            ("crates/lib1/Cargo.toml", &names[0]),
            ("crates/lib2/Cargo.toml", &names[1]),
            ("crates/libx/Cargo.toml", &names[2]),
            ("crates/lib10/Cargo.toml", &names[3]),
            ("crates/[odd]/Cargo.toml", &names[4]),
        ];

        with_repo("[repo.app]\n", &files, |cx, repo| {
            let crates = super::open(cx, repo)?.unwrap();

            crates
                .packages()
                .map(|manifest| Ok(manifest.ensure_package()?.name()?.to_owned()))
                .collect()
        })
    }

    #[test]
    fn members_are_patterns() {
        for (pattern, expected) in [
            (r#"["crates/lib[0-9]"]"#, &["lib1", "lib2"][..]),
            (r#"["crates/lib[!0-9]"]"#, &["libx"]),
            (r#"["crates/lib?"]"#, &["lib1", "lib2", "libx"]),
            (r#"["crates/[[]*"]"#, &["odd"]),
            // Matches nothing, so it is the path of a directory.
            (r#"["crates/[odd]"]"#, &["odd"]),
        ] {
            assert_eq!(members(pattern).unwrap(), expected, "{pattern}");
        }

        let error = members(r#"["crates/lib[0-9"]"#).unwrap_err().to_string();
        assert!(
            error.starts_with("Invalid pattern `crates/lib[0-9`"),
            "{error}"
        );
    }

    #[test]
    fn excluded_unless_written_out() {
        let is_excluded = |members: &str, exclude: &str, dir: &str| {
            let toml = format!("[workspace]\nmembers = {members}\nexclude = {exclude}\n");
            let manifest = Manifest::parse_for_test("Cargo.toml", &toml).unwrap();
            let workspace = manifest.as_workspace().unwrap();
            workspace.is_excluded(dir.as_ref())
        };

        let globbed = r#"["crates/*"]"#;
        assert!(is_excluded(globbed, r#"["crates/foo"]"#, "crates/foo"));
        assert!(is_excluded(globbed, r#"["./crates/foo/"]"#, "crates/foo"));
        assert!(is_excluded(globbed, r#"["crates"]"#, "crates/foo"));
        assert!(!is_excluded(globbed, r#"["crates/foo"]"#, "crates/foobar"));
        assert!(!is_excluded(globbed, r#"["crates/f*"]"#, "crates/foo"));

        let written = r#"["crates/foo"]"#;
        assert!(!is_excluded(written, written, "crates/foo"));
        assert!(!is_excluded(written, r#"["crates"]"#, "crates/foo/nested"));
        assert!(is_excluded(written, r#"["crates"]"#, "crates/bar"));
        assert!(!is_excluded(r#"["."]"#, r#"["sub"]"#, "sub"));
    }

    #[test]
    fn primary_package_is_the_root_unless_named() {
        let manifests = || {
            [("Cargo.toml", "root"), ("sub/Cargo.toml", "sub")]
                .map(|(path, name)| {
                    let toml = format!("[workspace]\n[package]\nname = \"{name}\"\n");
                    Manifest::parse_for_test(path, &toml).unwrap()
                })
                .to_vec()
        };

        let primary = |name: &str, is_configured| {
            let mut crates = Crates::from_manifests_for_test(manifests());
            crates.primary_package = Some(name.into());
            crates.is_primary_configured = is_configured;
            let package = crates.primary_package()?.ensure_package()?;
            Ok::<_, crate::error::Error>(package.name()?.to_owned())
        };

        assert_eq!(primary("project", false).unwrap(), "root");
        assert_eq!(primary("sub", false).unwrap(), "sub");
        assert_eq!(primary("sub", true).unwrap(), "sub");
        assert!(primary("typo", true).is_err());
    }
}
