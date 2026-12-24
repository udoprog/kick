use std::path::Path;

use terrarium::Filesystem;

use super::{Fragment, Glob};
use crate::testing::memory;

#[test]
fn test_fragment() {
    let fragment = Fragment::parse("abc*def.*").unwrap();
    assert!(fragment.is_match("abc_xyz_def.exe"));
    assert!(fragment.is_match("abc_xyz_def."));
    assert!(!fragment.is_match("ab_xyz_def.exe"));
    assert!(!fragment.is_match("abcdef"));
    assert!(!fragment.is_match("abc_xyz_def"));

    let fragment = Fragment::parse("*def").unwrap();
    assert!(fragment.is_match("abcdef"));
    assert!(!fragment.is_match("abcdeftrailing"));

    let fragment = Fragment::parse("abc*").unwrap();
    assert!(fragment.is_match("abcdef"));
    assert!(!fragment.is_match("leadingabc"));

    let fragment = Fragment::parse("*def").unwrap();
    assert!(fragment.is_match("abcdef"));
}

#[test]
fn wildcard_goes_on_after_a_mismatch() {
    let core = Fragment::parse("*-core").unwrap();
    assert!(core.is_match("my-core"));
    assert!(core.is_match("my-lib-core"));
    assert!(core.is_match("my-core-core"));
    assert!(core.is_match("-core"));
    assert!(!core.is_match("my-lib-cor"));
    assert!(!core.is_match("my-core-lib"));

    let md = Fragment::parse("*.md").unwrap();
    assert!(md.is_match("a.b.md"));
    assert!(md.is_match("v0.1.md"));
    assert!(!md.is_match("a.md.txt"));

    let several = Fragment::parse("a*b*c").unwrap();
    assert!(several.is_match("abc"));
    assert!(several.is_match("a-b-b-c-c"));
    assert!(several.is_match("aåbäc"));
    assert!(!several.is_match("acb"));

    // Takes too long if every wildcard is tried everywhere.
    let many = Fragment::parse("*a*a*a*a*a*a*a*a*a*a*b").unwrap();
    assert!(!many.is_match(&"a".repeat(200)));
}

#[test]
fn single_characters() {
    let is_match = |pattern: &str, name: &str| Fragment::parse(pattern).unwrap().is_match(name);

    for (pattern, matching, other) in [
        ("lib?", &["lib1", "libå", "lib?"][..], &["lib", "lib10"][..]),
        (
            "lib[0-9]",
            &["lib0", "lib5", "lib9"],
            &["lib", "liba", "lib10", "lib-"],
        ),
        ("lib[!0-9]", &["liba", "lib-"], &["lib", "lib5", "libab"]),
        ("[a-cx-z_]", &["a", "b", "y", "_"], &["d", "-", "w"]),
        ("[à-ö]", &["ä", "ö"], &["a"]),
        // A `-` at the start or end, and a `!` which isn't at the start.
        ("[-a]", &["-", "a"], &["b"]),
        ("[a-]", &["-", "a"], &["b"]),
        ("[a!]", &["a", "!"], &["b"]),
        // A `]` at the start is part of the set.
        ("[]]", &["]"], &["[", ""]),
        ("[]a]", &["]", "a"], &["b", "a]"]),
        ("[!]]", &["a", "["], &["]"]),
        ("[!!]", &["a"], &["!"]),
        // The end of the range is before its start.
        ("[z-a]", &[], &["a", "m", "z", "-"]),
        ("[[]a]", &["[a]"], &["a", "[", "[[]a]"]),
        ("[*][?]", &["*?"], &["ab"]),
        ("a]", &["a]"], &["a"]),
        // Together with a wildcard, which has to try again.
        ("*[0-9]?", &["a1b", "a1b2c", "123"], &["a1", "1bc"]),
        ("*-?.rs", &["a-b-c.rs"], &["a-b-.rs", "a.rs"]),
    ] {
        for name in matching {
            assert!(is_match(pattern, name), "{pattern}: {name}");
        }

        for name in other {
            assert!(!is_match(pattern, name), "{pattern}: {name}");
        }
    }
}

#[test]
fn sets_have_to_be_closed() {
    for pattern in ["[", "[]", "[!", "[!]", "a[b", "a[!b", "[a]["] {
        let error = Fragment::parse(pattern).unwrap_err().to_string();
        let expected = format!("Invalid pattern `{pattern}`:");
        assert!(error.starts_with(&expected), "{error}");
    }

    // A set is part of a single name, and the whole pattern is in the error.
    let (fs, _) = memory();
    let error = Glob::new(&fs, "root", "src/[a/b]")
        .err()
        .unwrap()
        .to_string();
    assert!(error.starts_with("Invalid pattern `src/[a/b]`:"), "{error}");
}

#[test]
fn escaped_names_are_not_wildcards() {
    let (fs, _) = memory();
    let has_wildcard = |pattern: &str| Glob::new(&fs, "root", pattern).unwrap().has_wildcard();

    for pattern in ["a/b", "[[]a]", "a[*]/[?]b"] {
        assert!(!has_wildcard(pattern), "{pattern}");
    }

    for pattern in ["a*", "a/?", "[ab]/c", "[!a]", "**"] {
        assert!(has_wildcard(pattern), "{pattern}");
    }
}

#[test]
fn patterns_in_names_on_disk() {
    let (fs, dir) = memory();
    // Neither the root nor directories which are found are patterns.
    let root = dir.join("[root]");
    write(&fs, &root, &["[a]/x1", "[a]/x2", "[a]/xy", "a/x1"]);

    assert_eq!(
        matches(&fs, &root, "*/x[0-9]"),
        ["[a]/x1", "[a]/x2", "a/x1"]
    );
    assert_eq!(matches(&fs, &root, "**/x1"), ["[a]/x1", "a/x1"]);
    assert_eq!(
        matches(&fs, &root, "[[]a]/x?"),
        ["[a]/x1", "[a]/x2", "[a]/xy"]
    );
    assert_eq!(matches(&fs, &root, "[a]/x1"), ["a/x1"]);
}

fn write(fs: &Filesystem, root: &Path, paths: &[&str]) {
    for path in paths {
        let path = root.join(path);
        fs.create_dir_all(path.parent().unwrap()).unwrap();
        fs.write(path, "").unwrap();
    }
}

fn matches(fs: &Filesystem, root: &Path, pattern: &str) -> Vec<String> {
    Glob::new(fs, root, pattern)
        .unwrap()
        .matcher()
        .map(|path| path.unwrap().into_string())
        .collect()
}

#[test]
fn matches_are_sorted() {
    let (fs, dir) = memory();
    write(
        &fs,
        &dir,
        &[
            "c-core/x",
            "my-lib-core/x",
            "a-core/x",
            "b-core/x",
            "other/x",
        ],
    );

    assert_eq!(
        matches(&fs, &dir, "*-core"),
        ["a-core", "b-core", "c-core", "my-lib-core"]
    );
}

#[test]
fn star_star_enters_directories_after_files() {
    let (fs, dir) = memory();
    write(
        &fs,
        &dir,
        &[
            "docs/a.txt",
            "docs/readme.txt",
            "docs/top.md",
            "docs/b/1.md",
            "docs/b/a.txt",
            "docs/b/c/2.md",
            "docs/b/c/a.txt",
            "docs/b/c/d/3.v1.md",
            "docs/e/4.md",
        ],
    );

    assert_eq!(
        matches(&fs, &dir, "docs/**/*.md"),
        [
            "docs/top.md",
            "docs/b/1.md",
            "docs/e/4.md",
            "docs/b/c/2.md",
            "docs/b/c/d/3.v1.md",
        ]
    );

    assert_eq!(
        matches(&fs, &dir, "docs/b/**"),
        [
            "docs/b",
            "docs/b/1.md",
            "docs/b/a.txt",
            "docs/b/c",
            "docs/b/c/2.md",
            "docs/b/c/a.txt",
            "docs/b/c/d",
            "docs/b/c/d/3.v1.md",
        ]
    );
}

#[test]
fn star_star_only_finds_names_which_exist() {
    let (fs, dir) = memory();
    write(&fs, &dir, &["a/x/file", "b/x", "c/file", "d/y/file"]);

    assert_eq!(
        matches(&fs, &dir, "**/file"),
        ["c/file", "a/x/file", "d/y/file"]
    );
    // `b/x` is a file, which has nothing in it.
    assert_eq!(matches(&fs, &dir, "**/x/file"), ["a/x/file"]);
    assert_eq!(matches(&fs, &dir, "**/x/f*"), ["a/x/file"]);
    assert!(matches(&fs, &dir, "missing/**").is_empty());
    // Without `**` a literal name is up to the caller to look for.
    assert_eq!(matches(&fs, &dir, "missing/file"), ["missing/file"]);
}

#[cfg(unix)]
#[test]
fn star_star_does_not_enter_links() {
    let (fs, dir) = memory();
    write(&fs, &dir, &["docs/a/1.md", "docs/b/2.md"]);
    fs.symlink("..", dir.join("docs/a/parent")).unwrap();
    fs.symlink("..", dir.join("docs/b/parent")).unwrap();
    fs.symlink("a/1.md", dir.join("docs/link.md")).unwrap();

    assert_eq!(
        matches(&fs, &dir, "docs/**/*.md"),
        ["docs/link.md", "docs/a/1.md", "docs/b/2.md"]
    );

    assert_eq!(
        matches(&fs, &dir, "docs/a/**"),
        ["docs/a", "docs/a/1.md", "docs/a/parent"]
    );

    // A link is entered when it is named.
    assert_eq!(
        matches(&fs, &dir, "docs/a/parent/**/*.md"),
        [
            "docs/a/parent/link.md",
            "docs/a/parent/a/1.md",
            "docs/a/parent/b/2.md",
        ]
    );
}

#[cfg(target_os = "linux")]
#[test]
fn names_which_are_not_utf8_are_skipped() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let (fs, dir) = memory();
    write(&fs, &dir, &["a.md"]);
    fs.write(dir.join(OsStr::from_bytes(b"b\xff.md")), "")
        .unwrap();

    assert_eq!(matches(&fs, &dir, "*.md"), ["a.md"]);
    assert_eq!(matches(&fs, &dir, "**/*.md"), ["a.md"]);
}
