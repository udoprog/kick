use std::fs;

use anyhow::{Result, bail};

use super::{move_aside, replace_temporarily, try_version};
use crate::cargo::RustVersion;
use crate::restore::Restore;
use crate::tui;

#[test]
fn temporary_manifest_is_restored() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("Cargo.toml");
    let original = dir.path().join("Cargo.toml.original");
    let lock = dir.path().join("Cargo.lock");
    let lock_original = dir.path().join("Cargo.lock.original");
    fs::write(&path, "original")?;
    fs::write(&lock, "lock")?;

    let mut restore = Restore::default();
    replace_temporarily(&mut restore, &path, &original, b"modified".to_vec())?;
    move_aside(&mut restore, &lock, &lock_original)?;
    assert_eq!(fs::read_to_string(&path)?, "modified");
    assert!(!lock.exists());

    // Cargo generates a new lock file, which is replaced.
    fs::write(&lock, "generated")?;
    restore.restore()?;

    assert_eq!(fs::read_to_string(&path)?, "original");
    assert_eq!(fs::read_to_string(&lock)?, "lock");
    assert!(!original.exists());
    assert!(!lock_original.exists());
    Ok(())
}

#[test]
fn changed_temporary_manifest_is_kept() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("Cargo.toml");
    let original = dir.path().join("Cargo.toml.original");
    fs::write(&path, "original")?;

    let mut restore = Restore::default();
    replace_temporarily(&mut restore, &path, &original, b"modified".to_vec())?;
    fs::write(&path, "edited")?;

    let error = restore.restore().unwrap_err().to_string();
    assert!(error.contains(&path.display().to_string()), "{error}");
    assert!(error.contains(&original.display().to_string()), "{error}");
    assert_eq!(fs::read_to_string(&path)?, "edited");
    assert_eq!(fs::read_to_string(&original)?, "original");

    // A leftover original is never overwritten by another run.
    let mut restore = Restore::default();
    assert!(replace_temporarily(&mut restore, &path, &original, b"modified".to_vec()).is_err());
    assert_eq!(fs::read_to_string(&path)?, "edited");
    assert_eq!(fs::read_to_string(&original)?, "original");
    Ok(())
}

#[test]
fn every_package_is_tried() -> Result<()> {
    let version = RustVersion::new(1, 70);
    let mut tried = Vec::new();

    let (builds, shown) = tui::capture(0, || {
        tui::task("find msrv", || {
            let failed = try_version(version, 3, |index| {
                tried.push(index);
                Ok((index == 1).then(|| "b (exit code 101)".to_owned()))
            })?;

            Ok::<_, anyhow::Error>((failed, try_version(version, 1, |_| Ok(None))?))
        })
    });

    assert_eq!(builds?, (false, true));
    assert_eq!(tried, [0, 1, 2]);
    assert_eq!(
        shown,
        "✗   0.0s  Rust 1.70 · does not build b (exit code 101)\n\
         ✓   0.0s  Rust 1.70 · builds\n\
         ✓   0.0s  find msrv\n"
    );

    let error = try_version(version, 1, |_| bail!("no rustup")).unwrap_err();
    assert_eq!(error.to_string(), "no rustup");
    Ok(())
}
