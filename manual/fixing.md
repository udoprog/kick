# Fixing what check finds

**What you'll do:** review the changes `kick check` staged, apply them, fix the
findings kick leaves to you, and end up with a repository that checks clean.

This continues with the `hello` repository from
[Your first check](first-check.md).

## Staged changes

When a kick command proposes edits and you do not pass `--save`, it stages
them in your state directory (`~/.local/state/kick/projects/` on Linux) rather
than inside the repository. They remain there until you apply them or a later
command replaces them. Older `changes.gz` files in a project root are still
read and cleaned up on the next save.

Review what is staged at any time with:

```sh
kick changes
```

It prints the same diffs `kick check` did. This is useful when the output of
the check scrolled by, or after you've looked into something it reported.

## Apply them

When you're happy with them, save them:

```sh
kick changes --save
```

```text
Cargo.toml:
...
✓   0.0s kick saving files . · 2 files saved
```

`git status` now shows the changed `Cargo.toml` and a new `README.md`. Look the
result over with `git diff`, like any other change.

If you already trust what a command will propose, pass `--save` to it directly
and skip the review step:

```sh
kick check --save
```

### When a repository fails

If a command fails in a repository, what it had staged there is dropped, so you
never save half of what it does. kick says so, and there is nothing to undo
before you fix the cause and run the command again:

```text
!   warn repos/beta: Dropped 2 staged changes since the repo failed
```

Changes to the other repositories are staged, or saved, as usual.

`kick check` is the exception. Everything it finds can be fixed by itself, so
what it found before the error is kept.

### When a file changed in between

kick only saves a file if it still has the content the change was made from. If
you edited `README.md` after the check, saving refuses rather than overwriting
your edit, and saves nothing at all:

```text
✗   0.0s kick saving files . · 0 of 1 file saved
✗  error README.md: was modified after changes to it were staged
✗  error Not saving any changes since not every file could be saved, use `--partial` to save what can be saved
...
✗  error Failed to apply 1 change(s)
```

Either run `kick check` again so the changes are made from the current files,
or pass `--partial` to save every change that still applies and keep the rest
staged.

### Every run starts over

Staged changes are a snapshot of what the last command proposed for the
project. Running `kick check` again replaces them, so there's never a stale
change waiting to be applied. If you run a command over only some repos of a
project (as in [Managing many repositories](many-repos.md)), what it proposes
replaces everything that was staged for that project.

A git worktree of a repo counts as its own checkout. Changes staged by
`kick check` in a worktree are kept separate from the main checkout, and
`kick changes --save` run in the worktree writes them there. kick refuses to
apply staged changes into a different checkout than the one they were staged
in.

## Fix the findings

kick can't know your crate's description, keywords or categories, so it only
reports them. Add them to `Cargo.toml` by hand:

```toml
[package]
name = "hello"
version = "0.1.0"
authors = ["Jane Doe <jane@example.com>"]
edition = "2024"
description = "Says hello."
readme = "README.md"
repository = "https://github.com/example/hello"
license = "MIT/Apache-2.0"
keywords = ["hello"]
categories = ["development-tools"]
```

Run the check again:

```sh
kick check
```

When there is nothing left to report, it prints nothing and exits successfully.
Commit the result.

## Keeping the README in step

From now on the crate documentation in `src/lib.rs` is the source of the README.
Edit the documentation, never the README, and let kick regenerate it. Change
`Say hello to the world.` to `Say hello to everyone.` in `src/lib.rs` and run
`kick check`:

```text
./README.md:
1    # hello
2    
3   -Say hello to the world.
    +Say hello to everyone.
4    
5    ```rust
6    assert_eq!(hello::greet(), "hello");
```

`kick check --save` brings the README back in step. Running `kick check` before
you commit keeps the two from drifting apart.

## Checking in CI

`kick check` exits with status `0` only when there is nothing left to fix:

* `0`: everything is clean (or `--save` saved all changes and no manual
  findings remain).
* `1`: an error occurred.
* `2`: invalid command-line arguments.
* `3`: changes were staged without `--save`, or manual findings remain.

That makes `kick check` work directly as a CI gate:

```sh
kick check
```

The step fails whenever the repository drifts from what kick expects—for
example, when `README.md` is out of sync with the crate documentation.

## When kick gets it wrong for you

kick's defaults reflect one set of conventions. When a default does not fit a
project, configure it rather than working around it:

* The license and authors it proposes come from your configuration, see
  [Configuring a project](configuration.md).
* Any module of the check can be turned off per repo with
  [`disabled`](reference/config/toplevel.md#disabled), such as
  `disabled = ["readme"]` for a project which writes its README by hand.
* The README and documentation header can be rendered from your own
  [templates](reference/config/toplevel.md#lib-and-readme).

## Next

Make kick's defaults your own: [Configuring a project](configuration.md).
