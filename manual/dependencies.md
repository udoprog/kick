# Keeping dependencies up to date

**What you'll do:** find every repo which depends on a crate, spot the
dependencies which have fallen behind, upgrade them, and find out which Rust
version your crate really needs.

These commands work over one repo or all of them, like every other, so the
examples run from the projects root of
[Managing many repositories](many-repos.md).

## Who depends on this?

A crate you maintain had a bug fix, and you want to know which of your projects
to update. `kick deps` lists every declaration of a crate across your repos:

```sh
kick deps serde
```

```text
repos/alpha: Cargo.toml [dependencies] serde = "1.0.100"
repos/beta: Cargo.toml [dependencies] serde = "1.0.150"
2 declarations in 2 repos
```

It reads every `Cargo.toml` in each repo's workspace, and finds renamed,
target-specific and workspace dependencies too. Add a semver selector to only
see the declarations which could still pick an affected version:

```sh
kick deps serde '<1.0.120'
```

```text
repos/alpha: Cargo.toml [dependencies] serde = "1.0.100"
1 declaration in 1 repo
```

A declaration matches when the lowest version its requirement admits does, so
`1.2` is tested as `1.2.0`. The selector can also be written as `serde@^1`.

This only reads your local manifests. Nothing is fetched.

## What's out of date?

`--outdated` checks your requirements against the newest versions on
crates.io:

```sh
kick deps --outdated
```

```text
repos/beta: Cargo.toml [dependencies] syn = "1.0.50" (latest 3.0.10)
1 outdated declaration in 1 repo
```

A dependency is outdated when its requirement doesn't admit the newest
version. `serde = "1.0.100"` isn't reported, since it admits every `1.x`
release; `cargo update` is enough to move it. Give a crate name to only check
that one.

Add `--transitive` to also check every package locked in `Cargo.lock`, each
labelled with what it takes to update it:

* `requirement`: the manifest has to change.
* `locked`: the requirement is fine but the locked version is older, which
  `cargo update` fixes.
* `transitive`: something you don't depend on directly, with the packages
  pulling it in.

To compare against another registry, pass `--index` with a sparse index URL or
a local directory with the same layout.

`kick deps --patched` lists the crates you've overridden with `[patch]` or
`[replace]`, which is easy to forget about once the fix you were waiting for has
been released.

## Upgrade

`kick upgrade` runs `cargo upgrade` from
[cargo-edit](https://github.com/killercup/cargo-edit) in each repo, so install
that first (`cargo install cargo-edit`). Like everything else in kick, it
[stages](fixing.md#staged-changes) the result instead of writing it:

```sh
kick upgrade
```

The manifests and lock files `cargo upgrade` changed are put back as they
were, and the changes are shown as diffs. Apply them with `kick changes --save`
once you've looked them over, or pass `--save` straight away. Anything after
the options is passed on to `cargo upgrade`, and `--workspace` and `--exclude
<crate>` are passed along too.

Some dependencies shouldn't be upgraded blindly. List them in the repo's
configuration and `kick upgrade` leaves them alone:

```toml
[repo."repos/alpha".upgrade]
exclude = [
    # Has a complex set of version-dependent feature flags.
    "libsqlite3-sys",
]
```

After upgrading, run the tests everywhere, and retry the failures with
[`--set bad`](sets.md#retry-what-failed):

```sh
kick run cargo test
```

## Which Rust version do I need?

`kick msrv` finds the oldest Rust version a crate builds with, by building it
with each version through `rustup` and narrowing it down. It needs `rustup`,
and installs the toolchains it tries.

```sh
kick msrv
```

By default it runs `cargo build --all-features` and tries versions from the
first with the 2024 edition up to your current `rustc`. `--earliest` and
`--latest` change the range, and a command after the options replaces the
build, such as `kick msrv -- cargo check`. Once you know it, declare it as
`rust-version` in `Cargo.toml`, and `kick check` keeps your CI testing with it,
as [Running GitHub workflows locally](workflows.md#keeping-actions-up-to-date)
shows.

## Next

Release what you've updated: [Versioning and publishing](versioning.md).
