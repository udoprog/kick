use std::path::{Path, PathBuf};

use fanfare::testing::Recorder;
use relative_path::RelativePath;

use super::{Packager, collect_files, is_config, multi_line, single_line};
use crate::config::PackageFile;
use crate::ctxt::Ctxt;
use crate::error::Result;
use crate::model::Repo;
use crate::testing::with_repo;
use crate::tilde::Tilde;

const PACKAGE: &str = "[package]\nname = \"tool\"\nversion = \"0.1.0\"\n";

/// Keeps where the files would be installed from.
#[derive(Default)]
struct Collected {
    ignores_case: bool,
    binaries: Vec<(PathBuf, String)>,
    files: Vec<(PathBuf, String)>,
}

impl Packager for Collected {
    fn binary_dir(&self) -> &'static str {
        "usr/bin"
    }

    fn ignores_case(&self) -> bool {
        self.ignores_case
    }

    fn add_binary(&mut self, path: &Path, dest: &RelativePath) -> Result<()> {
        self.binaries.push((path.to_owned(), dest.to_string()));
        Ok(())
    }

    fn add_file(&mut self, _: &PackageFile, path: &Path, dest: &RelativePath) -> Result<()> {
        self.files.push((path.to_owned(), dest.to_string()));
        Ok(())
    }
}

fn collect(
    cx: &Ctxt<'_>,
    repo: &Repo,
    target_dir: impl FnOnce(&Path) -> PathBuf,
) -> Result<(Collected, usize)> {
    let mut packager = Collected::default();

    let (_, missing) = collect_files(&Recorder::new(), &mut packager, cx, repo, false, target_dir)?;

    Ok((packager, missing))
}

fn exe(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

#[test]
fn binaries_of_a_manifest_in_a_subdirectory() {
    let config = "[repo.app]\ncargo_toml = \"rust/Cargo.toml\"\npackage = { binaries = true }\n";
    let built = format!("rust/target/release/{}", exe("tool"));

    let files = [
        ("rust/Cargo.toml", PACKAGE),
        ("rust/src/main.rs", ""),
        (built.as_str(), ""),
    ];

    with_repo(config, &files, |cx, repo| {
        let (packager, missing) = collect(cx, repo, |dir| {
            assert_eq!(dir, cx.to_path("app/rust"));
            dir.join("target")
        })
        .unwrap();

        assert_eq!(missing, 0);
        assert_eq!(
            packager.binaries,
            [(
                cx.to_path("app/rust/target/release").join(exe("tool")),
                format!("usr/bin/{}", exe("tool"))
            )]
        );
    });
}

#[test]
fn binaries_in_another_target_directory() {
    let config = "[repo.app]\npackage = { binaries = true }\n";
    let old = format!("target/release/{}", exe("tool"));
    let built = format!("elsewhere/release/{}", exe("tool"));

    // An older build in the default directory is not what cargo built.
    let files = [
        ("Cargo.toml", PACKAGE),
        ("src/main.rs", ""),
        (old.as_str(), ""),
        (built.as_str(), ""),
    ];

    with_repo(config, &files, |cx, repo| {
        let elsewhere = cx.to_path("app/elsewhere");
        let (packager, missing) = collect(cx, repo, |_| elsewhere.clone()).unwrap();

        assert_eq!(missing, 0);
        assert_eq!(
            packager.binaries,
            [(
                elsewhere.join("release").join(exe("tool")),
                format!("usr/bin/{}", exe("tool"))
            )]
        );

        let (packager, missing) = collect(cx, repo, |_| cx.to_path("app/missing")).unwrap();
        assert_eq!(missing, 1);
        assert!(packager.binaries.is_empty());
    });
}

/// Where `source` is installed with the given `dest`.
fn installed(source: &str, dest: &str) -> Result<Vec<String>> {
    let config = format!("[[repo.app.package.files]]\nsource = \"{source}\"\ndest = \"{dest}\"\n");

    let files = [
        ("Cargo.toml", PACKAGE),
        ("helper.sh", ""),
        ("assets/a.txt", ""),
        ("assets/b.txt", ""),
        ("pages/[id].js", ""),
    ];

    with_repo(&config, &files, |cx, repo| {
        let (packager, _) = collect(cx, repo, |_| unreachable!("no binaries"))?;

        let mut dests = Vec::new();

        for (path, dest) in packager.files {
            assert!(path.is_file(), "{}", path.display());
            dests.push(dest);
        }

        dests.sort();
        Ok(dests)
    })
}

#[test]
fn dest_is_the_path_of_a_single_file() {
    for (dest, expected) in [
        ("usr/share/tool/renamed.sh", "usr/share/tool/renamed.sh"),
        ("usr/share/tool/", "usr/share/tool/helper.sh"),
        ("", "helper.sh"),
        (".", "helper.sh"),
    ] {
        assert_eq!(
            installed("helper.sh", dest).unwrap(),
            [expected],
            "{dest:?}"
        );
    }
}

#[test]
fn dest_is_a_directory_for_a_wildcard() {
    for dest in ["usr/share/tool", "usr/share/tool/"] {
        assert_eq!(
            installed("assets/*", dest).unwrap(),
            ["usr/share/tool/a.txt", "usr/share/tool/b.txt"]
        );

        // Even if only one file matches.
        assert_eq!(
            installed("assets/a*", dest).unwrap(),
            ["usr/share/tool/a.txt"]
        );
        assert_eq!(
            installed("assets/[a].t?t", dest).unwrap(),
            ["usr/share/tool/a.txt"]
        );
    }
}

#[test]
fn escaped_name_is_a_single_file() {
    assert_eq!(
        installed("pages/[[]id].js", "usr/share/tool/id.js").unwrap(),
        ["usr/share/tool/id.js"]
    );

    let error = installed("pages/[id.js", "usr/share/tool/").unwrap_err();
    let error = error.to_string();
    assert!(
        error.starts_with("Invalid pattern `pages/[id.js`"),
        "{error}"
    );
}

#[test]
fn wildcard_has_to_match() {
    let error = installed("assets/*.png", "usr/share/tool/").unwrap_err();

    assert_eq!(
        error.to_string(),
        "No files matched `source = \"assets/*.png\"` in `[[package.files]]`"
    );
}

/// Package `files`, given as `(source, dest)`, together with the binary `tool`,
/// returning the error without the directory of the repo.
fn duplicate(files: &[(&str, &str)], ignores_case: bool) -> Option<String> {
    let mut config = String::from("[repo.app.package]\nbinaries = true\n");

    for (source, dest) in files {
        config.push_str(&format!(
            "[[repo.app.package.files]]\nsource = \"{source}\"\ndest = \"{dest}\"\n"
        ));
    }

    let built = format!("target/release/{}", exe("tool"));

    let files = [
        ("Cargo.toml", PACKAGE),
        ("src/main.rs", ""),
        (built.as_str(), ""),
        ("a.txt", ""),
        ("b.txt", ""),
        ("assets/a.txt", ""),
        ("assets/nested/a.txt", ""),
    ];

    with_repo(&config, &files, |cx, repo| {
        let mut packager = Collected {
            ignores_case,
            ..Collected::default()
        };

        let result = collect_files(&Recorder::new(), &mut packager, cx, repo, false, |dir| {
            dir.join("target")
        });

        let root = format!("{}{}", cx.to_path("app").tilde(), std::path::MAIN_SEPARATOR);
        let error = result.err()?.to_string();
        Some(error.replace(&root, "").replace('\\', "/"))
    })
}

#[test]
fn files_with_the_same_destination_are_refused() {
    let share = "usr/share/tool";

    for (files, dest, first, second) in [
        (
            [("a.txt", share), ("b.txt", share)],
            share,
            "a.txt",
            "b.txt",
        ),
        // A wildcard next to a file it matches.
        (
            [("a.txt", "usr/share/tool/"), ("*.txt", share)],
            "usr/share/tool/a.txt",
            "a.txt",
            "a.txt",
        ),
        // Spelled in another way.
        (
            [
                ("a.txt", "usr//share/./tool"),
                ("b.txt", "./usr/share/tool"),
            ],
            share,
            "a.txt",
            "b.txt",
        ),
        // In different directories.
        (
            [("b.txt", "usr/share/tool/"), ("assets/**/*.txt", share)],
            "usr/share/tool/a.txt",
            "assets/a.txt",
            "assets/nested/a.txt",
        ),
    ] {
        for ignores_case in [false, true] {
            assert_eq!(
                duplicate(&files, ignores_case).unwrap(),
                format!("Multiple files would be packaged as `{dest}`: {first} and {second}")
            );
        }
    }

    let distinct = [("a.txt", "usr/share/tool/"), ("b.txt", "usr/share/tool/")];
    assert_eq!(duplicate(&distinct, true), None);
}

#[test]
fn file_with_the_destination_of_a_binary_is_refused() {
    let dest = format!("usr/bin/{}", exe("tool"));

    assert_eq!(
        duplicate(&[("a.txt", &dest)], false).unwrap(),
        format!(
            "Multiple files would be packaged as `{dest}`: the binary `tool` of `tool` and a.txt"
        )
    );
}

#[test]
fn case_only_matters_where_the_package_is_installed() {
    let files = [("a.txt", "share/Tool"), ("b.txt", "share/tool")];

    assert_eq!(duplicate(&files, false), None);
    assert_eq!(
        duplicate(&files, true).unwrap(),
        "Multiple files would be packaged as `share/tool`: a.txt and b.txt"
    );
}

#[test]
fn file_at_the_path_of_a_directory_is_refused() {
    let error = |dest: &str, file: &str, nested: &str, nested_dest: &str| {
        format!(
            "`{dest}` would be both a file and a directory in the package: {file} is packaged as `{dest}` and {nested} as `{nested_dest}`"
        )
    };

    for (files, expected) in [
        (
            [("a.txt", "share/a"), ("b.txt", "share/a/b")],
            error("share/a", "a.txt", "b.txt", "share/a/b"),
        ),
        // The directory comes first.
        (
            [("b.txt", "share/a/b"), ("a.txt", "share/a")],
            error("share/a", "a.txt", "b.txt", "share/a/b"),
        ),
        // Further down, and spelled in another way.
        (
            [("a.txt", "./share//a"), ("b.txt", "share/a/b/c/")],
            error("share/a", "a.txt", "b.txt", "share/a/b/c/b.txt"),
        ),
        (
            [("b.txt", "share/a/b/c/"), ("a.txt", "share/a")],
            error("share/a", "a.txt", "b.txt", "share/a/b/c/b.txt"),
        ),
    ] {
        for ignores_case in [false, true] {
            assert_eq!(duplicate(&files, ignores_case).unwrap(), expected);
        }
    }

    // Only starts with the same characters.
    let distinct = [("a.txt", "share/a"), ("b.txt", "share/a.d/b")];
    assert_eq!(duplicate(&distinct, true), None);

    let case = [("a.txt", "share/A"), ("b.txt", "share/a/b")];
    assert_eq!(duplicate(&case, false), None);
    assert_eq!(
        duplicate(&case, true).unwrap(),
        error("share/A", "a.txt", "b.txt", "share/a/b")
    );

    let binary = format!("usr/bin/{}", exe("tool"));
    let nested = format!("{binary}/b");
    assert_eq!(
        duplicate(&[("b.txt", &nested)], false).unwrap(),
        error(&binary, "the binary `tool` of `tool`", "b.txt", &nested)
    );
    assert_eq!(
        duplicate(&[("a.txt", "usr/bin")], false).unwrap(),
        error("usr/bin", "a.txt", "the binary `tool` of `tool`", &binary)
    );
}

#[test]
fn files_under_etc_are_configuration() {
    for dest in ["etc/tool.conf", "/etc/tool/a.conf", "./etc//tool.conf"] {
        assert!(is_config(RelativePath::new(dest)), "{dest}");
    }

    for dest in [
        "usr/etc/tool.conf",
        "etcetera/a",
        "usr/bin/tool",
        "etc/../a",
    ] {
        assert!(!is_config(RelativePath::new(dest)), "{dest}");
    }
}

#[test]
fn descriptions_are_folded_into_a_line() {
    for (description, expected) in [
        ("A tool", "A tool"),
        ("\n  A tool\r\n\n\tfor\u{0}things.\n", "A tool for things."),
        ("Grüße\u{85}🦶", "Grüße 🦶"),
        (" \n\t", ""),
        ("", ""),
    ] {
        assert_eq!(single_line(description), expected, "{description:?}");
    }
}

#[test]
fn descriptions_keep_their_lines() {
    for (description, expected) in [
        ("A tool\n\n\tfor things.\n", "A tool\n\n\tfor things.\n"),
        ("A tool\r\nfor things", "A tool\nfor things"),
        ("a\rb\u{7}c\u{85}d", "a b c d"),
    ] {
        assert_eq!(multi_line(description), expected, "{description:?}");
    }
}
