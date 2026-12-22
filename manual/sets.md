# Repo sets

**What you'll do:** rerun a command over just the repos where it failed, keep
named groups of repos, and select repos with set expressions such as "every
repo with uncommitted changes".

This builds on the projects directory from
[Managing many repositories](many-repos.md).

## Retry what failed

Every command which runs over repos sorts them as it goes: the ones it
succeeded on go into a set named `good`, and the ones it failed on into `bad`.
Run something which fails in some repos:

```sh
kick run cargo test
```

Then fix what you found, and rerun it over only the repos that failed:

```sh
kick run --set bad cargo test
```

Each run replaces `good` and `bad`, so after the retry `bad` holds whatever is
still failing. Repeat until it's empty. `kick set ls` shows the sets and how many
repos each holds:

```text
bad   temporary  2 repos (2026-11-28 18:20:11, 3 snapshots)
good  temporary  0 repos (2026-11-28 18:20:11, 3 snapshots)
```

These are *temporary* sets. kick keeps the three most recent snapshots of each
in your state directory (`~/.local/state/kick/sets/` on Linux). If a long run
might be interrupted, pass `--set-remaining <name>` to save any failed or
unvisited repositories into a named set.

## Keep a group of repos

When you keep coming back to the same group of repos, give it a name with a
*persistent* set:

```sh
kick set create core -n alpha
```

```text
Created persistent set `core` with 1 repo (./sets/core)
```

A persistent set is a plain file with one repo per line, in a `sets/` directory
at the root (or `~/.config/kick/sets/` for your global repos). Edit it by hand,
with `kick set edit core`, or with the `kick set` commands, which keep its
comments and order:

```text
repos/alpha
# ignore this for now
# repos/unsync
```

The repos to add or remove are picked with the usual `-p` and `-n` options:

```sh
kick set add core -n beta                  # add repos to a set
kick set remove core -p repos/beta         # remove repos from a set
kick set show core                         # print the repos in a set
kick set show '@all - core'                # print the repos a set expression selects
kick set create retry --set bad            # keep a temporary set for later
kick set mv core primary
kick set rm retry
```

The name of a set can contain `a-z`, `A-Z`, `0-9` and `_`. Anything else, such as
the `-` in `my-set`, would be read as part of a [set expression](#set-expressions).

Persistent and temporary sets share one namespace, and a persistent set wins
over a temporary one with the same name. `good` and `bad` are reserved for
runs.

## Special sets

A few sets are computed when you use them:

* `@all`: every repo.
* `@dirty`: repos with uncommitted changes.
* `@outdated`: repos which are out of date with their remote. Add `--fetch` to
  fetch from the remotes first.
* `@cached`: repos with [staged changes](fixing.md#staged-changes).
* `@unreleased`: repos whose checked-out commit has no tag on the remote
  (meaning commits were added since the last release).

Commit everywhere you have work in progress, or see what's unreleased:

```sh
kick run -V --set @dirty git status --short
kick run -V --set @unreleased git log --oneline -3
```

### Groups

Any other `@<group>` selects the repos in that group. Put repos in groups with
[`groups`](reference/config/toplevel.md#groups) in your `Kick.toml`:

```toml
[repo."repos/alpha"]
groups = ["web"]
```

```sh
kick check --set @web
kick run --set '@rust - @web' cargo test
```

Repos with a `Cargo.toml` are in `@rust` automatically, unless you turn it off
with [`auto_groups = false`](reference/config/toplevel.md#auto_groups).

A name which is neither a built-in set nor a configured group is an error.

## Set expressions

`--set` takes an expression, evaluated left to right:

* `a + b` adds the repos of `b` to `a`.
* `a - b` removes the repos of `b` from `a`.
* `a & b` keeps the repos in both.
* `a ^ b` keeps the repos in one but not the other.

```sh
kick check --set '@all - core'            # everything but the core repos
kick run --set 'bad - @dirty' cargo test   # retry failures you haven't touched yet
```

A set which doesn't exist is empty, and is warned about. This is the case for
`bad` before the first run.

Note that `--set` implies `--all`. Inside a project with its own `Kick.toml`,
that selects from your *global* repos if any are declared. Run set expressions
from a directory where kick targets the set of repositories you intend.

## Next

Run CI on your own machine: [Running GitHub workflows locally](workflows.md).
