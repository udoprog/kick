//! The bin targets of a package, found the way Cargo finds them.

use std::{fs, io};

use relative_path::{RelativePath, RelativePathBuf};

use crate::ctxt::Ctxt;
use crate::error::{Context, Message, Result};

use super::Manifest;

/// A bin target of a package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BinTarget {
    /// The name of the target, which is the name of the built binary.
    pub(crate) name: String,
    /// The path of the target's source, relative to the root.
    pub(crate) path: RelativePathBuf,
}

/// The files bin targets are found among.
pub(crate) trait Files {
    /// Test if the given path is a file.
    fn is_file(&self, path: &RelativePath) -> bool;

    /// The names of the entries directly in the given directory, none if it
    /// does not exist.
    fn entries(&self, dir: &RelativePath) -> Result<Vec<String>>;
}

/// Files as seen through the overlay of the context, so that pending writes
/// count.
impl Files for Ctxt<'_> {
    fn is_file(&self, path: &RelativePath) -> bool {
        Ctxt::is_file(self, &self.to_path(path))
    }

    fn entries(&self, dir: &RelativePath) -> Result<Vec<String>> {
        let dir = self.to_path(dir);

        let entries = match fs::read_dir(&dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => {
                return Err(e).with_context(|| Message::Path(dir.clone()));
            }
            Ok(entries) => Some(entries),
        };

        let mut names = Vec::new();

        for entry in entries.into_iter().flatten() {
            let entry = entry.with_context(|| Message::ListingDir(dir.clone()))?;

            if let Some(name) = entry.file_name().to_str() {
                names.push(name.to_owned());
            }
        }

        for path in self.overlay.pending_in(&dir) {
            if let Some(name) = path.file_name().and_then(|s| s.to_str())
                && !names.iter().any(|n| n == name)
            {
                names.push(name.to_owned());
            }
        }

        Ok(names)
    }
}

impl Manifest {
    /// The bin targets of the package in this manifest, none if it is not a
    /// package.
    ///
    /// These are the explicit `[[bin]]` entries followed, unless `autobins`
    /// is `false`, by the targets Cargo discovers: `src/main.rs` named after
    /// the package, `src/bin/<name>.rs` and `src/bin/<name>/main.rs`. An
    /// explicit entry with the same name or path as a discovered target
    /// replaces it.
    pub(crate) fn bin_targets(&self, files: &dyn Files) -> Result<Vec<BinTarget>> {
        let Some(package) = self.as_package() else {
            return Ok(Vec::new());
        };

        let package_name = package.name()?;
        let dir = self.dir();
        let main = dir.join("src").join("main.rs");
        let bin_dir = dir.join("src").join("bin");

        let mut targets = Vec::new();

        let explicit = self
            .root()
            .and_then(|root| root.get("bin")?.as_array())
            .into_iter()
            .flat_map(|array| array.iter())
            .filter_map(|value| value.as_table());

        for table in explicit {
            let name = table.get("name").and_then(|v| v.as_str());
            let path = table.get("path").and_then(|v| v.as_str());

            let (name, path) = match (name, path) {
                (Some(name), Some(path)) => (name.to_owned(), dir.join(path)),
                (Some(name), None) => {
                    let path = explicit_path(files, name, package_name, &main, &bin_dir);
                    (name.to_owned(), path)
                }
                (None, Some(path)) => {
                    let path = dir.join(path);

                    let Some(name) = name_from_path(&path, package_name, &main) else {
                        continue;
                    };

                    (name, path)
                }
                (None, None) => continue,
            };

            targets.push(BinTarget { name, path });
        }

        if !package.is_autobins() {
            return Ok(targets);
        }

        let mut discovered = Vec::new();

        if files.is_file(&main) {
            discovered.push(BinTarget {
                name: package_name.to_owned(),
                path: main,
            });
        }

        let mut entries = files.entries(&bin_dir)?;
        entries.sort();

        for entry in entries {
            let file = bin_dir.join(&entry);

            if let Some(stem) = entry.strip_suffix(".rs")
                && !stem.is_empty()
                && files.is_file(&file)
            {
                discovered.push(BinTarget {
                    name: stem.to_owned(),
                    path: file,
                });

                continue;
            }

            let nested = file.join("main.rs");

            if files.is_file(&nested) {
                discovered.push(BinTarget {
                    name: entry,
                    path: nested,
                });
            }
        }

        for target in discovered {
            let replaced = targets
                .iter()
                .any(|t| t.name == target.name || t.path.normalize() == target.path.normalize());

            if !replaced {
                targets.push(target);
            }
        }

        Ok(targets)
    }
}

/// The path of an explicit `[[bin]]` entry without one, which is the first
/// that exists of `src/bin/<name>.rs`, `src/bin/<name>/main.rs` and, for the
/// entry named after the package, `src/main.rs`.
fn explicit_path(
    files: &dyn Files,
    name: &str,
    package_name: &str,
    main: &RelativePath,
    bin_dir: &RelativePath,
) -> RelativePathBuf {
    let file = bin_dir.join(format!("{name}.rs"));
    let nested = bin_dir.join(name).join("main.rs");

    if files.is_file(&file) {
        return file;
    }

    if files.is_file(&nested) {
        return nested;
    }

    if name == package_name && files.is_file(main) {
        return main.to_owned();
    }

    file
}

/// The name of an explicit `[[bin]]` entry without one, from its path.
fn name_from_path(path: &RelativePath, package_name: &str, main: &RelativePath) -> Option<String> {
    if path == main {
        return Some(package_name.to_owned());
    }

    if path.file_name() == Some("main.rs") {
        return Some(path.parent()?.file_name()?.to_owned());
    }

    Some(path.file_stem()?.to_owned())
}

/// The binaries to install from the given bin targets when every one of them
/// is installed, in the order they are found.
pub(crate) fn every_binary(package: &str, targets: &[BinTarget]) -> Result<Vec<String>> {
    if targets.is_empty() {
        return Err(Message::DeployNoBinTargets {
            package: package.to_owned(),
        }
        .into());
    }

    Ok(targets.iter().map(|t| t.name.clone()).collect())
}

/// The binary to build and install from the given bin targets when none is
/// configured, which is the only one.
pub(crate) fn default_binary(package: &str, targets: &[BinTarget]) -> Result<String> {
    match targets {
        [only] => Ok(only.name.clone()),
        [] => Err(Message::DeployNoBinTargets {
            package: package.to_owned(),
        }
        .into()),
        targets => {
            let candidates = targets
                .iter()
                .map(|t| format!("`{}`", t.name))
                .collect::<Vec<_>>()
                .join(", ");

            Err(Message::DeployAmbiguousBinary {
                package: package.to_owned(),
                candidates,
            }
            .into())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    /// Files held in memory.
    struct Memory(BTreeSet<RelativePathBuf>);

    impl Memory {
        fn new(files: &[&str]) -> Self {
            Self(files.iter().map(RelativePathBuf::from).collect())
        }
    }

    impl Files for Memory {
        fn is_file(&self, path: &RelativePath) -> bool {
            self.0.contains(&path.normalize())
        }

        fn entries(&self, dir: &RelativePath) -> Result<Vec<String>> {
            let dir = dir.normalize();
            let mut names = BTreeSet::new();

            for file in &self.0 {
                if let Ok(rest) = file.strip_prefix(&dir)
                    && let Some(first) = rest.components().next()
                {
                    names.insert(first.as_str().to_owned());
                }
            }

            Ok(names.into_iter().collect())
        }
    }

    fn targets(toml: &str, files: &[&str]) -> Vec<(String, String)> {
        let manifest = Manifest::parse_for_test("Cargo.toml", toml).unwrap();

        manifest
            .bin_targets(&Memory::new(files))
            .unwrap()
            .into_iter()
            .map(|t| (t.name, t.path.normalize().to_string()))
            .collect()
    }

    fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
        expected
            .iter()
            .map(|(n, p)| ((*n).to_owned(), (*p).to_owned()))
            .collect()
    }

    fn default(toml: &str, files: &[&str]) -> Result<String> {
        let manifest = Manifest::parse_for_test("Cargo.toml", toml).unwrap();
        let targets = manifest.bin_targets(&Memory::new(files)).unwrap();
        default_binary("foo-cli", &targets)
    }

    const PACKAGE: &str = "[package]\nname = \"foo-cli\"\n";

    #[test]
    fn main_is_named_after_package() {
        assert_eq!(
            targets(PACKAGE, &["src/main.rs", "src/lib.rs"]),
            pairs(&[("foo-cli", "src/main.rs")])
        );
        assert_eq!(default(PACKAGE, &["src/main.rs"]).unwrap(), "foo-cli");
    }

    #[test]
    fn library_has_no_targets() {
        assert!(targets(PACKAGE, &["src/lib.rs"]).is_empty());
        assert!(default(PACKAGE, &["src/lib.rs"]).is_err());
    }

    #[test]
    fn explicit_bin_with_other_name() {
        let toml = format!("{PACKAGE}\n[[bin]]\nname = \"foo\"\npath = \"src/main.rs\"\n");

        assert_eq!(
            targets(&toml, &["src/main.rs"]),
            pairs(&[("foo", "src/main.rs")])
        );
        assert_eq!(default(&toml, &["src/main.rs"]).unwrap(), "foo");
    }

    #[test]
    fn explicit_bin_path_defaults() {
        let toml = format!("{PACKAGE}\n[[bin]]\nname = \"foo\"\n");

        assert_eq!(
            targets(&toml, &["src/bin/foo.rs"]),
            pairs(&[("foo", "src/bin/foo.rs")])
        );

        assert_eq!(
            targets(&toml, &["src/bin/foo/main.rs"]),
            pairs(&[("foo", "src/bin/foo/main.rs")])
        );
    }

    #[test]
    fn explicit_bin_name_from_path() {
        let toml = format!("{PACKAGE}\nautobins = false\n\n[[bin]]\npath = \"tools/gen.rs\"\n");

        assert_eq!(
            targets(&toml, &["tools/gen.rs"]),
            pairs(&[("gen", "tools/gen.rs")])
        );
    }

    #[test]
    fn explicit_bin_replaces_main() {
        let toml = format!(
            "{PACKAGE}\n[[bin]]\nname = \"foo-cli\"\npath = \"src/cli.rs\"\nrequired-features = []\n"
        );

        assert_eq!(
            targets(&toml, &["src/main.rs", "src/cli.rs"]),
            pairs(&[("foo-cli", "src/cli.rs")])
        );

        let toml = format!("{PACKAGE}\n[[bin]]\nname = \"foo\"\npath = \"src/main.rs\"\n");

        assert_eq!(
            targets(&toml, &["src/main.rs", "src/bin/tool.rs"]),
            pairs(&[("foo", "src/main.rs"), ("tool", "src/bin/tool.rs")])
        );
    }

    #[test]
    fn discovers_bin_dir() {
        assert_eq!(
            targets(
                PACKAGE,
                &[
                    "src/main.rs",
                    "src/bin/b.rs",
                    "src/bin/a/main.rs",
                    "src/bin/a/util.rs",
                    "src/bin/notes.txt",
                    "src/bin/empty/lib.rs",
                ]
            ),
            pairs(&[
                ("foo-cli", "src/main.rs"),
                ("a", "src/bin/a/main.rs"),
                ("b", "src/bin/b.rs"),
            ])
        );
    }

    #[test]
    fn autobins_false() {
        let toml = format!("{PACKAGE}\nautobins = false\n");
        assert!(targets(&toml, &["src/main.rs", "src/bin/b.rs"]).is_empty());

        let toml = format!("{PACKAGE}\nautobins = false\n\n[[bin]]\nname = \"b\"\n");

        assert_eq!(
            targets(&toml, &["src/main.rs", "src/bin/b.rs"]),
            pairs(&[("b", "src/bin/b.rs")])
        );
        assert_eq!(
            default(&toml, &["src/main.rs", "src/bin/b.rs"]).unwrap(),
            "b"
        );
    }

    #[test]
    fn several_bins_are_ambiguous() {
        let files = ["src/main.rs", "src/bin/tool.rs"];
        let error = default(PACKAGE, &files).unwrap_err().to_string();
        assert!(error.contains("`foo-cli`, `tool`"), "{error}");

        // Even when none is named after the package.
        let toml = format!(
            "{PACKAGE}\n[[bin]]\nname = \"foo\"\npath = \"src/main.rs\"\n\n[[bin]]\nname = \"bar\"\npath = \"src/bar.rs\"\n"
        );
        let files = ["src/main.rs", "src/bar.rs"];
        let error = default(&toml, &files).unwrap_err().to_string();
        assert!(error.contains("`foo`, `bar`"), "{error}");
    }

    fn every(toml: &str, files: &[&str]) -> Result<Vec<String>> {
        let manifest = Manifest::parse_for_test("Cargo.toml", toml).unwrap();
        let targets = manifest.bin_targets(&Memory::new(files)).unwrap();
        every_binary("foo-cli", &targets)
    }

    #[test]
    fn every_binary_in_order() {
        let files = ["src/main.rs", "src/bin/tool.rs", "src/bin/aux/main.rs"];
        assert_eq!(every(PACKAGE, &files).unwrap(), ["foo-cli", "aux", "tool"]);

        assert_eq!(every(PACKAGE, &["src/main.rs"]).unwrap(), ["foo-cli"]);

        let toml = format!("{PACKAGE}\n[[bin]]\nname = \"b\"\n");
        assert_eq!(
            every(&toml, &["src/main.rs", "src/bin/b.rs"]).unwrap(),
            ["b", "foo-cli"]
        );
    }

    #[test]
    fn every_binary_needs_one() {
        let error = every(PACKAGE, &["src/lib.rs"]).unwrap_err().to_string();
        assert!(error.contains("no bin targets"), "{error}");
    }

    #[test]
    fn not_a_package() {
        assert!(targets("[workspace]\nmembers = []\n", &["src/main.rs"]).is_empty());
    }

    #[test]
    fn manifest_in_subdirectory() {
        let manifest = Manifest::parse_for_test("crates/foo/Cargo.toml", PACKAGE).unwrap();

        let targets = manifest
            .bin_targets(&Memory::new(&["crates/foo/src/main.rs"]))
            .unwrap();

        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].name, "foo-cli");
        assert_eq!(targets[0].path.normalize(), "crates/foo/src/main.rs");
    }
}
