# kick

[<img alt="github" src="https://img.shields.io/badge/github-udoprog/kick-8da0cb?style=for-the-badge&logo=github" height="20">](https://github.com/udoprog/kick)
[<img alt="docs.rs" src="https://img.shields.io/badge/docs.rs-kick-66c2a5?style=for-the-badge&logoColor=white&logo=data:image/svg+xml;base64,PHN2ZyByb2xlPSJpbWciIHhtbG5zPSJodHRwOi8vd3d3LnczLm9yZy8yMDAwL3N2ZyIgdmlld0JveD0iMCAwIDUxMiA1MTIiPjxwYXRoIGZpbGw9IiNmNWY1ZjUiIGQ9Ik00ODguNiAyNTAuMkwzOTIgMjE0VjEwNS41YzAtMTUtOS4zLTI4LjQtMjMuNC0zMy43bC0xMDAtMzcuNWMtOC4xLTMuMS0xNy4xLTMuMS0yNS4zIDBsLTEwMCAzNy41Yy0xNC4xIDUuMy0yMy40IDE4LjctMjMuNCAzMy43VjIxNGwtOTYuNiAzNi4yQzkuMyAyNTUuNSAwIDI2OC45IDAgMjgzLjlWMzk0YzAgMTMuNiA3LjcgMjYuMSAxOS45IDMyLjJsMTAwIDUwYzEwLjEgNS4xIDIyLjEgNS4xIDMyLjIgMGwxMDMuOS01MiAxMDMuOSA1MmMxMC4xIDUuMSAyMi4xIDUuMSAzMi4yIDBsMTAwLTUwYzEyLjItNi4xIDE5LjktMTguNiAxOS45LTMyLjJWMjgzLjljMC0xNS05LjMtMjguNC0yMy40LTMzLjd6TTM1OCAyMTQuOGwtODUgMzEuOXYtNjguMmw4NS0zN3Y3My4zek0xNTQgMTA0LjFsMTAyLTM4LjIgMTAyIDM4LjJ2LjZsLTEwMiA0MS40LTEwMi00MS40di0uNnptODQgMjkxLjFsLTg1IDQyLjV2LTc5LjFsODUtMzguOHY3NS40em0wLTExMmwtMTAyIDQxLjQtMTAyLTQxLjR2LS42bDEwMi0zOC4yIDEwMiAzOC4ydi42em0yNDAgMTEybC04NSA0Mi41di03OS4xbDg1LTM4Ljh2NzUuNHptMC0xMTJsLTEwMiA0MS40LTEwMi00MS40di0uNmwxMDItMzguMiAxMDIgMzguMnYuNnoiPjwvcGF0aD48L3N2Zz4K" height="20">](https://docs.rs/kick)
[<img alt="build status" src="https://img.shields.io/github/actions/workflow/status/udoprog/kick/ci.yml?branch=main&style=for-the-badge" height="20">](https://github.com/udoprog/kick/actions?query=branch%3Amain)

Give your projects a good 🦶!

This is what I'd like to call an omnibus project management tool. I'm
building it to do everything I need when managing my own projects to ensure
that they all have a valid configuration, up-to-date dependencies and a
consistent style.

Even though it's a bit opinionated `kick` also happens to be highly
configurable, so you might want to try it out!

To install a prebuilt binary, see <https://udoprog.github.io/kick/> or run:

```sh
curl -fsSL https://udoprog.github.io/kick/install.sh | sh
```

<br>

## Overview

This is an overview of the sections in the README:

* [The `Kick.toml` configuration][config]
* [Tour of commands](#tour-of-commands)
* [Run Github Workflows locally](#run-github-workflows-locally)
* [Maintaining Github Actions](#github-actions)
* [Staged changes](#staged-changes)
* [Running commands over repo sets](#repo-sets)
* [Easily package your project](#packaging)
* [Deploying over ssh](#deploying-over-ssh)
* [Flexible version specifications](#version-specification)
* [Integrating with Github Actions](#integrating-with-github-actions)

<br>

## Introduction

Kick can also be used *without* configuration in any standalone repository.
This is really all you need to get started, I frequently make use of `kick`
commands in regular repositories. The only pre-requisite is that there is a
`.git` repo. Its `origin` remote identifies the project, and without one
the repo's directory name is used as the project name:

```sh
$> kick check
README.md:
31   > Note that kick uses a nondestructive approach, so running any command like
32   > `kick check` is completely safe. To apply any proposed changes they can
33   > either be reviewed later with `kick changes` or applied directly by
34  -> specifying `--save`.
    +> specifying `--save`. See [Staged changes](#staged-changes) for more.
35
36   The other alternative is to run kick over a collection of repositories. To
37   add a repo to kick you can add the following to a `Kick.toml` file:
2025-12-06T06:50:42.488966Z  INFO kick: Writing to /home/user/.local/state/kick/projects/%2Fhome%2Fuser%2Frepos.gz, use `kick changes` to review it later
```

> Note that kick uses a nondestructive approach, so running any command like
> `kick check` is completely safe. To apply any proposed changes they can
> either be reviewed later with `kick changes` or applied directly by
> specifying `--save`. See [Staged changes](#staged-changes) for more.

The other alternative is to run kick over a collection of repositories. To
add a repo to kick you can add the following to a `Kick.toml` file:

```toml
[repo."repos/OxidizeBot"]
url = "https://github.com/udoprog/OxidizeBot"
```

Repos are only ever declared in `Kick.toml`. Git submodules and the
`.gitmodules` file are ignored, so a submodule only becomes a repo if it is
declared like above. Without any declared repos, kick acts on the project
itself.

Once this is done, kick can run any command over a collection of repos:

```sh
$> kick gh status
repos/anything: https://github.com/udoprog/anything
  Workflow `ci` (success):
    git: *2ab2ad7 (main)
    time: 2025-11-28
repos/async-fuse: https://github.com/udoprog/async-fuse
  Workflow `ci` (success):
    git: *4062549 (main)
    time: 2025-11-29
repos/argwerk: https://github.com/udoprog/argwerk
  Workflow `ci` (success):
    git: *4b6377c (main)
    time: 2025-11-27
```

When a workflow fails, `kick gh logs` prints the logs of the failed jobs in its
latest run, and `--tail <N>` keeps only the last lines of each log.

To run over only some of the repos, pass `-p`/`--path`. A path to an existing
directory, relative to the current directory, absolute or starting with `~/`,
selects the repo containing it no matter how it is spelled, so `-p .` inside of
a repo or `-p ~/repos/rune/src` both work. Anything else is matched against the
repo paths relative to the root, like `-p repos/rune` or `-p 'repos/*'`. Inside
of a repo kick only runs over that repo, pass `--all` to run over every repo.

Repos can also be selected by name with `-n`/`--repo-name`, like `-n rune`. A
repo's name is its `alias` if configured, else its `name`, else the last
component of its directory. A name which matches no repo or more than one is an
error, and `-n` combines with `-p` to select the repos matched by either.

If you want a complete example of this setup, see [my `projects` repo]. For
documentation on how kick can be further configured, see the [configuration
documentation][config].

[my `projects` repo]: https://github.com/udoprog/projects

<br>

## Configuration

Kick optionally reads `Kick.toml`, for how to configure projects. See the
[configuration documentation][config].

To see which configuration kick loaded and which repos it would act on from
the current directory, run `kick inspect`. It lists every `Kick.toml` which
was looked for in load order (with the keys and `[repo."<path>"]` sections
each one sets, or that it is missing), any errors loading them, every repo
and why the selection includes or excludes it, and the effective `[build]`,
`[install]` and `[deploy]` configuration of the selected repos, including the
profile `kick deploy` would pick and the absolute paths of files and unit
templates. It takes the same selection options as other commands, such as
`--all`, `-p` and `--set`, `--to <profile>` to report on a specific profile,
and `--json` for scripting. It exits with an error if the configuration or the
selection would make other commands refuse to run.

To see what applies to the repo in the current directory, run `kick cat`. It
prints, as TOML, the repo's effective `name` (what `-n` selects it by), its
effective `[config]`, which is every `Kick.toml` layer that applies to it merged
as written with the most specific one winning per key and arrays appended, and
its `[variables]`, the templating variables readme, lib and workflow templates
are rendered with, such as `package.name`, `rust_versions` and the configured
`[variables]`. It takes the same selection options as other commands, printing
one document per repo headed by a `# <path>` comment.

<br>

### Global configuration

Kick also loads a user-global `Kick.toml` from its user configuration
directory, which is `~/.config/kick/Kick.toml` on Linux (`kick info` prints
it). It has the same schema as a project `Kick.toml`.

The global configuration is loaded after every project `Kick.toml`, but it is
the least specific layer: anything a project or repo `Kick.toml` sets takes
precedence over it, so it's a good place for user defaults. Paths in it, such
as `[repo."<path>"]` keys and template paths, may be absolute, start with
`~/`, or be relative in which case they are resolved against the directory
holding the global `Kick.toml`, so `template = "data/ci.yml"` in
`~/.config/kick/Kick.toml` refers to `~/.config/kick/data/ci.yml`.

Every `*.toml` file under `~/.config/kick/user.d/`, in nested directories too,
is loaded after the global `Kick.toml` as a further global layer, sorted by its
path relative to `user.d/`. Later files take precedence over earlier ones, and a
`[repo."<path>"]` declared in more than one file is merged, the later file
winning per key. Hidden files and directories such as `.git` are skipped, so a
private git checkout can live at `~/.config/kick/user.d/private/` while
`~/.config/kick` is a public one. Relative paths in such a file resolve against
the directory holding it, so it can carry its own templates. `kick inspect`
lists every global file which was loaded and what each one sets.

Pass `--verbose` (`-V`) to any command to print every configuration file kick
looks for to stderr, in load order, marking missing ones and whether each
`[repo."<path>"]` section was applied or ignored.

Path-valued settings in any `Kick.toml` interpolate a leading `~` and
environment variables as `$VAR`, `${VAR}` or `${VAR:-default}`, and `$$` is a
literal `$`. Referencing an unset variable without a `:-` fallback is an error,
it never expands to an empty string. See [config.md][config-paths] for details.

When kick runs *outside* of a project, that is when no `Kick.toml` or git
checkout is found in the current directory or any of its parents, it acts on
the repos declared in the global configuration instead. This lets you keep
your list of projects per-user rather than in a `Kick.toml` hierarchy. Inside
of a project kick acts on the project's repos instead, unless `--all` or
`--set` is passed, a `-p`/`--path` names a directory outside of the project
which is inside of one of the global repos, or a `-n`/`--repo-name` matches
no repo in the project but one of them, in which case kick acts on the
global repos instead. A global `[repo]` section whose path is the project
root or one of its repos still applies to it, over the rest of the global
configuration and under the project's own (one for the root applies to the
whole project, like its root `Kick.toml`). The other global `[repo]`
sections are ignored.

```toml
# ~/.config/kick/Kick.toml
[repo."~/projects/OxidizeBot"]
url = "https://github.com/udoprog/OxidizeBot"
```

Projects in the global configuration can be managed with `kick project`, which
edits it in place while preserving formatting and comments:

```sh
kick project add                 # register the git checkout of the current directory
kick project add ~/src/foo --url https://github.com/udoprog/foo
kick project add ~/src/army --config ~/.config/kick/user.d/private/repos.toml
kick project list
kick project remove ~/src/foo
kick project move ~/src/bar ~/work/bar  # after moving the checkout on disk
kick project edit ~/src/foo      # edit its settings in $VISUAL or $EDITOR
```

`kick project add` stores directories inside of your home directory with a `~/`
prefix, and detects the url from the `origin` remote unless `--url` is given.
It writes to the global `Kick.toml` unless `--config` names a file under
`user.d/`. `kick project list` lists the projects of every global file, and
`kick project remove`, `kick project move` and `kick project edit` change the
file which declares the project, or the one named with `--config` if several
do. `kick project move` changes the directory a project is registered at,
keeping its settings and place in the file; it does not move the directory
itself, and refuses a directory which is already registered.
`kick project edit` (which defaults to the git checkout of the current
directory) writes the `[repo."<key>"]` table of a project to a temporary file
and opens it in `$VISUAL`, `$EDITOR` or `vi` (`notepad` on Windows). Once the
editor exits the edited settings are validated and merged back into the global
configuration; if they are invalid nothing is changed and the temporary file is
kept so the edits are not lost.
Persistent repo sets made while acting on global repos are stored in the user
configuration directory (`~/.config/kick/sets/`), while temporary run sets and
staged changes are stored in the user state directory (`~/.local/state/kick/`).

<br>

## Tour of commands

This section details some of my favorite things that Kick can do for you.
For a complete list of options, make use of `--help`.

Kick can `check`, which performs a project-specific sanity such as checking
that READMEs are up-to-date with their corresponding sources, badges are
configured, github actions are correctly configured and much more.

Since the README is generated from the crate documentation, rustdoc intra-doc
links in it such as `[Foo]` or `[text](crate::module::function)` are rewritten
to links to the latest version of the item on docs.rs. The links stay in
reference form in the text, with their definitions added to the bottom of
the README. Prelude types such as [`String`] and [`Option`], primitives such
as [`u8`] or [`&str`], and standard library items named by their path such
as [`std::collections::HashMap`] link to the standard library
documentation, unless an item of the crate has the same name. With the
`rust-src` component installed, any item of `std`, `core` or `alloc` and its
members can be linked to, such as `[std::alloc::GlobalAlloc::realloc]`, and
`use std::..` in the crate root brings them into scope; without it, only
common items are known. Items of
dependencies, named by their path such as `[serde::Serialize]` or brought
into scope with a `use` in the crate root, link to the dependency's own
docs.rs page. Their sources are read from the workspace for workspace
members and `path` dependencies, and from the cargo registry cache for
registry dependencies, preferring the version in `Cargo.lock`; nothing is
downloaded. Items re-exported with `pub use` from a dependency, such as a
derive macro from a proc-macro crate, link to where rustdoc inlines them in
the re-exporting crate, unless the re-export is `#[doc(no_inline)]`. That
includes what a dependency re-exports from its own dependencies, such as
`[serde::Serialize]` from `serde_core` or `[tokio::main]` from
`tokio-macros`, but not from dependencies further away. Like rustdoc, a
link naming both a trait and a derive macro, such as `[clap::Parser]`, links
to the trait. Links that can't be resolved, such as items of dependencies
whose sources are not available, relative paths, or links to the crate's own
items in a crate without a library target, make `check` fail instead of
producing a README with broken
links. So does defining a label twice, since
labels are case-insensitive and only the first definition counts, as in
`` [`Foo`]: Foo `` followed by `` [`foo`]: foo ``.

Kick can effortlessly package your Rust projects using actions such
`gzip`,`zip`, or packaging systems such as `rpm`, `deb`, or `msi` preparing
them for distribution.

Kick can run custom commands over git modules using convenient filters.
Combined with [repo sets](#repo-sets). Performing batch maintenance over
many git projects has never been easier!
* Want to do something with every project that hasn't been released yet? Try
  `kick run --unreleased`.
* Want to do something with every project that is out-of-sync with their
  remote? Try `kick run --outdated`.

Commands run by `kick run` have their stdin closed, so a tool which prompts
for input sees end of input instead of stalling the run, and `GIT_PAGER` and
`PAGER` set to `cat`, so `git log` or `git grep` print straight through
instead of opening a pager per repo. Pass `--interactive` to let them read
from the terminal and page as usual.

Kick can find the repos which depend on a crate with `kick deps`, so that
they can be updated. It reports every declaration in each repo's workspace,
including renamed, target-specific and workspace dependencies. An optional
semver selector after the crate name, like `sqll <= 0.14.7` or `serde@^1`,
limits it to declarations whose lowest admitted version matches, so `1.2`
is tested as `1.2.0`. Without `--outdated` this only reads local manifests
and never contacts a registry:

```text
> kick deps serde '<1.0.200'
repos/kick: Cargo.toml [dependencies] serde = "1.0.100"
repos/other: crates/a/Cargo.toml [dependencies] serde = "1.0.150" (workspace)
2 declarations in 2 repos
```

With `--outdated`, it instead reports the versioned registry dependencies
whose requirement does not admit the newest non-yanked version on the
crates.io index, ignoring pre-releases unless the requirement names one. The
crate is optional here, and without it every dependency is checked. Use
`--index` to compare against another sparse index (`sparse+https://...`) or
a local directory or `file://` URL with the same layout:

```text
> kick deps --outdated
repos/kick: Cargo.toml [dependencies] serde = "=1.0.100" (latest 1.0.228)
repos/other: Cargo.toml [workspace.dependencies] syn = "1.0.50" (latest 2.0.100)
2 outdated declarations in 2 repos
```

With `--transitive` as well, `--outdated` also reads the `Cargo.lock` next to
the workspace root and checks every registry package locked there, each line
labelled with what it takes to update:

* `requirement` - a declaration whose requirement does not admit the newest
  version, so the manifest has to change.
* `locked` - a direct dependency whose requirement admits the newest version
  but whose locked version is older, which `cargo update` fixes.
* `transitive` - a locked package which no declaration resolves to, with the
  packages that depend on it.

A repo without a `Cargo.lock` only has its declarations checked, which is
reported:

```text
> kick deps --outdated --transitive
repos/kick: requirement: Cargo.toml [dependencies] syn = "1.0.50" (latest 2.0.100)
repos/kick: locked: Cargo.lock serde 1.0.100 (latest 1.0.228)
repos/kick: transitive: Cargo.lock itoa 1.0.1 (latest 1.0.15, via serde_json)
repos/other: no Cargo.lock, transitive dependencies not checked
3 outdated dependencies in 1 repo: 1 requirement, 1 locked, 1 transitive
```

With `--patched`, it instead reports the crates overridden through
`[patch.<source>]` tables and legacy `[replace]` entries in each repo's
manifests, with the path or git source they point to. The crate is optional
here too; a selector matches a patch entry's `version` or the version in a
`[replace]` spec such as `foo:1.2.3`. Patches in `.cargo/config.toml` are not
read:

```text
> kick deps --patched
repos/kick: Cargo.toml [patch.crates-io] serde (path = "../serde")
repos/other: Cargo.toml [patch.'https://github.com/example/repo'] foo = "0.2.1" (git = "https://example.com/foo", branch = "fix")
repos/other: Cargo.toml [replace] bytes:1.10.1 (path = "../bytes")
3 patched declarations in 2 repos
```

Kick can change crate versions with `kick version`. Without `--major`,
`--minor`, `--patch`, `--pre` or `--override` it lists the current version of
each publishable crate, marking crates which inherit
`workspace.package.version` and the `[[version_group]]` they belong to.
Crate names given as arguments narrow both the listing and the crates which
are changed:

```text
> kick version
repos/kick: foo 0.1.0 (workspace; group: foo, foo-macros)
repos/kick: foo-macros 0.1.0 (group: foo, foo-macros)
```

When versions change, each changed crate is reported with its old and new
version, along with the workspace version when it changes. The repo is then
checked like `kick check` does as it is with the new versions, so that what
needs fixing is fixed in the changed files, unless `--no-check` is specified.
Changes are staged like any others (see [Staged changes](#staged-changes)), and
`--dry-run` shows what would be saved and committed without recording
anything:

```text
> kick version --minor --dry-run --commit
repos/kick: [workspace.package] version 0.1.0 -> 0.2.0
repos/kick: foo 0.1.0 -> 0.2.0
repos/kick: foo-macros 0.1.0 -> 0.2.0
repos/kick/Cargo.toml:
5    [workspace.package]
6   -version = "0.1.0"
    +version = "0.2.0"
7    edition = "2024"
repos/kick/foo-macros/Cargo.toml:
1    [package]
2    name = "foo-macros"
3   -version = "0.1.0"
    +version = "0.2.0"
4    edition = "2024"
2026-10-21T12:00:00.000000Z  INFO kick::changes: Would make commit `Release 0.2.0`
2026-10-21T12:00:00.000000Z  INFO kick::changes: Would make tag `0.2.0`
```

Kick can upgrade dependencies with `kick upgrade`, which runs `cargo upgrade`
(from cargo-edit) in each repo, excluding the crates listed under
`[upgrade] exclude` in its configuration. The manifests and lock files it
changes are put back as they were, and the changes are staged like any others
(see [Staged changes](#staged-changes)): they are shown as a diff and only
written with `--save`, or later with `kick changes --save`.

Kick can update itself with `kick update`, which replaces the running binary
with the [latest release](https://github.com/udoprog/kick/releases/latest) for
your platform, unless it is already up to date.

And much much more!

<br>

## Run Github Workflows locally

![Matrix and WSL integration](https://raw.githubusercontent.com/udoprog/kick/main/images/wsl.png)

Kick can run Github workflows locally using `kick run --job <job>`.

This tries to use system utilities which are available locally in order to
run the workflow on the appropriate operating system as specified through
`runs-on`.

This also comes with support for matrix expansion.

Supported integrations are:
* Running on the same operating system as where Kick is run (default).
* Running Linux on Windows through WSL.

<br>

## Maintaining Github Actions

Kick shines the brightest when used in combination with Github Actions. To
facilitate this, the Kick repo can be used in a job directly:

```yaml
jobs:
  build:
  - uses: udoprog/actions@kick
  - run: kick --version
```

In particular it is useful to specify a global `KICK_VERSION` using the
[wobbly version specification][wobbly-versions] so that all kick commands
that run will use the same version number.

```yaml
# If the `version` input is not available through a `workflow_dispatch`, defaults to a dated release.
env:
  KICK_VERSION: "${{github.event.inputs.version}} || %date"
```

### Keeping actions up to date

`kick check` upgrades the actions used by workflows to their latest versions.
The latest versions are found by listing the tags and branches of each
action's repo on GitHub, and are kept in a cache such as
`~/.cache/kick/actions/latest.json` on Linux, where they are looked up again
once they are more than a day old. A use keeps the style of its ref: `@v4` is
upgraded to the latest major version, like `@v5`, and `@v4.1.2` to the latest
version, like `@v5.0.1`. Branches such as `@main` and commit hashes are left
alone.

If an action can't be looked up, for example when offline, the version cached
for it is used, and if there is none it is not upgraded.

To see the latest versions of the actions used, or to look them all up again:

```text
> kick actions latest --refresh
actions/checkout: major v5, semver v5.0.1 (as of 2026-11-28 12:00 UTC), used at v4
```

The versions in `[actions.latest]` are still used where they are set, but it is
deprecated and `kick check` warns about every configuration file which uses it.

<br>

## Staged changes

If you specify `--save`, proposed changes that can be applied to a project
will be applied. Every file a change writes is shown as a diff against what it
was when the change was made. If `--save` is not specified the collection of
changes will be saved to be reviewed later using `kick changes`, and applied
using `kick changes --save`.

Staged changes are kept per project in the user's state directory, such as
`~/.local/state/kick/projects/` (`$XDG_STATE_HOME/kick`) on Linux, so they
never end up in the project itself. A `changes.gz` left in the root by older
versions of kick is still read, and removed once changes are saved again.

```text
> kick check
repos/kick/README.md:
3    A crate.
4   -An old description.
    +A new description.
5    More text.
2023-04-13T15:05:34.162252Z  INFO kick: Writing to /home/user/.local/state/kick/projects/%2Fhome%2Fuser%2Frepos.gz, use `kick changes` to review it later
```

Applying the staged changes:

```text
> kick changes --save
repos/kick/README.md:
3    A crate.
4   -An old description.
    +A new description.
5    More text.
repos/kick/README.md: Saved
```

Files are only saved if they still have the content the changes were made
from. If any of them changed since, or one fails to be saved, nothing is saved,
files which were already saved are restored, and no release commit or publish
is performed. The changes have to be made again by running the command which
proposed them. Specify `--partial` to instead save every change which can be
saved and keep the rest staged.

<br>

## Repo sets

Commands can produce temporary sets during a run, usually called `good` and
`bad` depending on the outcome for each repo, or named with
`--set-remaining <name>`. You can also maintain durable persistent sets with
`kick set`.

There are a number of special sets you can use:
* `@all` - All repositories.
* `@dirty` - Repositories with uncommitted changes.
* `@outdated` - Repositories that are out-of-date with their remote.
* `@cached` - Repositories with cached changes staged.
* `@unreleased` - Repositories have checked out revisions which do not have
  a corresponding remote tag.

The `--set` parameter also supports simple set operations such as adding
`+`, subtracting `-`, and difference `^`, and intersecting `&` between sets.
Such as selecting all repos which *are not* outdated with `@all -
@outdated`. Specifying `--set` implies `--all`.

Persistent and temporary sets share one namespace in `--set <expr>`:
persistent sets take precedence over temporary sets, and `good` and `bad`
are reserved for temporary runs.

* **Persistent sets** live as plain, hand-editable line-per-repo files in
  `<root>/sets/` (or `~/.config/kick/sets/` when acting on global repos),
  with no timestamped snapshots and never pruned.
* **Temporary sets** (`good`, `bad`, `--set-remaining`) live in the user's
  state directory (`$XDG_STATE_HOME/kick/sets/`), keeping the three most
  recent timestamped snapshots of each set.

Use `kick set` to inspect and manage sets:

```sh
kick set ls                            # list persistent and temporary sets
kick set show core                     # print the repos in a set
kick set create core -p repos/kick     # create a persistent set
kick set create retry --set bad        # promote a temporary set
kick set add core -n rune              # add repos to a persistent set
kick set remove core -p repos/kick     # remove repos from a persistent set
kick set rename core primary           # rename a persistent set
kick set edit primary                  # edit in $VISUAL or $EDITOR
kick set delete bad                    # delete a persistent or temporary set
```

Set files are simply lists of repositories, supporting blank lines and
comments prefixed with `#`. They are intended to be edited by hand if needed,
and `kick set add` / `kick set remove` preserve existing comments and order:

```text
repos/kick
# ignore this for now
# repos/unsync
```

<br>

## Packaging

The following actions are packaging actions:
* `zip` - Build .zip archives.
* `gzip` - Build .tar.gz archives.
* `msi` - Build .msi packages using wix.
* `rpm` - Build .rpm packages (builtin method).
* `deb` - Build .deb packages (builtin method).

These all look at the `[package]` section in the configuration to determine
what to include in a given package. For example:

```toml
[[package.files]]
source = "desktop/se.tedro.JapaneseDictionary.desktop"
dest = "/usr/share/applications/"
mode = "600"
```

Note that:
* The default mode for files is 655.
* Where approproate, the default version specification is a wildcard version, or `*`.

When a version specification is used, it supports the following formats:
* `*` - any version.
* `= 1.2.3` - exact version.
* `> 1.2.3` - greater than version.
* `>= 1.2.3` - greater than or equal to version.
* `< 1.2.3` - less than version.
* `<= 1.2.3` - less than or equal to version.

<br>

### `rpm` specific settings

For the `rpm` action, you can specify requires to add to the generated
archive in `Kick.toml`:

```toml
[[package.rpm.requires]]
package = "tesseract-langpack-jpn"
version = ">= 4.1.1"
```

<br>

### `deb` specific settings

For the `deb` action, you can specify dependencies to add to the generated
archive in `Kick.toml`:

```toml
[[package.rpm.depends]]
package = "tesseract-ocr-jpn"
version = ">= 4.1.1"
```

<br>

### The `msi` action

The `msi` action builds an MSI package.

It is configured by a single `wix/<main>.wsx` file in the repo. For an
example, [see the `jpv` project].

When building a wix package, we define the following variables that should
be used:
* `Root` - The root directory of the project. Use this for all files
  referenced.
* `Version` - The version of the package being build in the correct format
  the MSI expects.
* `Platform` - The platform the package is being built for. Either `x86` or
  `x64`. This is simply expected to be passed along to the `Platform`
  attribute in the `Package` element.
* `Win64` - Is either `x86_64` or `x86`. This is simply expected to be
  passed along to any elements with a `Win64` attribute.
* `ProgramFilesFolder` - The directory that corresponds to the
  platform-specific program files folder to use.
* `BinaryName` - The name of the main binary.
* `BinaryPath` - The path to the main binary. Should not be `Root` prefixed.

[see the `jpv` project]: https://github.com/udoprog/jpv/tree/main/wix

<br>

## Deploying over ssh

The `deploy` action is a lightweight way of getting a project onto a server.

It builds the project, sends the binary over `ssh`, installs it, and makes sure
that a systemd unit is installed and running. The defaults are picked so
that this needs no configuration at all:

```sh
kick deploy --host moore docular
```

That builds with `cargo build --release`, installs `target/release/docular` as
`/usr/local/bin/docular`, and installs and starts a `docular.service`. Anything
the build needs can be passed along:

```sh
kick deploy --host moore docular --pre-build "trunk build --release" --features bundle
```

The same things go in the configuration once they stop fitting on a command
line, or when they belong to the project rather than to one deployment. How the
project is built goes in `[build]`, which [`kick install`][install-config]
shares to build and install the binary into `~/.cargo/bin`, and where it goes in
`[deploy]`:

```toml
[build]
pre_build = ["trunk build --release"]
features = ["bundle"]

[deploy]
host = "integration@moore"

[deploy.systemd]
args = ["--bind", "0.0.0.0:3004"]
user = "track"
group = "track"
```

The host can also be left out of the configuration, typically in a
[profile][deploy-profiles] which is meant for any machine, in which case it is
given when deploying:

```sh
kick deploy --to remote --host moore
```

Either way `kick deploy` runs the build, and over a single `ssh` connection
uploads the binary, stops the service, installs the binary into `/usr/local/bin`,
installs the unit into `/etc/systemd/system`, and starts the service again. The
unit is compared against the installed one first, so systemd is only reloaded
when it actually changed.

The unit comes from a built-in template which is filled in from the variables
in `[deploy.systemd]`, so there is nothing to write to get a working service. When you need something it doesn't cover, point `systemd` at a unit file
of your own instead — they are [minijinja] templates, so
`ExecStart={{ exec }} {{ args | join(" ") }}` picks up the remote path of the
binary along with anything else you have defined.

[minijinja]: https://docs.rs/minijinja

Before any of this happens the host is logged into to make sure that we can
actually reach it as the user we expect, that the commands being used are
available, and that `sudo` doesn't need a password. Finding that out after a
lengthy build is not very helpful. The connection is kept open while building
and the deployment reuses it, so the host is only logged into once.

That last one matters because the install script is handed to `ssh` as a single
non-interactive command, which runs under `/bin/sh` whatever the login shell
of the user is. There is no terminal for a password prompt to be
answered on, so every privileged command uses `sudo -n` and the deploying user is
expected to have a `NOPASSWD` entry in sudoers.

Since nothing is installed remotely unless the upload succeeded, a failed
deployment leaves the currently running service alone.

To see exactly what would happen without changing anything, use `kick deploy
--dry-run`. For all available options, see the [deployment
documentation][deploy-config].

<br>

## Version specification

Some actions need to determine a version to use, such as when creating a
github release or building a package.

For these you can:
* Provide the version through the `--version <version>` switch.
* Defining the `KICK_VERSION` environment variable.

This primarily supports plain versions, dates, or tags, such as `1.2.3`,
`2021-01-01`, or `nightly1` and will be coerced as appropriate into a
target version specification depending in which type of package is being
built.

This also supports simple expressions such as `$VALUE || %date` which are
evaluated left-to-right and picks the first non-empty version defined.

For a full specification of the supported format, see the [wobbly version
specification][wobbly-versions].

<br>

## Integrating with Github Actions

Sometimes you want to export information from Kick so that it can be used in
other Github Actions, most commonly this involves the resolved version from
a [version specification](#version-specification).

The `define` command can easily be used to achieve this:

```yaml
# If the `version` input is not available through a `workflow_dispatch`, defaults to a dated release.
env:
  KICK_VERSION: "${{github.event.inputs.version}} || %date"

jobs:
  build:
  - uses: udoprog/actions@kick
  - run: kick define --github-action
    id: release
  # echo the selected version
  - run: echo ${{steps.release.outputs.version}}
  # echo "yes" or "no" depending on if the version is a pre-release or not.
  - run: echo ${{steps.release.outputs.pre}}
```

Note that version information is exported by default when specifying
`--github-action`. For other information that can be exported, see `define
--help`.

[`&str`]: https://doc.rust-lang.org/std/primitive.str.html
[`Option`]: https://doc.rust-lang.org/std/option/enum.Option.html
[`std::collections::HashMap`]: https://doc.rust-lang.org/std/collections/struct.HashMap.html
[`String`]: https://doc.rust-lang.org/std/string/struct.String.html
[`u8`]: https://doc.rust-lang.org/std/primitive.u8.html
[config-paths]: https://github.com/udoprog/kick/blob/main/config.md#paths-and-environment-variables
[config]: https://github.com/udoprog/kick/blob/main/config.md
[deploy-config]: https://github.com/udoprog/kick/blob/main/config/deploy.md
[deploy-profiles]: https://github.com/udoprog/kick/blob/main/config/deploy.md#profiles
[install-config]: https://github.com/udoprog/kick/blob/main/config/install.md
[wobbly-versions]: https://github.com/udoprog/kick/blob/main/WOBBLY_VERSIONS.md
