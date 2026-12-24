//! Finding the sources of registry dependencies in the cargo registry cache,
//! so that item links into them can be resolved. Nothing is downloaded: a
//! dependency whose sources are not unpacked there is not found.

use std::io;
use std::path::{Path, PathBuf};

use crate::error::{Context, Message, Result};
use crate::manifest;
use nondestructive::toml::Any;
use relative_path::RelativePathBuf;
use semver::{Version, VersionReq};
use terrarium::Filesystem;

/// The library of a registry package found in the cargo registry cache.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Source {
    /// The directory the package is unpacked in.
    pub(super) root: PathBuf,
    /// The name of its library crate.
    pub(super) crate_name: String,
    /// The entrypoint of its library, relative to `root`.
    pub(super) entry: RelativePathBuf,
}

/// The cargo home directory: `CARGO_HOME`, else `~/.cargo`.
pub(super) fn cargo_home() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("CARGO_HOME") {
        return Some(PathBuf::from(home));
    }

    directories::BaseDirs::new().map(|d| d.home_dir().join(".cargo"))
}

/// Find the unpacked sources of the package `name` in the registry caches
/// under `cargo_home`, preferring a version in `locked` which matches
/// `requirement`, else the newest one matching it.
pub(super) fn find(
    fs: &Filesystem,
    cargo_home: &Path,
    name: &str,
    requirement: Option<&VersionReq>,
    locked: &[&Version],
) -> Result<Option<Source>> {
    let src = cargo_home.join("registry").join("src");

    let registries = match fs.read_dir(&src) {
        Ok(registries) => registries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| Message::ReadingFile(src)),
    };

    let prefix = format!("{name}-");
    let mut candidates = Vec::new();

    for registry in registries {
        let registry = registry.with_context(|| Message::ReadingFile(src.clone()))?;

        let Ok(packages) = fs.read_dir(registry.path()) else {
            continue;
        };

        for package in packages.flatten() {
            let file_name = package.file_name();

            let Some(version) = file_name
                .to_str()
                .and_then(|n| n.strip_prefix(&prefix))
                .and_then(|v| Version::parse(v).ok())
            else {
                continue;
            };

            if requirement.is_none_or(|r| r.matches(&version)) {
                candidates.push((version, package.path()));
            }
        }
    }

    candidates.sort_by(|a, b| a.0.cmp(&b.0));

    let preferred = candidates
        .iter()
        .rev()
        .find(|(version, _)| locked.contains(&version))
        .or_else(|| candidates.last());

    let Some((_, root)) = preferred else {
        return Ok(None);
    };

    library(fs, root, name)
}

/// A dependency declared in the manifest of a package in the registry cache.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Requirement {
    /// The name the dependency is known by in the package.
    pub(super) key: String,
    /// The package depended on.
    pub(super) package: String,
    /// The version requirement, if any.
    pub(super) version: Option<String>,
}

/// The normal dependencies of the package unpacked in `root`, including
/// optional and target-specific ones, but not dev or build dependencies.
/// Manifests in the registry cache are normalized, so they only name registry
/// dependencies.
pub(super) fn dependencies(fs: &Filesystem, root: &Path) -> Result<Vec<Requirement>> {
    let path = root.join("Cargo.toml");

    let input = match fs.read_to_string(&path) {
        Ok(input) => input,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| Message::ReadingFile(path)),
    };

    let doc = manifest::parse(&input).with_context(|| Message::ParsingFile(path))?;
    let manifest = doc.as_ref().as_table();

    let mut tables = Vec::new();
    tables.extend(manifest.and_then(|m| m.get("dependencies")?.as_table()));

    if let Some(targets) = manifest.and_then(|m| m.get("target")?.as_table()) {
        for (_, target) in targets {
            tables.extend(
                target
                    .as_table()
                    .and_then(|t| t.get("dependencies")?.as_table()),
            );
        }
    }

    let mut requirements = Vec::<Requirement>::new();

    for table in tables {
        for (key, value) in table {
            let (package, version) = match value.as_any() {
                Any::String(version) => (key, Some(version)),
                Any::Table(table) => {
                    if table.contains_key("path") || table.contains_key("git") {
                        continue;
                    }

                    let package = table.get("package").and_then(|p| p.as_str()).unwrap_or(key);

                    (package, table.get("version").and_then(|v| v.as_str()))
                }
                _ => continue,
            };

            if requirements.iter().any(|r| r.key == key) {
                continue;
            }

            requirements.push(Requirement {
                key: key.to_owned(),
                package: package.to_owned(),
                version: version.map(str::to_owned),
            });
        }
    }

    Ok(requirements)
}

/// The library target of the package unpacked in `root`.
fn library(fs: &Filesystem, root: &Path, name: &str) -> Result<Option<Source>> {
    let path = root.join("Cargo.toml");

    let input = match fs.read_to_string(&path) {
        Ok(input) => input,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| Message::ReadingFile(path)),
    };

    let doc = manifest::parse(&input).with_context(|| Message::ParsingFile(path))?;
    let manifest = doc.as_ref().as_table();

    let lib = manifest.and_then(|m| m.get("lib")?.as_table());
    let get = |key| lib.and_then(|lib| lib.get(key)?.as_str());

    let crate_name = get("name").unwrap_or(name).replace('-', "_");
    let entry = RelativePathBuf::from(get("path").unwrap_or("src/lib.rs"));

    if !fs.is_file(entry.to_path(root)) {
        return Ok(None);
    }

    Ok(Some(Source {
        root: root.to_owned(),
        crate_name,
        entry,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::memory;

    fn package(
        fs: &Filesystem,
        home: &Path,
        registry: &str,
        dir: &str,
        manifest: &str,
        lib: Option<&str>,
    ) {
        let root = home.join("registry").join("src").join(registry).join(dir);
        fs.create_dir_all(root.join("src")).unwrap();
        fs.write(root.join("Cargo.toml"), manifest).unwrap();

        if let Some(lib) = lib {
            fs.write(root.join(lib), "pub struct Foo;\n").unwrap();
        }
    }

    #[test]
    fn finds_locked_or_newest_matching() {
        let (fs, home) = memory();

        let manifest = "[package]\nname = \"serde\"\n";
        package(&fs, &home, "a", "serde-1.0.1", manifest, Some("src/lib.rs"));
        package(&fs, &home, "b", "serde-1.0.3", manifest, Some("src/lib.rs"));
        package(&fs, &home, "a", "serde-2.0.0", manifest, Some("src/lib.rs"));
        package(
            &fs,
            &home,
            "a",
            "serde-json-1.0.9",
            manifest,
            Some("src/lib.rs"),
        );

        let root = |version: &str| {
            home.join("registry")
                .join("src")
                .join(if version == "1.0.3" { "b" } else { "a" })
                .join(format!("serde-{version}"))
        };

        let req = VersionReq::parse("1.0.0").unwrap();
        let locked = Version::parse("1.0.1").unwrap();

        let found = find(&fs, &home, "serde", Some(&req), &[&locked])
            .unwrap()
            .unwrap();
        assert_eq!(found.root, root("1.0.1"));
        assert_eq!(found.crate_name, "serde");
        assert_eq!(found.entry, "src/lib.rs");

        let found = find(&fs, &home, "serde", Some(&req), &[]).unwrap().unwrap();
        assert_eq!(found.root, root("1.0.3"));

        let found = find(&fs, &home, "serde", None, &[]).unwrap().unwrap();
        assert_eq!(found.root, root("2.0.0"));

        let req = VersionReq::parse("3").unwrap();
        assert_eq!(find(&fs, &home, "serde", Some(&req), &[]).unwrap(), None);
        assert_eq!(find(&fs, &home, "missing", None, &[]).unwrap(), None);
    }

    #[test]
    fn reads_dependencies() {
        let (fs, home) = memory();

        package(
            &fs,
            &home,
            "a",
            "facade-1.0.0",
            r#"
[package]
name = "facade"

[dependencies]
facade-core = { version = "=1.0.0", default-features = false }
plain = "0.2"
renamed = { package = "other-name", version = "1" }
local = { path = "../local" }

[dependencies.facade_derive]
version = "1"
optional = true

[target.'cfg(unix)'.dependencies]
libc = "0.2"
plain = "0.3"

[dev-dependencies]
dev-only = "1"

[build-dependencies]
build-only = "1"
"#,
            Some("src/lib.rs"),
        );

        let root = home.join("registry/src/a/facade-1.0.0");

        let requirement = |key: &str, package: &str, version: &str| Requirement {
            key: key.to_owned(),
            package: package.to_owned(),
            version: Some(version.to_owned()),
        };

        assert_eq!(
            dependencies(&fs, &root).unwrap(),
            [
                requirement("facade-core", "facade-core", "=1.0.0"),
                requirement("plain", "plain", "0.2"),
                requirement("renamed", "other-name", "1"),
                requirement("facade_derive", "facade_derive", "1"),
                requirement("libc", "libc", "0.2"),
            ]
        );

        assert_eq!(dependencies(&fs, &home.join("missing")).unwrap(), []);
    }

    #[test]
    fn reads_library_target() {
        let (fs, home) = memory();

        package(
            &fs,
            &home,
            "a",
            "my-lib-0.1.0",
            "[package]\nname = \"my-lib\"\n\n[lib]\nname = \"other_name\"\npath = \"src/main.rs\"\n",
            Some("src/main.rs"),
        );
        package(
            &fs,
            &home,
            "a",
            "no-lib-0.1.0",
            "[package]\nname = \"no-lib\"\n",
            None,
        );

        let found = find(&fs, &home, "my-lib", None, &[]).unwrap().unwrap();
        assert_eq!(found.crate_name, "other_name");
        assert_eq!(found.entry, "src/main.rs");

        assert_eq!(find(&fs, &home, "no-lib", None, &[]).unwrap(), None);

        assert_eq!(
            find(&fs, &home.join("empty"), "my-lib", None, &[]).unwrap(),
            None
        );
    }
}
