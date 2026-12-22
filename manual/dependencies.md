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

It reads every `Cargo.toml` in each repo's workspace, including renamed,
target-specific, and workspace dependencies. Add a SemVer version requirement
(such as `'<1.0.120'`) to see only declarations that could match an affected
version:

```sh
kick deps serde '<1.0.120'
```

```text
repos/alpha: Cargo.toml [dependencies] serde = "1.0.100"
1 declaration in 1 repo
```

A declaration matches if the lowest version allowed by its requirement matches
the selector (for example, `1.2` is tested as `1.2.0`). You can also write the
selector inline as `serde@^1`.

This only reads your local manifests. Nothing is fetched from the network.

## What's out of date?

`--outdated` checks your version requirements against the newest versions on
crates.io:

```sh
kick deps --outdated
```

```text
repos/beta: Cargo.toml [dependencies] syn = "1.0.50" (latest 3.0.10)
1 outdated declaration in 1 repo
```

A dependency is outdated when its requirement does not allow the newest
release. `serde = "1.0.100"` is not reported because it already allows every
`1.x` release; `cargo update` is enough to update it. A requirement which is
ahead of the newest release isn't outdated either. Pass a crate name to check
only that crate.

Path and git dependencies are not checked, and neither are those with a
`registry` of their own, which kick warns about.

Add `--transitive` to check every package locked in `Cargo.lock` as well,
labelled with what it takes to update it:

* `requirement`: the manifest must be updated.
* `locked`: the version requirement already allows the latest release, so
  `cargo update` fixes it.
* `transitive`: an indirect dependency, listed alongside the packages pulling
  it in.

To compare against another registry, pass `--index` with a sparse index URL or
a local directory with the same layout.

`kick deps --patched` lists crates overridden with `[patch]` or `[replace]`
sections in `Cargo.toml`, which are easy to forget once an upstream fix has
been released.

## Upgrade

`kick upgrade` runs `cargo upgrade` from
[cargo-edit](https://github.com/killercup/cargo-edit) in each repo, so install
that first (`cargo install cargo-edit`). It is run in the directory of the
repo's [`cargo_toml`](reference/config/toplevel.md#cargo_toml). Like everything else in kick, it
[stages](fixing.md#staged-changes) the result instead of writing it:

```sh
kick upgrade
```

```text
✓   1.6s repos/alpha upgrade 1/2
✓   1.6s repos/gamma upgrade 2/2
✓   1.6s kick upgrade · 2 ok
```

See [Follow what kick is doing](many-repos.md#follow-what-kick-is-doing) for how
to read this, and pass `--verbose` to see the commands and what came of each, such
as `1 file changed` or `nothing to upgrade`.

The manifests and lock files `cargo upgrade` changed are put back as they
were, and the changes are shown as diffs. Apply them with `kick changes --save`
once you've looked them over, or pass `--save` straight away. Anything after
`--` is passed on to `cargo upgrade`, as in `kick upgrade -- --incompatible`,
and `--workspace` and `--exclude <crate>` are passed along too.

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

`kick msrv` finds your crate's MSRV (minimum supported Rust version)—the oldest
Rust release that builds it—by testing versions through `rustup` and narrowing
down the result. It requires `rustup` and installs the toolchains it tests.

```sh
kick msrv
```

```text
✗   2.1s Rust 1.92 · does not build tool (exit code 101)
✓   3.4s Rust 1.96 · builds
✓   3.2s Rust 1.94 · builds
✗   1.9s Rust 1.93 · does not build tool (exit code 101)
✓  10.7s kick find msrv . · Rust 1.94
```

Pass `--verbose` to see why a version doesn't build.

By default it runs `cargo build --all-features` and tries versions from the
`rust-version` in `Cargo.toml`, or the first with the 2021 edition without one,
up to your current `rustc`. `--earliest` and `--latest` change the range, and a
command after the options replaces the build, such as `kick msrv -- cargo check`. Once you know it, declare it as
`rust-version` in `Cargo.toml`, and `kick check` keeps your CI testing with it,
as [Running GitHub workflows locally](workflows.md#keeping-actions-up-to-date)
shows. `--save` does this for you, in `[workspace.package]` for crates which
have `rust-version.workspace = true`.

## Next

Release what you've updated: [Versioning and publishing](versioning.md).
