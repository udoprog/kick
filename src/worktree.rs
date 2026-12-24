//! Detection of git checkouts nested inside of a registered repo, such as a
//! git worktree of the repo placed in a subdirectory of its main checkout.

#![cfg_attr(not(test), deny(clippy::disallowed_methods, clippy::disallowed_types))]

use std::path::{Path, PathBuf};

use relative_path::{RelativePath, RelativePathBuf};
use terrarium::Filesystem;

/// A git checkout nested strictly below a registered repo.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Nested {
    /// A git worktree of the repo it is nested in.
    Worktree {
        repo: RelativePathBuf,
        checkout: RelativePathBuf,
    },
    /// Any other checkout, like a nested clone or a worktree of a different
    /// repo.
    Other {
        repo: RelativePathBuf,
        checkout: RelativePathBuf,
    },
    /// A worktree whose `.git` file links to a `gitdir` which does not exist,
    /// such as after its main checkout was moved.
    Broken {
        repo: RelativePathBuf,
        checkout: RelativePathBuf,
        gitdir: PathBuf,
    },
}

/// The outcome of resolving the git common directory of a checkout.
#[derive(Debug)]
enum CommonDir {
    /// The canonical common directory.
    Found(PathBuf),
    /// The `.git` file links to a `gitdir` which does not exist.
    Missing(PathBuf),
    /// The common directory could not be determined.
    Unknown,
}

/// Detect if `current` is inside of a git checkout which is nested strictly
/// below one of the registered `repos`.
///
/// Returns `None` if the nearest checkout is itself a registered repo, is not
/// below any registered repo, or if there is no checkout.
pub(crate) fn detect<'a>(
    fs: &Filesystem,
    root: &Path,
    current: &RelativePath,
    repos: impl IntoIterator<Item = &'a RelativePath>,
) -> Option<Nested> {
    let checkout = crate::cli::unregistered_git_checkout(fs, root, current)?;

    let mut enclosing = None::<&RelativePath>;

    for repo in repos {
        if repo == checkout {
            return None;
        }

        if repo.as_str().is_empty() || !checkout.starts_with(repo) {
            continue;
        }

        // Pick the innermost enclosing repo.
        if enclosing.is_none_or(|e| repo.starts_with(e)) {
            enclosing = Some(repo);
        }
    }

    let repo = enclosing?;

    let common = common_dir(fs, &checkout.to_path(root));
    let repo_git = fs.canonicalize(repo.to_path(root).join(".git"));

    let repo = repo.to_owned();
    let checkout = checkout.to_owned();

    Some(match (common, repo_git) {
        (CommonDir::Found(a), Ok(b)) if a == b => Nested::Worktree { repo, checkout },
        (CommonDir::Missing(gitdir), _) => Nested::Broken {
            repo,
            checkout,
            gitdir,
        },
        _ => Nested::Other { repo, checkout },
    })
}

/// Detect if `current` is inside of a git worktree of the repo whose main
/// checkout is the root itself, nested strictly below it.
///
/// This is the case for a standalone repo, whose `Kick.toml` sits at its
/// checkout root and which has no registered repos. Returns the path to the
/// worktree, or `None` for anything else, such as a nested clone or a broken
/// worktree.
pub(crate) fn detect_root(
    fs: &Filesystem,
    root: &Path,
    current: &RelativePath,
) -> Option<RelativePathBuf> {
    let checkout = crate::cli::unregistered_git_checkout(fs, root, current)?;

    let CommonDir::Found(common) = common_dir(fs, &checkout.to_path(root)) else {
        return None;
    };

    let root_git = fs.canonicalize(root.join(".git")).ok()?;
    (common == root_git).then(|| checkout.to_owned())
}

/// The main checkout of the linked git worktree at `dir`.
///
/// Returns `None` if `dir` is not the root of a linked worktree, or if it has
/// no main checkout, such as a worktree of a bare repository.
pub(crate) fn main_checkout(fs: &Filesystem, dir: &Path) -> Option<PathBuf> {
    let content = fs.read_to_string(dir.join(".git")).ok()?;
    let git_dir = linked_git_dir(dir, &content)?;

    // NB: Only the git directory of a linked worktree has a `commondir`, that
    // of a submodule does not.
    let common = fs.read_to_string(git_dir.join("commondir")).ok()?;

    // NB: Not canonicalized, since the result is compared to configured paths.
    let common = crate::fs::absolute(fs, &git_dir.join(common.trim())).ok()?;
    let common = crate::global::normalize(&common);

    if common.file_name()? != ".git" || !fs.is_dir(&common) {
        return None;
    }

    Some(common.parent()?.to_owned())
}

/// Test if `dir` is the root of a linked git worktree, including one of a bare
/// repository and one whose git directory no longer exists.
pub(crate) fn is_linked(fs: &Filesystem, dir: &Path) -> bool {
    let Ok(content) = fs.read_to_string(dir.join(".git")) else {
        return false;
    };

    // NB: The git directory of a submodule has no `commondir`.
    linked_git_dir(dir, &content)
        .is_some_and(|git_dir| fs.is_file(git_dir.join("commondir")) || !fs.exists(&git_dir))
}

/// The git directory which the `content` of the `.git` file in `dir` links to.
fn linked_git_dir(dir: &Path, content: &str) -> Option<PathBuf> {
    let git_dir = content
        .lines()
        .find_map(|line| line.strip_prefix("gitdir:"))?;

    // Relative gitdir paths are relative to the checkout.
    Some(dir.join(git_dir.trim()))
}

/// Resolve the canonical git common directory of the checkout at `dir`, which
/// for a worktree is the `.git` directory of its main checkout.
fn common_dir(fs: &Filesystem, dir: &Path) -> CommonDir {
    let dot_git = dir.join(".git");

    let Ok(meta) = fs.metadata(&dot_git) else {
        return CommonDir::Unknown;
    };

    if meta.is_dir() {
        return found(fs.canonicalize(&dot_git));
    }

    let Ok(content) = fs.read_to_string(&dot_git) else {
        return CommonDir::Unknown;
    };

    let Some(git_dir) = linked_git_dir(dir, &content) else {
        return CommonDir::Unknown;
    };

    if !fs.try_exists(&git_dir).unwrap_or(true) {
        return CommonDir::Missing(git_dir);
    }

    let common = match fs.read_to_string(git_dir.join("commondir")) {
        Ok(common) => git_dir.join(common.trim()),
        Err(_) => git_dir,
    };

    found(fs.canonicalize(common))
}

fn found(path: std::io::Result<PathBuf>) -> CommonDir {
    match path {
        Ok(path) => CommonDir::Found(path),
        Err(_) => CommonDir::Unknown,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::fs;
    use std::path::Path;
    use std::process::Command;

    use relative_path::RelativePath;

    use super::{Nested, detect, detect_root, is_linked, main_checkout};
    use crate::testing::{memory, real};

    pub(crate) fn git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
            .args([
                "-c",
                "init.defaultBranch=main",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .current_dir(dir)
            .output()
            .expect("running git");

        assert!(
            status.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&status.stderr)
        );
    }

    pub(crate) fn init(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        git(dir, &["init", "-q"]);
        fs::write(dir.join("README"), "hello").unwrap();
        git(dir, &["add", "README"]);
        git(dir, &["commit", "-q", "-m", "initial"]);
    }

    #[test]
    fn detects_nested_checkouts() {
        let fs = real();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        init(&root.join("repos/track"));
        init(&root.join("repos/other"));
        fs::create_dir_all(root.join("repos/track/src/deep")).unwrap();

        // A worktree of the same repo, nested inside of it.
        git(
            &root.join("repos/track"),
            &["worktree", "add", "-q", ".claude/worktrees/wt"],
        );
        fs::create_dir_all(root.join("repos/track/.claude/worktrees/wt/src")).unwrap();
        // A worktree of a different repo, nested inside of track.
        git(
            &root.join("repos/other"),
            &["worktree", "add", "-q", "../track/foreign"],
        );
        // A nested clone.
        init(&root.join("repos/track/vendor/clone"));
        // A worktree outside of any registered repo.
        git(
            &root.join("repos/track"),
            &["worktree", "add", "-q", "../track-sibling"],
        );

        // A worktree of track whose link points to a gitdir that no longer
        // exists, as if track had been moved from `repos/old-track`.
        git(
            &root.join("repos/track"),
            &["worktree", "add", "-q", ".claude/worktrees/stale"],
        );
        let missing = root.join("repos/old-track/.git/worktrees/stale");
        fs::write(
            root.join("repos/track/.claude/worktrees/stale/.git"),
            format!("gitdir: {}\n", missing.display()),
        )
        .unwrap();

        let repos = [
            RelativePath::new("repos/track"),
            RelativePath::new("repos/other"),
        ];

        let check = |p: &str| detect(&fs, root, RelativePath::new(p), repos);

        let worktree = Some(Nested::Worktree {
            repo: "repos/track".into(),
            checkout: "repos/track/.claude/worktrees/wt".into(),
        });

        assert_eq!(check("repos/track/.claude/worktrees/wt"), worktree);
        assert_eq!(check("repos/track/.claude/worktrees/wt/src"), worktree);

        assert_eq!(
            check("repos/track/foreign"),
            Some(Nested::Other {
                repo: "repos/track".into(),
                checkout: "repos/track/foreign".into(),
            })
        );
        assert_eq!(
            check("repos/track/vendor/clone"),
            Some(Nested::Other {
                repo: "repos/track".into(),
                checkout: "repos/track/vendor/clone".into(),
            })
        );

        let broken = Some(Nested::Broken {
            repo: "repos/track".into(),
            checkout: "repos/track/.claude/worktrees/stale".into(),
            gitdir: missing.clone(),
        });

        assert_eq!(check("repos/track/.claude/worktrees/stale"), broken);

        // Plain directories and the main checkouts themselves.
        assert_eq!(check("repos/track"), None);
        assert_eq!(check("repos/track/src/deep"), None);
        assert_eq!(check("repos/track/.claude"), None);
        assert_eq!(check("repos/other"), None);
        assert_eq!(check("repos"), None);
        assert_eq!(check(""), None);
        // Sibling worktrees are left to the unregistered checkout check.
        assert_eq!(check("repos/track-sibling"), None);
    }

    #[test]
    fn detects_worktrees_of_root() {
        let fs = real();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        init(root);
        fs::create_dir_all(root.join("src")).unwrap();
        git(root, &["worktree", "add", "-q", ".claude/worktrees/wt"]);
        fs::create_dir_all(root.join(".claude/worktrees/wt/src")).unwrap();
        init(&root.join("vendor/clone"));
        git(root, &["worktree", "add", "-q", ".claude/worktrees/stale"]);
        fs::write(
            root.join(".claude/worktrees/stale/.git"),
            "gitdir: /nonexistent-kick-gitdir\n",
        )
        .unwrap();

        let check = |p: &str| detect_root(&fs, root, RelativePath::new(p)).map(|p| p.to_string());

        let wt = Some(String::from(".claude/worktrees/wt"));
        assert_eq!(check(".claude/worktrees/wt"), wt);
        assert_eq!(check(".claude/worktrees/wt/src"), wt);
        assert_eq!(check(".claude/worktrees/stale"), None);
        assert_eq!(check("vendor/clone"), None);
        assert_eq!(check("src"), None);
        assert_eq!(check(""), None);
    }

    #[test]
    fn finds_main_checkout() {
        let fs = real();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let main = root.join("main");

        init(&main);
        git(&main, &["worktree", "add", "-q", ".claude/worktrees/wt"]);
        git(&main, &["worktree", "add", "-q", "../sibling"]);
        git(&root, &["clone", "-q", "--bare", "main", "bare.git"]);
        git(
            &root.join("bare.git"),
            &["worktree", "add", "-q", "../of-bare"],
        );

        let wt = main.join(".claude/worktrees/wt");
        assert_eq!(main_checkout(&fs, &wt), Some(main.clone()));
        assert_eq!(
            main_checkout(&fs, &root.join("sibling")),
            Some(main.clone())
        );

        // A relative link, as with `worktree.useRelativePaths`.
        fs::write(wt.join(".git"), "gitdir: ../../../.git/worktrees/wt\n").unwrap();
        assert_eq!(main_checkout(&fs, &wt), Some(main.clone()));

        // A submodule links to a git directory without a `commondir`.
        let module = main.join("module");
        fs::create_dir_all(&module).unwrap();
        fs::create_dir_all(main.join(".git/modules/module")).unwrap();
        fs::write(module.join(".git"), "gitdir: ../.git/modules/module\n").unwrap();
        assert_eq!(main_checkout(&fs, &module), None);

        assert!(is_linked(&fs, &wt));
        assert!(is_linked(&fs, &root.join("sibling")));
        assert!(is_linked(&fs, &root.join("of-bare")));
        assert!(!is_linked(&fs, &module));
        assert!(!is_linked(&fs, &main));
        assert!(!is_linked(&fs, &root));

        // Its main checkout is gone.
        fs::write(wt.join(".git"), "gitdir: /missing/.git/worktrees/wt\n").unwrap();
        assert!(is_linked(&fs, &wt));

        assert_eq!(main_checkout(&fs, &main), None);
        assert_eq!(main_checkout(&fs, &root.join("of-bare")), None);
        assert_eq!(main_checkout(&fs, &root), None);
    }

    #[test]
    fn links_can_be_relative() {
        let (fs, dir) = memory();
        let main = dir.join("main");
        let linked = dir.join("linked");
        let git_dir = main.join(".git/worktrees/linked");

        fs.create_dir_all(&git_dir).unwrap();
        fs.write(git_dir.join("commondir"), "../..\n").unwrap();
        fs.create_dir_all(&linked).unwrap();
        fs.write(
            linked.join(".git"),
            "gitdir: ../main/.git/worktrees/linked\n",
        )
        .unwrap();

        assert_eq!(main_checkout(&fs, &linked), Some(main.clone()));
        assert!(is_linked(&fs, &linked));

        fs.set_current_dir(&linked).unwrap();
        assert_eq!(main_checkout(&fs, Path::new(".")), Some(main.clone()));
        assert!(is_linked(&fs, Path::new(".")));

        fs.set_current_dir(&main).unwrap();
        assert_eq!(main_checkout(&fs, Path::new(".")), None);
        assert!(!is_linked(&fs, Path::new(".")));
    }

    #[cfg(unix)]
    #[test]
    fn detects_worktree_linked_through_symbolic_link() {
        let (fs, dir) = memory();
        let main = dir.join("main");
        let alias = dir.join("alias");
        let git_dir = main.join(".git/worktrees/wt");

        fs.create_dir_all(&git_dir).unwrap();
        fs.write(git_dir.join("commondir"), "../..\n").unwrap();
        fs.symlink(&main, &alias).unwrap();
        fs.create_dir_all(main.join("wt")).unwrap();
        fs.write(
            main.join("wt/.git"),
            format!("gitdir: {}\n", alias.join(".git/worktrees/wt").display()),
        )
        .unwrap();

        let wt = RelativePath::new("wt");
        assert_eq!(detect_root(&fs, &main, wt).as_deref(), Some(wt));
        assert_eq!(detect_root(&fs, &alias, wt).as_deref(), Some(wt));

        // The main checkout is spelled as the link is.
        assert_eq!(main_checkout(&fs, &main.join("wt")), Some(alias));
    }
}
