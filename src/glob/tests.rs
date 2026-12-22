use std::fs;
use std::path::Path;

use super::{Fragment, Glob};

#[test]
fn test_fragment() {
    let fragment = Fragment::parse("abc*def.*");
    assert!(fragment.is_match("abc_xyz_def.exe"));
    assert!(fragment.is_match("abc_xyz_def."));
    assert!(!fragment.is_match("ab_xyz_def.exe"));
    assert!(!fragment.is_match("abcdef"));
    assert!(!fragment.is_match("abc_xyz_def"));

    let fragment = Fragment::parse("*def");
    assert!(fragment.is_match("abcdef"));
    assert!(!fragment.is_match("abcdeftrailing"));

    let fragment = Fragment::parse("abc*");
    assert!(fragment.is_match("abcdef"));
    assert!(!fragment.is_match("leadingabc"));

    let fragment = Fragment::parse("*def");
    assert!(fragment.is_match("abcdef"));
}

#[test]
fn wildcard_goes_on_after_a_mismatch() {
    let core = Fragment::parse("*-core");
    assert!(core.is_match("my-core"));
    assert!(core.is_match("my-lib-core"));
    assert!(core.is_match("my-core-core"));
    assert!(core.is_match("-core"));
    assert!(!core.is_match("my-lib-cor"));
    assert!(!core.is_match("my-core-lib"));

    let md = Fragment::parse("*.md");
    assert!(md.is_match("a.b.md"));
    assert!(md.is_match("v0.1.md"));
    assert!(!md.is_match("a.md.txt"));

    let several = Fragment::parse("a*b*c");
    assert!(several.is_match("abc"));
    assert!(several.is_match("a-b-b-c-c"));
    assert!(several.is_match("aåbäc"));
    assert!(!several.is_match("acb"));

    // Takes too long if every wildcard is tried everywhere.
    let many = Fragment::parse("*a*a*a*a*a*a*a*a*a*a*b");
    assert!(!many.is_match(&"a".repeat(200)));
}

fn write(root: &Path, paths: &[&str]) {
    for path in paths {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "").unwrap();
    }
}

fn matches(root: &Path, pattern: &str) -> Vec<String> {
    Glob::new(root, pattern)
        .matcher()
        .map(|path| path.unwrap().into_string())
        .collect()
}

#[test]
fn matches_are_sorted() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        &[
            "c-core/x",
            "my-lib-core/x",
            "a-core/x",
            "b-core/x",
            "other/x",
        ],
    );

    assert_eq!(
        matches(dir.path(), "*-core"),
        ["a-core", "b-core", "c-core", "my-lib-core"]
    );
}

#[test]
fn star_star_enters_directories_after_files() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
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
        matches(dir.path(), "docs/**/*.md"),
        [
            "docs/top.md",
            "docs/b/1.md",
            "docs/e/4.md",
            "docs/b/c/2.md",
            "docs/b/c/d/3.v1.md",
        ]
    );

    assert_eq!(
        matches(dir.path(), "docs/b/**"),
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
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), &["a/x/file", "b/x", "c/file", "d/y/file"]);

    assert_eq!(
        matches(dir.path(), "**/file"),
        ["c/file", "a/x/file", "d/y/file"]
    );
    // `b/x` is a file, which has nothing in it.
    assert_eq!(matches(dir.path(), "**/x/file"), ["a/x/file"]);
    assert_eq!(matches(dir.path(), "**/x/f*"), ["a/x/file"]);
    assert!(matches(dir.path(), "missing/**").is_empty());
    // Without `**` a literal name is up to the caller to look for.
    assert_eq!(matches(dir.path(), "missing/file"), ["missing/file"]);
}

#[cfg(unix)]
#[test]
fn star_star_does_not_enter_links() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), &["docs/a/1.md", "docs/b/2.md"]);
    symlink("..", dir.path().join("docs/a/parent")).unwrap();
    symlink("..", dir.path().join("docs/b/parent")).unwrap();
    symlink("a/1.md", dir.path().join("docs/link.md")).unwrap();

    assert_eq!(
        matches(dir.path(), "docs/**/*.md"),
        ["docs/link.md", "docs/a/1.md", "docs/b/2.md"]
    );

    assert_eq!(
        matches(dir.path(), "docs/a/**"),
        ["docs/a", "docs/a/1.md", "docs/a/parent"]
    );

    // A link is entered when it is named.
    assert_eq!(
        matches(dir.path(), "docs/a/parent/**/*.md"),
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

    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), &["a.md"]);
    fs::write(dir.path().join(OsStr::from_bytes(b"b\xff.md")), "").unwrap();

    assert_eq!(matches(dir.path(), "*.md"), ["a.md"]);
    assert_eq!(matches(dir.path(), "**/*.md"), ["a.md"]);
}
