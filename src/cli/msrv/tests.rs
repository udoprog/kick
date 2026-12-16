use std::fs;

use fanfare::testing::Outcome;

use super::{move_aside, replace_temporarily, try_version};
use crate::cargo::RustVersion;
use crate::error::{Error, Message};
use crate::restore::Restore;

#[test]
fn temporary_manifest_is_restored() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("Cargo.toml");
    let original = dir.path().join("Cargo.toml.original");
    let lock = dir.path().join("Cargo.lock");
    let lock_original = dir.path().join("Cargo.lock.original");
    fs::write(&path, "original").unwrap();
    fs::write(&lock, "lock").unwrap();

    let mut restore = Restore::default();
    replace_temporarily(&mut restore, &path, &original, b"modified".to_vec()).unwrap();
    move_aside(&mut restore, &lock, &lock_original).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "modified");
    assert!(!lock.exists());

    // Cargo generates a new lock file, which is replaced.
    fs::write(&lock, "generated").unwrap();
    restore.restore().unwrap();

    assert_eq!(fs::read_to_string(&path).unwrap(), "original");
    assert_eq!(fs::read_to_string(&lock).unwrap(), "lock");
    assert!(!original.exists());
    assert!(!lock_original.exists());
}

#[test]
fn changed_temporary_manifest_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("Cargo.toml");
    let original = dir.path().join("Cargo.toml.original");
    fs::write(&path, "original").unwrap();

    let mut restore = Restore::default();
    replace_temporarily(&mut restore, &path, &original, b"modified".to_vec()).unwrap();
    fs::write(&path, "edited").unwrap();

    let error = restore.restore().unwrap_err().to_string();
    assert!(error.contains(&path.display().to_string()), "{error}");
    assert!(error.contains(&original.display().to_string()), "{error}");
    assert_eq!(fs::read_to_string(&path).unwrap(), "edited");
    assert_eq!(fs::read_to_string(&original).unwrap(), "original");

    // A leftover original is never overwritten by another run.
    let mut restore = Restore::default();
    assert!(replace_temporarily(&mut restore, &path, &original, b"modified".to_vec()).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), "edited");
    assert_eq!(fs::read_to_string(&original).unwrap(), "original");
}

#[test]
fn every_package_is_tried() {
    let version = RustVersion::new(1, 70);
    let mut tried = Vec::new();

    let (builds, shown) = fanfare::testing::record(|scope| {
        scope.step("find msrv").run(|step| {
            let failed = try_version(step, version, 3, |_, index| {
                tried.push(index);
                Ok((index == 1).then(|| "b (exit code 101)".to_owned()))
            })?;

            Ok::<_, Error>((failed, try_version(step, version, 1, |_, _| Ok(None))?))
        })
    });

    assert_eq!(builds.unwrap(), (false, true));
    assert_eq!(tried, [0, 1, 2]);

    let task = shown.group("find msrv").task("find msrv");
    assert_eq!(task.outcome(), Outcome::Ok);

    let tries = task.steps();
    let tries = tries
        .iter()
        .map(|step| (step.name(), step.outcome(), step.result()));

    assert_eq!(
        tries.collect::<Vec<_>>(),
        [
            (
                "Rust 1.70",
                Outcome::Failed,
                Some("does not build b (exit code 101)")
            ),
            ("Rust 1.70", Outcome::Ok, Some("builds")),
        ]
    );

    let (error, _) = fanfare::testing::record(|scope| {
        try_version(scope, version, 1, |_, _| {
            Err(Error::new(Message::MsrvRustupRun))
        })
        .unwrap_err()
    });
    assert_eq!(error.to_string(), "Command through `rustup run`");
}
