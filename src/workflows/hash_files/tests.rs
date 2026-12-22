use super::*;

/// The files which are matched by the given patterns, in order.
fn matched<'a>(args: &[&str], files: &[&'a str]) -> Vec<&'a str> {
    let args = args.iter().map(|&arg| arg.to_owned()).collect::<Vec<_>>();
    let patterns = Patterns::parse(&["/repo", "/mnt/c/repo"], &args).unwrap();

    let is_match = |file: &&str| {
        let names = file.split('/').map(str::to_owned).collect::<Vec<_>>();
        let is_match = patterns.is_match(&names);

        // Nothing which is matched is in a directory which isn't looked in.
        for n in 0..names.len() {
            assert!(!is_match || patterns.is_match_in(&names[..n]), "{file}");
        }

        is_match
    };

    files.iter().copied().filter(is_match).collect()
}

#[test]
fn patterns_match_files() {
    let files = [
        ".cargo/config.toml",
        "Cargo.lock",
        "a/Cargo.lock",
        "a/b/Cargo.lock",
        "a/b/[x].rs",
        "a/b/x.rs",
        "a/y.rs",
    ];

    for (args, expected) in [
        (&["Cargo.lock"][..], &["Cargo.lock"][..]),
        (&["./Cargo.lock"], &["Cargo.lock"]),
        (&["/Cargo.lock"], &["Cargo.lock"]),
        (&["/repo/Cargo.lock"], &["Cargo.lock"]),
        (&["/mnt/c/repo/a/*.rs"], &["a/y.rs"]),
        (&["/repository/Cargo.lock"], &[]),
        (
            &["**/Cargo.lock"],
            &["Cargo.lock", "a/Cargo.lock", "a/b/Cargo.lock"],
        ),
        (
            &["**/Cargo.lock", "!a/b/**"],
            &["Cargo.lock", "a/Cargo.lock"],
        ),
        (
            &["**/Cargo.lock\n# comment\n\n  !a/**\n", "a/b/Cargo.lock"],
            &["Cargo.lock", "a/b/Cargo.lock"],
        ),
        (&["!Cargo.lock"], &[]),
        (&["!!Cargo.lock"], &["Cargo.lock"]),
        // What is in a directory which matches also does.
        (&["a/b"], &["a/b/Cargo.lock", "a/b/[x].rs", "a/b/x.rs"]),
        (&["a/*/"], &["a/b/Cargo.lock", "a/b/[x].rs", "a/b/x.rs"]),
        (&["Cargo.lock/"], &[]),
        (&["*.toml"], &[]),
        (&["**/*.toml"], &[".cargo/config.toml"]),
        (&["*/config.*"], &[".cargo/config.toml"]),
        (&["a/?.rs", "a/**/?.rs"], &["a/b/x.rs", "a/y.rs"]),
        (&["a/[!x].rs"], &["a/y.rs"]),
        (&["a/**/[x-z].rs"], &["a/b/x.rs", "a/y.rs"]),
        (&["a/b/[[]x].rs"], &["a/b/[x].rs"]),
        (&["cargo.lock"], &[]),
        (&["*"], &files),
        (&["."], &files),
    ] {
        assert_eq!(matched(args, &files), expected, "{args:?}");
    }
}

#[test]
fn bad_patterns_are_errors() {
    for (args, expected) in [
        (
            &["a/../b"][..],
            "Expected `a/../b` in `hashFiles` to have no `.` or `..`",
        ),
        (
            &["--other", "a"],
            "Unsupported option `--other` in `hashFiles`",
        ),
    ] {
        let args = args.iter().map(|&arg| arg.to_owned()).collect::<Vec<_>>();
        let error = Patterns::parse(&[], &args).err().unwrap();
        assert_eq!(error.display_chain().to_string(), expected);
    }
}

#[test]
fn search_starts_where_there_are_no_wildcards() {
    for (args, expected) in [
        (&["b/*.rs", "a", "b/*.toml"][..], &["b", "a"][..]),
        (&["a/b/c", "a/*", "!d/*"], &["a"]),
        (&["a/b", "**/c"], &[""]),
        (&["ab/*", "a/*"], &["ab", "a"]),
    ] {
        let args = args.iter().map(|&arg| arg.to_owned()).collect::<Vec<_>>();
        let starts = Patterns::parse(&[], &args).unwrap().starts();
        let starts = starts.iter().map(|names| names.join("/"));
        assert_eq!(starts.collect::<Vec<_>>(), expected, "{args:?}");
    }
}

#[test]
fn hash_is_of_the_hash_of_each_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("a/b")).unwrap();
    fs::write(root.join("a/b/x"), "1").unwrap();
    fs::write(root.join("a/y"), "2").unwrap();

    let hash = |args: &[&str]| {
        let args = args.iter().map(|&arg| arg.to_owned()).collect::<Vec<_>>();
        hash_files(root, None, &args).unwrap()
    };

    let expected = |contents: &[&str]| {
        let mut hash = Sha256::new();

        for contents in contents {
            hash.update(Sha256::digest(contents));
        }

        let hash = hash.finalize();
        hash.iter().map(|b| format!("{b:02x}")).collect::<String>()
    };

    assert_eq!(hash(&["**"]), expected(&["1", "2"]));
    assert_eq!(hash(&["a/y", "a/b/x"]), expected(&["2", "1"]));
    assert_eq!(hash(&["a/y"]), expected(&["2"]));
    assert_eq!(hash(&["a/y/z", "none", "none/*"]), "");
    assert_eq!(hash(&[]), "");

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("..", root.join("a/b/up")).unwrap();
        std::os::unix::fs::symlink("a", root.join("link")).unwrap();
        assert_eq!(hash(&["**"]), expected(&["1", "2"]));
        assert_eq!(hash(&["link/y", "a/y"]), expected(&["2", "2"]));

        let follow = hash(&["--follow-symbolic-links", "**"]);
        assert_eq!(follow, expected(&["1", "2", "1", "2"]));
    }
}
