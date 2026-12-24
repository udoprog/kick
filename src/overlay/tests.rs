use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use terrarium::{Filesystem, Memory};

use super::{Expected, Overlay, PendingWrite, commit, key, write_atomic};

/// A filesystem with the given files in it.
fn with_files(files: &[(&str, &str)]) -> (Memory, Filesystem) {
    let memory = Memory::new();

    for (path, content) in files {
        memory.put(path, content.as_bytes()).unwrap();
    }

    let fs = Filesystem::from(memory.clone());
    (memory, fs)
}

fn read(fs: &Filesystem, path: impl AsRef<Path>) -> Option<String> {
    fs.read_to_string(path).ok()
}

#[cfg(unix)]
fn mode(fs: &Filesystem, path: &str) -> u32 {
    use terrarium::unix::MetadataExt;
    fs.metadata(path).unwrap().mode() & 0o7777
}

/// Everything under `dir`, with the content of what is a file.
fn tree(fs: &Filesystem, dir: &Path) -> BTreeMap<PathBuf, Option<String>> {
    let mut out = BTreeMap::new();

    for entry in fs.read_dir(dir).unwrap() {
        let path = entry.unwrap().path();

        if fs.is_dir(&path) {
            out.extend(tree(fs, &path));
            out.insert(path, None);
        } else {
            let content = read(fs, &path);
            out.insert(path, content);
        }
    }

    out
}

#[test]
fn reads_see_pending_writes() {
    let (_, fs) = with_files(&[("/dir/a.txt", "one\n")]);
    let a = Path::new("/dir/a.txt");
    let new = Path::new("/dir/sub/new.txt");

    let overlay = Overlay::new(&fs);
    assert_eq!(overlay.read_to_string(a).unwrap().as_deref(), Some("one\n"));
    assert!(!overlay.is_file(new));

    overlay.write(a, b"two\n".to_vec(), 0).unwrap();
    overlay.write(new, b"new\n".to_vec(), 1).unwrap();

    assert_eq!(overlay.read_to_string(a).unwrap().as_deref(), Some("two\n"));
    assert_eq!(
        overlay.read_to_string(new).unwrap().as_deref(),
        Some("new\n")
    );
    assert!(overlay.is_file(new));
    // The same file however it is spelled.
    let spelled = Path::new("/dir/sub/../a.txt");
    assert_eq!(
        overlay.read_to_string(spelled).unwrap().as_deref(),
        Some("two\n")
    );

    let pending = overlay.pending_in(Path::new("/dir/sub"));
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].file_name().unwrap(), "new.txt");

    // Nothing is written to disk.
    assert_eq!(read(&fs, a).as_deref(), Some("one\n"));
    assert!(!fs.exists(new));
}

#[test]
fn is_file_looks_at_the_filesystem() {
    let (_, fs) = with_files(&[("/dir/a.txt", "a\n")]);
    let overlay = Overlay::new(&fs);
    assert!(overlay.is_file(Path::new("/dir/a.txt")));
    assert!(overlay.fork().is_file(Path::new("/dir/a.txt")));
    assert!(!overlay.is_file(Path::new("/dir")));
    assert!(!overlay.is_file(Path::new("/dir/b.txt")));
}

#[test]
fn writes_keep_the_first_original() {
    let (_, fs) = with_files(&[("/a.txt", "one\n")]);
    let a = Path::new("/a.txt");

    let overlay = Overlay::new(&fs);
    overlay.read(a).unwrap();
    // A file changed on disk after it was read is not picked up.
    fs.write(a, "changed\n").unwrap();
    overlay.write(a, b"two\n".to_vec(), 0).unwrap();
    overlay.write(a, b"three\n".to_vec(), 3).unwrap();

    let pending = overlay.pending();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].original.as_deref(), Some(&b"one\n"[..]));
    assert_eq!(pending[0].content, b"three\n");
    assert_eq!(
        pending[0].changes.iter().copied().collect::<Vec<_>>(),
        [0, 3]
    );

    assert_eq!(
        overlay.expected(),
        [Expected {
            path: key(&fs, a),
            original: Some(b"one\n".to_vec()),
        }]
    );
}

#[test]
fn expected_content_is_read() {
    let (_, fs) = with_files(&[("/a.txt", "on disk\n")]);
    let a = Path::new("/a.txt");

    let overlay = Overlay::new(&fs);

    overlay.expect(Expected {
        path: a.to_owned(),
        original: Some(b"staged\n".to_vec()),
    });

    assert_eq!(
        overlay.read_to_string(a).unwrap().as_deref(),
        Some("staged\n")
    );

    overlay.write(a, b"new\n".to_vec(), 0).unwrap();

    // The file changed since the write was staged.
    let result = commit(&fs, &overlay.pending(), false);
    assert_eq!(result.written.len(), 0);
    assert_eq!(result.conflicts.len(), 1);
    assert_eq!(read(&fs, a).as_deref(), Some("on disk\n"));
}

#[test]
fn commit_saves_every_file() {
    let (_, fs) = with_files(&[("/dir/a.txt", "one\n")]);
    let a = Path::new("/dir/a.txt");
    let new = Path::new("/dir/x/y/new.txt");

    let overlay = Overlay::new(&fs);
    overlay.write(a, b"two\n".to_vec(), 0).unwrap();
    overlay.write(new, b"new\n".to_vec(), 1).unwrap();

    let result = commit(&fs, &overlay.pending(), false);
    assert!(result.is_complete());
    assert_eq!(result.written.len(), 2);
    assert_eq!(read(&fs, a).as_deref(), Some("two\n"));
    assert_eq!(read(&fs, new).as_deref(), Some("new\n"));

    for path in &result.written {
        overlay.saved(path);
    }

    assert!(overlay.pending().is_empty());
    assert_eq!(overlay.read_to_string(a).unwrap().as_deref(), Some("two\n"));
}

#[test]
fn commit_refuses_all_on_conflict() {
    let (_, fs) = with_files(&[("/a.txt", "a\n"), ("/b.txt", "b\n")]);
    let a = Path::new("/a.txt");
    let b = Path::new("/b.txt");
    let c = Path::new("/c.txt");

    let overlay = Overlay::new(&fs);
    overlay.write(a, b"a2\n".to_vec(), 0).unwrap();
    overlay.write(b, b"b2\n".to_vec(), 1).unwrap();
    overlay.write(c, b"c2\n".to_vec(), 2).unwrap();

    fs.write(b, "modified\n").unwrap();
    fs.write(c, "created\n").unwrap();

    let result = commit(&fs, &overlay.pending(), false);
    assert!(!result.is_complete());
    assert!(result.written.is_empty());

    let conflicts = result
        .conflicts
        .iter()
        .map(|c| c.reason)
        .collect::<Vec<_>>();

    assert_eq!(
        conflicts,
        [
            "was modified after changes to it were staged",
            "was created after changes to it were staged"
        ]
    );

    assert_eq!(read(&fs, a).as_deref(), Some("a\n"));
    assert_eq!(read(&fs, b).as_deref(), Some("modified\n"));
    assert_eq!(read(&fs, c).as_deref(), Some("created\n"));

    // A removed file is a conflict too.
    fs.remove_file(a).unwrap();
    let result = commit(&fs, &overlay.pending()[..1], false);
    assert_eq!(
        result.conflicts[0].reason,
        "was removed after changes to it were staged"
    );
}

#[test]
fn commit_partial_saves_what_it_can() {
    let (_, fs) = with_files(&[("/a.txt", "a\n"), ("/b.txt", "b\n")]);
    let a = Path::new("/a.txt");
    let b = Path::new("/b.txt");

    let overlay = Overlay::new(&fs);
    overlay.write(a, b"a2\n".to_vec(), 0).unwrap();
    overlay.write(b, b"b2\n".to_vec(), 1).unwrap();
    fs.write(b, "modified\n").unwrap();

    let result = commit(&fs, &overlay.pending(), true);
    assert_eq!(result.conflicts.len(), 1);
    assert_eq!(result.written, [key(&fs, a)]);
    assert_eq!(read(&fs, a).as_deref(), Some("a2\n"));
    assert_eq!(read(&fs, b).as_deref(), Some("modified\n"));
}

/// Files which are replaced and created, in directories which are there and
/// which are not. The one in `a` is saved first, so what comes after it can
/// fail once there is something to remove again.
fn mixed_writes() -> (Memory, Filesystem, Vec<PendingWrite>) {
    let (memory, fs) = with_files(&[("/dir/b.txt", "b\n"), ("/dir/c.txt", "c\n")]);
    let overlay = Overlay::new(&fs);

    let writes = [
        "/dir/a/new.txt",
        "/dir/b.txt",
        "/dir/c.txt",
        "/dir/d/e/new.txt",
    ];

    for (index, path) in writes.into_iter().enumerate() {
        overlay
            .write(Path::new(path), b"saved\n".to_vec(), index)
            .unwrap();
    }

    let pending = overlay.pending();
    // Writes are ordered by path.
    assert!(pending.is_sorted_by_key(|w| &w.path));
    assert_eq!(pending.len(), writes.len());
    (memory, fs, pending)
}

/// Whatever fails while saving, everything is as it was before.
#[test]
fn commit_rolls_back_on_failure() {
    let mut failures = 0;

    for after in 0.. {
        let (memory, fs, pending) = mixed_writes();
        let before = tree(&fs, Path::new("/dir"));

        let _ = memory.fail(after, 1);
        let result = commit(&fs, &pending, false);
        let failed = memory.fail(0, 0);

        assert!(result.conflicts.is_empty(), "{after}");
        assert!(result.rollback_errors.is_empty(), "{after}: {result:?}");

        if !failed {
            assert!(result.is_complete());
            assert_eq!(result.written.len(), pending.len());
            break;
        }

        assert_eq!(result.errors.len(), 1, "{after}");
        assert!(result.written.is_empty(), "{after}: {result:?}");
        assert_eq!(tree(&fs, Path::new("/dir")), before, "{after}");
        failures += 1;
    }

    // Creating a file, writing to it and moving it for each of the writes, and
    // creating three directories.
    assert!(failures >= 4 * 3 + 3, "{failures}");
}

/// Only the file which fails is not saved.
#[test]
fn commit_partial_continues_after_failure() {
    for after in 0.. {
        let (memory, fs, pending) = mixed_writes();
        let _ = memory.fail(after, 1);
        let result = commit(&fs, &pending, true);

        if !memory.fail(0, 0) {
            assert!(result.is_complete());
            break;
        }

        let [(failed, _)] = &result.errors[..] else {
            panic!("{after}: {result:?}");
        };

        assert_eq!(result.written.len(), pending.len() - 1, "{after}");

        for w in &pending {
            let saved = w.display != *failed;
            assert_eq!(result.written.contains(&w.path), saved, "{after}");

            let expected = if saved {
                Some(w.content.clone())
            } else {
                w.original.clone()
            };

            assert_eq!(fs.read(&w.path).ok(), expected, "{after}");
        }

        // Neither temporary files nor directories are left behind.
        let files = tree(&fs, Path::new("/dir"));
        assert!(
            files
                .keys()
                .all(|path| pending.iter().any(|w| w.display.starts_with(path))),
            "{after}: {files:?}"
        );
        assert_eq!(
            fs.exists("/dir/d"),
            !failed.starts_with("/dir/d"),
            "{after}"
        );
    }
}

/// A file which can't be restored is reported, since it is left as saved.
#[test]
fn commit_reports_what_is_not_rolled_back() {
    let mut reported = 0;

    for after in 0.. {
        let (memory, fs, pending) = mixed_writes();
        let _ = memory.fail(after, usize::MAX);
        let result = commit(&fs, &pending, false);

        if !memory.fail(0, 0) {
            assert!(result.is_complete());
            break;
        }

        assert_eq!(result.errors.len(), 1, "{after}");
        assert!(result.written.is_empty(), "{after}");

        let mut not_restored = result
            .rollback_errors
            .iter()
            .map(|(path, _)| path.clone())
            .collect::<Vec<_>>();
        not_restored.sort();

        let changed = pending
            .iter()
            .filter(|w| fs.read(&w.path).ok() != w.original)
            .map(|w| w.display.clone())
            .collect::<Vec<_>>();

        assert_eq!(not_restored, changed, "{after}");
        reported = reported.max(changed.len());
    }

    // All of them but the last one, which is the one that failed.
    assert_eq!(reported, 3);
}

#[test]
fn write_atomic_keeps_the_old_file_on_failure() {
    for after in 0.. {
        let (memory, fs) = with_files(&[("/dir/a.txt", "old\n")]);
        let _ = memory.fail(after, 1);
        let result = write_atomic(&fs, Path::new("/dir/a.txt"), b"new\n");
        let failed = memory.fail(0, 0);

        assert_eq!(result.is_err(), failed, "{after}");
        assert_eq!(fs.read_dir("/dir").unwrap().count(), 1, "{after}");

        let expected = if failed { "old\n" } else { "new\n" };
        assert_eq!(read(&fs, "/dir/a.txt").as_deref(), Some(expected));

        if !failed {
            break;
        }
    }
}

#[cfg(unix)]
#[test]
fn write_atomic_keeps_permissions_and_links() {
    use terrarium::Permissions;
    use terrarium::unix::PermissionsExt;

    let (_, fs) = with_files(&[("/dir/target.txt", "old\n")]);
    fs.symlink("/dir/target.txt", "/link.txt").unwrap();

    // The last of them has bits which the umask takes away from a new file.
    for expected in [0o640, 0o600, 0o755, 0o666] {
        fs.set_permissions("/dir/target.txt", Permissions::from_mode(expected))
            .unwrap();

        write_atomic(&fs, Path::new("/link.txt"), b"new\n").unwrap();

        assert!(fs.is_symlink("/link.txt"));
        assert_eq!(read(&fs, "/dir/target.txt").as_deref(), Some("new\n"));
        assert_eq!(mode(&fs, "/dir/target.txt"), expected);
        assert_eq!(fs.read_dir("/dir").unwrap().count(), 1);
    }
}

/// A new file has the permissions which the umask gives any other file.
#[cfg(unix)]
#[test]
fn write_atomic_creates_with_the_umask() {
    let (_, fs) = with_files(&[("/other.txt", "")]);
    write_atomic(&fs, Path::new("/new.txt"), b"new\n").unwrap();
    assert_eq!(mode(&fs, "/new.txt"), mode(&fs, "/other.txt"));
    assert_eq!(mode(&fs, "/new.txt"), 0o644);
}

/// Keys are saved with staged changes and compared by later runs.
#[cfg(unix)]
#[test]
fn key_is_absolute_and_lexical() {
    let (_, fs) = with_files(&[("/work/dir/a.txt", "")]);
    fs.symlink("/work/dir", "/work/link").unwrap();
    fs.set_current_dir("/work").unwrap();

    let cases = [
        ("a.txt", "/work/a.txt"),
        ("./dir/./a.txt", "/work/dir/a.txt"),
        ("../a.txt", "/a.txt"),
        ("dir/", "/work/dir"),
        (".", "/work"),
        // Links are not followed, even though this isn't the same file.
        ("link/a.txt", "/work/link/a.txt"),
        ("link/../a.txt", "/work/a.txt"),
        ("/x/../y//z/", "/y/z"),
        ("", ""),
    ];

    for (path, expected) in cases {
        assert_eq!(key(&fs, Path::new(path)), Path::new(expected), "{path:?}");
    }
}

#[test]
fn key_uses_the_directory_of_the_process() {
    let fs = crate::testing::real();
    let current = std::env::current_dir().unwrap();
    assert_eq!(key(&fs, Path::new("a/../b")), current.join("b"));
    assert_eq!(key(&fs, &current.join("b")), current.join("b"));
}

#[test]
fn fork_is_only_seen_once_merged() {
    let (_, fs) = with_files(&[("/dir/a.txt", "a\n")]);
    let dir = key(&fs, Path::new("/dir"));
    let a = dir.join("a.txt");
    let b = dir.join("b.txt");

    let overlay = Overlay::new(&fs);
    overlay.write(&a, b"one\n".to_vec(), 0).unwrap();

    let fork = overlay.fork();
    assert!(fork.is_pending(&a));
    assert_eq!(fork.pending_in(&dir), std::slice::from_ref(&a));
    assert_eq!(fork.read(&a).unwrap().as_deref(), Some(&b"one\n"[..]));

    fork.write(&a, b"two\n".to_vec(), 0).unwrap();
    fork.write(&b, b"new\n".to_vec(), 1).unwrap();
    assert_eq!(fork.pending_in(&dir), [a.clone(), b.clone()]);
    assert_eq!(overlay.read(&a).unwrap().as_deref(), Some(&b"one\n"[..]));
    assert!(!overlay.is_file(&b));

    overlay.merge(fork, 1).unwrap();

    let pending = overlay.pending();
    let [a, b] = pending.as_slice() else {
        panic!("{pending:?}");
    };

    assert_eq!(a.original.as_deref(), Some(&b"a\n"[..]));
    assert_eq!(a.content, b"two\n");
    assert_eq!(a.changes.iter().copied().collect::<Vec<_>>(), [0, 1]);
    assert_eq!(b.original, None);
    assert_eq!(b.content, b"new\n");
    assert_eq!(b.changes.iter().copied().collect::<Vec<_>>(), [2]);
}

#[test]
fn merging_a_fork_never_undoes_a_write() {
    let (_, fs) = with_files(&[("/a.txt", "a\n")]);
    let a = PathBuf::from("/a.txt");
    let b = PathBuf::from("/b.txt");

    let overlay = Overlay::new(&fs);
    let first = overlay.fork();
    let second = overlay.fork();
    let same = overlay.fork();

    first.write(&a, b"first\n".to_vec(), 0).unwrap();
    second.write(&a, b"second\n".to_vec(), 0).unwrap();
    second.write(&b, b"second\n".to_vec(), 0).unwrap();
    same.write(&a, b"first\n".to_vec(), 0).unwrap();

    overlay.merge(first, 0).unwrap();
    assert_eq!(
        overlay.merge(second, 1).unwrap_err(),
        std::slice::from_ref(&a)
    );
    overlay.merge(same, 1).unwrap();

    let pending = overlay.pending();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].content, b"first\n");
}
