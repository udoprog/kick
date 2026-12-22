use std::collections::{HashSet, VecDeque};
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

    let primary_package = match cx.config.name(repo).or(repo.repo().map(|repo| repo.name)) {
        Some(name) => Some(Box::from(name)),
        None => dir_name(cx, repo.path()),
    };

    let Some(manifest) = cargo::open(cx, &manifest_path)? else {
        return Ok(None);
    };

    let mut queue = VecDeque::new();
    queue.push_back(manifest);

    let mut visited = HashSet::new();

    let mut manifests = Vec::new();
    let mut workspaces = Vec::new();
    let mut packages = Vec::new();

    while let Some(manifest) = queue.pop_front() {
        if !visited.insert(manifest.dir().to_owned()) {
            tracing::trace!(?manifest, "Already loaded");
            continue;
        }

        if manifest.is_package() {
            packages.push(manifests.len());
        }

        tracing::trace!(path = ?manifest.path(), "Processing manifest");

        if let Some(workspace) = manifest.as_workspace() {
            let members = expand_members(cx, &manifest, workspace.members())?;

            for manifest_dir in members {
                let manifest_path = manifest_dir.join(CARGO_TOML);

                let manifest = cargo::open(cx, &manifest_path)
                    .with_context(|| Message::RelativePath(manifest_path.to_string()))?
                    .with_context(|| Message::WorkspaceMissingManifest {
                        path: manifest_path.to_string(),
                    })?;

                queue.push_back(manifest);
            }

            workspaces.push(manifests.len());
        }

        manifests.push(manifest);
    }

    Ok(Some(Crates {
        primary_package,
        manifests,
        packages,
        workspaces,
    }))
}

fn expand_members<'a>(
    cx: &Ctxt<'_>,
    manifest: &Manifest,
    iter: impl Iterator<Item = &'a RelativePath>,
) -> Result<Vec<RelativePathBuf>> {
    let mut output = Vec::new();

    for path in iter {
        // Glob from the manifest directory as resolved by the context, so
        // that a repo redirected to a worktree is expanded in the worktree.
        let manifest_dir = cx.to_path(manifest.dir());
        let glob = Glob::new(&manifest_dir, path);

        for path in glob.matcher() {
            let path = manifest
                .dir()
                .join(path.with_context(|| Message::ListingDir(manifest_dir.clone()))?);

            if !cx.to_path(&path).is_dir() {
                continue;
            }

            output.push(path);
        }
    }

    Ok(output)
}

#[derive(Debug)]
pub(crate) struct Crates {
    primary_package: Option<Box<str>>,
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

    let root = cx.paths.root.canonicalize().ok()?;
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
}
