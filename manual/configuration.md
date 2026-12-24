# Configuring a project

**What you'll do:** write a `Kick.toml` to change kick's defaults, see which
configuration kick loaded and why, and move the settings you want everywhere
into your global configuration.

kick runs without configuration, and everything it does has a default. A
`Kick.toml` is where you change those defaults, once, rather than on every
command.

## Your first `Kick.toml`

In [Your first check](first-check.md), kick proposed `license =
"MIT/Apache-2.0"` and an empty `authors` list. Suppose your projects use the
standard SPDX expression `MIT OR Apache-2.0`. Put a `Kick.toml` in the root of
the `hello` repository:

```toml
kick = "1.0"
license = "MIT OR Apache-2.0"
authors = ["Jane Doe <jane@example.com>"]
```

The `kick` key says [which version of the
format](reference/config.md#version) the file uses.

Run `kick check`, and the proposal follows your configuration:

```text
./Cargo.toml:
  package.license: wrong
./Cargo.toml:
7    description = "Says hello."
8    readme = "README.md"
9    repository = "https://github.com/example/hello"
10  -license = "MIT/Apache-2.0"
    +license = "MIT OR Apache-2.0"
11   keywords = ["hello"]
12   categories = ["development-tools"]
```

Every key `Kick.toml` takes is in the [reference](reference/config.md). The
ones you're likely to reach for first are [`license`, `authors`, `name` and
`disabled`](reference/config/toplevel.md), [badges](reference/config/badges.md)
for the README and crate documentation, and [`[actions]`](reference/config/actions.md)
for CI.

## A crate with its own license

The `license` and `authors` you set apply to every crate of a workspace. If one
of them differs, such as one which includes data from somewhere else, override
it in a table named after the crate:

```toml
license = "MIT OR Apache-2.0"

[crate.hello-data]
license = "(MIT OR Apache-2.0) AND Unicode-3.0"
```

`kick check` then expects the combined license in the `Cargo.toml` of
`hello-data`, and `MIT OR Apache-2.0` in all others. See the
[reference](reference/config/toplevel.md#cratename) for what else can be set for
a crate, such as its badges.

## Adding badges

Badges are a good example of configuration using templates—placeholders like
`{{package.repo}}` that kick fills in for each repository. Add one to
`Kick.toml`:

```toml
[[badge]]
id = "github"
alt = "github"
src = "https://img.shields.io/badge/github-{{package.repo | dash_escape}}-8da0cb?style=for-the-badge&logo=github"
href = "https://github.com/{{package.repo}}"
height = "20"
```

`{{package.repo}}` is filled in for each repo, here with `example/hello` from
the `origin` remote. `kick check` now proposes the badge both at the top of the
crate documentation in `src/lib.rs` and in the README it generates from it:

```text
./README.md:
1    # hello
2    
    +[<img alt="github" src="https://img.shields.io/badge/github-example/hello-8da0cb?style=for-the-badge&logo=github" height="20">](https://github.com/example/hello)
    +
3    Say hello to the world.
```

The variables available in templates, and how to define your own, are
described under [`[variables]`](reference/config/variables.md) and
[templates](reference/config/templates.md). To see the variables of a repo, run
`kick cat`, which you'll meet below.

## Where kick finds `Kick.toml`

kick determines a *root* for every command from your current directory:

* It searches the current directory and its parent directories; the root is the
  **outermost** directory (closest to the filesystem root) containing a
  `Kick.toml`.
* If no `Kick.toml` is found, the root is the git checkout you are in.

This lets a single `Kick.toml` sit above a whole tree of repositories, as
[Managing many repositories](many-repos.md) shows. It also means a stray
`Kick.toml` in a parent directory, such as your home directory, will take over
every project underneath it.

Configuration is layered from least to most specific:

1. kick's built-in defaults.
2. Your [global configuration](#your-own-defaults-the-global-configuration).
3. The `Kick.toml` at the root.
4. For one repo: a `[repo."<path>"]` section naming it, or a `Kick.toml` inside
   it.

A more specific layer wins per key, and lists such as `authors` are added to
rather than replaced.

## What did kick load?

When configuration doesn't do what you expect, ask kick:

```sh
kick inspect
```

It lists every `Kick.toml` it looked for in load order, what each one sets,
which repos it found and whether the command would run over them:

```text
Root: ~/hello
Current: . (relative to the root)
Worktree: none

Configuration, in load order:
  1. built-in defaults (built-in)
       sets: variables.ci_name, variables.weekly_name
  2. ~/hello/Kick.toml (loaded)
       applies to every repo
       version 1.0
       sets: license, authors, badge
  3. ~/.config/kick/Kick.toml (missing)
       global user configuration, applies to every repo as the least specific layer
...
```

It ends with the effective `[build]`, `[install]` and `[deploy]`
configuration, which [Installing and deploying](deploying.md) uses.
`kick inspect --json` prints the same for scripts. It lists problems with
settings, such as a misspelled key, as warnings, and exits with an error when a
configuration file can't be read or isn't valid TOML, which makes other commands
refuse to run (see [Problems in the
configuration](reference/config.md#problems-in-the-configuration)).

To see the result of all the layers for a repo, use `kick cat`. It prints the
repo's effective `name`, its merged configuration and the variables templates
are rendered with:

```text
# .
name = "hello"

[config]
license = "MIT OR Apache-2.0"
authors = ["Jane Doe <jane@example.com>"]
...

[variables.package]
name = "hello"
repo = "example/hello"
description = "Says hello."
```

To print only the effective variables for each repo, use `kick variables`.

For a quick trace on any command, add `-V`. It prints each configuration file
as it is loaded, and whether each `[repo."<path>"]` section applied:

```text
config: Kick.toml (loaded)
config: global ~/.config/kick/Kick.toml (missing)
```

## Your own defaults: the global configuration

Your license and name are the same in every project, so they don't belong in
each project's `Kick.toml`. Put them in your global configuration instead,
`~/.config/kick/Kick.toml` on Linux (`kick info` prints where it is on your
system):

```toml
# ~/.config/kick/Kick.toml
kick = "1.0"
license = "MIT OR Apache-2.0"
authors = ["Jane Doe <jane@example.com>"]
```

It has the same schema as a project `Kick.toml`, but it is the least specific
layer, so anything a project sets wins over it. Remove the two keys from the
project's `Kick.toml` and `kick inspect` shows them coming from the global file
instead:

```text
  3. ~/.config/kick/Kick.toml (loaded)
       global user configuration, applies to every repo as the least specific layer
       version 1.0
       sets: license, authors
```

The global configuration can also hold the list of projects you work on, which
the next chapter covers.

If you keep `~/.config/kick` in a public git repository, put private settings
in `*.toml` files under `~/.config/kick/user.d/`. Those files are loaded after
the global `Kick.toml`.

To split your configuration across multiple repositories—such as a public one
and a private one—check each out under `~/.config/kick/repos.d/<name>/`.
Top-level settings in a configuration repo apply only to the repositories
listed in it. When a repository appears in more than one configuration repo,
they layer in ascending order of the `priority` set in each `Kick.toml`:

```toml
# ~/.config/kick/repos.d/private/Kick.toml
kick = "1.0"
priority = 10
authors = ["Jane Doe <jane@private.example.com>"]
```

`kick inspect` then names the repo each global file comes from:

```text
  4. ~/.config/kick/repos.d/private/Kick.toml (loaded)
       global user configuration from repos.d/private, priority 10, applies to repos listed in it
       version 1.0
       sets: authors
```

See [global configuration](reference/config.md#global-configuration) for the
details, and [splitting public and private
configuration](many-repos.md#splitting-public-and-private-configuration) for a
walkthrough, including moving an existing `~/.config/kick` checkout into
`repos.d/` with `kick config migrate`.

## Paths and environment variables

Paths in `Kick.toml`, such as template files and `[repo."<path>"]` keys, can
start with `~/` and use environment variables:

```toml
lib = "${KICK_TEMPLATES:-$HOME/.config/kick/templates}/lib.md"
```

An unset variable without a `:-` fallback is an error rather than an empty
string. Relative paths are relative to the `Kick.toml` they're written in. See
[paths and environment variables](reference/config.md#paths-and-environment-variables).

## Next

Put kick to work on more than one repository:
[Managing many repositories](many-repos.md).
