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
in your state directory (`~/.local/state/kick/sets/` on Linux). Name a set of
your own for the repos a run failed on or didn't get to, if it is interrupted,
with `--set-remaining <name>`.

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
kick set rename core primary
kick set delete retry
```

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
* `@unreleased`: repos whose checked out revision has no tag on the remote,
  which is to say something has been committed since the last release.

Commit everywhere you have work in progress, or see what's unreleased:

```sh
kick run --set @dirty git status --short
kick run --set @unreleased git log --oneline -3
```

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

Note that `--set` implies `--all`. Inside of a project whose repos you
declared in its `Kick.toml`, that means sets select among your *global* repos
if your global configuration declares any, so use set expressions from a
directory where the repos you mean are the ones kick acts on.

## Next

Run CI on your own machine: [Running GitHub workflows locally](workflows.md).
