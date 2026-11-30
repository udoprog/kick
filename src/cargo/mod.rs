pub(crate) use self::dependencies::Dependencies;
mod dependencies;

pub(crate) use self::dependency::Dependency;
mod dependency;

pub(crate) use self::package_manifest::Package;
mod package_manifest;

pub(crate) use self::workspace_table::WorkspaceTable;
mod workspace_table;

use self::dependencies_table::DependenciesTable;
mod dependencies_table;

pub(crate) use self::dependency_item::DependencyItem;
mod dependency_item;

pub(crate) use self::rust_version::RustVersion;
pub(crate) mod rust_version;

pub(crate) mod runner;

use std::collections::HashSet;
use std::{fs, io};

use anyhow::{Context, Result, anyhow};
use musli::{Decode, Encode};
use relative_path::{RelativePath, RelativePathBuf};
use toml_edit::{DocumentMut, Item, Table, TableLike};

use crate::ctxt::Ctxt;
use crate::tilde::Tilde;
use crate::workspace::Crates;

/// The "workspace" field.
pub(crate) const WORKSPACE: &str = "workspace";
/// The "dependencies" field.
pub(crate) const DEPENDENCIES: &str = "dependencies";
/// The "dev-dependencies" field.
pub(crate) const DEV_DEPENDENCIES: &str = "dev-dependencies";
/// The "build-dependencies" field.
pub(crate) const BUILD_DEPENDENCIES: &str = "build-dependencies";
/// Various kinds of dependencies sections.
pub(crate) const DEPS: [&str; 3] = [DEPENDENCIES, DEV_DEPENDENCIES, BUILD_DEPENDENCIES];
/// The "target" field.
pub(crate) const TARGET: &str = "target";
/// The "patch" field.
pub(crate) const PATCH: &str = "patch";
/// The legacy "replace" field.
pub(crate) const REPLACE: &str = "replace";

/// Open a `Cargo.toml`.
pub(crate) fn open(cx: &Ctxt<'_>, manifest_path: &RelativePath) -> Result<Option<Manifest>> {
    let Some(input) = cx.read_to_string(manifest_path)? else {
        return Ok(None);
    };

    Ok(Some(Manifest {
        doc: input.parse().with_context(|| anyhow!("{manifest_path}"))?,
        path: manifest_path.into(),
    }))
}

/// A binary defined in a cargo manifest.
pub(crate) enum ManifestBinary {
    /// An autobin directory which should be listed.
    AutoBin(RelativePathBuf),
    /// An automatic main binary.
    AutoMain(String, RelativePathBuf),
}

impl ManifestBinary {
    pub(crate) fn list(&self, cx: &Ctxt<'_>, names: &mut Vec<String>) -> Result<()> {
        match self {
            ManifestBinary::AutoBin(dir) => {
                let dir = cx.to_path(dir);

                let entries = match fs::read_dir(&dir) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                    Err(e) => {
                        return Err(e).with_context(|| dir.tilde().to_string());
                    }
                    Ok(entries) => Some(entries),
                };

                let mut paths = Vec::new();

                for entry in entries.into_iter().flatten() {
                    let entry = entry.with_context(|| anyhow!("listing: {}", dir.tilde()))?;
                    paths.push(entry.path());
                }

                for path in cx.overlay.pending_in(&dir) {
                    if !paths.iter().any(|p| p.file_name() == path.file_name()) {
                        paths.push(path);
                    }
                }

                for path in paths {
                    if !cx.is_file(&path) {
                        continue;
                    }

                    if !matches!(path.extension().and_then(|s| s.to_str()), Some("rs")) {
                        continue;
                    }

                    let Some(name) = path.file_stem().and_then(|s| s.to_str()) else {
                        continue;
                    };

                    names.push(name.to_owned());
                }
            }
            ManifestBinary::AutoMain(name, path) => {
                let path = cx.to_path(path);

                if !cx.is_file(&path) {
                    return Ok(());
                }

                names.push(name.to_owned());
            }
        }

        Ok(())
    }
}

/// A parsed `Cargo.toml`.
#[derive(Debug, Clone, Encode, Decode)]
pub(crate) struct Manifest {
    path: Box<RelativePath>,
    #[musli(with = musli::display)]
    doc: DocumentMut,
}

impl Manifest {
    /// Path of the manifest.
    pub(crate) fn path(&self) -> &RelativePath {
        self.path.as_ref()
    }

    /// Directory of manifest.
    pub(crate) fn dir(&self) -> &RelativePath {
        self.path.parent().unwrap_or(RelativePath::new("."))
    }

    /// List of binary candidates.
    pub(crate) fn binaries(&self, binaries: &mut Vec<ManifestBinary>) -> Result<()> {
        if let Some(package) = self.as_package()
            && package.is_autobin()
        {
            binaries.push(ManifestBinary::AutoBin(self.dir().join("src").join("bin")));

            binaries.push(ManifestBinary::AutoMain(
                package.name()?.to_owned(),
                self.dir().join("src").join("main.rs"),
            ));
        }

        Ok(())
    }

    /// Find the location of the entrypoint `lib.rs`.
    pub(crate) fn entries(&self) -> Vec<RelativePathBuf> {
        if let Some(path) = self
            .lib()
            .and_then(|lib| lib.get("path").and_then(Item::as_str))
        {
            vec![self.dir().join(path)]
        } else {
            vec![
                self.dir().join("src").join("lib.rs"),
                self.dir().join("src").join("main.rs"),
            ]
        }
    }

    /// Test if toml defines a package.
    pub(crate) fn is_package(&self) -> bool {
        self.doc.contains_key("package")
    }

    /// Get workspace configuration.
    pub(crate) fn as_workspace(&self) -> Option<&WorkspaceTable> {
        let doc = self.doc.get("workspace")?.as_table()?;
        Some(WorkspaceTable::new(doc))
    }

    /// Access `[package]` section.
    pub(crate) fn as_package(&self) -> Option<&Package> {
        let doc = self.doc.get("package")?.as_table()?;
        Some(Package::new(doc))
    }

    /// Access `[package]` section mutably.
    pub(crate) fn as_package_mut(&mut self) -> Option<&mut Package> {
        let doc = self.doc.get_mut("package")?.as_table_mut()?;
        Some(Package::new_mut(doc))
    }

    fn manifest_features(&self) -> (Vec<(String, Vec<String>)>, Vec<String>) {
        let table = self.doc.get("features").and_then(Item::as_table_like);

        let features = table
            .iter()
            .flat_map(|t| t.iter())
            .map(|(key, item)| (key.to_owned(), string_array(item)))
            .collect::<Vec<_>>();

        let mut optional = Vec::new();

        let mut tables = vec![self.doc.get(DEPENDENCIES)];

        if let Some(target) = self.doc.get(TARGET).and_then(Item::as_table_like) {
            tables.extend(target.iter().map(|(_, t)| t.get(DEPENDENCIES)));
        }

        for deps in tables.into_iter().flatten().filter_map(Item::as_table_like) {
            for (key, dep) in deps.iter() {
                if dep.get("optional").and_then(Item::as_bool) == Some(true) {
                    optional.push(key.to_owned());
                }
            }
        }

        // An optional dependency named with `dep:` has no implicit feature.
        optional.retain(|dep| {
            !features
                .iter()
                .flat_map(|(_, values)| values)
                .any(|v| v.strip_prefix("dep:") == Some(dep))
        });

        (features, optional)
    }

    /// List of features, excluding `default`.
    ///
    /// Includes explicit `[features]` entries and implicit features from
    /// optional dependencies not referenced via `dep:<name>`.
    pub(crate) fn features(&self) -> HashSet<String> {
        let (features, optional) = self.manifest_features();

        features
            .into_iter()
            .map(|(key, _)| key)
            .filter(|key| key != "default")
            .chain(optional)
            .collect()
    }

    /// The features docs.rs builds the package with, as configured in
    /// `[package.metadata.docs.rs]`: every feature with `all-features = true`,
    /// else those of `features = [..]` and the default features unless
    /// `no-default-features = true`, with the features they enable. Optional
    /// dependencies count as features of the same name unless a feature names
    /// them as `dep:<name>`.
    pub(crate) fn docs_rs_features(&self) -> HashSet<String> {
        let (features, optional) = self.manifest_features();

        let meta = self
            .doc
            .get("package")
            .and_then(|p| p.get("metadata"))
            .and_then(|m| m.get("docs"))
            .and_then(|d| d.get("rs"));

        let flag = |key: &str| meta.and_then(|m| m.get(key)).and_then(Item::as_bool) == Some(true);

        if flag("all-features") {
            return features
                .into_iter()
                .map(|(key, _)| key)
                .chain(optional)
                .collect();
        }

        let mut queue = meta
            .and_then(|m| m.get("features"))
            .map(string_array)
            .unwrap_or_default();

        if !flag("no-default-features") {
            queue.push("default".to_owned());
        }

        let mut enabled = HashSet::new();

        while let Some(value) = queue.pop() {
            // `dep:x` enables a dependency, `x?/y` a feature of a dependency
            // only if it is enabled otherwise, and `x/y` the dependency `x`
            // too.
            if value.starts_with("dep:") {
                continue;
            }

            let name = match value.split_once('/') {
                Some((name, _)) if name.ends_with('?') => continue,
                Some((name, _)) => name,
                None => value.as_str(),
            };

            let known = features.iter().find(|(key, _)| key == name);

            if (known.is_some() || optional.iter().any(|dep| dep == name))
                && enabled.insert(name.to_owned())
                && let Some((_, values)) = known
            {
                queue.extend(values.iter().cloned());
            }
        }

        enabled
    }

    /// Access `[package]` section.
    pub(crate) fn ensure_package(&self) -> Result<&Package> {
        self.as_package().context("missing `[package]`")
    }

    /// Access `[lib]` section.
    pub(crate) fn lib(&self) -> Option<&Table> {
        self.doc.get("lib").and_then(|table| table.as_table())
    }

    /// Access `[package]` section mutably.
    pub(crate) fn ensure_package_mut(&mut self) -> Result<&mut Package> {
        self.as_package_mut().context("missing `[package]`")
    }

    /// Access dependencies.
    pub(crate) fn dependencies<'a>(&'a self, crates: &'a Crates) -> Option<Dependencies<'a>> {
        let doc = self
            .doc
            .get(DEPENDENCIES)
            .and_then(|table| table.as_table())?;

        Some(Dependencies::new(doc, crates, WorkspaceTable::dependencies))
    }

    /// Access dev-dependencies.
    pub(crate) fn dev_dependencies<'a>(&'a self, crates: &'a Crates) -> Option<Dependencies<'a>> {
        let doc = self
            .doc
            .get(DEV_DEPENDENCIES)
            .and_then(|table| table.as_table())?;

        Some(Dependencies::new(
            doc,
            crates,
            // Cargo only inherits from `[workspace.dependencies]`, whatever
            // the kind of the dependency.
            WorkspaceTable::dependencies,
        ))
    }

    /// Access build-dependencies.
    pub(crate) fn build_dependencies<'a>(&'a self, crates: &'a Crates) -> Option<Dependencies<'a>> {
        let doc = self
            .doc
            .get(BUILD_DEPENDENCIES)
            .and_then(|table| table.as_table())?;

        Some(Dependencies::new(doc, crates, WorkspaceTable::dependencies))
    }

    /// Access `[workspace.dependencies]`.
    pub(crate) fn workspace_dependencies<'a>(
        &'a self,
        crates: &'a Crates,
    ) -> Option<Dependencies<'a>> {
        let doc = self
            .doc
            .get(WORKSPACE)?
            .get(DEPENDENCIES)
            .and_then(Item::as_table)?;

        Some(Dependencies::new(doc, crates, WorkspaceTable::dependencies))
    }

    /// Access dependencies of the given kind (one of [`DEPS`]) declared in
    /// `[target.<cfg>.<kind>]` tables, together with the `<cfg>` they are
    /// declared under.
    pub(crate) fn target_dependencies<'a>(
        &'a self,
        crates: &'a Crates,
        kind: &str,
    ) -> Vec<(&'a str, Dependencies<'a>)> {
        let Some(target) = self.doc.get(TARGET).and_then(Item::as_table) else {
            return Vec::new();
        };

        let mut output = Vec::new();

        for (cfg, value) in target.iter() {
            let Some(table) = value.get(kind).and_then(Item::as_table) else {
                continue;
            };

            // Cargo only inherits from `[workspace.dependencies]`.
            output.push((
                cfg,
                Dependencies::new(table, crates, WorkspaceTable::dependencies),
            ));
        }

        output
    }

    /// Access the `[patch.<source>]` tables, together with the `<source>` they
    /// override, such as `crates-io` or a git URL.
    pub(crate) fn patches<'a>(&'a self, crates: &'a Crates) -> Vec<(&'a str, Dependencies<'a>)> {
        let Some(patch) = self.doc.get(PATCH).and_then(Item::as_table) else {
            return Vec::new();
        };

        let mut output = Vec::new();

        for (source, value) in patch.iter() {
            let Some(table) = value.as_table() else {
                continue;
            };

            // Patch entries cannot be inherited, so the accessor goes unused.
            output.push((
                source,
                Dependencies::new(table, crates, WorkspaceTable::dependencies),
            ));
        }

        output
    }

    /// Access the legacy `[replace]` table, whose keys are package id specs
    /// such as `foo:1.2.3`.
    pub(crate) fn replace<'a>(&'a self, crates: &'a Crates) -> Option<Dependencies<'a>> {
        let doc = self.doc.get(REPLACE).and_then(Item::as_table)?;
        Some(Dependencies::new(doc, crates, WorkspaceTable::dependencies))
    }

    /// Remove the dependency declared under `key` in the `[dev-dependencies]`
    /// table, or in `[target.<target>.dev-dependencies]` if `target` is
    /// specified.
    ///
    /// Returns `true` if the dependency was removed.
    pub(crate) fn remove_dev_dependency(&mut self, target: Option<&str>, key: &str) -> bool {
        let table = match target {
            Some(target) => self
                .doc
                .get_mut(TARGET)
                .and_then(Item::as_table_like_mut)
                .and_then(|t| t.get_mut(target))
                .and_then(Item::as_table_like_mut)
                .and_then(|t| t.get_mut(DEV_DEPENDENCIES)),
            None => self.doc.get_mut(DEV_DEPENDENCIES),
        };

        let Some(table) = table.and_then(Item::as_table_like_mut) else {
            return false;
        };

        table.remove(key).is_some()
    }

    /// Construct a manifest from a string for testing.
    #[cfg(test)]
    pub(crate) fn parse_for_test(path: &str, input: &str) -> Result<Self> {
        Ok(Self {
            doc: input.parse()?,
            path: RelativePath::new(path).into(),
        })
    }

    /// Render the manifest to a string.
    pub(crate) fn to_toml_string(&self) -> String {
        self.doc.to_string()
    }

    /// Get the document as a [`TableLike`].
    pub(crate) fn as_table_like_mut(&mut self) -> &mut dyn TableLike {
        self.doc.as_table_mut()
    }

    /// Get the given key.
    pub(crate) fn get_mut(&mut self, key: &str) -> Option<&mut Item> {
        self.doc.get_mut(key)
    }

    pub(crate) fn remove(&mut self, key: &str) -> bool {
        self.doc.remove(key).is_some()
    }

    /// Remove everything related to the given key, including target keys.
    pub(crate) fn remove_all(&mut self, key: &str) -> bool {
        let mut removed = self.remove(key);

        self.for_each_target_mut(|table| {
            removed |= table.remove(key).is_some();
        });

        removed
    }

    fn for_each_target_mut(&mut self, mut f: impl FnMut(&mut dyn TableLike)) {
        let Some(target) = self.doc.get_mut("target") else {
            return;
        };

        let Some(table) = target.as_table_like_mut() else {
            return;
        };

        for (_, value) in table.iter_mut() {
            let Some(table) = value.as_table_like_mut() else {
                continue;
            };

            f(table);
        }
    }
}

fn string_array(item: &Item) -> Vec<String> {
    item.as_array()
        .into_iter()
        .flat_map(|a| a.iter())
        .filter_map(|v| v.as_str())
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn features(toml: &str) -> Vec<String> {
        let manifest = Manifest::parse_for_test("Cargo.toml", toml).unwrap();
        let mut features = manifest.features().into_iter().collect::<Vec<_>>();
        features.sort();
        features
    }

    fn docs_rs(toml: &str) -> Vec<String> {
        let manifest = Manifest::parse_for_test("Cargo.toml", toml).unwrap();
        let mut features = manifest.docs_rs_features().into_iter().collect::<Vec<_>>();
        features.sort();
        features
    }

    const FEATURES: &str = r#"
[features]
default = ["std"]
std = ["alloc", "serde?/std"]
alloc = []
trace = ["dep:tracing", "log/std"]
extra = []

[dependencies]
serde = { version = "1", optional = true }
tracing = { version = "0.1", optional = true }
log = { version = "0.4", optional = true }
plain = "1"

[target.'cfg(unix)'.dependencies]
libc = { version = "0.2", optional = true }
"#;

    #[test]
    fn manifest_features_exclude_dep_optional_dependencies() {
        assert_eq!(
            features(FEATURES),
            ["alloc", "extra", "libc", "log", "serde", "std", "trace"]
        );

        assert_eq!(
            features(
                r#"
[features]
default = ["dep:default_dep"]
serde = ["dep:serde_core"]

[dependencies]
serde_core = { version = "1", optional = true }
default_dep = { version = "1", optional = true }
renamed = { package = "actual", version = "1", optional = true }
"#
            ),
            ["renamed", "serde"]
        );

        assert_eq!(
            features("[package]\nname = \"empty\"\n"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn docs_rs_features() {
        // Without metadata, the default features.
        assert_eq!(docs_rs(FEATURES), ["alloc", "default", "std"]);

        assert_eq!(
            docs_rs(&format!(
                "{FEATURES}\n[package.metadata.docs.rs]\nall-features = true\n"
            )),
            [
                "alloc", "default", "extra", "libc", "log", "serde", "std", "trace"
            ]
        );

        assert_eq!(
            docs_rs(&format!(
                "{FEATURES}\n[package.metadata.docs.rs]\nfeatures = [\"trace\", \"serde\"]\n"
            )),
            ["alloc", "default", "log", "serde", "std", "trace"]
        );

        assert_eq!(
            docs_rs(&format!(
                "{FEATURES}\n[package.metadata.docs.rs]\nfeatures = [\"extra\"]\nno-default-features = true\n"
            )),
            ["extra"]
        );

        assert_eq!(
            docs_rs("[package]\nname = \"empty\"\n"),
            Vec::<String>::new()
        );
    }
}
