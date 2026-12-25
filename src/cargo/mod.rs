pub(crate) use self::dependencies::Dependencies;
mod dependencies;

pub(crate) use self::dependency::Dependency;
mod dependency;

pub(crate) use self::package_manifest::{Package, PackageMut};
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

pub(crate) use self::target_dir::target_dir;
mod target_dir;

pub(crate) use self::bins::{BinTarget, default_binary, every_binary};
mod bins;

use std::collections::HashSet;
use std::path::Path;

use musli::{Decode, Encode};
use nondestructive::toml::{Document, Table, TableMut, Value};
use relative_path::{RelativePath, RelativePathBuf};

use crate::ctxt::Ctxt;
use crate::error::{Context, Message, Result};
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

    Ok(Some(Manifest::parse(manifest_path, input.as_ref())?))
}

/// A parsed `Cargo.toml`.
#[derive(Debug, Clone, Encode, Decode)]
pub(crate) struct Manifest {
    path: Box<RelativePath>,
    #[musli(with = document)]
    doc: Document,
}

impl Manifest {
    /// Parse the content of the manifest at `path`.
    pub(crate) fn parse(path: &RelativePath, input: &[u8]) -> Result<Self> {
        Ok(Self {
            doc: nondestructive::toml::from_slice(input)
                .with_context(|| Message::RelativePath(path.to_string()))?,
            path: path.into(),
        })
    }

    /// Path of the manifest.
    pub(crate) fn path(&self) -> &RelativePath {
        self.path.as_ref()
    }

    /// Directory of manifest.
    pub(crate) fn dir(&self) -> &RelativePath {
        parent_dir(&self.path)
    }

    /// Find the location of the entrypoint `lib.rs`.
    pub(crate) fn entries(&self) -> Vec<RelativePathBuf> {
        if let Some(path) = self.lib().and_then(|lib| lib.get("path")?.as_str()) {
            vec![self.dir().join(path)]
        } else {
            vec![
                self.dir().join("src").join("lib.rs"),
                self.dir().join("src").join("main.rs"),
            ]
        }
    }

    /// The root table of the document.
    fn root(&self) -> Option<Table<'_>> {
        self.doc.as_ref().as_table()
    }

    /// The root table of the document, mutably.
    pub(crate) fn root_mut(&mut self) -> Option<TableMut<'_>> {
        self.doc.as_mut().into_table_mut()
    }

    /// Get the table at the given key of the root table.
    fn table(&self, key: &str) -> Option<Table<'_>> {
        self.root()?.get(key)?.as_table()
    }

    /// Test if toml defines a package.
    pub(crate) fn is_package(&self) -> bool {
        self.root().is_some_and(|root| root.contains_key("package"))
    }

    /// Get workspace configuration.
    pub(crate) fn as_workspace(&self) -> Option<WorkspaceTable<'_>> {
        Some(WorkspaceTable::new(self.table(WORKSPACE)?))
    }

    /// Access `[package]` section.
    pub(crate) fn as_package(&self) -> Option<Package<'_>> {
        Some(Package::new(self.table("package")?, self.dir()))
    }

    /// Access `[package]` section mutably.
    pub(crate) fn as_package_mut(&mut self) -> Option<PackageMut<'_>> {
        let root = self.doc.as_mut().into_table_mut()?;
        let doc = root.get_into_mut("package")?.into_table_mut()?;
        Some(PackageMut::new(doc, parent_dir(&self.path)))
    }

    /// Access `[workspace.package]` section mutably.
    fn workspace_package_mut(&mut self) -> Option<TableMut<'_>> {
        self.root_mut()?
            .get_into_mut(WORKSPACE)?
            .into_table_mut()?
            .get_into_mut("package")?
            .into_table_mut()
    }

    /// Set `rust-version` in `[workspace.package]`, if there is such a
    /// section.
    ///
    /// Returns `true` if it was modified.
    pub(crate) fn set_workspace_rust_version(&mut self, version: &RustVersion) -> bool {
        self.workspace_package_mut()
            .is_some_and(|mut table| package_manifest::set_rust_version(&mut table, version))
    }

    /// Remove `rust-version` from `[workspace.package]`.
    pub(crate) fn remove_workspace_rust_version(&mut self) -> bool {
        self.workspace_package_mut()
            .is_some_and(|mut table| table.remove("rust-version"))
    }

    fn manifest_features(&self) -> (Vec<(String, Vec<String>)>, Vec<String>) {
        let table = self.table("features");

        let features = table
            .iter()
            .flat_map(|t| t.iter())
            .map(|(key, item)| (key.to_owned(), string_array(item)))
            .collect::<Vec<_>>();

        let mut optional = Vec::new();

        let mut tables = vec![self.table(DEPENDENCIES)];

        if let Some(target) = self.table(TARGET) {
            tables.extend(
                target
                    .iter()
                    .map(|(_, t)| t.as_table()?.get(DEPENDENCIES)?.as_table()),
            );
        }

        for deps in tables.into_iter().flatten() {
            for (key, dep) in deps.iter() {
                if get(dep, "optional").and_then(|v| v.as_bool()) == Some(true) {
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
            .root()
            .and_then(|root| get(root.get("package")?, "metadata"))
            .and_then(|m| get(m, "docs"))
            .and_then(|d| get(d, "rs"));

        let flag = |key: &str| meta.and_then(|m| get(m, key)?.as_bool()) == Some(true);

        if flag("all-features") {
            return features
                .into_iter()
                .map(|(key, _)| key)
                .chain(optional)
                .collect();
        }

        let mut queue = meta
            .and_then(|m| get(m, "features"))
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
    pub(crate) fn ensure_package(&self) -> Result<Package<'_>> {
        self.as_package().context(Message::CargoMissingPackage)
    }

    /// Access `[lib]` section.
    pub(crate) fn lib(&self) -> Option<Table<'_>> {
        self.table("lib")
    }

    /// Access `[package]` section mutably.
    pub(crate) fn ensure_package_mut(&mut self) -> Result<PackageMut<'_>> {
        self.as_package_mut().context(Message::CargoMissingPackage)
    }

    /// Access dependencies.
    pub(crate) fn dependencies<'a>(&'a self, crates: &'a Crates) -> Option<Dependencies<'a>> {
        let doc = self.table(DEPENDENCIES)?;

        Some(Dependencies::new(doc, crates, WorkspaceTable::dependencies))
    }

    /// Access dev-dependencies.
    pub(crate) fn dev_dependencies<'a>(&'a self, crates: &'a Crates) -> Option<Dependencies<'a>> {
        let doc = self.table(DEV_DEPENDENCIES)?;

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
        let doc = self.table(BUILD_DEPENDENCIES)?;

        Some(Dependencies::new(doc, crates, WorkspaceTable::dependencies))
    }

    /// Access `[workspace.dependencies]`.
    pub(crate) fn workspace_dependencies<'a>(
        &'a self,
        crates: &'a Crates,
    ) -> Option<Dependencies<'a>> {
        let doc = self.table(WORKSPACE)?.get(DEPENDENCIES)?.as_table()?;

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
        let Some(target) = self.table(TARGET) else {
            return Vec::new();
        };

        let mut output = Vec::new();

        for (cfg, value) in target.iter() {
            let Some(table) = get(value, kind).and_then(|v| v.as_table()) else {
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

    /// The directories of path dependencies of every kind. Those which are
    /// inherited are looked up in the `[workspace.dependencies]` of `root`.
    pub(crate) fn path_dependencies(&self, root: &Manifest) -> Vec<RelativePathBuf> {
        let inherited = root.as_workspace().and_then(|w| w.dependencies());

        let targets = self
            .table(TARGET)
            .into_iter()
            .flat_map(|target| target.iter())
            .filter_map(|(_, value)| value.as_table());

        let mut output = Vec::new();

        for table in self.root().into_iter().chain(targets) {
            for kind in DEPS {
                let Some(deps) = table.get(kind).and_then(|deps| deps.as_table()) else {
                    continue;
                };

                for (key, value) in deps.iter() {
                    let item = DependencyItem::new(value);

                    let (dir, path) = if item.is_workspace() == Some(true) {
                        let item = inherited.and_then(|deps| deps.get(key));
                        (root.dir(), item.and_then(|item| item.path()))
                    } else {
                        (self.dir(), item.path())
                    };

                    // An absolute path has no meaning relative to a manifest.
                    if let Some(path) = path.filter(|path| !Path::new(path).has_root()) {
                        output.push(dir.join(path));
                    }
                }
            }
        }

        output
    }

    /// Access the `[patch.<source>]` tables, together with the `<source>` they
    /// override, such as `crates-io` or a git URL.
    pub(crate) fn patches<'a>(&'a self, crates: &'a Crates) -> Vec<(&'a str, Dependencies<'a>)> {
        let Some(patch) = self.table(PATCH) else {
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
        let doc = self.table(REPLACE)?;
        Some(Dependencies::new(doc, crates, WorkspaceTable::dependencies))
    }

    /// Remove the dependency declared under `key` in the `[dev-dependencies]`
    /// table, or in `[target.<target>.dev-dependencies]` if `target` is
    /// specified.
    ///
    /// Returns `true` if the dependency was removed.
    pub(crate) fn remove_dev_dependency(&mut self, target: Option<&str>, key: &str) -> bool {
        let Some(root) = self.root_mut() else {
            return false;
        };

        let table = match target {
            Some(target) => root
                .get_into_mut(TARGET)
                .and_then(|t| t.into_table_mut())
                .and_then(|t| t.get_into_mut(target))
                .and_then(|t| t.into_table_mut())
                .and_then(|t| t.get_into_mut(DEV_DEPENDENCIES)),
            None => root.get_into_mut(DEV_DEPENDENCIES),
        };

        let Some(mut table) = table.and_then(|t| t.into_table_mut()) else {
            return false;
        };

        table.remove(key)
    }

    /// Construct a manifest from a string for testing.
    #[cfg(test)]
    pub(crate) fn parse_for_test(path: &str, input: &str) -> Result<Self> {
        Self::parse(RelativePath::new(path), input.as_bytes())
    }

    /// Render the manifest to a string.
    pub(crate) fn to_toml_string(&self) -> String {
        self.doc.to_string()
    }

    pub(crate) fn remove(&mut self, key: &str) -> bool {
        self.root_mut().is_some_and(|mut root| root.remove(key))
    }

    /// Remove everything related to the given key, including target keys.
    pub(crate) fn remove_all(&mut self, key: &str) -> bool {
        let mut removed = self.remove(key);

        self.for_each_target_mut(|table| {
            removed |= table.remove(key);
        });

        removed
    }

    /// Call `f` with each `[target.<cfg>]` table.
    pub(crate) fn for_each_target_mut(&mut self, mut f: impl FnMut(&mut TableMut<'_>)) {
        let Some(mut target) = self
            .root_mut()
            .and_then(|root| root.get_into_mut(TARGET))
            .and_then(|target| target.into_table_mut())
        else {
            return;
        };

        let keys = target
            .as_ref()
            .iter()
            .map(|(key, _)| key.to_owned())
            .collect::<Vec<_>>();

        for key in keys {
            let Some(mut table) = target.get_mut(&key).and_then(|t| t.into_table_mut()) else {
                continue;
            };

            f(&mut table);
        }
    }
}

/// The directory of the manifest at `path`.
fn parent_dir(path: &RelativePath) -> &RelativePath {
    path.parent().unwrap_or(RelativePath::new("."))
}

/// Get `key` of `value` if it is a table.
fn get<'a>(value: Value<'a>, key: &str) -> Option<Value<'a>> {
    value.as_table()?.get(key)
}

fn string_array(value: Value<'_>) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flat_map(|a| a.iter())
        .filter_map(|v| v.as_str())
        .map(str::to_owned)
        .collect()
}

/// Encode a [`Document`] as its text and decode it by parsing it again.
mod document {
    use musli::{Context, Decoder, Encoder};
    use nondestructive::toml::Document;

    #[inline]
    pub(super) fn encode<E>(value: &Document, encoder: E) -> Result<(), E::Error>
    where
        E: Encoder,
    {
        musli::display::encode(value, encoder)
    }

    #[inline]
    pub(super) fn decode<'de, D>(decoder: D) -> Result<Document, D::Error>
    where
        D: Decoder<'de>,
    {
        let cx = decoder.cx();
        decoder.decode_unsized(|string: &str| {
            nondestructive::toml::from_slice(string).map_err(|error| cx.message(error))
        })
    }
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

    #[test]
    fn package_edits_keep_formatting() {
        let mut manifest = Manifest::parse_for_test(
            "Cargo.toml",
            r#"# The package.
[package]
name = "foo" # The name.
version = "0.1.0"   # Bumped by kick.
keywords = ["b",   "a"] # Sorted.

[dependencies]
serde = "1" # Serde.
"#,
        )
        .unwrap();

        let mut package = manifest.ensure_package_mut().unwrap();
        assert!(package.set_version("0.2.0"));
        assert!(!package.set_version("0.2.0"));
        package.insert_keywords(["a", "b"]).unwrap();
        package.insert_license("MIT").unwrap();
        assert!(!manifest.remove(DEV_DEPENDENCIES));

        assert_eq!(
            manifest.to_toml_string(),
            r#"# The package.
[package]
name = "foo" # The name.
version = "0.2.0"   # Bumped by kick.
keywords = ["a", "b"] # Sorted.
license = "MIT"

[dependencies]
serde = "1" # Serde.
"#
        );
    }

    #[test]
    fn sort_package_keys_keeps_comments() {
        let mut manifest = Manifest::parse_for_test(
            "Cargo.toml",
            r#"[package]
# About the version.
version = "0.1.0" # Version.
name = "foo"
edition.workspace = true

[package.metadata.docs.rs]
all-features = true

[dependencies]
"#,
        )
        .unwrap();

        manifest
            .ensure_package_mut()
            .unwrap()
            .sort_package_keys()
            .unwrap();

        let output = manifest.to_toml_string();
        let package = manifest.as_package().unwrap();
        let keys = package
            .table()
            .iter()
            .map(|(key, _)| key)
            .collect::<Vec<_>>();

        assert_eq!(keys, ["name", "version", "edition", "metadata"]);
        assert!(package.inherits("edition"));
        assert_eq!(
            output,
            r#"[package]
name = "foo"
# About the version.
version = "0.1.0" # Version.
edition.workspace = true

[package.metadata.docs.rs]
all-features = true

[dependencies]
"#
        );
    }

    #[test]
    fn remove_all_removes_target_tables() {
        let mut manifest = Manifest::parse_for_test(
            "Cargo.toml",
            r#"[package]
name = "foo"

[dev-dependencies]
a = "1"

[target.'cfg(unix)'.dev-dependencies]
b = "1"

# Kept.
[target.'cfg(unix)'.dependencies]
c = "1"
"#,
        )
        .unwrap();

        assert!(manifest.remove_all(DEV_DEPENDENCIES));
        assert!(!manifest.remove_all(DEV_DEPENDENCIES));

        assert_eq!(
            manifest.to_toml_string(),
            r#"[package]
name = "foo"

# Kept.
[target.'cfg(unix)'.dependencies]
c = "1"
"#
        );
    }
}
