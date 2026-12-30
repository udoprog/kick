//! Support for tests which need a repo on disk.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use terrarium::{FileTimes, Filesystem, Memory, Real};

use crate::config::{self, Distribution, Os};
use crate::ctxt::{Ctxt, Paths};
use crate::env::Env;
use crate::model::{Repo, RepoSource};
use crate::overlay::Overlay;
use crate::system::System;
use crate::templates::Templating;

/// The real filesystem, for tests which share files with something which can't be
/// given another one.
pub(crate) fn real() -> Filesystem {
    Filesystem::from(Real::new())
}

/// A filesystem in memory, with the absolute path of an empty directory in it.
pub(crate) fn memory() -> (Filesystem, PathBuf) {
    let fs = Filesystem::from(Memory::new());
    let dir = PathBuf::from(if cfg!(windows) { r"C:\dir" } else { "/dir" });
    fs.create_dir_all(&dir).unwrap();
    (fs, dir)
}

/// A file in memory with the given contents and modification time.
pub(crate) fn memory_file(contents: &[u8], modified: SystemTime) -> (Filesystem, PathBuf) {
    let (fs, dir) = memory();
    let path = dir.join("file");
    fs.write(&path, contents).unwrap();
    fs.set_times(&path, FileTimes::new().set_modified(modified))
        .unwrap();
    (fs, path)
}

/// Call `f` with a repo in the directory `app` of a temporary root, which is
/// configured through the `Kick.toml` in the root and has the given files.
pub(crate) fn with_repo<T>(
    config: &str,
    files: &[(&str, &str)],
    f: impl FnOnce(&Ctxt<'_>, &Repo) -> T,
) -> T {
    let filesystem = real();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    fs::create_dir(root.join("app")).unwrap();
    fs::write(root.join("Kick.toml"), format!("kick = \"1.0\"\n{config}")).unwrap();

    for (path, content) in files {
        let path = root.join("app").join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    let templating = Templating::new().unwrap();
    let defaults = config::defaults();

    let paths = Paths {
        root,
        current: None,
        config: None,
        cache: None,
        redirect: None,
        home: None,
    };

    let loaded = config::load_all_with(&filesystem, paths, &templating, &defaults, None);
    assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
    assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);

    let repos = [Repo::new(
        [RepoSource::Config("app".into())],
        "app".into(),
        None,
    )];

    let cx = Ctxt {
        fs: &filesystem,
        term: Arc::new(AtomicBool::new(false)),
        system: &System::default(),
        git_credentials: &None,
        os: Os::Linux,
        dist: Distribution::Other,
        paths,
        config: &loaded.config,
        repos: &repos,
        rustc_version: None,
        warnings: Mutex::new(Vec::new()),
        changes: Mutex::new(Vec::new()),
        env: &Env::new(),
        overlay: Overlay::new(&filesystem),
    };

    f(&cx, &repos[0])
}
