# Fixing what check finds

**What you'll do:** review the changes `kick check` staged, apply them, fix the
findings kick leaves to you, and end up with a repository that checks clean.

This continues with the `hello` repository from
[Your first check](first-check.md).

## Staged changes

When a kick command proposes changes and you didn't ask it to save them, it
stages them: it stores them per project in your state directory
(`~/.local/state/kick/projects/` on Linux), never in the project itself. They
stay there until you apply them or the next command replaces them. (A
`changes.gz` in the root of a project, left there by older versions of kick, is
still read, and removed once changes are saved again.)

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
./Cargo.toml:
...
Cargo.toml: Saved
README.md: Saved
```

`git status` now shows the changed `Cargo.toml` and a new `README.md`. Look the
result over with `git diff`, like any other change.

If you already trust what a command will propose, pass `--save` to it directly
and skip the review step:

```sh
kick check --save
```

### When a file changed in between

kick only saves a file if it still has the content the change was made from. If
you edited `README.md` after the check, saving refuses rather than overwriting
your edit, and saves nothing at all:

```text
ERROR kick::changes: README.md: was modified after changes to it were staged
ERROR kick::changes: Not saving any changes since not every file could be saved, use `--partial` to save what can be saved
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

A git worktree of a repo counts as its own checkout: changes staged by
`kick check` in a worktree are kept apart from those of the main checkout, and
`kick changes --save` run from the worktree writes them into it. Staged changes
are never saved into a checkout other than the one they were staged in, kick
refuses instead.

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
2   -Say hello to the world.
    +Say hello to everyone.
3    
4    ```rust
5    assert_eq!(hello::greet(), "hello");
```

`kick check --save` brings the README back in step. Running `kick check` before
you commit keeps the two from drifting apart.

## Checking in CI

`kick check` only exits successfully when it leaves nothing to do. It exits
with status 3 when it staged changes you didn't save, or reported something it
can't fix for you, like a missing description. Errors exit with status 1, and
mistakes on the command line with status 2. So a CI step which runs

```sh
kick check
```

fails whenever the repository has drifted from what kick expects, such as a
README which is out of step with the crate documentation. `kick check --save`
exits successfully once it saved every change, as long as nothing is left to fix
by hand.

## When kick gets it wrong for you

kick's defaults are opinions. Where one doesn't suit you, configure it rather
than fight it:

* The license and authors it proposes come from your configuration, see
  [Configuring a project](configuration.md).
* Any module of the check can be turned off per repo with
  [`disabled`](reference/config/toplevel.md#disabled), such as
  `disabled = ["readme"]` for a project which writes its README by hand.
* The README and documentation header can be rendered from your own
  [templates](reference/config/toplevel.md#lib-and-readme).

## Next

Make kick's defaults your own: [Configuring a project](configuration.md).
