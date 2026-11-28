//! Finding the sources of registry dependencies in the cargo registry cache,
//! so that item links into them can be resolved. Nothing is downloaded: a
//! dependency whose sources are not unpacked there is not found.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use relative_path::RelativePathBuf;
use semver::{Version, VersionReq};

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
    cargo_home: &Path,
    name: &str,
    requirement: Option<&VersionReq>,
    locked: &[&Version],
) -> Result<Option<Source>> {
    let src = cargo_home.join("registry").join("src");

    let registries = match fs::read_dir(&src) {
        Ok(registries) => registries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| anyhow!("Reading {}", src.display())),
    };

    let prefix = format!("{name}-");
    let mut candidates = Vec::new();

    for registry in registries {
        let registry = registry.with_context(|| anyhow!("Reading {}", src.display()))?;

        let Ok(packages) = fs::read_dir(registry.path()) else {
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

    library(root, name)
}

/// The library target of the package unpacked in `root`.
fn library(root: &Path, name: &str) -> Result<Option<Source>> {
    let path = root.join("Cargo.toml");

    let input = match fs::read_to_string(&path) {
        Ok(input) => input,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| anyhow!("Reading {}", path.display())),
    };

    let manifest: toml::Table =
        toml::from_str(&input).with_context(|| anyhow!("Parsing {}", path.display()))?;

    let lib = manifest.get("lib").and_then(|lib| lib.as_table());
    let get = |key: &str| lib.and_then(|lib| lib.get(key)).and_then(|v| v.as_str());

    let crate_name = get("name").unwrap_or(name).replace('-', "_");
    let entry = RelativePathBuf::from(get("path").unwrap_or("src/lib.rs"));

    if !entry.to_path(root).is_file() {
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

    fn package(home: &Path, registry: &str, dir: &str, manifest: &str, lib: Option<&str>) {
        let root = home.join("registry").join("src").join(registry).join(dir);
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("Cargo.toml"), manifest).unwrap();

        if let Some(lib) = lib {
            fs::write(root.join(lib), "pub struct Foo;\n").unwrap();
        }
    }

    #[test]
    fn finds_locked_or_newest_matching() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();

        let manifest = "[package]\nname = \"serde\"\n";
        package(home, "a", "serde-1.0.1", manifest, Some("src/lib.rs"));
        package(home, "b", "serde-1.0.3", manifest, Some("src/lib.rs"));
        package(home, "a", "serde-2.0.0", manifest, Some("src/lib.rs"));
        package(home, "a", "serde-json-1.0.9", manifest, Some("src/lib.rs"));

        let root = |version: &str| {
            home.join("registry")
                .join("src")
                .join(if version == "1.0.3" { "b" } else { "a" })
                .join(format!("serde-{version}"))
        };

        let req = VersionReq::parse("1.0.0").unwrap();
        let locked = Version::parse("1.0.1").unwrap();

        let found = find(home, "serde", Some(&req), &[&locked])
            .unwrap()
            .unwrap();
        assert_eq!(found.root, root("1.0.1"));
        assert_eq!(found.crate_name, "serde");
        assert_eq!(found.entry, "src/lib.rs");

        let found = find(home, "serde", Some(&req), &[]).unwrap().unwrap();
        assert_eq!(found.root, root("1.0.3"));

        let found = find(home, "serde", None, &[]).unwrap().unwrap();
        assert_eq!(found.root, root("2.0.0"));

        let req = VersionReq::parse("3").unwrap();
        assert_eq!(find(home, "serde", Some(&req), &[]).unwrap(), None);
        assert_eq!(find(home, "missing", None, &[]).unwrap(), None);
    }

    #[test]
    fn reads_library_target() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();

        package(
            home,
            "a",
            "my-lib-0.1.0",
            "[package]\nname = \"my-lib\"\n\n[lib]\nname = \"other_name\"\npath = \"src/main.rs\"\n",
            Some("src/main.rs"),
        );
        package(
            home,
            "a",
            "no-lib-0.1.0",
            "[package]\nname = \"no-lib\"\n",
            None,
        );

        let found = find(home, "my-lib", None, &[]).unwrap().unwrap();
        assert_eq!(found.crate_name, "other_name");
        assert_eq!(found.entry, "src/main.rs");

        assert_eq!(find(home, "no-lib", None, &[]).unwrap(), None);

        let empty = tempfile::tempdir().unwrap();
        assert_eq!(find(empty.path(), "my-lib", None, &[]).unwrap(), None);
    }
}
