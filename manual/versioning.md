# Versioning and publishing

**What you'll do:** bump the version of a crate, make the release commit and
tag, keep version numbers in documentation in step, version several crates
together, and publish a workspace to crates.io in the right order.

## See the current versions

```sh
kick version
```

```text
.: hello 0.1.0
```

Without any options, `kick version` lists every publishable crate with its
version. In a workspace, crates which inherit `workspace.package.version` are
marked `workspace`, and crates which share a version through a
[version group](#version-several-crates-together) name it:

```text
repos/kick: foo 0.1.0 (workspace; group: foo, foo-macros)
repos/kick: foo-macros 0.1.0 (group: foo, foo-macros)
```

## Bump a version

Pick the part to bump with `--major`, `--minor` or `--patch`, set a
pre-release with `--pre <pre>`, or give an exact version with `--override
<version>` (`--override <crate>=<version>` for one crate). Try it with
`--dry-run` first:

```sh
kick version --minor --commit --dry-run
```

```text
.: hello 0.1.0 -> 0.2.0
./Cargo.toml:
1    [package]
2    name = "hello"
3   -version = "0.1.0"
    +version = "0.2.0"
4    authors = ["Jane Doe <jane@example.com>"]
5    edition = "2024"
INFO kick::changes: Would make commit `Release 0.2.0`
INFO kick::changes: Would make tag `0.2.0`
```

Without `--dry-run`, the new versions are [staged](fixing.md#staged-changes)
like any other change, and saved with `kick changes --save`, or straight away
with `--save`. With `--commit`, saving also makes the release commit and tags
it:

```sh
kick version --minor --commit --save
```

```text
./Cargo.toml: Saved
INFO kick::changes: Making commit `Release 0.2.0`
INFO kick::changes: Tagging `0.2.0`
```

Nothing is pushed. Look the commit over and push it, and the tag, yourself.

When you name only some of the crates, the release commit names every crate
whose version changes and tags each of them as `<crate>-<version>` rather than
with the bare version, so releases of different crates in one repo don't share
a tag:

```sh
kick version --patch hello hello-cli --commit --save
```

```text
INFO kick::changes: Making commit `Release hello-0.1.1, hello-cli-0.3.2`
INFO kick::changes: Tagging `hello-0.1.1`
INFO kick::changes: Tagging `hello-cli-0.3.2`
```

The same happens, named or not, when the crates end up with different
versions, such as when `--patch` bumps crates which are on versions of their
own. When they all end up on one version, and no crates or every crate which
would change with none named are named, the commit and tag are the bare
`Release <version>` and `<version>`.

The crates of a [version group](#version-several-crates-together) are one
entry in the message and get one tag, named after the group's `name`, or else
the first published crate listed in it. With `crates = ["hello", "hello-macros"]`:

```sh
kick version --patch hello-macros --commit --save
```

```text
INFO kick::changes: Making commit `Release hello-0.1.1`
INFO kick::changes: Tagging `hello-0.1.1`
```

After changing the versions, kick checks the repo the way
[`kick check`](first-check.md) does, so anything that depends on the version,
such as a README generated from documentation which mentions it, is fixed in
the same change. Skip that with `--no-check`. Crate names given as arguments,
like `kick version --patch hello-macros`, only change those crates.

## Keep versions in documentation in step

Documentation often tells people which version to depend on:

```rust
//! ```toml
//! hello = "0.1.0"
//! ```
```

List the files and a pattern for such references with
[`[[version]]`](reference/config/versions.md), and `kick version` replaces them
too. The `version` group of the regular expression is what gets replaced:

```toml
[[version]]
paths = ["src/**/*.rs"]
pattern = "//!\\s+[a-z-]+\\s*=\\s*.+(?P<version>[0-9]+\\.[0-9]+\\.[0-9]+).+"
```

Only matches of the version you're bumping *from* are replaced, so a version
of some other crate in the same file is left alone.

## Version several crates together

A crate and its proc-macro crate are usually released together, with the same
version. Say so with a [`[[version_group]]`](reference/config/versions.md#version_group):

```toml
[[version_group]]
crates = ["foo", "foo-macros"]
```

Bumping either one now bumps both, to the same version, based on the highest
of their current versions. Give the group a `name` to release it under that
name, as in `Release foo-suite-1.2.0` and the tag `foo-suite-1.2.0`, rather
than as its first crate. `kick check` reports group members whose version
has drifted from the others and proposes bringing them back in line. Pass
`--no-group` to `kick version` to change only the crates you named.

Crates which inherit their version with `version.workspace = true` always move
together, since changing their version means changing
`[workspace.package] version`.

## Publish

Publishing a workspace by hand means working out which crate has to go first.
`kick publish` does it for you, running `cargo publish` for every publishable
crate of the workspace so that each one is published after the crates it
depends on:

```sh
kick publish --dry-run
```

`--dry-run` passes `--dry-run` to `cargo publish`, so you see the order and
that each crate packages without publishing anything. Name crates to only
publish those, `--skip <crate>` to leave one out, and pass anything else to
`cargo publish` with `--option`, such as `--option=--locked`.

While planning, kick looks up each crate's version on the crates.io index and
leaves out the ones already published, yanked versions included since cargo
can't publish those again, logging `<crate>@<version> is already published,
skipping`. So after a release only the crates that still need publishing are
listed, and a publish that stopped halfway picks up where it left off. If the
index can't be reached kick warns and plans the crate anyway, and the publish
is skipped if cargo then reports the version as already uploaded. Publishing to
another registry, pass `--index` with its sparse index URL (`sparse+https://...`)
or a local directory with the same layout.

A dev-dependency on a crate which is published later would make `cargo
publish` fail, since that version isn't on the registry yet. kick removes such
dev-dependencies from `Cargo.toml` while publishing and puts them back
afterwards. Pass `--keep-circular-dev` to leave the manifest alone and only pass
`--no-verify` instead.

A [trug] module crate can ship a prebuilt wasm, named in its manifest. kick
rebuilds it before publishing the crate, so the package never carries a stale
one:

```toml
[package]
include = ["src/**", "trug/module.wasm"]

[lib]
crate-type = ["cdylib", "rlib"]

[package.metadata.trug.module]
abi = 1
wasm = "trug/module.wasm"
```

kick builds the library for `wasm32-unknown-unknown` the way trug builds
modules from source (release, `opt-level = "s"`, `lto = true`,
`codegen-units = 1`) and copies it to the `wasm` path, which has to be inside
the crate and listed in `include`. Add the target with `rustup target add
wasm32-unknown-unknown` if it is missing. Keep the file out of git with
`.gitignore`: cargo counts it as uncommitted, so kick checks with git that
nothing else in the crate is, and then passes `--allow-dirty` for it. With
`--allow-dirty <crate>` that check is skipped.

[trug]: https://github.com/udoprog/trug

## Versions outside of Cargo.toml

Packages, GitHub releases and CI builds need a version too, often one that
isn't a crate's version, like a dated nightly. Commands which need one take
`--version`, or the `KICK_VERSION` environment variable, which can be a plain
version, a date or a name:

```sh
kick define --version 1.2.3
kick define --version %date
kick define --version nightly1
```

`kick define` prints the version it resolved and whether it is a pre-release,
which is how you try a version out:

```text
version=2026-11-28
pre=no
```

It can also be an expression which picks the first candidate that isn't
empty, which is what makes it useful in CI, where a variable is often empty:

```sh
kick define --version '%custom || %date' --define custom=2.0.0
```

```text
version=2.0.0
pre=no
```

The full syntax is in the
[wobbly version specification](reference/wobbly-versions.md), and
[Running GitHub workflows locally](workflows.md#using-kick-in-github-actions)
shows it in a release workflow.

## Checking the version being released

A release workflow which is triggered by a tag should make sure the tag
agrees with the version in `Cargo.toml`, so that a package isn't built with
one version from a crate which has another. `kick version --verify` compares
the version given through `--version` or `KICK_VERSION` to it, and fails if
they differ:

```sh
KICK_VERSION=0.1.4 kick version --verify
```

```text
.: 0.1.4: matches version 0.1.4 of hello
```

A repo with many crates is tagged `<crate>-<version>` by `kick version
--commit`, and the [name](reference/wobbly-versions.md) in front of the
version picks the crate to compare to, or every crate of the
[`[[version_group]]`](reference/config/versions.md) released under that name.
Without a name it is the primary crate:

```sh
KICK_VERSION=hello-cli-0.3.0 kick version --verify
```

```text
Version `hello-cli-0.3.0` (0.3.0) does not match Cargo.toml: `hello-cli` has version 0.2.1
```

In a workflow it is a job which the others wait for:

```yaml
on:
  push:
    tags:
    - 'hello-*'

env:
  KICK_VERSION: "${{github.event.inputs.version}} || %{github.tag}"

jobs:
  version:
    runs-on: ubuntu-latest
    steps:
    - uses: actions/checkout@v7
    - uses: udoprog/actions@kick
    - run: kick version --verify
```

## Next

Turn a release into packages: [Packaging](packaging.md).
