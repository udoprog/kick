//! Detection of git checkouts nested inside of a registered repo, such as a
//! git worktree of the repo placed in a subdirectory of its main checkout.

use std::fs;
use std::path::{Path, PathBuf};

use crate::tilde::Tilde;
use relative_path::{RelativePath, RelativePathBuf};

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
    root: &Path,
    current: &RelativePath,
    repos: impl IntoIterator<Item = &'a RelativePath>,
) -> Option<Nested> {
    let checkout = crate::cli::unregistered_git_checkout(root, current)?;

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

    let common = common_dir(&checkout.to_path(root));
    let repo_git = repo.to_path(root).join(".git").canonicalize();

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
pub(crate) fn detect_root(root: &Path, current: &RelativePath) -> Option<RelativePathBuf> {
    let checkout = crate::cli::unregistered_git_checkout(root, current)?;

    let CommonDir::Found(common) = common_dir(&checkout.to_path(root)) else {
        return None;
    };

    let root_git = root.join(".git").canonicalize().ok()?;
    (common == root_git).then(|| checkout.to_owned())
}

/// The main checkout of the linked git worktree at `dir`.
///
/// Returns `None` if `dir` is not the root of a linked worktree, or if it has
/// no main checkout, such as a worktree of a bare repository.
pub(crate) fn main_checkout(dir: &Path) -> Option<PathBuf> {
    let content = fs::read_to_string(dir.join(".git")).ok()?;
    let git_dir = linked_git_dir(dir, &content)?;

    // NB: Only the git directory of a linked worktree has a `commondir`, that
    // of a submodule does not.
    let common = fs::read_to_string(git_dir.join("commondir")).ok()?;

    // NB: Not canonicalized, since the result is compared to configured paths.
    let common = std::path::absolute(git_dir.join(common.trim())).ok()?;
    let common = crate::global::normalize(&common);

    if common.file_name()? != ".git" || !common.is_dir() {
        return None;
    }

    Some(common.parent()?.to_owned())
}

/// Test if `dir` is the root of a linked git worktree, including one of a bare
/// repository and one whose git directory no longer exists.
pub(crate) fn is_linked(dir: &Path) -> bool {
    let Ok(content) = fs::read_to_string(dir.join(".git")) else {
        return false;
    };

    // NB: The git directory of a submodule has no `commondir`.
    linked_git_dir(dir, &content)
        .is_some_and(|git_dir| git_dir.join("commondir").is_file() || !git_dir.exists())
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
fn common_dir(dir: &Path) -> CommonDir {
    let dot_git = dir.join(".git");

    let Ok(meta) = fs::metadata(&dot_git) else {
        return CommonDir::Unknown;
    };

    if meta.is_dir() {
        return found(dot_git.canonicalize());
    }

    let Ok(content) = fs::read_to_string(&dot_git) else {
        return CommonDir::Unknown;
    };

    let Some(git_dir) = linked_git_dir(dir, &content) else {
        return CommonDir::Unknown;
    };

    if !git_dir.try_exists().unwrap_or(true) {
        return CommonDir::Missing(git_dir);
    }

    let common = match fs::read_to_string(git_dir.join("commondir")) {
        Ok(common) => git_dir.join(common.trim()),
        Err(_) => git_dir,
    };

    found(common.canonicalize())
}

fn found(path: std::io::Result<PathBuf>) -> CommonDir {
    match path {
        Ok(path) => CommonDir::Found(path),
        Err(_) => CommonDir::Unknown,
    }
}

/// Build the error explaining that the current directory is inside a checkout
/// nested in a registered repo which kick can't use as that repo.
pub(crate) fn nested_checkout_message(
    root: &Path,
    checkout_dir: &Path,
    repo: &RelativePath,
    repo_dir: &Path,
) -> String {
    format!(
        "The current directory is inside git checkout `{checkout_dir}`, which is nested inside repo `{repo}` of kick's {kick_toml} at `{root}` but is not a git worktree of it.\n\
         \n\
         Run kick from the main checkout `{repo_dir}` instead, or pass `--all`, `-p`/`--path` or `--set` to select repos explicitly.",
        checkout_dir = checkout_dir.tilde(),
        kick_toml = crate::KICK_TOML,
        root = root.tilde(),
        repo_dir = repo_dir.tilde(),
    )
}

/// Build the error explaining that the current directory is inside a worktree
/// nested in a registered repo whose link to its `gitdir` is broken.
pub(crate) fn broken_worktree_message(
    root: &Path,
    checkout_dir: &Path,
    gitdir: &Path,
    repo: &RelativePath,
    repo_dir: &Path,
) -> String {
    format!(
        "The current directory is inside git worktree `{checkout_dir}`, which is nested inside repo `{repo}` of kick's {kick_toml} at `{root}`, but its link is broken: its .git file points to gitdir `{gitdir}`, which does not exist. This usually happens when the repo was moved.\n\
         \n\
         To fix the link, run `git worktree repair {checkout_dir}` from the main checkout `{repo_dir}`. Otherwise run kick from the main checkout, or pass `--all`, `-p`/`--path` or `--set` to select repos explicitly.",
        checkout_dir = checkout_dir.tilde(),
        gitdir = gitdir.tilde(),
        kick_toml = crate::KICK_TOML,
        root = root.tilde(),
        repo_dir = repo_dir.tilde(),
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use std::fs;
    use std::path::Path;
    use std::process::Command;

    use relative_path::RelativePath;

    use super::{Nested, broken_worktree_message, detect, detect_root, is_linked, main_checkout};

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

        let check = |p: &str| detect(root, RelativePath::new(p), repos);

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

        let check = |p: &str| detect_root(root, RelativePath::new(p)).map(|p| p.to_string());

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
        assert_eq!(main_checkout(&wt), Some(main.clone()));
        assert_eq!(main_checkout(&root.join("sibling")), Some(main.clone()));

        // A relative link, as with `worktree.useRelativePaths`.
        fs::write(wt.join(".git"), "gitdir: ../../../.git/worktrees/wt\n").unwrap();
        assert_eq!(main_checkout(&wt), Some(main.clone()));

        // A submodule links to a git directory without a `commondir`.
        let module = main.join("module");
        fs::create_dir_all(&module).unwrap();
        fs::create_dir_all(main.join(".git/modules/module")).unwrap();
        fs::write(module.join(".git"), "gitdir: ../.git/modules/module\n").unwrap();
        assert_eq!(main_checkout(&module), None);

        assert!(is_linked(&wt));
        assert!(is_linked(&root.join("sibling")));
        assert!(is_linked(&root.join("of-bare")));
        assert!(!is_linked(&module));
        assert!(!is_linked(&main));
        assert!(!is_linked(&root));

        // Its main checkout is gone.
        fs::write(wt.join(".git"), "gitdir: /missing/.git/worktrees/wt\n").unwrap();
        assert!(is_linked(&wt));

        assert_eq!(main_checkout(&main), None);
        assert_eq!(main_checkout(&root.join("of-bare")), None);
        assert_eq!(main_checkout(&root), None);
    }

    #[test]
    fn broken_worktree_message_names_gitdir() {
        let message = broken_worktree_message(
            Path::new("/root"),
            Path::new("/root/repos/track/.claude/worktrees/stale"),
            Path::new("/root/repos/old-track/.git/worktrees/stale"),
            RelativePath::new("repos/track"),
            Path::new("/root/repos/track"),
        );

        assert!(message.contains("gitdir `/root/repos/old-track/.git/worktrees/stale`"));
        assert!(message.contains("does not exist"));
        assert!(message.contains("repo was moved"));
        assert!(message.contains(
            "`git worktree repair /root/repos/track/.claude/worktrees/stale` from the main checkout `/root/repos/track`"
        ));
        assert!(message.contains("`--all`, `-p`/`--path` or `--set`"));
    }
}
