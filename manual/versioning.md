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
version. These are the members of the workspace as cargo sees them, which includes
path dependencies inside it and leaves out what is under `exclude`. In a workspace,
crates which inherit `workspace.package.version` are marked `workspace`, and crates
which share a version through a [version group](#version-several-crates-together)
name it:

```text
repos/kick: foo 0.1.0 (workspace; group: foo, foo-macros)
repos/kick: foo-macros 0.1.0 (group: foo, foo-macros)
```

## Bump a version

Pick the part to bump with `--major`, `--minor` or `--patch` (or the kind of
change with [`--breaking`, `--feature` or
`--fix`](#bump-by-the-kind-of-change)), set a pre-release with `--pre <pre>`,
or give an exact version with `--exact <version>`, which applies to every
selected crate (all publishable crates when none are named). Use `--exact <crate>=<version>` for one crate. Try it with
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
✓   0.0s kick bump version .
    info Would make commit `Release 0.2.0`
    info Would make tag `0.2.0`
```

Without `--dry-run`, the new versions are [staged](fixing.md#staged-changes)
like any other change, and saved with `kick changes --save`, or straight away
with `--save`. With `--commit`, saving also makes the release commit and tags
it:

```sh
kick version --minor --commit --save
```

```text
.: hello 0.1.0 -> 0.2.0
...
✓   0.0s kick bump version .
✓   0.0s kick saving files . · 1 file saved
✓   0.0s committing · `Release 0.2.0`, 1 file
✓   0.0s tagging · `0.2.0`
✓   0.0s kick release .
```

Nothing is pushed. Look the commit over and push it, and the tag, yourself.

The commit has only the files kick wrote: those with the new versions, and
those it fixed when checking the repo, described below. This includes files it
created, such as a missing `README.md`. If other tracked files are modified or
already staged, kick lists them in a warning, also with `--dry-run`, and leaves
them as they are:

```text
!   warn .: Leaving modified files which kick did not write out of the commit: notes.txt
```

A file kick wrote which git ignores is not committed either, and is listed in a
warning of its own unless it is a `Cargo.lock`.

A file kick writes is committed whole, so if you had other edits in, say,
`Cargo.toml`, they become part of the release commit.

If anything fails before the files are saved, such as the check, the new versions
in that repo are [dropped](fixing.md#when-a-repository-fails), so running the
command again doesn't bump them twice.

If the files are saved but the commit fails, because of a commit hook for
example, fix the cause and run `kick changes --save` to make the commit from
the files which were already saved.

A release fails before changing anything if one of its tags already exists. If
the commit is made but tagging it fails, fix the cause and run
`kick changes --save`, which goes on with the tags that are missing as long as the
release commit is the last one.

If the last commit already has the versions being released, because they were
changed by hand or in another commit, pass `--same` (or give them with
`--exact`). There is then nothing to commit, so kick tags the last commit
instead of making one:

```sh
kick version --same --commit --save
```

```text
...
✓   0.0s committing · nothing to commit, tagging `HEAD`
✓   0.0s tagging · `0.2.0`
```

`--same` takes crate names like the bump flags (`kick version --same hello
--commit --save`), so you can tag a subset of crates or combine it with bumps
for other crates. This is refused while a released crate's `Cargo.toml` has
changes which are not committed. If the check fixes something, there is
something to commit, and a release commit is made as usual.

When you name only some of the crates, as arguments, after a level flag or with
`--exact <crate>=<version>`, the release commit names every crate
whose version changes and tags each of them as `<crate>-<version>` rather than
with the bare version, so releases of different crates in one repo don't share
a tag:

```sh
kick version --patch hello hello-cli --commit --save
```

```text
...
✓   0.0s committing · `Release hello-0.1.1, hello-cli-0.3.2`, 2 files
✓   0.0s tagging · `hello-0.1.1`
✓   0.0s tagging · `hello-cli-0.3.2`
```

The same per-crate naming is used whenever updated crates end up at different
versions (for example, when `--patch` bumps crates that were already on
different versions). When all updated crates share a single version—and you did
not restrict the command to a subset of crates—kick uses the shorter
`Release <version>` commit message and `<version>` tag.

The crates of a [version group](#version-several-crates-together) are one
entry in the message and get one tag, named after the group's `name`, or else
the first published crate listed in it. With `crates = ["hello", "hello-macros"]`:

```sh
kick version --patch hello-macros --commit --save
```

```text
...
✓   0.0s committing · `Release hello-0.1.1`, 2 files
✓   0.0s tagging · `hello-0.1.1`
```

After changing the versions, kick checks the repo the way
[`kick check`](first-check.md) does, so anything that depends on the version,
such as a README generated from documentation which mentions it, is fixed in
the same change. Skip that with `--no-check`. Crate names given as arguments,
like `kick version --patch hello-macros`, only change those crates. A name which
is not a crate in any of the selected repos is an error and changes nothing, and
so is one of a crate with `publish = false`, unless its
[version group](#version-several-crates-together) has a published crate.

### Bump by the kind of change

`--major`, `--minor` and `--patch` always bump that part of the version. Under
Cargo's semver, though, the leftmost non-zero part is the breaking one, so
`--minor` on `0.3.0` makes `0.4.0`, a breaking release. To bump for the kind of
change instead, use `--breaking`, `--feature` or `--fix`, which pick the part
from each crate's current version:

| flag | `X.Y.Z` (X ≥ 1) | `0.Y.Z` (Y ≥ 1) | `0.0.Z` |
|---|---|---|---|
| `--breaking` | `(X+1).0.0` | `0.(Y+1).0` | `0.0.(Z+1)` |
| `--feature` | `X.(Y+1).0` | `0.Y.(Z+1)` | error |
| `--fix` | `X.Y.(Z+1)` | `0.Y.(Z+1)` | error |

```sh
kick version --feature --commit --dry-run
```

```text
.: hello 0.1.0 -> 0.1.1
```

Each crate is bumped from its own version, and a
[version group](#version-several-crates-together) from the highest version
among its crates, so a `1.x` and a `0.x` crate bumped together each get the
right bump. Every bump of a `0.0.z` version is breaking for Cargo, so
`--feature` and `--fix` refuse to bump one and change nothing, naming the
crates; use `--breaking`, or `--patch` to bump it anyway. They combine with
`--pre`, `--commit`, `--no-group` and crate names like the other bump flags,
and with each other for [different crates](#bump-crates-at-different-levels).

### Bump crates at different levels

Every level flag (`--major`, `--minor`, `--patch`, `--breaking`, `--feature`,
`--fix` and `--same`) takes the crates which get that level, so one run can
bump some crates more than others:

```sh
kick version --fix hello --feature hello-cli hello-test --commit --dry-run
```

```text
.: hello 0.1.0 -> 0.1.1
.: hello-cli 1.3.0 -> 1.4.0
.: hello-test 1.0.2 -> 1.1.0
    info Would make commit `Release hello-0.1.1, hello-cli-1.4.0, hello-test-1.1.0`
```

One level flag may be given without crates. It then applies to the crates
given as arguments, like `kick version hello --patch`, or with none to every
crate not named by another level flag, so `kick version --patch --minor
hello-cli` bumps `hello-cli` by minor and everything else by patch. A crate
can only have one level, and the crates of a
[version group](#version-several-crates-together) are bumped together, so
naming them under different levels is an error unless `--no-group` is given.
`--exact <crate>=<version>` sets crates which have no level, and `--pre`
applies to every bumped crate.

## Keep versions in documentation in step

Documentation often tells people which version to depend on:

```rust
//! ```toml
//! hello = "0.1.0"
//! ```
```

List the files and a pattern for such references with
[`[[version]]`](reference/config/versions.md), and `kick version` updates them
too. The named capture group `(?P<version>...)` in the regular expression marks
the part that gets replaced:

```toml
[[version]]
paths = ["src/**/*.rs"]
pattern = "//!\\s+[a-z-]+\\s*=\\s*.+(?P<version>[0-9]+\\.[0-9]+\\.[0-9]+).+"
```

Only matches of the version you're bumping *from* are replaced, so a version
of some other crate in the same file is left alone.

## Version several crates together

A crate and its procedural macro crate are usually released together at the
same version. Declare that with a
[`[[version_group]]`](reference/config/versions.md#version_group):

```toml
[[version_group]]
crates = ["foo", "foo-macros"]
```

Bumping either one now bumps both, to the same version, based on the highest
of their current versions. Give the group a `name` to release it under that
name, as in `Release foo-suite-1.2.0` and the tag `foo-suite-1.2.0`, rather
than as its first crate. `kick check` reports group members whose version
has drifted from the others and proposes bringing them back in line, and
`kick publish foo` [publishes](#publish) both. Pass `--no-group` to
`kick version` or `kick publish` to act on only the crates you named.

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

This lists what would be published. `--dry-run` makes it `cargo publish
--dry-run`, which `--save` runs, so you see the order and that each crate packages
without publishing anything:

```sh
kick publish --dry-run --save
```

Name crates to only publish those, `--skip <crate>` to leave one out, and pass anything else to
`cargo publish` with `--option`, such as `--option=--locked`. A name which is not
a crate in any of the selected repos is an error.

Either way the publishes are [staged](fixing.md#staged-changes), and
made with `kick changes --save`, or straight away with `--save`.

While publishing, kick shows which crate it is at and what cargo is doing, and
ends with what became of each crate. A crate which depends on one that failed is
not published, the others still are:

```text
✓  21.4s publishing hello-core 0.2.0 · 1/4 · published
✗   3.2s publishing hello-macros 0.2.0 · exit code 101
error: failed to verify package tarball
✗   0.0s publishing hello 0.2.0 · not published, since `hello-macros` was not
✓  19.8s publishing hello-cli 0.2.0 · 4/4 · published
✗  44.4s kick publish . · 2 published, 1 failed, 1 not published
Published (2 crates):
  hello-core 0.2.0
  hello-cli 0.2.0
Failed to publish (1 crate):
  hello-macros 0.2.0, exit code 101
Did not publish (1 crate):
  hello 0.2.0, since `hello-macros` was not published
```

Those which were not published stay staged, so fix the cause and run
`kick changes --save` to publish the rest. Interrupting kick with Ctrl-C
publishes no more crates after the current one. Pass `--verbose` to see every
command kick runs along with everything it prints.

A publish can't be undone, so kick refuses to make one which covers more than
one repo unless you say so. It stops before saving or publishing anything, and
lists what it was about to publish and the option to pass:

```sh
kick publish --all --save
```

```text
✗  error Refusing to publish crates from 2 repos, which can't be undone:   repos/hello: hello 0.2.0, hello-macros 0.2.0   repos/world: world 1.0.3
Hint: pass `--allow-dangerous publish-2-repos` to go ahead
```

```sh
kick publish --all --save --allow-dangerous publish-2-repos
```

`kick changes --save` takes the same option for publishes which were staged.
Only repos with a crate left to publish count, not those where every version
is already published, and one repo needs no option however many crates it has.
The phrase has to match exactly, so one for another number of repos is refused
and you get to see what changed. `--dry-run`, and staging without `--save`,
don't need it and tell you the phrase to use. It can only be given on the
command line, not in `Kick.toml` or the environment.

Since the crates of a [version group](#version-several-crates-together) are
released together, naming one of them publishes every publishable crate in its
group and logs each crate it pulled in. `--skip <crate>` still leaves a member
out, and `--no-group` publishes only the named crates.

While planning, kick checks each crate's version against the crates.io index
and skips versions that are already published (including yanked versions, which
cargo cannot re-upload), logging `<crate>@<version> is already published,
skipping`. After a release, only unpublished crates are listed, and an
interrupted publish picks up where it left off.

If the index cannot be reached, kick warns and plans the crate anyway, skipping
it if `cargo publish` reports the version is already uploaded. To publish to
another registry, pass `--index` with its sparse index URL
(`sparse+https://...`) or a local directory with the same layout. Without it,
crates which list another registry in `publish = ["..."]` are planned without
looking them up, leaving it to cargo in the same way.

A dev-dependency on a crate published later in the same workspace would make
`cargo publish` fail, because that version is not on the registry yet. kick
temporarily removes such dev-dependencies from `Cargo.toml` during publishing
and restores them afterwards. Pass `--keep-circular-dev` to leave the manifest
alone and pass `--no-verify` instead.

The modified `Cargo.toml` can only be published with cargo's `--allow-dirty`,
which kick passes by itself. So that nothing else goes out with it, kick first
verifies with git that the crate has no uncommitted changes, including in
`Cargo.toml`, and otherwise fails with the files that do. The same goes for
`--remove-dev <crate>`, which removes all dev-dependencies of a crate. Pass
`--allow-dirty <crate>` to skip the check and publish the changes too.

Every such crate is checked before the first one is uploaded, and if one of them
has uncommitted changes nothing in its repository is published. Files of other
packages in the directory of a crate don't count, and neither does a
`Cargo.lock` which was changed by publishing an earlier crate.

If you maintain a [trug] web-bundler module crate that ships a prebuilt
WebAssembly (`.wasm`) file declared in its manifest, kick rebuilds it before
publishing so the package never ships a stale binary:

```toml
[package]
include = ["src/**", "trug/module.wasm"]

[lib]
crate-type = ["cdylib", "rlib"]

[package.metadata.trug.module]
abi = 1
wasm = "trug/module.wasm"
```

kick builds the library for `wasm32-unknown-unknown` with the same release
settings trug uses (`opt-level = "s"`, `lto = true`, `codegen-units = 1`) and
copies the output to the `wasm` path, which must be inside the crate and listed
in `include`. Install the target first with `rustup target add
wasm32-unknown-unknown` if needed.

Keep the generated `.wasm` file out of git via `.gitignore`. Because cargo
treats the generated file as uncommitted, kick makes the same check before it
rebuilds the module, leaving out only the generated file, and then passes
`--allow-dirty` for that crate. Pass `--allow-dirty <crate>` to skip the check.

[trug]: https://github.com/udoprog/trug

## Versions outside of Cargo.toml

Packages, GitHub releases, and CI builds also need a version—often one that is
not a crate's `Cargo.toml` version, such as a dated nightly build. Commands
that need one take `--version` or the `KICK_VERSION` environment variable,
which can be a plain version, a date, or a tag name:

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

A release workflow triggered by a tag should verify that the tag matches the
version in `Cargo.toml`, so a package is not built with the wrong version.
`kick version --verify` compares the version from `--version` or `KICK_VERSION`
against `Cargo.toml` and fails if they differ:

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
