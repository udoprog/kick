use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use crate::error::Result;
use clap::Parser;
use fanfare::Scope;
use fanfare::testing::{DescribedNode, Outcome, Recorder};
use relative_path::RelativePath;
use termcolor::NoColor;

use crate::changes::Change;
use crate::cli::WithRepos;
use crate::config::{self, Distribution, Os};
use crate::ctxt::{Ctxt, Paths};
use crate::env::Env;
use crate::global::Global;
use crate::model::Repo;
use crate::overlay::Overlay;
use crate::repo_sets::RepoSets;
use crate::system::{Git, System};
use crate::templates::Templating;
use crate::terminal;
use crate::testing::real;
use crate::worktree::tests::git;

const LIB_RS: &str = "\
//! A crate.
//!
//! ```toml
//! proj = \"0.1.0\"
//! ```

pub fn hello() {}
";

const README: &str = "\
# proj

A crate.

```toml
proj = \"0.1.0\"
```
";

/// A project registered in a global configuration in a scratch directory.
struct Project {
    dir: tempfile::TempDir,
    home: PathBuf,
    global: Global,
    /// The current directory relative to `home`, if it is inside of it.
    current: Option<&'static str>,
}

impl Project {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let proj = home.join("proj");
        fs::create_dir_all(proj.join("src")).unwrap();

        let path = dir.path().join("config/kick/Kick.toml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();

        fs::write(
            &path,
            "[repo.\"~/proj\"]\nurl = \"https://github.com/example/proj\"\n",
        )
        .unwrap();

        fs::write(
            proj.join("Kick.toml"),
            "disabled = [\"ci\"]\n\
             \n\
             [[version]]\n\
             paths = [\"src/lib.rs\"]\n\
             pattern = 'proj = \"(?P<version>[0-9]+\\.[0-9]+\\.[0-9]+)\"'\n",
        )
        .unwrap();

        fs::write(
            proj.join("Cargo.toml"),
            "[package]\n\
             name = \"proj\"\n\
             version = \"0.1.0\"\n\
             edition = \"2024\"\n",
        )
        .unwrap();

        fs::write(proj.join("src/lib.rs"), LIB_RS).unwrap();
        fs::write(proj.join("README.md"), README).unwrap();

        let global = Global::new(&real(), &path, &home, true);
        Self {
            dir,
            home,
            global,
            current: None,
        }
    }

    /// Register the repo `name`, a workspace with the given crates which
    /// inherit the version 0.3.0.
    fn add_workspace(&self, name: &str, crates: &[&str]) {
        let path = self.dir.path().join("config/kick/Kick.toml");
        let mut config = fs::read_to_string(&path).unwrap();
        config.push_str(&format!(
            "[repo.\"~/{name}\"]\nurl = \"https://github.com/example/{name}\"\n"
        ));
        fs::write(&path, config).unwrap();

        let root = self.home.join(name);
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            format!(
                "[workspace]\nmembers = {crates:?}\n\n[workspace.package]\nversion = \"0.3.0\"\n"
            ),
        )
        .unwrap();

        for name in crates {
            fs::create_dir_all(root.join(name)).unwrap();
            fs::write(
                root.join(name).join("Cargo.toml"),
                format!("[package]\nname = \"{name}\"\nversion.workspace = true\n"),
            )
            .unwrap();
        }
    }

    fn path(&self, path: &str) -> PathBuf {
        self.home.join("proj").join(path)
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.path(path)).unwrap()
    }

    /// Run with a context for the project.
    fn with_cx<T, E: std::fmt::Debug>(
        &self,
        f: impl FnOnce(&mut WithRepos<'_>) -> std::result::Result<T, E>,
    ) -> (T, Ctxt<'_>) {
        self.with_cx_in(None, f)
    }

    /// The directory of the worktree `wt` of the project.
    fn worktree(&self) -> PathBuf {
        self.home.join("wt")
    }

    /// Copy the project into the worktree `wt`, as a git worktree of it would
    /// be.
    fn add_worktree(&self) {
        let wt = self.worktree();
        fs::create_dir_all(wt.join("src")).unwrap();

        for path in ["Kick.toml", "Cargo.toml", "src/lib.rs", "README.md"] {
            fs::copy(self.path(path), wt.join(path)).unwrap();
        }
    }

    /// The staged changes of the project, for its worktree `wt` if
    /// `worktree` is set.
    fn changes_file(&self, worktree: bool) -> super::ChangesFile {
        let worktree = worktree.then(|| self.worktree());

        super::ChangesFile {
            fs: real(),
            path: self.dir.path().join("changes.gz"),
            legacy: None,
            target: super::Target::new(&real(), &self.home, worktree.as_deref()),
        }
    }

    /// Run with a context for the project, with the project redirected to
    /// its worktree `wt` if `worktree` is set.
    fn with_cx_in<T, E: std::fmt::Debug>(
        &self,
        worktree: Option<&'static str>,
        f: impl FnOnce(&mut WithRepos<'_>) -> std::result::Result<T, E>,
    ) -> (T, Ctxt<'_>) {
        // Leaked so the context can outlive this function in tests.
        let templating = Box::leak(Box::new(Templating::new().unwrap()));
        let defaults = Box::leak(Box::new(config::defaults()));
        let root: &Path = Box::leak(self.home.clone().into_boxed_path());
        let global = Box::leak(Box::new(self.global.clone()));
        let fs = Box::leak(Box::new(real()));

        let paths = Paths {
            root,
            current: self.current.map(RelativePath::new),
            config: None,
            cache: None,
            redirect: worktree.map(|worktree| crate::ctxt::Redirect {
                repo: RelativePath::new("proj"),
                worktree: RelativePath::new(worktree),
            }),
            home: None,
        };

        let loaded = config::load_all_with(fs, paths, templating, defaults, Some(global));
        assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        let config = Box::leak(Box::new(loaded.config));

        let repos: &[Repo] = Box::leak(
            crate::cli::collect_repos(&fanfare::testing::Recorder::new(), fs, config, root, None)
                .unwrap()
                .0
                .into_boxed_slice(),
        );

        let sets = Box::leak(Box::new(
            RepoSets::new(&terrarium::Memory::new().into(), "/sets", "/tmp-sets").unwrap(),
        ));

        let mut system = System::default();

        let mut dirs = fs::read_dir(&self.home).unwrap();

        if dirs.any(|dir| dir.unwrap().path().join(".git").exists()) {
            system.git.push(Git::new("git".into()));
        }

        let cx = Ctxt {
            fs,
            term: Arc::new(AtomicBool::new(false)),
            system: Box::leak(Box::new(system)),
            git_credentials: &None,
            os: Os::Linux,
            dist: Distribution::Other,
            paths,
            config,
            repos,
            rustc_version: None,
            warnings: Mutex::new(Vec::new()),
            changes: Mutex::new(Vec::new()),
            env: Box::leak(Box::new(Env::new())),
            overlay: Overlay::new(fs),
        };

        let mut with_repos = WithRepos::new(&Recorder::new(), cx, sets, 1);
        let output = f(&mut with_repos).unwrap();
        (output, with_repos.into_cx())
    }
}

fn version(args: &[&str]) -> crate::cli::version::Opts {
    crate::cli::version::Opts::parse_from(["version"].iter().chain(args))
}

fn apply(cx: &Ctxt<'_>, save: bool, partial: bool) -> (String, usize) {
    apply_in(&Recorder::new(), cx, save, partial)
}

fn apply_in(scope: &Scope, cx: &Ctxt<'_>, save: bool, partial: bool) -> (String, usize) {
    let mut o = NoColor::new(Vec::new());
    let failed = super::apply_changes(scope, &mut o, cx, save, partial).unwrap();
    (String::from_utf8(o.into_inner()).unwrap(), failed)
}

#[test]
fn version_is_checked_with_its_changes() {
    let project = Project::new();

    let ((), cx) = project.with_cx(|r| crate::cli::version::entry(r, &version(&["--minor"])));

    let pending = cx
        .overlay
        .pending()
        .into_iter()
        .filter(|w| !w.is_unchanged())
        .map(|w| {
            let path = w.path.strip_prefix(project.path("")).unwrap().to_owned();
            (path, String::from_utf8(w.content).unwrap())
        })
        .collect::<Vec<_>>();

    let paths = pending
        .iter()
        .map(|(p, _)| p.to_str().unwrap())
        .collect::<Vec<_>>();

    // The readme is only out of date once the documentation in lib.rs has
    // the new version, so the check must have seen the version change.
    assert_eq!(paths, ["Cargo.toml", "README.md", "src/lib.rs"]);

    for (_, content) in &pending {
        assert!(content.contains("0.2.0"), "{content}");
        assert!(!content.contains("0.1.0"), "{content}");
    }

    // Nothing is written without saving.
    let (output, failed) = apply(&cx, false, false);
    assert_eq!(failed, 0);
    assert!(output.contains("-proj = \"0.1.0\""), "{output}");
    assert!(output.contains("+proj = \"0.2.0\""), "{output}");
    assert_eq!(project.read("src/lib.rs"), LIB_RS);
    assert_eq!(project.read("README.md"), README);

    let (_, failed) = apply(&cx, true, false);
    assert_eq!(failed, 0);
    assert!(cx.changes().iter().all(|c| c.written));
    // Fixes from the check are made to the manifest with the new version.
    let cargo_toml = project.read("Cargo.toml");
    assert!(cargo_toml.contains("version = \"0.2.0\""), "{cargo_toml}");
    assert!(
        cargo_toml.contains("readme = \"README.md\""),
        "{cargo_toml}"
    );
    assert!(project.read("src/lib.rs").contains("proj = \"0.2.0\""));
    assert!(project.read("README.md").contains("proj = \"0.2.0\""));
}

#[test]
fn version_without_check() {
    let project = Project::new();

    let ((), cx) =
        project.with_cx(|r| crate::cli::version::entry(r, &version(&["--minor", "--no-check"])));

    let mut paths = cx
        .overlay
        .pending()
        .into_iter()
        .map(|w| w.path)
        .collect::<Vec<_>>();

    paths.sort();
    assert_eq!(
        paths,
        [project.path("Cargo.toml"), project.path("src/lib.rs")]
    );
}

/// Bump the project with the given `Kick.toml` and save it, returning how many
/// replacements were staged.
fn save_version(project: &Project, kick_toml: &str, args: &[&str]) -> usize {
    fs::write(project.path("Kick.toml"), kick_toml).unwrap();

    let mut args = args.to_vec();
    args.push("--no-check");

    let ((), cx) = project.with_cx(|r| crate::cli::version::entry(r, &version(&args)));
    let (output, failed) = apply(&cx, true, false);
    assert_eq!(failed, 0, "{output}");

    cx.changes()
        .iter()
        .filter(|c| matches!(c.change, super::Change::Replace { .. }))
        .count()
}

#[test]
fn version_replacement_in_manifest_keeps_new_version() {
    let project = Project::new();
    let manifest = project.read("Cargo.toml") + "\n[package.metadata.x]\nnote = \"0.1.0\"\n";
    fs::write(project.path("Cargo.toml"), &manifest).unwrap();

    let replaced = save_version(
        &project,
        "[[version]]\n\
         paths = [\"Cargo.toml\"]\n\
         pattern = 'note = \"(?P<version>[^\"]+)\"'\n",
        &["--minor"],
    );

    assert_eq!(replaced, 1);
    assert_eq!(
        project.read("Cargo.toml"),
        manifest.replace("0.1.0", "0.2.0")
    );
}

#[test]
fn version_replacement_in_manifest_of_another_crate_is_kept() {
    let project = Project::new();
    add_sub_crate(&project, "0.3.0");
    let manifest = project.read("sub/Cargo.toml") + "\n[package.metadata.x]\nproj = \"0.1.0\"\n";
    fs::write(project.path("sub/Cargo.toml"), &manifest).unwrap();

    let replaced = save_version(
        &project,
        "[[version]]\n\
         crate = \"proj\"\n\
         paths = [\"sub/Cargo.toml\"]\n\
         pattern = 'proj = \"(?P<version>[^\"]+)\"'\n",
        &["--minor"],
    );

    assert_eq!(replaced, 1);
    assert_eq!(
        project.read("sub/Cargo.toml"),
        manifest.replace("0.3.0", "0.4.0").replace("0.1.0", "0.2.0")
    );
}

/// The replacements in the table of a crate are made in its directory, and only
/// when it is bumped.
#[test]
fn version_replacement_of_a_crate_is_made_for_it_only() {
    let project = Project::new();
    add_sub_crate(&project, "0.1.0");
    let note = "note = \"0.1.0\"\n";
    fs::write(project.path("note.txt"), note).unwrap();
    fs::write(project.path("sub/note.txt"), note).unwrap();

    let replaced = save_version(
        &project,
        "[[crate.sub.version]]\n\
         paths = [\"note.txt\"]\n\
         pattern = 'note = \"(?P<version>[^\"]+)\"'\n",
        &["--minor"],
    );

    assert_eq!(replaced, 1);
    assert_eq!(project.read("sub/note.txt"), "note = \"0.2.0\"\n");
    assert_eq!(project.read("note.txt"), note);
}

/// The new version of `sub` is the old version of `proj`, whose pattern also
/// matches the dependency on `sub`.
#[test]
fn version_replacement_leaves_new_versions_of_other_crates() {
    let project = Project::new();
    add_sub_crate(&project, "0.0.9");
    let manifest = project.read("Cargo.toml")
        + "\n[dependencies]\nsub = { path = \"sub\", version = \"0.0.9\" }\n";
    fs::write(project.path("Cargo.toml"), &manifest).unwrap();

    save_version(
        &project,
        "[[version]]\n\
         crate = \"proj\"\n\
         paths = [\"Cargo.toml\"]\n\
         pattern = 'version = \"(?P<version>[^\"]+)\"'\n",
        &["--minor"],
    );

    assert_eq!(
        project.read("Cargo.toml"),
        manifest.replace("0.1.0", "0.2.0").replace("0.0.9", "0.1.0")
    );
}

#[test]
fn version_replacements_in_one_file_are_all_kept() {
    let project = Project::new();
    fs::write(
        project.path("shared.txt"),
        "first = 0.1.0\nsecond = 0.1.0\nthird = 0.1.0\n",
    )
    .unwrap();

    let replaced = save_version(
        &project,
        "[[version]]\n\
         paths = [\"shared.txt\"]\n\
         pattern = 'first = (?P<version>.+)'\n\
         \n\
         [[version]]\n\
         paths = [\"shared.txt\"]\n\
         pattern = 'second = (?P<version>.+)'\n",
        &["--minor"],
    );

    assert_eq!(replaced, 2);
    assert_eq!(
        project.read("shared.txt"),
        "first = 0.2.0\nsecond = 0.2.0\nthird = 0.1.0\n"
    );
}

/// The new version starts with the old one, so the pattern captures the old
/// version again in what has been replaced.
#[test]
fn version_replacement_matching_a_file_twice_is_made_once() {
    let project = Project::new();
    fs::write(project.path("shared.txt"), "proj = 0.1.0\n").unwrap();

    let replaced = save_version(
        &project,
        "[[version]]\n\
         paths = [\"shared.txt\", \"*.txt\"]\n\
         pattern = 'proj = (?P<version>[0-9]+\\.[0-9]+\\.[0-9]+)'\n",
        &["--exact", "0.1.0-rc.1"],
    );

    assert_eq!(replaced, 1);
    assert_eq!(project.read("shared.txt"), "proj = 0.1.0-rc.1\n");
}

/// The old version starts with the new one, so what is to be replaced also looks
/// like it starts with the replacement.
#[test]
fn version_replacement_with_a_prefix_of_the_old_version_is_made() {
    for (old, new) in [("1.0.0-rc.1", "1.0.0"), ("0.1.10", "0.1.1")] {
        let project = Project::new();
        let manifest = project.read("Cargo.toml").replace("0.1.0", old)
            + &format!("\n[package.metadata.x]\nnote = \"{old}\"\n");
        fs::write(project.path("Cargo.toml"), &manifest).unwrap();
        fs::write(project.path("shared.txt"), format!("proj = {old}\n")).unwrap();

        let replaced = save_version(
            &project,
            "[[version]]\n\
             paths = [\"Cargo.toml\"]\n\
             pattern = 'note = \"(?P<version>[^\"]+)\"'\n\
             \n\
             [[version]]\n\
             paths = [\"shared.txt\"]\n\
             pattern = 'proj = (?P<version>.+)'\n",
            &["--exact", new],
        );

        assert_eq!(replaced, 2, "{old} -> {new}");
        assert_eq!(project.read("Cargo.toml"), manifest.replace(old, new));
        assert_eq!(project.read("shared.txt"), format!("proj = {new}\n"));
    }
}

const LOCK: &str = "\
# This file is automatically @generated by Cargo.
# It is not intended for manual editing.
version = 4

[[package]]
name = \"proj\"
version = \"0.1.0\"
dependencies = [
 \"serde\",
]

[[package]]
name = \"serde\"
version = \"0.1.0\"
source = \"registry+https://github.com/rust-lang/crates.io-index\"
checksum = \"0000\"
";

#[test]
fn version_updates_lock() {
    let project = Project::new();
    fs::write(project.path("Cargo.lock"), LOCK).unwrap();

    let ((), cx) = project.with_cx(|r| {
        crate::cli::version::entry(r, &version(&["--minor", "--no-check", "--commit"]))
    });

    // A dry run shows the lock being updated before the release commit.
    let (output, failed) = apply(&cx, false, false);
    assert_eq!(failed, 0);
    assert!(output.contains("+version = \"0.2.0\""), "{output}");
    assert_eq!(project.read("Cargo.lock"), LOCK);

    let changes = cx.changes();
    let lock = changes
        .iter()
        .position(|c| matches!(c.change, super::Change::UpdateLock { .. }))
        .expect("lock update staged");
    let commit = changes
        .iter()
        .position(|c| matches!(c.change, super::Change::ReleaseCommit { .. }))
        .expect("release commit staged");
    assert!(lock < commit);
    drop(changes);

    let mut paths = cx
        .overlay
        .pending()
        .into_iter()
        .map(|w| w.path)
        .collect::<Vec<_>>();
    paths.sort();
    assert_eq!(
        paths,
        [
            project.path("Cargo.lock"),
            project.path("Cargo.toml"),
            project.path("src/lib.rs")
        ]
    );

    // Only the workspace package changes; the registry one is untouched.
    let pending = cx
        .overlay
        .read_to_string(&project.path("Cargo.lock"))
        .unwrap()
        .unwrap();
    assert_eq!(
        pending,
        LOCK.replace(
            "name = \"proj\"\nversion = \"0.1.0\"",
            "name = \"proj\"\nversion = \"0.2.0\""
        )
    );
}

/// Set for the test binary when it is run in the directory of a project.
const IN_REPO: &str = "KICK_TEST_IN_REPO";

/// The current directory is shared by every test in a process, so the test is
/// run again by itself in a process which is started in the repo.
#[test]
fn version_updates_lock_in_directory_of_repo() {
    if std::env::var_os(IN_REPO).is_some() {
        let home = std::env::current_dir()
            .unwrap()
            .parent()
            .unwrap()
            .to_owned();
        let config = home.parent().unwrap().join("config/kick/Kick.toml");

        let project = Project {
            dir: tempfile::tempdir().unwrap(),
            global: Global::new(&real(), &config, &home, true),
            home,
            current: Some("proj"),
        };

        let ((), cx) = project
            .with_cx(|r| crate::cli::version::entry(r, &version(&["--minor", "--no-check"])));

        assert_eq!(cx.to_path("proj/Cargo.lock"), Path::new("Cargo.lock"));
        let (_, failed) = apply(&cx, true, false);
        assert_eq!(failed, 0);
        return;
    }

    let project = Project::new();
    fs::write(project.path("Cargo.lock"), LOCK).unwrap();
    init_repo(&project.path(""));

    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "changes::staging_tests::version_updates_lock_in_directory_of_repo",
        ])
        .env(IN_REPO, "1")
        .current_dir(project.path(""))
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    assert_eq!(
        project.read("Cargo.lock"),
        LOCK.replace(
            "name = \"proj\"\nversion = \"0.1.0\"",
            "name = \"proj\"\nversion = \"0.2.0\""
        )
    );
}

/// A crate which is not published still changes version when it inherits it
/// from the workspace, while one with a version of its own doesn't.
#[test]
fn version_updates_unpublished_crates_which_inherit() {
    let project = Project::new();

    let member = |name: &str, manifest: &str| {
        fs::create_dir_all(project.path(name).join("src")).unwrap();
        fs::write(project.path(name).join("src/lib.rs"), "").unwrap();
        fs::write(
            project.path(name).join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nedition = \"2024\"\n{manifest}"),
        )
        .unwrap();
    };

    let lock = |inherited: &str| {
        let package = |name: &str, version: &str| {
            format!("\n[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n")
        };

        format!(
            "version = 4\n{}{}{}{}",
            package("other", "2.0.0"),
            package("proj", inherited),
            package("three", "1.2.3"),
            package("two", inherited)
        )
    };

    fs::write(
        project.path("Cargo.toml"),
        "[workspace]\n\
         members = [\"proj\", \"other\", \"two\", \"three\"]\n\
         \n\
         [workspace.package]\n\
         version = \"1.2.3\"\n",
    )
    .unwrap();

    member("proj", "version.workspace = true\n");
    member("other", "version = \"2.0.0\"\n");
    member("two", "version.workspace = true\npublish = false\n");
    member(
        "three",
        "version = \"1.2.3\"\n\
         publish = false\n\
         \n\
         [dependencies]\n\
         two = { path = \"../two\", version = \"1.2.3\" }\n",
    );
    fs::write(project.path("Cargo.lock"), lock("1.2.3")).unwrap();

    let two = project.read("two/Cargo.toml");
    let three = project.read("three/Cargo.toml");

    let ((), cx) = project.with_cx(|r| {
        crate::cli::version::entry(r, &version(&["--patch", "proj", "--no-check", "--commit"]))
    });

    let released = cx
        .changes()
        .iter()
        .find_map(|c| match &c.change {
            Change::ReleaseCommit {
                version, packages, ..
            } => Some(super::release_tags(version, packages)),
            _ => None,
        })
        .expect("release commit staged");
    assert_eq!(released, ["proj-1.2.4"]);

    for write in cx.overlay.pending() {
        fs::write(&write.path, &write.content).unwrap();
    }

    assert_eq!(project.read("Cargo.lock"), lock("1.2.4"));
    assert_eq!(project.read("two/Cargo.toml"), two);
    assert_eq!(
        project.read("three/Cargo.toml"),
        three.replace(
            "path = \"../two\", version = \"1.2.3\"",
            "path = \"../two\", version = \"1.2.4\""
        )
    );
}

#[test]
fn version_without_lock_creates_none() {
    let project = Project::new();

    let ((), cx) =
        project.with_cx(|r| crate::cli::version::entry(r, &version(&["--minor", "--no-check"])));

    assert!(
        !cx.changes()
            .iter()
            .any(|c| matches!(c.change, super::Change::UpdateLock { .. }))
    );

    let (_, failed) = apply(&cx, true, false);
    assert_eq!(failed, 0);
    assert!(!project.path("Cargo.lock").exists());
}

#[test]
fn save_refuses_files_changed_since_staged() {
    let project = Project::new();

    let ((), cx) = project.with_cx(|r| crate::cli::version::entry(r, &version(&["--minor"])));

    fs::write(project.path("README.md"), "edited\n").unwrap();

    let (_, failed) = apply(&cx, true, false);
    assert_eq!(failed, cx.changes().len());
    assert!(cx.changes().iter().all(|c| !c.written));
    assert!(project.read("Cargo.toml").contains("version = \"0.1.0\""));
    assert_eq!(project.read("src/lib.rs"), LIB_RS);
    assert_eq!(project.read("README.md"), "edited\n");

    // The expected content of every file is kept for when the changes are
    // staged again.
    assert_eq!(cx.overlay.expected().len(), 3);

    // With partial, everything but the conflicting file is saved.
    let (_, failed) = apply(&cx, true, true);
    assert_eq!(failed, 1);
    assert!(project.read("Cargo.toml").contains("version = \"0.2.0\""));
    assert!(project.read("src/lib.rs").contains("proj = \"0.2.0\""));
    assert_eq!(project.read("README.md"), "edited\n");
    assert_eq!(cx.overlay.expected().len(), 1);
}

#[test]
fn staged_changes_are_verified_when_loaded() {
    let project = Project::new();
    let changes_file = project.changes_file(false);

    let ((), cx) = project.with_cx(|r| crate::cli::version::entry(r, &version(&["--minor"])));
    changes_file
        .save(&cx.changes(), &cx.overlay.expected())
        .unwrap();
    drop(cx);

    // Loading staged changes shows the same diff.
    let ((), cx) = project.with_cx(|r| crate::cli::changes::entry(&r.cx, &changes_file));
    let (output, _) = apply(&cx, false, false);
    assert!(output.contains("+proj = \"0.2.0\""), "{output}");
    drop(cx);

    fs::write(project.path("src/lib.rs"), "// edited\n").unwrap();

    let ((), cx) = project.with_cx(|r| crate::cli::changes::entry(&r.cx, &changes_file));
    let (_, failed) = apply(&cx, true, false);
    assert!(failed > 0);
    assert_eq!(project.read("README.md"), README);
    assert!(project.read("Cargo.toml").contains("version = \"0.1.0\""));
}

#[test]
fn upgrade_is_staged() {
    use relative_path::RelativePathBuf;

    use crate::changes::{Change, UpgradedFile};

    let project = Project::new();
    let changes_file = project.changes_file(false);
    let original = project.read("Cargo.toml");
    let upgraded = original.replace(
        "edition = \"2024\"",
        "edition = \"2024\"\n\n[dependencies]\nserde = \"1.0.200\"",
    );

    let stage = |r: &mut WithRepos<'_>| {
        r.cx.change(Change::Upgrade {
            path: RelativePathBuf::from("proj"),
            files: vec![UpgradedFile {
                path: RelativePathBuf::from("proj/Cargo.toml"),
                content: upgraded.clone().into_bytes(),
            }],
        })
    };

    let ((), cx) = project.with_cx(stage);
    let (output, failed) = apply(&cx, false, false);
    assert_eq!(failed, 0);
    assert!(output.contains("+serde = \"1.0.200\""), "{output}");
    assert_eq!(project.read("Cargo.toml"), original);
    changes_file
        .save(&cx.changes(), &cx.overlay.expected())
        .unwrap();
    drop(cx);

    let ((), cx) = project.with_cx(|r| crate::cli::changes::entry(&r.cx, &changes_file));
    let (_, failed) = apply(&cx, true, false);
    assert_eq!(failed, 0);
    assert_eq!(project.read("Cargo.toml"), upgraded);
}

/// The readme is in sync with lib.rs before versions change.
#[test]
fn check_alone_leaves_readme() {
    let project = Project::new();
    let kick = crate::manifest::fix::with_version(&project.read("Kick.toml"));
    fs::write(project.path("Kick.toml"), kick).unwrap();

    let (_, cx) = project.with_cx(|r| block_on(crate::cli::check::entry(r, &Default::default())));

    let paths = cx
        .overlay
        .pending()
        .into_iter()
        .filter(|w| !w.is_unchanged())
        .map(|w| w.path)
        .collect::<Vec<_>>();

    assert_eq!(paths, [project.path("Cargo.toml")]);
}

/// An outdated configuration file is updated along with its templates.
#[test]
fn check_updates_configuration() {
    let project = Project::new();
    let kick = "readme = \"README.tmpl\"\n";
    let template = "{{literal body}}\n";

    fs::write(project.path("README.tmpl"), template).unwrap();

    let updated = || {
        let (_, cx) =
            project.with_cx(|r| block_on(crate::cli::check::entry(r, &Default::default())));

        let changes = cx.changes();

        changes
            .iter()
            .filter(|c| matches!(c.change, Change::UpdateManifest { .. }))
            .count()
    };

    let disabled = format!("disabled = [\"config\"]\n{kick}");
    fs::write(project.path("Kick.toml"), disabled).unwrap();
    assert_eq!(updated(), 0);

    fs::write(project.path("Kick.toml"), kick).unwrap();
    assert_eq!(updated(), 1);

    let (_, cx) = project.with_cx(|r| block_on(crate::cli::check::entry(r, &Default::default())));
    let (_, failed) = apply(&cx, true, false);
    assert_eq!(failed, 0);

    assert_eq!(project.read("Kick.toml"), format!("kick = \"1.0\"\n{kick}"));
    assert_eq!(project.read("README.tmpl"), "{{body}}\n");
    assert_eq!(updated(), 0);
}

fn block_on<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(f)
}

/// Run `kick check` over the project and apply its changes, returning whether
/// it leaves work to do, as `kick check` reports through its exit code.
fn check_leaves_work(project: &Project, save: bool) -> bool {
    let (problems, cx) =
        project.with_cx(|r| block_on(crate::cli::check::entry(r, &Default::default())));
    let (output, failed) = apply(&cx, save, false);
    assert_eq!(failed, 0, "{output}");
    crate::cli::check::leaves_work(&cx, problems)
}

/// Make the project's manifest complete, so that what remains for `kick check`
/// to report it can fix.
fn complete_manifest(project: &Project) {
    fs::write(
        project.path("Cargo.toml"),
        "[package]\n\
         name = \"proj\"\n\
         version = \"0.1.0\"\n\
         authors = [\"Jane Doe <jane@example.com>\"]\n\
         edition = \"2024\"\n\
         description = \"A crate.\"\n\
         keywords = [\"proj\"]\n\
         categories = [\"development-tools\"]\n",
    )
    .unwrap();
}

/// Staged changes which are not saved leave work to do.
#[test]
fn check_without_save_leaves_work() {
    let project = Project::new();
    complete_manifest(&project);
    assert!(check_leaves_work(&project, false));
}

/// Problems kick can't fix leave work to do, even with `--save`.
#[test]
fn check_with_unfixable_problems_leaves_work() {
    let project = Project::new();
    assert!(check_leaves_work(&project, true));
    assert!(project.read("Cargo.toml").contains("license"));
    assert!(check_leaves_work(&project, true));
}

/// Saving every change leaves nothing to do, and checking again finds
/// nothing.
#[test]
fn check_with_save_fixing_everything_leaves_no_work() {
    let project = Project::new();
    complete_manifest(&project);
    assert!(!check_leaves_work(&project, true));
    assert!(project.read("Cargo.toml").contains("license"));
    assert!(!check_leaves_work(&project, false));
}

/// A missing readme which is generated is fixed.
#[test]
fn check_generating_missing_readme_leaves_no_work() {
    let project = Project::new();
    complete_manifest(&project);
    fs::remove_file(project.path("README.md")).unwrap();
    assert!(!check_leaves_work(&project, true));
    assert!(project.path("README.md").is_file());
    assert!(!check_leaves_work(&project, false));
}

/// Stage a minor version bump in the worktree of the project.
fn stage_in_worktree(project: &Project) -> super::Staged {
    project.add_worktree();

    let ((), cx) = project.with_cx_in(Some("wt"), |r| {
        crate::cli::version::entry(r, &version(&["--minor"]))
    });

    super::Staged {
        changes: cx.changes().to_vec(),
        expected: cx.overlay.expected(),
        target: None,
        verified: true,
    }
}

/// Load staged changes from `changes_file` with the project redirected to
/// its worktree if `worktree` is set, and save them.
fn save_staged(
    project: &Project,
    worktree: bool,
    changes_file: &super::ChangesFile,
) -> Result<String, String> {
    let worktree = worktree.then_some("wt");
    let (result, cx) = project.with_cx_in(worktree, |r| {
        Ok::<_, crate::error::Error>(
            crate::cli::changes::entry(&r.cx, changes_file).map_err(|e| format!("{e:#}")),
        )
    });

    result?;
    let (output, failed) = apply(&cx, true, false);
    assert_eq!(failed, 0, "{output}");
    Ok(output)
}

fn assert_main_unchanged(project: &Project) {
    assert!(project.read("Cargo.toml").contains("version = \"0.1.0\""));
    assert_eq!(project.read("src/lib.rs"), LIB_RS);
    assert_eq!(project.read("README.md"), README);
}

#[test]
fn worktree_changes_are_saved_into_the_worktree() {
    let project = Project::new();
    let staged = stage_in_worktree(&project);

    // The worktree diverges from the main checkout after staging.
    let readme = project.worktree().join("README.md");
    fs::write(project.path("README.md"), "# proj\nnewer in main\n").unwrap();

    let changes_file = project.changes_file(true);
    changes_file
        .save(&staged.changes, &staged.expected)
        .unwrap();

    save_staged(&project, true, &changes_file).unwrap();

    let wt = |path: &str| fs::read_to_string(project.worktree().join(path)).unwrap();
    assert!(wt("Cargo.toml").contains("version = \"0.2.0\""));
    assert!(wt("src/lib.rs").contains("proj = \"0.2.0\""));
    assert!(fs::read_to_string(readme).unwrap().contains("0.2.0"));

    assert_eq!(project.read("README.md"), "# proj\nnewer in main\n");
    assert!(project.read("Cargo.toml").contains("version = \"0.1.0\""));
    assert_eq!(project.read("src/lib.rs"), LIB_RS);
}

#[test]
fn worktree_changes_are_refused_in_another_checkout() {
    let project = Project::new();
    let staged = stage_in_worktree(&project);

    project
        .changes_file(true)
        .save(&staged.changes, &staged.expected)
        .unwrap();

    // The same file read for the main checkout, as if it was keyed by it.
    let error = save_staged(&project, false, &project.changes_file(false)).unwrap_err();
    assert!(error.contains("Changes were staged for"), "{error}");
    assert!(error.contains("wt"), "{error}");
    assert_main_unchanged(&project);
}

#[test]
fn older_worktree_changes_are_refused_in_another_checkout() {
    let project = Project::new();
    let staged = stage_in_worktree(&project);

    // Staged by an older version of kick, which recorded the files of the
    // worktree but not the checkout, under the key of the main checkout.
    let changes_file = project.changes_file(false);
    super::save_changes_v2(
        &changes_file.fs,
        &staged.changes,
        &staged.expected,
        &changes_file.path,
    )
    .unwrap();

    let error = save_staged(&project, false, &changes_file).unwrap_err();
    assert!(error.contains("Changes were not staged against"), "{error}");
    assert_main_unchanged(&project);

    // From the worktree they are still saved.
    save_staged(&project, true, &project.changes_file(true)).unwrap();
    let wt = fs::read_to_string(project.worktree().join("Cargo.toml")).unwrap();
    assert!(wt.contains("version = \"0.2.0\""), "{wt}");
    assert_main_unchanged(&project);
}

/// Make the project a workspace with a second published crate `sub` at
/// `version`.
fn add_sub_crate(project: &Project, version: &str) {
    let sub = project.path("sub");
    fs::create_dir_all(sub.join("src")).unwrap();

    fs::write(
        sub.join("Cargo.toml"),
        format!("[package]\nname = \"sub\"\nversion = \"{version}\"\nedition = \"2024\"\n"),
    )
    .unwrap();

    fs::write(sub.join("src/lib.rs"), "").unwrap();

    let mut manifest = project.read("Cargo.toml");
    manifest.push_str("\n[workspace]\nmembers = [\"sub\"]\n");
    fs::write(project.path("Cargo.toml"), manifest).unwrap();
}

/// Saving writes the license of each crate, after which checking again leaves
/// them alone.
#[test]
fn check_with_save_writes_license_of_each_crate() {
    let project = Project::new();
    add_sub_crate(&project, "0.1.0");

    fs::write(
        project.path("Kick.toml"),
        "license = \"MIT\"\n\
         disabled = [\"ci\"]\n\
         \n\
         [crate.sub]\n\
         license = \"MIT AND Unicode-3.0\"\n",
    )
    .unwrap();

    for _ in 0..2 {
        check_leaves_work(&project, true);

        let manifest = project.read("Cargo.toml");
        assert!(manifest.contains("license = \"MIT\"\n"), "{manifest}");

        let sub = project.read("sub/Cargo.toml");
        assert!(sub.contains("license = \"MIT AND Unicode-3.0\"\n"), "{sub}");
    }
}

/// Saving uses the templates, variables, wordmark and lints of each crate, and
/// the root README those of the primary crate.
#[test]
fn check_with_save_uses_settings_of_each_crate() {
    let project = Project::new();
    add_sub_crate(&project, "0.1.0");

    let other = project.path("other");
    fs::create_dir_all(other.join("src")).unwrap();
    fs::write(
        other.join("Cargo.toml"),
        "[package]\nname = \"other\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(other.join("src/lib.rs"), "").unwrap();

    let manifest = project.read("Cargo.toml");
    let manifest = manifest.replace("[\"sub\"]", "[\"sub\", \"other\"]");
    fs::write(project.path("Cargo.toml"), manifest).unwrap();

    fs::write(
        project.path("readme.tmpl.md"),
        "{{package.name}} from {{site}}{% for b in badges %} {{b.markdown}}{% endfor %}\
         {% if wordmark %} {{wordmark.markdown}}{% endif %}\n",
    )
    .unwrap();

    fs::write(
        project.path("Kick.toml"),
        r#"kick = "1.0"
documentation = "{{site}}/{{package.name}}"
readme = "readme.tmpl.md"
disabled = ["ci"]

[variables]
site = "repo"

[[badge]]
id = "build"
alt = "build"
src = "{{site}}-build.svg"
href = "{{site}}"
height = "20"

[crate.proj]
badges = ["-build"]

[crate.sub]
documentation = "{{site}}/{{package.name}}"
wordmark = { src = "{{site}}-logo.svg" }
variables.site = "sub-site"

[crate.other]
lints = ["-readme"]
variables.site = "other-site"
"#,
    )
    .unwrap();

    for _ in 0..2 {
        check_leaves_work(&project, true);

        for (path, documentation) in [
            ("Cargo.toml", "repo/proj"),
            ("sub/Cargo.toml", "sub-site/sub"),
            // The link of the repo is that of its primary crate.
            ("other/Cargo.toml", "other-site/proj"),
        ] {
            let manifest = project.read(path);
            let expected = format!("documentation = \"{documentation}\"\n");
            assert!(manifest.contains(&expected), "{path}: {manifest}");
        }

        assert_eq!(project.read("README.md").trim(), "proj from repo");

        let readme = project.read("sub/README.md");
        assert!(readme.starts_with("sub from sub-site "), "{readme}");
        assert!(readme.contains("sub-site-build.svg"), "{readme}");
        assert!(readme.contains("sub-site-logo.svg"), "{readme}");

        let lib = project.read("sub/src/lib.rs");
        assert!(lib.contains("sub-site-build.svg"), "{lib}");
        assert!(lib.contains("sub-site-logo.svg"), "{lib}");

        assert!(!project.path("other/README.md").exists());
        assert_eq!(project.read("other/src/lib.rs"), "");
    }
}

/// The version and packages of the release commit staged by a minor bump of
/// the crates named in `args`.
fn staged_release(project: &Project, args: &[&str]) -> (String, Vec<String>) {
    let mut args = args.to_vec();
    args.extend(["--minor", "--no-check", "--commit"]);

    let ((), cx) = project.with_cx(|r| crate::cli::version::entry(r, &version(&args)));

    let changes = cx.changes();

    changes
        .iter()
        .find_map(|c| match &c.change {
            super::Change::ReleaseCommit {
                version, packages, ..
            } => Some((
                version.to_string(),
                packages
                    .iter()
                    .map(|p| format!("{}-{}", p.name, p.version))
                    .collect(),
            )),
            _ => None,
        })
        .expect("release commit staged")
}

#[test]
fn version_naming_every_crate_releases_bare() {
    let project = Project::new();
    add_sub_crate(&project, "0.1.0");

    let (version, packages) = staged_release(&project, &["proj", "sub"]);
    assert_eq!(version, "0.2.0");
    assert!(packages.is_empty(), "{packages:?}");
}

#[test]
fn version_naming_only_crate_releases_bare() {
    let project = Project::new();

    let (version, packages) = staged_release(&project, &["proj"]);
    assert_eq!(version, "0.2.0");
    assert!(packages.is_empty(), "{packages:?}");
}

#[test]
fn version_naming_some_crates_releases_per_crate() {
    let project = Project::new();
    add_sub_crate(&project, "0.1.0");

    let (_, packages) = staged_release(&project, &["sub"]);
    assert_eq!(packages, ["sub-0.2.0"]);
}

#[test]
fn version_naming_every_crate_at_different_versions_releases_per_crate() {
    let project = Project::new();
    add_sub_crate(&project, "0.3.0");

    let (_, packages) = staged_release(&project, &["proj", "sub"]);
    assert_eq!(packages, ["proj-0.2.0", "sub-0.4.0"]);
}

#[test]
fn changes_list_files_and_repos() {
    let project = Project::new();

    let ((), cx) = project.with_cx(|r| crate::cli::version::entry(r, &version(&["--minor"])));
    let changes_file = project.changes_file(false);
    changes_file
        .save(&cx.changes(), &cx.overlay.expected())
        .unwrap();

    let ((), cx) = project.with_cx(|r| crate::cli::changes::entry(&r.cx, &changes_file));

    let mut files = Vec::new();
    crate::cli::changes::list_files(&mut files, &cx).unwrap();
    let files = String::from_utf8(files).unwrap();
    let file_lines: Vec<&str> = files.lines().collect();
    assert!(
        file_lines.iter().any(|l| l.ends_with("Cargo.toml")),
        "expected Cargo.toml in {file_lines:?}"
    );
    assert!(
        file_lines.iter().any(|l| l.ends_with("README.md")),
        "expected README.md in {file_lines:?}"
    );
    assert!(
        file_lines.iter().any(|l| l.ends_with("src/lib.rs")),
        "expected src/lib.rs in {file_lines:?}"
    );

    let mut repos = Vec::new();
    crate::cli::changes::list_repos(&mut repos, &cx).unwrap();
    let repos = String::from_utf8(repos).unwrap();
    assert_eq!(repos, format!("{}\n", cx.display("proj")));
}

#[test]
fn changes_list_empty_when_no_staged_changes() {
    let project = Project::new();
    let changes_file = project.changes_file(false);
    let ((), cx) = project.with_cx(|r| crate::cli::changes::entry(&r.cx, &changes_file));

    let mut files = Vec::new();
    crate::cli::changes::list_files(&mut files, &cx).unwrap();
    assert!(files.is_empty());

    let mut repos = Vec::new();
    crate::cli::changes::list_repos(&mut repos, &cx).unwrap();
    assert!(repos.is_empty());
}

#[test]
fn report_warnings_groups_by_feature_with_deduplicated_note() {
    let project = Project::new();
    let ((), cx) = project.with_cx(|r| {
        let path = relative_path::RelativePathBuf::from("proj/.github/workflows/ci.yml");
        r.cx.warning(crate::changes::Warning::MissingEmptyFeatures {
            path: path.clone(),
            command: "check",
            required_features: Vec::new(),
        });
        r.cx.warning(crate::changes::Warning::NonLibMissingAllFeatures {
            path: path.clone(),
            command: "cargo test --workspace".into(),
            is_test: true,
        });
        r.cx.warning(crate::changes::Warning::MissingAllFeatures {
            path,
            command: "check",
        });
        Ok::<_, crate::error::Error>(())
    });

    let mut out = NoColor::new(Vec::new());
    crate::changes::report_warnings(&mut out, &cx).unwrap();
    let text = String::from_utf8(out.into_inner()).unwrap();

    assert_eq!(
        text.matches("note: lint `ci-feature-combos`").count(),
        1,
        "{text}"
    );
    assert_eq!(
        text.matches("note: lint `ci-non-lib-all-features`").count(),
        1,
        "{text}"
    );
    assert!(!text.contains("[ci-feature-combos]"), "{text}");
    assert!(
        text.contains("warning: missing empty features `--lib` build"),
        "{text}"
    );
    assert!(
        text.contains("  = help: add `cargo check --lib --no-default-features`"),
        "{text}"
    );
    assert!(
        text.contains("note: lint `ci-feature-combos` — run `kick lint show ci-feature-combos` to configure or disable"),
        "{text}"
    );
}

#[test]
fn apply_changes_emits_per_repo_not_grouped_by_kind() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let repo_a = home.join("repo-a");
    let repo_b = home.join("repo-b");

    for (name, repo_dir) in [("repo-a", &repo_a), ("repo-b", &repo_b)] {
        fs::create_dir_all(repo_dir.join("src")).unwrap();
        fs::write(repo_dir.join("Kick.toml"), "disabled = [\"ci\"]\n").unwrap();
        fs::write(
            repo_dir.join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
        )
        .unwrap();
        fs::write(repo_dir.join("src/lib.rs"), format!("//! {name} crate.\n")).unwrap();
        fs::write(repo_dir.join("README.md"), "stale readme\n").unwrap();
    }

    let config_path = dir.path().join("config/kick/Kick.toml");
    fs::create_dir_all(config_path.parent().unwrap()).unwrap();
    fs::write(
        &config_path,
        "[repo.\"~/repo-a\"]\nurl = \"https://github.com/example/repo-a\"\n\
         [repo.\"~/repo-b\"]\nurl = \"https://github.com/example/repo-b\"\n",
    )
    .unwrap();

    let project = Project {
        dir,
        home: home.clone(),
        global: Global::new(&real(), &config_path, &home, true),
        current: None,
    };

    let ((), cx) = project.with_cx(|r| {
        let rel_a_readme = RelativePath::new("repo-a/README.md").to_owned();
        let rel_b_readme = RelativePath::new("repo-b/README.md").to_owned();
        let rel_a_ci = RelativePath::new("repo-a/.github/workflows/ci.yml").to_owned();
        let rel_b_ci = RelativePath::new("repo-b/.github/workflows/ci.yml").to_owned();

        // Interleave warnings, change descriptions, and file writes across both repos.
        r.cx.warning(crate::changes::Warning::MissingAllFeatures {
            path: rel_a_ci,
            command: "check",
        });
        r.cx.warning(crate::changes::Warning::MissingAllFeatures {
            path: rel_b_ci,
            command: "check",
        });

        r.cx.change(crate::changes::Change::CargoTomlIssues {
            path: RelativePath::new("repo-a/Cargo.toml").to_owned(),
            cargo: None,
            issues: vec![crate::changes::CargoIssue::MissingPackageLicense],
        })?;
        r.cx.change(crate::changes::Change::CargoTomlIssues {
            path: RelativePath::new("repo-b/Cargo.toml").to_owned(),
            cargo: None,
            issues: vec![crate::changes::CargoIssue::MissingPackageLicense],
        })?;

        r.cx.change(crate::changes::Change::UpdateReadme {
            path: rel_a_readme,
            readme: Arc::new(crate::file::File::from_string(String::from("# repo-a\n"))),
        })?;
        r.cx.change(crate::changes::Change::UpdateReadme {
            path: rel_b_readme,
            readme: Arc::new(crate::file::File::from_string(String::from("# repo-b\n"))),
        })?;

        Ok::<_, crate::error::Error>(())
    });

    let (output, failed) = apply(&cx, false, false);
    assert_eq!(failed, 0);

    let a_warn = output
        .find("repo-a/.github/workflows/ci.yml")
        .expect("repo-a warning missing");
    let a_issue = output
        .find("repo-a/Cargo.toml:")
        .expect("repo-a Cargo.toml issue missing");
    let a_diff = output
        .find("repo-a/README.md")
        .expect("repo-a README diff missing");

    let b_warn = output
        .find("repo-b/.github/workflows/ci.yml")
        .expect("repo-b warning missing");
    let b_issue = output
        .find("repo-b/Cargo.toml:")
        .expect("repo-b Cargo.toml issue missing");
    let b_diff = output
        .find("repo-b/README.md")
        .expect("repo-b README diff missing");

    // All repo-a emissions appear before any repo-b emissions.
    assert!(
        a_warn < a_issue,
        "expected repo-a warning before issue:\n{output}"
    );
    assert!(
        a_issue < a_diff,
        "expected repo-a issue before diff:\n{output}"
    );
    assert!(
        a_diff < b_warn,
        "expected all repo-a output before repo-b warning:\n{output}"
    );
    assert!(
        b_warn < b_issue,
        "expected repo-b warning before issue:\n{output}"
    );
    assert!(
        b_issue < b_diff,
        "expected repo-b issue before diff:\n{output}"
    );
}

#[test]
fn bad_workflow_edits_report_feature_and_note() {
    let project = Project::new();
    let ((), cx) = project.with_cx(|r| {
        let doc = nondestructive::yaml::from_slice(
            "name: CI\non:\n  push: {}\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - run: cargo check --lib\n",
        )
        .unwrap();
        let steps_id = doc
            .as_ref()
            .as_mapping()
            .unwrap()
            .get("jobs")
            .unwrap()
            .as_mapping()
            .unwrap()
            .get("test")
            .unwrap()
            .as_mapping()
            .unwrap()
            .get("steps")
            .unwrap()
            .as_sequence()
            .unwrap()
            .id();

        let mut edits = crate::edits::Edits::default();
        edits.for_lint(crate::lints::CI_FEATURE_COMBOS).push(
            steps_id,
            "add `cargo check --lib --no-default-features`",
            crate::edits::Value::Mapping(vec![(
                "run".into(),
                crate::edits::Value::String("cargo check --lib --no-default-features".into()),
            )]),
        );
        edits.for_lint(crate::lints::CI_FEATURE_COMBOS).push(
            steps_id,
            "add `cargo check --lib --all-features`",
            crate::edits::Value::Mapping(vec![(
                "run".into(),
                crate::edits::Value::String("cargo check --lib --all-features".into()),
            )]),
        );

        r.cx.change(crate::changes::Change::BadWorkflow {
            path: relative_path::RelativePathBuf::from("proj/.github/workflows/ci.yml"),
            doc,
            edits,
            errors: Vec::new(),
        })?;
        Ok::<_, crate::error::Error>(())
    });

    let (output, failed) = apply(&cx, false, false);
    assert_eq!(failed, 0);
    assert!(
        output.contains("[ci-feature-combos] add `cargo check --lib --no-default-features`"),
        "{output}"
    );
    assert_eq!(
        output.matches("note: lint `ci-feature-combos`").count(),
        1,
        "{output}"
    );
}

/// Stage what `kick publish` does with the given arguments against the index
/// in `index`.
fn publish<'a>(project: &'a Project, index: &Path, args: &[&str]) -> Ctxt<'a> {
    let index = index.to_str().unwrap();
    let args = ["publish", "--index", index]
        .into_iter()
        .chain(args.iter().copied());
    let opts = crate::cli::publish::Opts::parse_from(args);

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let ((), cx) = project.with_cx(|r| runtime.block_on(crate::cli::publish::entry(r, &opts)));
    cx
}

fn confirm(cx: &Ctxt<'_>, save: bool, allow: Option<&str>) -> Result<Option<String>> {
    crate::cli::publish::confirm(cx, save, allow)
}

/// The error of a command which stages nothing.
fn rejected<T: std::fmt::Debug>(
    project: &Project,
    f: impl FnOnce(&mut WithRepos<'_>) -> Result<T>,
) -> String {
    let (error, cx) = project.with_cx(|r| Ok::<_, crate::error::Error>(f(r).unwrap_err()));
    assert!(cx.changes().is_empty());
    error.to_string()
}

fn version_error(project: &Project, args: &[&str]) -> String {
    rejected(project, |r| crate::cli::version::entry(r, &version(args)))
}

fn publish_error(project: &Project, args: &[&str]) -> String {
    let index = tempfile::tempdir().unwrap();
    let args = ["publish", "--index", index.path().to_str().unwrap()]
        .into_iter()
        .chain(args.iter().copied());
    let opts = crate::cli::publish::Opts::parse_from(args);

    rejected(project, |r| block_on(crate::cli::publish::entry(r, &opts)))
}

/// A name only has to be a crate in one of the repos.
#[test]
fn unknown_crates_are_refused() {
    let project = Project::new();
    project.add_workspace("ws", &["a", "b"]);

    for args in [
        &["--exact", "typo=9.9.9"][..],
        &["--patch", "typo"],
        &["typo", "--patch"],
        &["proj", "typo", "--patch"],
        &["--patch", "proj", "--minor", "a", "typo"],
        &["typo"],
    ] {
        assert_eq!(
            version_error(&project, args),
            "No such crate in any selected repo: `typo`",
            "{args:?}"
        );
    }

    for args in [
        &["typo"][..],
        &["proj", "typo"],
        &["--skip", "typo"],
        &["--remove-dev", "typo"],
    ] {
        assert_eq!(
            publish_error(&project, args),
            "No such crate in any selected repo: `typo`",
            "{args:?}"
        );
    }

    assert_eq!(
        version_error(&project, &["--patch", "wrong", "typo"]),
        "No such crate in any selected repo: `typo`, `wrong`"
    );

    let ((), cx) = project.with_cx(|r| {
        crate::cli::version::entry(r, &version(&["--patch", "proj", "a", "--no-check"]))
    });
    assert!(failed_repos(&cx).is_empty());

    let mut pending = pending_files(&project, &cx);
    pending.sort();
    assert_eq!(
        pending,
        ["proj/Cargo.toml", "proj/src/lib.rs", "ws/Cargo.toml"]
    );
}

#[test]
fn unpublished_crates_are_refused() {
    let project = Project::new();
    project.add_workspace("ws", &["a", "b"]);

    let b = project.home.join("ws/b/Cargo.toml");
    let mut manifest = fs::read_to_string(&b).unwrap();
    manifest.push_str("publish = false\n");
    fs::write(&b, manifest).unwrap();

    let error = "Not versioned or published since they have `publish = false`: `b`";

    for args in [
        &["--exact", "b=9.9.9"][..],
        &["--patch", "b"],
        &["a", "b", "--patch"],
    ] {
        assert_eq!(version_error(&project, args), error, "{args:?}");
    }

    assert_eq!(publish_error(&project, &["b"]), error);

    // Skipping it is fine, since it is a crate.
    let index = tempfile::tempdir().unwrap();
    let cx = publish(&project, index.path(), &["a", "--skip", "b"]);
    assert_eq!(cx.changes().len(), 1);
    drop(cx);

    // So is naming it for a group which has a published crate.
    fs::write(
        project.home.join("ws/Kick.toml"),
        "[[version_group]]\ncrates = [\"a\", \"b\"]\n",
    )
    .unwrap();

    let cx = publish(&project, index.path(), &["b"]);
    assert_eq!(cx.changes().len(), 1);
    drop(cx);

    assert_eq!(publish_error(&project, &["b", "--no-group"]), error);
    assert_eq!(
        version_error(&project, &["--patch", "b", "--no-group"]),
        error
    );
}

#[test]
fn publish_from_one_repo_needs_no_phrase() {
    let project = Project::new();
    project.add_workspace("ws", &["a", "b", "c"]);
    let index = tempfile::tempdir().unwrap();

    let cx = publish(&project, index.path(), &["a", "b", "c"]);
    assert_eq!(cx.changes().len(), 3);
    assert_eq!(confirm(&cx, false, None).unwrap(), None);
    assert_eq!(confirm(&cx, true, None).unwrap(), None);
    assert_eq!(confirm(&cx, true, Some("publish-1-repos")).unwrap(), None);
    assert!(confirm(&cx, true, Some("publish-3-repos")).is_err());
}

#[test]
fn publish_from_two_repos_needs_phrase() {
    let project = Project::new();
    project.add_workspace("ws", &["a", "b"]);
    let index = tempfile::tempdir().unwrap();

    let cx = publish(&project, index.path(), &[]);

    let error = confirm(&cx, true, None).unwrap_err().report();
    assert!(error.contains("2 repos"), "{error}");
    assert!(error.contains("proj: proj 0.1.0\n"), "{error}");
    assert!(error.contains("ws: a 0.3.0, b 0.3.0\n"), "{error}");
    assert!(
        error.contains("`--allow-dangerous publish-2-repos`"),
        "{error}"
    );

    for wrong in ["publish-1-repos", "publish-3-repos", "publish"] {
        let error = confirm(&cx, true, Some(wrong)).unwrap_err().report();
        assert!(error.contains("ws: a 0.3.0, b 0.3.0\n"), "{error}");
        assert!(
            error.contains("`--allow-dangerous publish-2-repos`"),
            "{error}"
        );
    }

    assert_eq!(confirm(&cx, true, Some("publish-2-repos")).unwrap(), None);

    // Nothing is published without saving, whatever the phrase.
    for allow in [None, Some("publish-3-repos")] {
        assert_eq!(
            confirm(&cx, false, allow).unwrap().as_deref(),
            Some("publish-2-repos")
        );
    }
}

#[test]
fn already_published_crates_do_not_count_as_repos() {
    let project = Project::new();
    project.add_workspace("ws", &["a", "b"]);
    let index = tempfile::tempdir().unwrap();
    crate::cli::index::write_for_test(&real(), index.path(), "proj", &[("0.1.0", false)]);

    let cx = publish(&project, index.path(), &[]);
    assert_eq!(cx.changes().len(), 2);
    assert_eq!(confirm(&cx, true, None).unwrap(), None);
    assert!(confirm(&cx, true, Some("publish-2-repos")).is_err());
}

#[test]
fn publish_dry_run_needs_no_phrase() {
    let project = Project::new();
    project.add_workspace("ws", &["a"]);
    let index = tempfile::tempdir().unwrap();

    let cx = publish(&project, index.path(), &["--dry-run"]);

    for save in [false, true] {
        assert_eq!(
            confirm(&cx, save, None).unwrap().as_deref(),
            Some("publish-2-repos")
        );
    }
}

#[test]
fn staged_publishes_need_phrase() {
    let project = Project::new();
    project.add_workspace("ws", &["a", "b"]);
    let index = tempfile::tempdir().unwrap();
    let file = project.changes_file(false);

    let cx = publish(&project, index.path(), &[]);
    file.save(&cx.changes(), &cx.overlay.expected()).unwrap();

    let ((), cx) = project.with_cx(|r| crate::cli::changes::entry(&r.cx, &file));

    let error = confirm(&cx, true, None).unwrap_err().report();
    assert!(error.contains("ws: a 0.3.0, b 0.3.0\n"), "{error}");
    assert_eq!(confirm(&cx, true, Some("publish-2-repos")).unwrap(), None);

    // What has already been published doesn't count.
    for change in cx.changes_mut().iter_mut() {
        if let super::Change::Publish { name, .. } = &change.change {
            change.written = name == "proj";
        }
    }

    assert_eq!(confirm(&cx, true, None).unwrap(), None);
}

#[test]
fn staged_publishes_in_unknown_repos_are_counted() {
    let project = Project::new();
    project.add_workspace("ws", &["a"]);
    let index = tempfile::tempdir().unwrap();
    let file = project.changes_file(false);

    let cx = publish(&project, index.path(), &[]);
    file.save(&cx.changes(), &cx.overlay.expected()).unwrap();

    // Both repos are gone from the configuration.
    let config = project.dir.path().join("config/kick/Kick.toml");
    fs::write(&config, "[repo.\"~/other\"]\n").unwrap();

    let ((), cx) = project.with_cx(|r| crate::cli::changes::entry(&r.cx, &file));

    let error = confirm(&cx, true, None).unwrap_err().report();
    assert!(error.contains("proj: proj\n"), "{error}");
    assert!(error.contains("ws/a: a\n"), "{error}");
    assert!(error.contains("publish-2-repos"), "{error}");
}

#[test]
fn staged_publishes_are_not_counted_as_an_enclosing_repo() {
    let project = Project::new();
    project.add_workspace("ws", &["a"]);
    let index = tempfile::tempdir().unwrap();
    let file = project.changes_file(false);

    let cx = publish(&project, index.path(), &[]);
    file.save(&cx.changes(), &cx.overlay.expected()).unwrap();

    // Only the directory holding both repos is still configured.
    let config = project.dir.path().join("config/kick/Kick.toml");
    fs::write(
        &config,
        "[repo.\"~\"]\nurl = \"https://github.com/example/home\"\n",
    )
    .unwrap();

    let ((), cx) = project.with_cx(|r| crate::cli::changes::entry(&r.cx, &file));
    assert_eq!(cx.repos().count(), 1);

    let error = confirm(&cx, true, None).unwrap_err().report();
    assert!(error.contains("proj: proj\n"), "{error}");
    assert!(error.contains("ws/a: a\n"), "{error}");
    assert!(error.contains("publish-2-repos"), "{error}");
}

/// Commit the project to a git repo of its own, along with the files
/// `notes.txt` and `other.txt`.
fn init_git(project: &Project) {
    fs::write(project.path("notes.txt"), "notes\n").unwrap();
    fs::write(project.path("other.txt"), "other\n").unwrap();

    init_repo(&project.path(""));
}

/// Make `dir` a git repository with everything in it committed.
fn init_repo(dir: &Path) {
    git(dir, &["init", "-q"]);

    for (key, value) in [
        ("user.name", "test"),
        ("user.email", "test@example.com"),
        ("commit.gpgsign", "false"),
        ("tag.gpgsign", "false"),
        ("core.hooksPath", ".git/hooks"),
    ] {
        git(dir, &["config", key, value]);
    }

    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", "initial"]);
}

/// The lines git prints in the project.
fn git_lines(project: &Project, args: &[&str]) -> Vec<String> {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(project.path(""))
        .output()
        .unwrap();

    assert!(output.status.success(), "git {args:?}");

    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// The message of the last commit and the files in it.
fn last_commit(project: &Project) -> (String, Vec<String>) {
    let mut lines = git_lines(project, &["log", "-1", "--name-only", "--format=%s"]);
    let message = lines.remove(0);
    lines.retain(|line| !line.is_empty());
    (message, lines)
}

/// Apply the changes, returning what was logged and how many failed.
fn apply_logged(cx: &Ctxt<'_>, save: bool, partial: bool) -> (String, usize) {
    let log = tempfile::NamedTempFile::new().unwrap();

    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(Arc::new(log.reopen().unwrap()))
        .finish();

    let (_, failed) = tracing::subscriber::with_default(subscriber, || apply(cx, save, partial));

    (fs::read_to_string(log.path()).unwrap(), failed)
}

const RELEASE: &[&str] = &["--minor", "--no-check", "--commit"];

#[test]
fn release_commit_leaves_out_unrelated_changes() {
    let project = Project::new();
    init_git(&project);

    fs::write(project.path("notes.txt"), "edited\n").unwrap();
    fs::write(project.path("other.txt"), "staged\n").unwrap();
    git(&project.path(""), &["add", "other.txt"]);
    fs::write(project.path("untracked.txt"), "untracked\n").unwrap();

    let ((), cx) = project.with_cx(|r| crate::cli::version::entry(r, &version(RELEASE)));

    let warning = "which kick did not write out of the commit: notes.txt, other.txt\n";

    let (log, failed) = apply_logged(&cx, false, false);
    assert_eq!(failed, 0, "{log}");
    assert!(log.contains(warning), "{log}");
    assert!(log.contains("Would make commit `Release 0.2.0`"), "{log}");
    assert_eq!(last_commit(&project).0, "initial");

    let (log, failed) = apply_logged(&cx, true, false);
    assert_eq!(failed, 0, "{log}");
    assert!(log.contains(warning), "{log}");

    let (message, files) = last_commit(&project);
    assert_eq!(message, "Release 0.2.0");
    assert_eq!(files, ["Cargo.toml", "src/lib.rs"]);
    assert_eq!(git_lines(&project, &["tag", "--points-at"]), ["0.2.0"]);

    // What was left out is as it was, staged or not.
    assert_eq!(
        git_lines(&project, &["status", "--porcelain"]),
        [" M notes.txt", "M  other.txt", "?? untracked.txt"]
    );
}

/// Other edits in a file kick writes are part of the commit.
#[test]
fn release_commit_has_whole_files() {
    let project = Project::new();
    init_git(&project);

    let lib = format!("{LIB_RS}\npub fn other() {{}}\n");
    fs::write(project.path("src/lib.rs"), lib).unwrap();

    let ((), cx) = project.with_cx(|r| crate::cli::version::entry(r, &version(RELEASE)));
    let (log, failed) = apply_logged(&cx, true, false);
    assert_eq!(failed, 0, "{log}");
    assert!(!log.contains("out of the commit"), "{log}");
    assert_eq!(last_commit(&project).1, ["Cargo.toml", "src/lib.rs"]);
    assert!(git_lines(&project, &["status", "--porcelain"]).is_empty());
}

#[test]
fn release_commit_has_fixes_from_check() {
    let project = Project::new();
    init_git(&project);
    fs::write(project.path("notes.txt"), "edited\n").unwrap();

    let ((), cx) =
        project.with_cx(|r| crate::cli::version::entry(r, &version(&["--minor", "--commit"])));
    let (log, failed) = apply_logged(&cx, true, false);
    assert_eq!(failed, 0, "{log}");

    let (_, files) = last_commit(&project);
    assert_eq!(files, ["Cargo.toml", "README.md", "src/lib.rs"]);
}

/// A readme which kick generates is in the commit whose manifest refers to it.
#[test]
fn release_commit_has_created_files() {
    let project = Project::new();
    fs::remove_file(project.path("README.md")).unwrap();
    init_git(&project);
    fs::write(project.path("untracked.txt"), "untracked\n").unwrap();

    let ((), cx) =
        project.with_cx(|r| crate::cli::version::entry(r, &version(&["--minor", "--commit"])));

    let (log, failed) = apply_logged(&cx, false, false);
    assert_eq!(failed, 0, "{log}");
    assert!(!log.contains("out of the commit"), "{log}");

    let (log, failed) = apply_logged(&cx, true, false);
    assert_eq!(failed, 0, "{log}");
    assert!(!log.contains("out of the commit"), "{log}");

    let (_, files) = last_commit(&project);
    assert_eq!(files, ["Cargo.toml", "README.md", "src/lib.rs"]);
    assert_eq!(
        git_lines(&project, &["show", "0.2.0:README.md"]).join("\n"),
        project.read("README.md").trim_end()
    );
    assert_eq!(
        git_lines(&project, &["status", "--porcelain"]),
        ["?? untracked.txt"]
    );
}

/// A created file is still in the commit when an earlier attempt failed after
/// git was told about it.
#[test]
fn release_commit_is_retried_with_created_files() {
    let project = Project::new();
    fs::remove_file(project.path("README.md")).unwrap();
    init_git(&project);

    // Git can't commit without the program which signs the commit.
    let proj = project.path("");
    git(&proj, &["config", "gpg.program", "/nonexistent/gpg"]);
    git(&proj, &["config", "commit.gpgsign", "true"]);

    let ((), cx) =
        project.with_cx(|r| crate::cli::version::entry(r, &version(&["--minor", "--commit"])));

    let (log, failed) = apply_logged(&cx, true, false);
    assert_eq!(failed, 1, "{log}");
    assert!(project.path("README.md").is_file());
    assert_eq!(last_commit(&project).0, "initial");

    git(&proj, &["config", "commit.gpgsign", "false"]);

    let (log, failed) = apply_logged(&cx, true, false);
    assert_eq!(failed, 0, "{log}");

    let (_, files) = last_commit(&project);
    assert_eq!(files, ["Cargo.toml", "README.md", "src/lib.rs"]);
    assert!(git_lines(&project, &["status", "--porcelain"]).is_empty());
}

#[test]
fn release_commit_leaves_out_ignored_files() {
    let project = Project::new();
    fs::remove_file(project.path("README.md")).unwrap();
    fs::write(project.path(".gitignore"), "/README.md\n").unwrap();
    init_git(&project);

    let ((), cx) =
        project.with_cx(|r| crate::cli::version::entry(r, &version(&["--minor", "--commit"])));

    let warning = "Leaving files which git ignores out of the commit: README.md\n";

    let (log, failed) = apply_logged(&cx, false, false);
    assert_eq!(failed, 0, "{log}");
    assert!(log.contains(warning), "{log}");

    let (log, failed) = apply_logged(&cx, true, false);
    assert_eq!(failed, 0, "{log}");
    assert!(log.contains(warning), "{log}");
    assert!(project.path("README.md").is_file());
    assert_eq!(last_commit(&project).1, ["Cargo.toml", "src/lib.rs"]);
}

/// A new file is found in the checkout also when it is reached through a
/// symbolic link, before and after it is written.
#[cfg(unix)]
#[test]
fn release_files_are_found_through_symbolic_links() {
    let project = Project::new();
    fs::write(project.path(".gitignore"), "*.log\nCargo.lock\n").unwrap();
    init_git(&project);

    let link = project.home.join("link");
    std::os::unix::fs::symlink(project.path(""), &link).unwrap();

    let files = ["new/a[b].txt", "new/a.log", "new/Cargo.lock"].map(|path| link.join(path));
    let git = Git::new("git".into());

    let release =
        super::ReleaseFiles::find(&Recorder::new(), &real(), &git, &link, &files).unwrap();
    assert!(release.commit.is_empty());
    assert_eq!(release.ignored, ["new/a.log"]);

    fs::create_dir(project.path("new")).unwrap();

    for path in &files {
        fs::write(path, "").unwrap();
    }

    let release =
        super::ReleaseFiles::find(&Recorder::new(), &real(), &git, &link, &files).unwrap();
    assert_eq!(release.commit, ["new/a[b].txt"]);
    assert_eq!(release.untracked, ["new/a[b].txt"]);
    assert_eq!(release.ignored, ["new/a.log"]);
}

#[test]
fn release_commit_of_workspace_has_lock() {
    let project = Project::new();
    add_sub_crate(&project, "0.1.0");
    let lock = format!("{LOCK}\n[[package]]\nname = \"sub\"\nversion = \"0.1.0\"\n");
    fs::write(project.path("Cargo.lock"), lock).unwrap();
    init_git(&project);
    fs::write(project.path("sub/src/lib.rs"), "// edited\n").unwrap();

    let ((), cx) = project.with_cx(|r| crate::cli::version::entry(r, &version(RELEASE)));
    let (log, failed) = apply_logged(&cx, true, false);
    assert_eq!(failed, 0, "{log}");
    assert!(log.contains("out of the commit: sub/src/lib.rs\n"), "{log}");

    let (_, files) = last_commit(&project);
    assert_eq!(
        files,
        ["Cargo.lock", "Cargo.toml", "src/lib.rs", "sub/Cargo.toml"]
    );
}

/// The files saved by an attempt whose commit failed are in the commit once
/// it is made from the staged changes.
#[test]
fn release_commit_is_retried_with_saved_files() {
    let project = Project::new();
    init_git(&project);
    fs::write(project.path("notes.txt"), "edited\n").unwrap();

    // Git refuses to commit while something else holds the lock on its index.
    let lock = project.path(".git/index.lock");
    fs::write(&lock, "").unwrap();

    let changes_file = project.changes_file(false);

    let ((), cx) = project.with_cx(|r| crate::cli::version::entry(r, &version(RELEASE)));
    let (log, failed) = apply_logged(&cx, true, false);
    assert_eq!(failed, 1, "{log}");
    assert!(log.contains("index.lock"), "{log}");
    assert!(project.read("Cargo.toml").contains("version = \"0.2.0\""));
    assert_eq!(last_commit(&project).0, "initial");
    changes_file
        .save(&cx.changes(), &cx.overlay.expected())
        .unwrap();
    drop(cx);

    fs::remove_file(&lock).unwrap();

    let ((), cx) = project.with_cx(|r| crate::cli::changes::entry(&r.cx, &changes_file));
    let (log, failed) = apply_logged(&cx, true, false);
    assert_eq!(failed, 0, "{log}");
    assert!(log.contains("out of the commit: notes.txt\n"), "{log}");

    let (message, files) = last_commit(&project);
    assert_eq!(message, "Release 0.2.0");
    assert_eq!(files, ["Cargo.toml", "src/lib.rs"]);
}

/// A file which `--partial` does not save since it was edited after its change
/// was staged is not committed.
#[test]
fn release_commit_leaves_out_unsaved_files() {
    let project = Project::new();
    init_git(&project);

    let ((), cx) = project.with_cx(|r| crate::cli::version::entry(r, &version(RELEASE)));
    fs::write(project.path("src/lib.rs"), "// edited\n").unwrap();

    let (log, failed) = apply_logged(&cx, true, true);
    assert_eq!(failed, 1, "{log}");
    assert!(log.contains("out of the commit: src/lib.rs\n"), "{log}");
    assert_eq!(last_commit(&project).1, ["Cargo.toml"]);
}

/// Files are written through symbolic links, so what one points to is
/// committed.
#[cfg(unix)]
#[test]
fn release_commit_follows_symbolic_links() {
    let project = Project::new();
    fs::rename(project.path("src/lib.rs"), project.path("actual.rs")).unwrap();
    std::os::unix::fs::symlink("../actual.rs", project.path("src/lib.rs")).unwrap();
    init_git(&project);

    let ((), cx) = project.with_cx(|r| crate::cli::version::entry(r, &version(RELEASE)));
    let (log, failed) = apply_logged(&cx, true, false);
    assert_eq!(failed, 0, "{log}");
    assert_eq!(last_commit(&project).1, ["Cargo.toml", "actual.rs"]);
}

#[test]
fn release_with_existing_tag_changes_nothing() {
    let project = Project::new();
    init_git(&project);
    git(&project.path(""), &["tag", "0.2.0"]);

    let ((), cx) = project.with_cx(|r| crate::cli::version::entry(r, &version(RELEASE)));
    assert_eq!(failed_repos(&cx), ["proj"]);
    assert!(cx.changes().is_empty());
    assert!(pending_files(&project, &cx).is_empty());

    let error = super::check_release_tags(
        &Recorder::new(),
        &cx,
        RelativePath::new("proj"),
        &semver::Version::new(0, 2, 0),
        &[],
        &[],
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("since it would make tags which already exist: `0.2.0`"),
        "{error}"
    );
}

/// A tag made after the release was staged stops it before the commit.
#[test]
fn release_with_tag_made_since_staged_is_not_committed() {
    let project = Project::new();
    init_git(&project);
    let proj = project.path("");

    let ((), cx) = project.with_cx(|r| crate::cli::version::entry(r, &version(RELEASE)));
    git(&proj, &["tag", "0.2.0"]);

    for save in [false, true] {
        let (log, failed) = apply_logged(&cx, save, false);
        assert_eq!(failed, 1, "{log}");
        assert!(log.contains("already exist: `0.2.0`"), "{log}");
        assert_eq!(last_commit(&project).0, "initial");
    }

    git(&proj, &["tag", "-d", "0.2.0"]);

    let (log, failed) = apply_logged(&cx, true, false);
    assert_eq!(failed, 0, "{log}");
    assert_eq!(last_commit(&project).0, "Release 0.2.0");
    assert_eq!(git_lines(&project, &["tag", "--points-at"]), ["0.2.0"]);
}

/// The commit is not made again, and neither are the tags which were made.
#[test]
fn release_whose_tag_failed_is_resumed() {
    let project = Project::new();
    add_sub_crate(&project, "0.3.0");
    init_git(&project);
    let proj = project.path("");

    // Git can't make a tag which is a directory of other tags.
    git(&proj, &["tag", "sub-0.4.0/other"]);

    let changes_file = project.changes_file(false);

    let ((), cx) = project.with_cx(|r| crate::cli::version::entry(r, &version(RELEASE)));
    let (log, failed) = apply_logged(&cx, true, false);
    assert_eq!(failed, 1, "{log}");
    assert_eq!(last_commit(&project).0, "Release proj-0.2.0, sub-0.4.0");
    assert_eq!(git_lines(&project, &["tag", "--points-at"]), ["proj-0.2.0"]);
    changes_file
        .save(&cx.changes(), &cx.overlay.expected())
        .unwrap();
    drop(cx);

    let head = git_lines(&project, &["rev-parse", "HEAD"]);
    git(&proj, &["tag", "-d", "sub-0.4.0/other"]);

    let ((), cx) = project.with_cx(|r| crate::cli::changes::entry(&r.cx, &changes_file));

    let (log, failed) = apply_logged(&cx, false, false);
    assert_eq!(failed, 0, "{log}");
    assert!(log.contains("0.4.0` is already made"), "{log}");
    assert!(log.contains("Would make tag `sub-0.4.0`"), "{log}");
    assert!(!log.contains("Would make tag `proj-0.2.0`"), "{log}");

    let (log, failed) = apply_logged(&cx, true, false);
    assert_eq!(failed, 0, "{log}");
    assert_eq!(git_lines(&project, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        git_lines(&project, &["tag", "--points-at"]),
        ["proj-0.2.0", "sub-0.4.0"]
    );
}

#[test]
fn release_whose_tag_failed_is_resumed_by_version() {
    const EXACT: &[&str] = &["--exact", "0.2.0", "--no-check", "--commit"];

    let project = Project::new();
    init_git(&project);
    let proj = project.path("");
    git(&proj, &["tag", "0.2.0/other"]);

    let ((), cx) = project.with_cx(|r| crate::cli::version::entry(r, &version(RELEASE)));
    let (log, failed) = apply_logged(&cx, true, false);
    assert_eq!(failed, 1, "{log}");
    assert_eq!(last_commit(&project).0, "Release 0.2.0");
    drop(cx);

    git(&proj, &["tag", "-d", "0.2.0/other"]);

    // A tag of another commit is still in the way.
    git(&proj, &["tag", "0.2.0", "HEAD~"]);
    let ((), cx) = project.with_cx(|r| crate::cli::version::entry(r, &version(EXACT)));
    assert_eq!(failed_repos(&cx), ["proj"]);
    drop(cx);
    git(&proj, &["tag", "-d", "0.2.0"]);

    let head = git_lines(&project, &["rev-parse", "HEAD"]);

    // Once it is all made there is nothing left to do.
    for _ in 0..2 {
        let ((), cx) = project.with_cx(|r| crate::cli::version::entry(r, &version(EXACT)));
        let (log, failed) = apply_logged(&cx, true, false);
        assert_eq!(failed, 0, "{log}");
        assert_eq!(git_lines(&project, &["rev-parse", "HEAD"]), head);
        assert_eq!(git_lines(&project, &["tag", "--points-at"]), ["0.2.0"]);
    }
}

/// A commit which only has the message of the release is not tagged while the
/// new version is yet to be saved.
#[test]
fn release_is_not_resumed_without_its_version() {
    let project = Project::new();
    init_git(&project);

    let ((), cx) = project.with_cx(|r| crate::cli::version::entry(r, &version(RELEASE)));

    fs::write(project.path("src/lib.rs"), "// edited\n").unwrap();
    fs::write(
        project.path("Cargo.toml"),
        format!("{}\n", project.read("Cargo.toml")),
    )
    .unwrap();
    git(
        &project.path(""),
        &["commit", "-q", "-a", "-m", "Release 0.2.0"],
    );

    let (log, failed) = apply_logged(&cx, true, true);
    assert!(failed > 0, "{log}");
    assert!(log.contains("kick wrote no changes to commit"), "{log}");
    assert!(git_lines(&project, &["tag"]).is_empty());
}

/// Without any file written by kick there is nothing to commit, rather than
/// everything else.
#[test]
fn release_commit_without_written_files_fails() {
    let project = Project::new();
    init_git(&project);
    fs::write(project.path("notes.txt"), "edited\n").unwrap();

    let ((), cx) = project.with_cx(|r| {
        r.cx.change(super::Change::ReleaseCommit {
            path: "proj".into(),
            version: semver::Version::new(0, 2, 0),
            packages: Vec::new(),
            manifests: vec![super::ReleaseManifest {
                path: "proj/Cargo.toml".into(),
                workspace: None,
                version: semver::Version::new(0, 2, 0),
            }],
            tag_only: false,
        })
    });

    let (log, failed) = apply_logged(&cx, true, false);
    assert_eq!(failed, 1, "{log}");
    assert!(log.contains("kick wrote no changes to commit"), "{log}");
    assert_eq!(last_commit(&project).0, "initial");
    assert!(git_lines(&project, &["tag"]).is_empty());
}

/// Set the exact version `set` and release it, without checking the repo.
fn release_exact<'a>(project: &'a Project, set: &str) -> Ctxt<'a> {
    let args = ["--exact", set, "--no-check", "--commit"];
    let ((), cx) = project.with_cx(|r| crate::cli::version::entry(r, &version(&args)));
    cx
}

/// The descriptions of the staged releases.
fn described_releases(cx: &Ctxt<'_>) -> Vec<String> {
    cx.changes()
        .iter()
        .filter(|c| matches!(c.change, Change::ReleaseCommit { .. }))
        .map(|c| c.change.to_string())
        .collect()
}

#[test]
fn release_of_exact_crate_is_per_crate() {
    for (set, tag) in [("sub=0.2.0", "sub-0.2.0"), ("proj=0.2.0", "proj-0.2.0")] {
        let project = Project::new();
        add_sub_crate(&project, "0.1.0");
        init_git(&project);

        let cx = release_exact(&project, set);
        let (log, failed) = apply_logged(&cx, true, false);
        assert_eq!(failed, 0, "{log}");
        assert_eq!(last_commit(&project).0, format!("Release {tag}"));
        assert_eq!(git_lines(&project, &["tag"]), [tag]);
    }
}

/// A version which is already committed is released by tagging the last commit,
/// also of a crate which is not the primary one.
#[test]
fn release_of_committed_version_tags_head() {
    for (set, tag) in [("sub=0.1.0", "sub-0.1.0"), ("proj=0.1.0", "proj-0.1.0")] {
        let project = Project::new();
        add_sub_crate(&project, "0.1.0");
        init_git(&project);
        fs::write(project.path("notes.txt"), "edited\n").unwrap();
        let head = git_lines(&project, &["rev-parse", "HEAD"]);

        let cx = release_exact(&project, set);
        assert_eq!(
            described_releases(&cx),
            [format!("proj: Tag `HEAD` as `{tag}`")]
        );

        let (log, failed) = apply_logged(&cx, false, false);
        assert_eq!(failed, 0, "{log}");
        assert!(log.contains("would tag `HEAD`"), "{log}");
        assert!(log.contains(&format!("Would make tag `{tag}`")), "{log}");
        assert!(!log.contains("Would make commit"), "{log}");
        assert!(git_lines(&project, &["tag"]).is_empty());
        drop(cx);

        // Once it is tagged there is nothing left to do.
        for _ in 0..2 {
            let cx = release_exact(&project, set);
            let (log, failed) = apply_logged(&cx, true, false);
            assert_eq!(failed, 0, "{log}");
            assert_eq!(git_lines(&project, &["rev-parse", "HEAD"]), head);
            assert_eq!(git_lines(&project, &["tag", "--points-at"]), [tag]);
        }
    }
}

#[test]
fn release_of_committed_version_of_only_crate_is_bare() {
    let project = Project::new();
    init_git(&project);

    let cx = release_exact(&project, "proj=0.1.0");
    let (log, failed) = apply_logged(&cx, true, false);
    assert_eq!(failed, 0, "{log}");
    assert_eq!(last_commit(&project).0, "initial");
    assert_eq!(git_lines(&project, &["tag", "--points-at"]), ["0.1.0"]);
}

#[test]
fn release_of_committed_workspace_version_tags_head() {
    let project = Project::new();
    fs::write(
        project.path("Cargo.toml"),
        "[workspace]\n\
         members = [\"sub\"]\n\
         \n\
         [workspace.package]\n\
         version = \"0.1.0\"\n\
         \n\
         [package]\n\
         name = \"proj\"\n\
         version.workspace = true\n\
         edition = \"2024\"\n",
    )
    .unwrap();
    fs::create_dir_all(project.path("sub/src")).unwrap();
    fs::write(project.path("sub/src/lib.rs"), "").unwrap();
    fs::write(
        project.path("sub/Cargo.toml"),
        "[package]\nname = \"sub\"\nversion.workspace = true\nedition = \"2024\"\n",
    )
    .unwrap();
    init_git(&project);

    let cx = release_exact(&project, "sub=0.1.0");
    let (log, failed) = apply_logged(&cx, true, false);
    assert_eq!(failed, 0, "{log}");
    assert_eq!(last_commit(&project).0, "initial");
    assert_eq!(git_lines(&project, &["tag", "--points-at"]), ["0.1.0"]);
}

#[test]
fn release_of_committed_version_is_refused_with_modified_manifest() {
    let project = Project::new();
    init_git(&project);
    fs::write(
        project.path("Cargo.toml"),
        format!("{}\n", project.read("Cargo.toml")),
    )
    .unwrap();

    let cx = release_exact(&project, "0.1.0");
    let (log, failed) = apply_logged(&cx, true, false);
    assert_eq!(failed, 1, "{log}");
    assert!(log.contains("kick wrote no changes to commit"), "{log}");
    assert!(git_lines(&project, &["tag"]).is_empty());
}

#[test]
fn release_of_committed_version_is_refused_with_tag_of_another_commit() {
    let project = Project::new();
    init_git(&project);
    let proj = project.path("");
    git(&proj, &["tag", "0.1.0"]);
    git(&proj, &["commit", "-q", "--allow-empty", "-m", "next"]);

    let cx = release_exact(&project, "0.1.0");
    assert_eq!(failed_repos(&cx), ["proj"]);
    assert!(cx.changes().is_empty());
}

/// What `HEAD` has is looked at again when the tag is made.
#[test]
fn release_of_committed_version_is_refused_once_head_has_another() {
    let project = Project::new();
    init_git(&project);

    let cx = release_exact(&project, "0.1.0");

    let manifest = project.read("Cargo.toml").replace("0.1.0", "0.1.1");
    fs::write(project.path("Cargo.toml"), manifest).unwrap();
    git(&project.path(""), &["commit", "-q", "-a", "-m", "next"]);

    let (log, failed) = apply_logged(&cx, true, false);
    assert_eq!(failed, 1, "{log}");
    assert!(log.contains("kick wrote no changes to commit"), "{log}");
    assert!(git_lines(&project, &["tag"]).is_empty());
}

/// Fixes from the check are something to commit, even if the version is not.
#[test]
fn release_of_committed_version_commits_fixes_from_check() {
    let project = Project::new();
    init_git(&project);

    let args = ["--exact", "0.1.0", "--commit"];
    let ((), cx) = project.with_cx(|r| crate::cli::version::entry(r, &version(&args)));
    assert_eq!(
        described_releases(&cx),
        ["proj: Release commit `Release 0.1.0`"]
    );

    let (log, failed) = apply_logged(&cx, true, false);
    assert_eq!(failed, 0, "{log}");
    assert_eq!(last_commit(&project).0, "Release 0.1.0");
    assert_eq!(git_lines(&project, &["tag", "--points-at"]), ["0.1.0"]);
}

#[test]
fn release_with_same_tags_head() {
    let project = Project::new();
    init_git(&project);
    let head = git_lines(&project, &["rev-parse", "HEAD"]);

    let args = ["--same", "--no-check", "--commit"];
    let ((), cx) = project.with_cx(|r| crate::cli::version::entry(r, &version(&args)));
    assert_eq!(described_releases(&cx), ["proj: Tag `HEAD` as `0.1.0`"]);

    let (log, failed) = apply_logged(&cx, false, false);
    assert_eq!(failed, 0, "{log}");
    assert!(log.contains("would tag `HEAD`"), "{log}");
    assert!(log.contains("Would make tag `0.1.0`"), "{log}");
    assert!(!log.contains("Would make commit"), "{log}");
    assert!(git_lines(&project, &["tag"]).is_empty());
    drop(cx);

    for _ in 0..2 {
        let ((), cx) = project.with_cx(|r| crate::cli::version::entry(r, &version(&args)));
        let (log, failed) = apply_logged(&cx, true, false);
        assert_eq!(failed, 0, "{log}");
        assert_eq!(git_lines(&project, &["rev-parse", "HEAD"]), head);
        assert_eq!(git_lines(&project, &["tag", "--points-at"]), ["0.1.0"]);
    }
}

#[test]
fn release_with_same_tags_per_crate_and_mixed_versions() {
    let project = Project::new();
    add_sub_crate(&project, "0.3.0");
    init_git(&project);
    let head = git_lines(&project, &["rev-parse", "HEAD"]);

    // Naming one crate tags only that crate.
    let ((), cx) = project.with_cx(|r| {
        crate::cli::version::entry(r, &version(&["--same", "sub", "--no-check", "--commit"]))
    });
    let (log, failed) = apply_logged(&cx, true, false);
    assert_eq!(failed, 0, "{log}");
    assert_eq!(git_lines(&project, &["rev-parse", "HEAD"]), head);
    assert_eq!(git_lines(&project, &["tag", "--points-at"]), ["sub-0.3.0"]);
    drop(cx);

    // Releasing all crates with distinct versions tags each missing one.
    let ((), cx) = project.with_cx(|r| {
        crate::cli::version::entry(r, &version(&["--same", "--no-check", "--commit"]))
    });
    let (log, failed) = apply_logged(&cx, true, false);
    assert_eq!(failed, 0, "{log}");
    assert_eq!(git_lines(&project, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        git_lines(&project, &["tag", "--points-at"]),
        ["proj-0.1.0", "sub-0.3.0"]
    );
}

#[test]
fn release_of_committed_version_ignores_modified_unrelated_manifest() {
    let project = Project::new();
    add_sub_crate(&project, "0.1.0");
    init_git(&project);
    let head = git_lines(&project, &["rev-parse", "HEAD"]);

    // Modify `sub/Cargo.toml` while leaving `proj/Cargo.toml` clean.
    fs::write(
        project.path("sub/Cargo.toml"),
        format!("{}\n", project.read("sub/Cargo.toml")),
    )
    .unwrap();

    // `proj` is clean in `HEAD`, so it can still be tagged.
    let ((), cx) = project.with_cx(|r| {
        crate::cli::version::entry(r, &version(&["--same", "proj", "--no-check", "--commit"]))
    });
    let (log, failed) = apply_logged(&cx, true, false);
    assert_eq!(failed, 0, "{log}");
    assert_eq!(git_lines(&project, &["rev-parse", "HEAD"]), head);
    assert_eq!(git_lines(&project, &["tag", "--points-at"]), ["proj-0.1.0"]);
    drop(cx);

    // `sub` has a modified manifest, so it is still refused.
    let ((), cx) = project.with_cx(|r| {
        crate::cli::version::entry(r, &version(&["--same", "sub", "--no-check", "--commit"]))
    });
    let (log, failed) = apply_logged(&cx, true, false);
    assert_eq!(failed, 1, "{log}");
    assert!(log.contains("kick wrote no changes to commit"), "{log}");
    assert_eq!(git_lines(&project, &["tag", "--points-at"]), ["proj-0.1.0"]);
}

#[test]
fn release_with_same_and_patch_commits_and_tags_both() {
    let project = Project::new();
    add_sub_crate(&project, "0.3.0");
    init_git(&project);

    let args = ["--same", "proj", "--patch", "sub", "--no-check", "--commit"];
    let ((), cx) = project.with_cx(|r| crate::cli::version::entry(r, &version(&args)));
    let (log, failed) = apply_logged(&cx, true, false);
    assert_eq!(failed, 0, "{log}");
    assert_eq!(last_commit(&project).0, "Release proj-0.1.0, sub-0.3.1");
    assert_eq!(
        git_lines(&project, &["tag", "--points-at"]),
        ["proj-0.1.0", "sub-0.3.1"]
    );
}

#[test]
fn release_with_same_and_pre_only_is_refused() {
    let project = Project::new();
    init_git(&project);

    for args in [
        &["--same", "--pre", "rc.1", "--no-check", "--commit"][..],
        &["--same", "proj", "--pre", "rc.1", "--no-check", "--commit"][..],
    ] {
        let error = version_error(&project, args);
        assert!(
            error.contains("`--same` cannot be combined with `--pre`"),
            "{error}"
        );
    }
}

/// Publishes to nowhere, recording what it was asked to do.
#[cfg(unix)]
#[derive(Default)]
struct FakeCargo {
    /// The crates which fail to publish, and those already published.
    fail: Vec<&'static str>,
    exists: Vec<&'static str>,
    /// Interrupt kick while this crate is published.
    interrupt: Option<(&'static str, Arc<AtomicBool>)>,
    /// Files which are appended to while a crate is published.
    changes: Vec<(&'static str, PathBuf)>,
    /// The command for each crate, and the manifest it was run with.
    ran: Arc<Mutex<Vec<(String, String)>>>,
}

#[cfg(unix)]
impl super::Cargo for FakeCargo {
    fn build_trug_module(
        &mut self,
        _: &fanfare::Scope,
        _: &Path,
        name: &str,
        wasm: &relative_path::RelativePathBuf,
    ) -> Result<()> {
        let mut ran = self.ran.lock().unwrap();
        ran.push((format!("build {name} {wasm}"), String::new()));
        Ok(())
    }

    fn publish(
        &mut self,
        scope: &fanfare::Scope,
        command: &mut crate::process::Command,
        name: &str,
    ) -> Result<crate::cli::publish::CargoPublish> {
        use std::os::unix::process::ExitStatusExt;
        use std::process::ExitStatus;
        use std::sync::atomic::Ordering;

        let line = command.command_line(crate::shell::Shell::Bash);
        let (dir, line) = line.split_once(" && ").unwrap();
        let dir = Path::new(dir.strip_prefix("(cd ").unwrap());

        let mut ran = self.ran.lock().unwrap();
        ran.push((
            line.trim_end_matches(')').to_owned(),
            fs::read_to_string(dir.join("Cargo.toml")).unwrap_or_default(),
        ));

        if let Some((interrupt, term)) = &self.interrupt
            && *interrupt == name
        {
            term.store(true, Ordering::SeqCst);
        }

        for (_, path) in self.changes.iter().filter(|(c, _)| *c == name) {
            let content = fs::read_to_string(path).unwrap_or_default();
            fs::write(path, content + "# changed\n").unwrap();
        }

        let already_exists = self.exists.contains(&name);
        let ok = !already_exists && !self.fail.contains(&name);

        if !ok {
            crate::process::command_failed(scope, "exit code 101", b"error: no\n");
        }

        Ok(crate::cli::publish::CargoPublish {
            status: ExitStatus::from_raw(if ok { 0 } else { 101 << 8 }),
            already_exists,
        })
    }
}

#[cfg(unix)]
fn publish_change(dir: &str, depends_on: &[&str]) -> super::Change {
    super::Change::Publish {
        name: dir.rsplit('/').next().unwrap().to_owned(),
        manifest_dir: dir.into(),
        dry_run: false,
        no_verify: None,
        allow_dirty: None,
        remove_dev: false,
        args: Vec::new(),
        circular_dev: Vec::new(),
        depends_on: depends_on.iter().map(|d| d.to_string()).collect(),
        trug_wasm: None,
    }
}

/// What a repo of `project` is called.
fn repo(project: &Project, name: &str) -> String {
    project.home.join(name).display().to_string()
}

/// How each step of `node` ended, and its result.
fn told<'a>(node: &DescribedNode<'a>) -> Vec<(&'a str, Outcome<'a>, Option<&'a str>)> {
    let steps = node.steps();
    let steps = steps.iter();
    steps.map(|s| (s.name(), s.outcome(), s.result())).collect()
}

/// Publish with a fake cargo, returning what was shown and then written, and
/// how many failed.
#[cfg(unix)]
fn apply_publish(
    project: &Project,
    cx: &Ctxt<'_>,
    cargo: FakeCargo,
) -> (terminal::Shown, String, usize) {
    let ((output, failed), shown) = terminal::capture(0, |scope| {
        let mut o = NoColor::new(Vec::new());
        let failed = super::apply_changes_with(scope, &mut o, cx, true, false, cargo).unwrap();
        (String::from_utf8(o.into_inner()).unwrap(), failed)
    });

    let home = format!("{}/", project.home.display());
    (shown, output.replace(&home, ""), failed)
}

#[cfg(unix)]
#[test]
fn publish_tells_what_went_out() {
    let project = Project::new();
    project.add_workspace("ws", &["a", "b", "c", "d", "e"]);
    project.add_workspace("other", &["f"]);

    let ((), cx) = project.with_cx(|r| {
        r.cx.change(publish_change("ws/a", &[]))?;
        r.cx.change(publish_change("ws/b", &["a"]))?;
        // Repos are published in the order they were staged, even interleaved.
        r.cx.change(publish_change("other/f", &[]))?;
        r.cx.change(publish_change("ws/c", &["b"]))?;
        r.cx.change(publish_change("ws/d", &["c"]))?;
        r.cx.change(publish_change("ws/e", &["a"]))
    });

    let cargo = FakeCargo {
        fail: vec!["b"],
        exists: vec!["a"],
        ..FakeCargo::default()
    };

    let ran = cargo.ran.clone();
    let (shown, output, failed) = apply_publish(&project, &cx, cargo);

    assert_eq!(failed, 3);
    assert_eq!(ran.lock().unwrap().len(), 4);

    let publish = shown.group("publish");
    let ws = publish.task(repo(&project, "ws"));
    assert_eq!(ws.outcome(), Outcome::Failed);
    assert_eq!(
        ws.result(),
        Some("1 published, 1 already published, 1 failed, 2 not published")
    );
    assert_eq!(
        told(&ws),
        [
            (
                "publishing a 0.3.0",
                Outcome::Ok,
                Some("1/5 · already published, skipped")
            ),
            ("publishing b 0.3.0", Outcome::Failed, Some("exit code 101")),
            (
                "publishing c 0.3.0",
                Outcome::Failed,
                Some("not published, since `b` was not")
            ),
            (
                "publishing d 0.3.0",
                Outcome::Failed,
                Some("not published, since `c` was not")
            ),
            ("publishing e 0.3.0", Outcome::Ok, Some("5/5 · published")),
        ]
    );
    assert_eq!(ws.step("publishing b 0.3.0").output(), b"error: no\n");

    let other = publish.task(repo(&project, "other"));
    assert_eq!(other.outcome(), Outcome::Ok);
    assert_eq!(other.result(), Some("1 published"));
    assert_eq!(
        told(&other),
        [("publishing f 0.3.0", Outcome::Ok, Some("published"))]
    );

    assert_eq!(
        output,
        "Published (2 crates):\n\
         \x20 other: f 0.3.0\n\
         \x20 ws: e 0.3.0\n\
         Skipped, already published (1 crate):\n\
         \x20 ws: a 0.3.0\n\
         Failed to publish (1 crate):\n\
         \x20 ws: b 0.3.0, exit code 101\n\
         Did not publish (2 crates):\n\
         \x20 ws: c 0.3.0, since `b` was not published\n\
         \x20 ws: d 0.3.0, since `c` was not published\n"
    );

    let written = cx.changes().iter().map(|c| c.written).collect::<Vec<_>>();
    assert_eq!(written, [true, false, true, false, false, true]);
}

#[cfg(unix)]
#[test]
fn interrupted_publish_stops_between_crates() {
    let project = Project::new();
    project.add_workspace("ws", &["a", "b", "c"]);

    let ((), cx) = project.with_cx(|r| {
        r.cx.change(publish_change("ws/a", &[]))?;
        r.cx.change(publish_change("ws/b", &["a"]))?;
        r.cx.change(publish_change("ws/c", &["b"]))
    });

    let cargo = FakeCargo {
        interrupt: Some(("a", cx.term.clone())),
        ..FakeCargo::default()
    };

    let ran = cargo.ran.clone();
    let (shown, output, failed) = apply_publish(&project, &cx, cargo);

    assert_eq!(failed, 2);
    assert_eq!(ran.lock().unwrap().len(), 1);

    let ws = shown.group("publish").task(repo(&project, "ws"));
    assert_eq!(ws.outcome(), Outcome::Failed);
    assert_eq!(ws.result(), Some("1 published, 2 not published"));

    let interrupted = Some("not published, since kick was interrupted");
    assert_eq!(
        told(&ws),
        [
            ("publishing a 0.3.0", Outcome::Ok, Some("1/3 · published")),
            ("publishing b 0.3.0", Outcome::Failed, interrupted),
            ("publishing c 0.3.0", Outcome::Failed, interrupted),
        ]
    );

    assert_eq!(
        output,
        "Published (1 crate):\n\
         \x20 ws: a 0.3.0\n\
         Did not publish (2 crates):\n\
         \x20 ws: b 0.3.0, since kick was interrupted\n\
         \x20 ws: c 0.3.0, since kick was interrupted\n"
    );
}

#[cfg(unix)]
#[test]
fn publish_without_dev_dependencies_restores_manifest() {
    let project = Project::new();
    project.add_workspace("ws", &["a"]);

    let path = project.home.join("ws/a/Cargo.toml");
    let mut manifest = fs::read_to_string(&path).unwrap();
    manifest.push_str("\n[dev-dependencies]\nb = \"0.3\"\n");
    fs::write(&path, &manifest).unwrap();
    init_repo(&project.home.join("ws"));

    let mut change = publish_change("ws/a", &[]);

    if let super::Change::Publish {
        remove_dev,
        allow_dirty,
        trug_wasm,
        args,
        ..
    } = &mut change
    {
        *remove_dev = true;
        *allow_dirty = Some(super::AllowDirty::DevDependency);
        *trug_wasm = Some("trug/module.wasm".into());
        args.push("--locked".into());
    }

    let ((), cx) = project.with_cx(|r| r.cx.change(change));

    let cargo = FakeCargo {
        fail: vec!["a"],
        ..FakeCargo::default()
    };

    let ran = cargo.ran.clone();
    let (shown, _, failed) = apply_publish(&project, &cx, cargo);
    assert_eq!(failed, 1);

    let ran = ran.lock().unwrap();
    assert_eq!(ran[0].0, "build a trug/module.wasm");
    assert_eq!(ran[1].0, "cargo publish --allow-dirty --locked");
    assert!(!ran[1].1.contains("dev-dependencies"), "{}", ran[1].1);
    assert_eq!(fs::read_to_string(&path).unwrap(), manifest);

    let ws = shown.group("publish").task(repo(&project, "ws"));
    assert_eq!(ws.outcome(), Outcome::Failed);
    assert_eq!(ws.result(), Some("1 failed"));

    let publishing = ws.step("publishing a 0.3.0");
    assert_eq!(publishing.outcome(), Outcome::Failed);
    assert_eq!(publishing.result(), Some("exit code 101"));
    assert_eq!(publishing.output(), b"error: no\n");
    assert_eq!(
        told(&publishing),
        [
            ("checking for uncommitted changes", Outcome::Ok, None),
            (
                "building trug module",
                Outcome::Ok,
                Some("trug/module.wasm")
            ),
            (
                "removing dev-dependencies",
                Outcome::Ok,
                Some("all dev-dependencies due to `--remove-dev`")
            ),
            ("restoring Cargo.toml", Outcome::Ok, None),
        ]
    );
}

/// Plan and publish `b` of a workspace with `cargo` faked, where `b` ends with
/// `manifest` and `dirty` is a file in it changed since it was committed.
/// Returns the commands which were run, and what was shown.
#[cfg(unix)]
fn publish_dirty(manifest: &str, dirty: Option<&str>, args: &[&str]) -> (Vec<String>, String) {
    let project = Project::new();
    project.add_workspace("ws", &["a", "b"]);

    let ws = project.home.join("ws");
    let b = ws.join("b");

    let append = |path: &Path, text: &str| {
        let content = fs::read_to_string(path).unwrap_or_default();
        fs::write(path, content + text).unwrap();
    };

    append(
        &ws.join("a/Cargo.toml"),
        "\n[dependencies]\nb = { path = \"../b\", version = \"0.3.0\" }\n",
    );
    append(&b.join("Cargo.toml"), manifest);
    fs::create_dir_all(b.join("src")).unwrap();
    fs::write(b.join("src/lib.rs"), "").unwrap();
    init_repo(&ws);

    if manifest.contains("module.wasm") {
        fs::create_dir_all(b.join("trug")).unwrap();
        fs::write(b.join("trug/module.wasm"), "stale").unwrap();
    }

    if let Some(dirty) = dirty {
        append(&b.join(dirty), "\n# changed\n");
    }

    let before = fs::read_to_string(b.join("Cargo.toml")).unwrap();

    let index = project.dir.path().join("index");
    fs::create_dir_all(&index).unwrap();

    let opts = ["publish", "b", "--index", index.to_str().unwrap()];
    let opts = opts.iter().chain(args);
    let opts = crate::cli::publish::Opts::try_parse_from(opts).unwrap();
    let ((), cx) = project.with_cx(|r| block_on(crate::cli::publish::entry(r, &opts)));

    let cargo = FakeCargo::default();
    let ran = cargo.ran.clone();
    let (shown, _, failed) = apply_publish(&project, &cx, cargo);

    let after = fs::read_to_string(b.join("Cargo.toml")).unwrap();
    assert_eq!(before, after);

    let ran = ran.lock().unwrap();
    let ran = ran.iter().map(|(line, _)| line.clone()).collect::<Vec<_>>();
    assert_eq!(failed, usize::from(ran.is_empty()));

    (ran, shown.to_string())
}

#[cfg(unix)]
#[test]
fn publish_refuses_uncommitted_changes() {
    const DEV: &str = "\n[dev-dependencies]\na = { path = \"../a\", version = \"0.3.0\" }\n";
    const TRUG: &str = "\n[package.metadata.trug.module]\nwasm = \"trug/module.wasm\"\n";

    let both = format!("{DEV}{TRUG}");
    let publish = "cargo publish --allow-dirty";
    let build = "build b trug/module.wasm";

    let cases: [(&str, &[&str], &[&str]); 4] = [
        (DEV, &[], &[publish]),
        (DEV, &["--remove-dev", "b"], &[publish]),
        (TRUG, &[], &[build, publish]),
        (&both, &[], &[build, publish]),
    ];

    for (manifest, args, expected) in cases {
        let (ran, output) = publish_dirty(manifest, None, args);
        assert_eq!(ran, expected, "{manifest} {args:?}: {output}");

        for dirty in ["src/lib.rs", "notes.txt", "Cargo.toml"] {
            let (ran, output) = publish_dirty(manifest, Some(dirty), args);
            assert!(ran.is_empty(), "{manifest} {args:?} {dirty}: {ran:?}");
            assert!(output.contains(&format!("b/{dirty}")), "{dirty}: {output}");
            assert!(output.contains("--allow-dirty b"), "{dirty}: {output}");

            let allow = [args, &["--allow-dirty", "b"]].concat();
            let (ran, output) = publish_dirty(manifest, Some(dirty), &allow);
            assert_eq!(ran, expected, "{manifest} {allow:?} {dirty}: {output}");
        }
    }
}

/// A change which publishes the crate in `dir` without dev-dependencies.
#[cfg(unix)]
fn publish_without_dev(dir: &str, allow: super::AllowDirty) -> super::Change {
    let mut change = publish_change(dir, &[]);

    if let super::Change::Publish {
        remove_dev,
        allow_dirty,
        ..
    } = &mut change
    {
        *remove_dev = true;
        *allow_dirty = Some(allow);
    }

    change
}

/// Publish `m` and then `ws`, the crate at the root of the workspace it is in,
/// both without their dev-dependencies. The files `dirty` are changed to begin
/// with, and `changes` while `m` is published. Returns the commands which were
/// run and what was written.
#[cfg(unix)]
fn publish_root(
    allow: super::AllowDirty,
    dirty: &[&str],
    changes: &[&str],
) -> (Vec<String>, String, terminal::Shown) {
    let project = Project::new();
    project.add_workspace("ws", &["m"]);
    let ws = project.home.join("ws");

    for (path, package) in [
        (
            "Cargo.toml",
            "\n[package]\nname = \"ws\"\nversion = \"0.3.0\"\n",
        ),
        ("m/Cargo.toml", ""),
    ] {
        let mut manifest = fs::read_to_string(ws.join(path)).unwrap();
        manifest.push_str(package);
        manifest.push_str("\n[dev-dependencies]\nx = \"1\"\n");
        fs::write(ws.join(path), manifest).unwrap();
    }

    fs::write(ws.join("Cargo.lock"), "# lock\n").unwrap();
    init_repo(&ws);

    for path in dirty {
        fs::write(ws.join(path), "# dirty\n").unwrap();
    }

    let ((), cx) = project.with_cx(|r| {
        r.cx.change(publish_without_dev("ws/m", allow))?;
        r.cx.change(publish_without_dev("ws", super::AllowDirty::DevDependency))
    });

    let cargo = FakeCargo {
        changes: changes.iter().map(|path| ("m", ws.join(path))).collect(),
        ..FakeCargo::default()
    };

    let ran = cargo.ran.clone();
    let (shown, output, _) = apply_publish(&project, &cx, cargo);
    let ran = ran.lock().unwrap();
    let ran = ran.iter().map(|(line, _)| line.clone()).collect();
    (ran, output, shown)
}

#[cfg(unix)]
#[test]
fn publish_ignores_lock_file_it_changed() {
    let publish = "cargo publish --allow-dirty";

    let (ran, output, _) = publish_root(super::AllowDirty::DevDependency, &[], &["Cargo.lock"]);
    assert_eq!(ran, [publish, publish], "{output}");

    // Other files changed in the meantime are not kick's.
    let (ran, output, _) = publish_root(
        super::AllowDirty::DevDependency,
        &[],
        &["Cargo.lock", "notes.txt"],
    );
    assert_eq!(ran, [publish], "{output}");
    assert!(output.contains("Failed to publish (1 crate):\n  ws: ws 0.3.0"));
}

#[cfg(unix)]
#[test]
fn publish_checks_every_crate_before_the_first() {
    for dirty in ["Cargo.lock", "notes.txt"] {
        for allow in [
            super::AllowDirty::DevDependency,
            super::AllowDirty::Argument,
        ] {
            let (ran, output, shown) = publish_root(allow, &[dirty], &["Cargo.lock"]);
            assert!(ran.is_empty(), "{dirty}: {ran:?}");

            let shown = shown.to_string();
            assert!(shown.contains(dirty), "{dirty}: {shown}");
            assert!(
                output.contains("ws: m 0.3.0, since `ws` can't be published"),
                "{output}"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn publish_ignores_dirty_files_of_nested_packages() {
    let (ran, output, _) = publish_root(super::AllowDirty::Argument, &["m/notes.txt"], &[]);
    assert_eq!(ran.len(), 2, "{output}");
}

#[cfg(unix)]
#[test]
fn publish_is_checked_after_its_release_commit() {
    let project = Project::new();
    init_git(&project);

    let ((), cx) = project.with_cx(|r| {
        crate::cli::version::entry(r, &version(RELEASE))?;
        r.cx.change(publish_without_dev(
            "proj",
            super::AllowDirty::DevDependency,
        ))
    });

    let cargo = FakeCargo::default();
    let ran = cargo.ran.clone();
    let (_, output, failed) = apply_publish(&project, &cx, cargo);
    assert_eq!(failed, 0, "{output}");
    assert_eq!(ran.lock().unwrap().len(), 1);
}

#[test]
fn saving_and_releasing_are_shown_per_repo() {
    let project = Project::new();
    init_git(&project);

    let ((), cx) = project.with_cx(|r| crate::cli::version::entry(r, &version(RELEASE)));
    let ((_, failed), shown) = terminal::capture(0, |scope| apply_in(scope, &cx, true, false));
    assert_eq!(failed, 0);

    let saving = shown.group("saving files").task(repo(&project, "proj"));
    assert_eq!(saving.outcome(), Outcome::Ok);
    assert_eq!(saving.result(), Some("2 files saved"));

    let release = shown.group("release").task(repo(&project, "proj"));
    assert_eq!(release.outcome(), Outcome::Ok);
    assert_eq!(
        told(&release),
        [
            ("committing", Outcome::Ok, Some("`Release 0.2.0`, 2 files")),
            ("tagging", Outcome::Ok, Some("`0.2.0`")),
        ]
    );
}

#[test]
fn files_which_are_not_saved_are_shown() {
    let project = Project::new();

    let ((), cx) =
        project.with_cx(|r| crate::cli::version::entry(r, &version(&["--minor", "--no-check"])));
    fs::write(project.path("src/lib.rs"), "// edited\n").unwrap();

    let ((_, failed), shown) = terminal::capture(0, |scope| apply_in(scope, &cx, true, true));
    assert_eq!(failed, 1);

    let saving = shown.group("saving files").task(repo(&project, "proj"));
    assert_eq!(saving.outcome(), Outcome::Failed);
    assert_eq!(saving.result(), Some("1 of 2 files saved"));
}

/// The files with a pending write, relative to the home directory.
fn pending_files(project: &Project, cx: &Ctxt<'_>) -> Vec<String> {
    cx.overlay
        .pending()
        .into_iter()
        .filter(|w| !w.is_unchanged())
        .map(|w| {
            let path = w.path.strip_prefix(&project.home).unwrap();
            path.to_str().unwrap().replace('\\', "/")
        })
        .collect()
}

fn failed_repos(cx: &Ctxt<'_>) -> Vec<String> {
    cx.repos()
        .filter(|repo| matches!(repo.state(), crate::model::State::Error))
        .map(|repo| repo.path().to_string())
        .collect()
}

/// A `Cargo.lock` which can't be parsed fails once the new version has been
/// staged in the other files.
#[test]
fn version_which_fails_stages_nothing_in_that_repo() {
    let project = Project::new();
    project.add_workspace("ws", &["a"]);
    let manifest = project.read("Cargo.toml");
    fs::write(project.path("Cargo.lock"), "[[package\n").unwrap();

    let (((), cx), shown) = terminal::capture(0, |_| {
        project.with_cx(|r| {
            crate::cli::version::entry(r, &version(&["--minor", "--no-check", "--commit"]))
        })
    });

    assert_eq!(failed_repos(&cx), ["proj"]);
    assert_eq!(pending_files(&project, &cx), ["ws/Cargo.toml"]);

    let shown = shown.to_string();
    assert!(
        shown.contains("proj: Dropped 2 staged changes since the repo failed"),
        "{shown}"
    );

    let commits = cx
        .changes()
        .iter()
        .filter(|c| matches!(c.change, Change::ReleaseCommit { .. }))
        .count();
    assert_eq!(commits, 1);

    // The index of each change still matches the files it writes.
    for write in cx.overlay.pending() {
        for index in write.changes {
            assert!(matches!(
                cx.changes()[index].change,
                Change::SavePackage { .. }
            ));
        }
    }

    drop(cx);

    let ((), cx) =
        project.with_cx(|r| crate::cli::version::entry(r, &version(&["--minor", "--no-check"])));
    let (_, failed) = apply(&cx, true, false);
    assert_eq!(failed, 0);

    assert_eq!(project.read("Cargo.toml"), manifest);
    assert_eq!(project.read("src/lib.rs"), LIB_RS);

    let ws = fs::read_to_string(project.home.join("ws/Cargo.toml")).unwrap();
    assert!(ws.contains("version = \"0.4.0\""), "{ws}");
}

/// What a check finds before a link which can't be resolved is still staged.
#[test]
fn check_which_fails_keeps_what_it_found() {
    let project = Project::new();
    fs::write(
        project.path("src/lib.rs"),
        "//! See [other](other.md).\n\npub fn hello() {}\n",
    )
    .unwrap();

    let (_, cx) = project.with_cx(|r| block_on(crate::cli::check::entry(r, &Default::default())));

    assert_eq!(failed_repos(&cx), ["proj"]);

    let pending = pending_files(&project, &cx);
    assert!(
        pending.iter().any(|path| path == "proj/Cargo.toml"),
        "{pending:?}"
    );
}

/// The members of a workspace are the ones Cargo has.
#[test]
fn workspace_members() {
    let project = Project::new();

    let write = |path: &str, toml: &str| {
        let path = project.path(path).join("Cargo.toml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, toml).unwrap();
    };

    let package = |name: &str, dependencies: &str| {
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n[dependencies]\n{dependencies}")
    };

    write(
        "",
        &format!(
            "{}[workspace]\nmembers = [\"crates/*-core\"]\nexclude = [\"crates/old-core\", \"ex\"]\n",
            package("proj", "sub = { path = \"sub\" }\nex = { path = \"ex\" }\n"),
        ),
    );
    write("crates/a-core", &package("a-core", ""));
    write("crates/my-lib-core", &package("my-lib-core", ""));
    write("crates/old-core", &package("old-core", ""));
    // Not a member, so it doesn't need a manifest.
    fs::create_dir_all(project.path("crates/other")).unwrap();
    write(
        "sub",
        &package(
            "sub",
            "deep = { path = \"../deep\" }\nproj = { path = \"..\" }\n",
        ),
    );
    write("deep", &package("deep", ""));
    write("ex", &package("ex", "via-ex = { path = \"../via-ex\" }\n"));
    write("via-ex", &package("via-ex", ""));

    let (names, _) = project.with_cx(|r| {
        let cx = r.cx();
        let repo = cx.repos().next().unwrap();
        let crates = repo.require_workspace(cx)?;
        let primary = crates.primary_package()?.ensure_package()?.name()?;
        assert_eq!(primary, "proj");

        crates
            .packages()
            .map(|m| Ok(m.ensure_package()?.name()?.to_owned()))
            .collect::<Result<Vec<_>>>()
    });

    assert_eq!(names, ["proj", "a-core", "my-lib-core", "sub", "deep"]);
}
