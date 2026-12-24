use std::fs;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;

use fanfare::testing::Recorder;

use super::{Opts, run_staged, upgrade};
use crate::error::{Context, Error, Message, Result};
use crate::overlay::Overlay;
use crate::testing::{real, with_repo};

struct Files {
    _dir: tempfile::TempDir,
    toml: PathBuf,
    lock: PathBuf,
    member_lock: PathBuf,
}

impl Files {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let toml = dir.path().join("Cargo.toml");
        let lock = dir.path().join("Cargo.lock");
        fs::create_dir(dir.path().join("member")).unwrap();
        let member_lock = dir.path().join("member").join("Cargo.lock");
        fs::write(&toml, "serde = \"1.0.0\"\n").unwrap();
        fs::write(&lock, "serde 1.0.0\n").unwrap();

        Self {
            _dir: dir,
            toml,
            lock,
            member_lock,
        }
    }

    fn paths(&self) -> Vec<PathBuf> {
        vec![
            self.toml.clone(),
            self.lock.clone(),
            self.member_lock.clone(),
        ]
    }

    fn upgrade(&self) -> Result<()> {
        fs::write(&self.toml, "serde = \"1.0.200\"\n")
            .with_context(|| Message::Path(self.toml.clone()))?;
        fs::write(&self.lock, "serde 1.0.200\n")
            .with_context(|| Message::Path(self.lock.clone()))?;
        Ok(())
    }

    fn assert_original(&self) {
        assert_eq!(
            fs::read_to_string(&self.toml).unwrap(),
            "serde = \"1.0.0\"\n"
        );
        assert_eq!(fs::read_to_string(&self.lock).unwrap(), "serde 1.0.0\n");
        assert!(!self.member_lock.exists());
    }
}

#[test]
fn upgrade_is_restored_and_returned() {
    let files = Files::new();
    let overlay = Overlay::new(&real());

    let changed = run_staged(&real(), &overlay, &files.paths(), || {
        files.upgrade()?;
        // A file which did not exist is created.
        fs::write(&files.member_lock, "new\n")
            .with_context(|| Message::Path(files.member_lock.clone()))?;
        Ok(())
    })
    .unwrap();

    files.assert_original();

    let changed = changed
        .into_iter()
        .map(|(i, content)| (i, String::from_utf8(content).unwrap()))
        .collect::<Vec<_>>();

    assert_eq!(
        changed,
        [
            (0, String::from("serde = \"1.0.200\"\n")),
            (1, String::from("serde 1.0.200\n")),
            (2, String::from("new\n")),
        ]
    );

    // The files were read through the overlay, so writes staged from the
    // returned contents are verified against the originals.
    for (i, content) in changed {
        overlay
            .write(&files.paths()[i], content.into_bytes(), 0)
            .unwrap();
    }

    let pending = overlay.pending();
    assert_eq!(pending.len(), 3);
    assert_eq!(
        pending[0].original.as_deref(),
        Some(&b"serde 1.0.0\n"[..]),
        "{}",
        pending[0].path.display()
    );
    assert_eq!(pending[2].original, None);
}

#[test]
fn nothing_changed() {
    let files = Files::new();
    let changed = run_staged(&real(), &Overlay::new(&real()), &files.paths(), || Ok(())).unwrap();
    assert!(changed.is_empty());
    files.assert_original();
}

#[test]
fn restored_on_error() {
    let files = Files::new();

    let result = run_staged(&real(), &Overlay::new(&real()), &files.paths(), || {
        files.upgrade()?;
        Err(Error::new(Message::ReportedStatus {
            status: String::from("exit code 1"),
        }))
    });

    assert!(result.is_err());
    files.assert_original();
}

#[test]
fn restored_on_panic() {
    let files = Files::new();

    let result = catch_unwind(AssertUnwindSafe(|| {
        run_staged(&real(), &Overlay::new(&real()), &files.paths(), || {
            files.upgrade()?;
            panic!("upgrade panicked");
        })
    }));

    assert!(result.is_err());
    files.assert_original();
}

#[test]
fn refused_with_pending_writes() {
    let files = Files::new();
    let overlay = Overlay::new(&real());
    overlay.write(&files.toml, b"staged\n".to_vec(), 0).unwrap();

    let mut ran = false;

    let result = run_staged(&real(), &overlay, &files.paths(), || {
        ran = true;
        Ok(())
    });

    let err = result.unwrap_err();
    let error = err.to_string();
    assert!(error.contains("unsaved changes"), "{error}");
    assert!(
        err.hints().iter().any(|h| h.contains("save")),
        "{:?}",
        err.hints()
    );
    assert!(!ran);
    files.assert_original();
}

#[test]
fn refused_if_changed_since_read() {
    let files = Files::new();
    let overlay = Overlay::new(&real());
    overlay.read(&files.lock).unwrap();
    fs::write(&files.lock, "edited\n").unwrap();

    let mut ran = false;

    let result = run_staged(&real(), &overlay, &files.paths(), || {
        ran = true;
        Ok(())
    });

    assert!(result.is_err());
    assert!(!ran);
    assert_eq!(fs::read_to_string(&files.lock).unwrap(), "edited\n");
}

#[test]
fn upgrades_the_configured_manifest() {
    const ORIGINAL: &str = "[package]\nname = \"tool\"\n\n[dependencies]\nserde = \"1.0.0\"\n";
    const UNRELATED: &str = "[package]\nname = \"unrelated\"\n";

    let config = "[repo.app]\ncargo_toml = \"rust/Cargo.toml\"\n";
    let files = [("Cargo.toml", UNRELATED), ("rust/Cargo.toml", ORIGINAL)];

    with_repo(config, &files, |cx, repo| {
        let upgraded = ORIGINAL.replace("1.0.0", "1.0.200");

        upgrade(
            &Recorder::new(),
            cx,
            &Opts::default(),
            repo,
            |_, command| {
                let dir = command.current_dir.clone().unwrap();
                assert_eq!(dir, cx.to_path("app/rust"));
                fs::write(dir.join("Cargo.toml"), &upgraded).unwrap();
                Ok(())
            },
        )
        .unwrap();

        let path = cx.to_path("app/rust/Cargo.toml");
        assert_eq!(fs::read_to_string(path).unwrap(), ORIGINAL);

        let staged = cx.read_to_string("app/rust/Cargo.toml").unwrap();
        assert_eq!(staged.as_deref(), Some(upgraded.as_str()));
    });
}
