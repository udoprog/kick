The following section documents top-level configuration available in
`Kick.toml`, either at the top of the file or in a `[repo."<path>"]` section for
a single repo.

### `url`

The URL of the repo, such as `https://github.com/udoprog/kick`.

It is what [`kick sync --init`](../../many-repos.md#clone-whats-missing) clones
a missing repo from, and is detected from the `origin` remote of a repo which
doesn't set it. `kick config add` writes it for you.

<br>

#### Examples

```toml
[repo."repos/OxidizeBot"]
url = "https://github.com/udoprog/OxidizeBot"
```

<br>

### `branch`

The branch of the repo, which `kick sync` fetches and fast-forwards to, and
`kick sync --init` checks out. There is no default, so `kick sync` needs it to
be set. If something else is checked out, `kick sync` updates the local branch
without switching to it.

<br>

#### Examples

```toml
branch = "main"

[repo."repos/legacy"]
branch = "master"
```

<br>

### `name`

Set the name of the primary crate.

By default, the name is derived from the last component of the repo URL—so for
an origin like `https://github.com/udoprog/awesome`, the name is `awesome`. A
repo without a GitHub `origin` uses its directory name.

This is primarily used to figure out which is the primary crate in a workspace.
It is also the name the repo is selected by with `-n`/`--repo-name`, unless an
[`alias`](#alias) is set.

<br>

#### Examples

```toml
[repo."repos/OxidizeBot"]
name = "oxidize"
url = "https://github.com/udoprog/OxidizeBot"
```

<br>

### `alias`

Set the name the repo is selected by with `-n`/`--repo-name`, such as `kick
check -n oxidize`, without changing the [`name`](#name) of its primary crate.

A repo's selection name is its `alias` if set, else its `name`, else the last
component of its directory. A `-n` name which matches no repo, or more than
one, is an error listing the known names or the matching repo paths, so give
repos which share a directory name distinct aliases.

<br>

#### Examples

```toml
[repo."~/repo/aiocp"]
name = "iocp"     # the primary crate
alias = "aiocp"   # selected with `-n aiocp`
url = "https://github.com/udoprog/aiocp"
```

<br>

### `badges`, `lib_badges` and `readme_badges`

Defines the set of badges to use: `badges` applies to both the `lib` and
`readme` files, `lib_badges` only to the `lib` file, and `readme_badges` only
to the `readme` file.

Badges are either included by prefixing them with `+`, or excluded by prefixing
them with `-`. This overrides each badge's default `enabled` setting (see
[badges](./badges.md)).

`badges` is applied first, so `lib_badges` and `readme_badges` take priority
over it. Each configuration layer (the global configuration, then the project
`Kick.toml`, then a repo's settings) is applied in turn over the one before it,
so a repo can include a badge with `badges` which the global configuration
excluded with `lib_badges`.

The identifier used is the one specified in the [badges](./badges.md)
configuration.

<br>

#### Examples

```toml
[repo."repos/OxidizeBot"]
badges = ["-docs.rs", "-crates.io", "+discord"]
readme_badges = ["+docs.rs"]
```

<br>

### `lints` and `[lint.<id>]`

Enables or disables named `kick check` lints using `+id` and `-id` entries,
just like [`badges`](#badges-lib_badges-and-readme_badges). Run `kick lint ls`
to list all available lints and `kick lint show <id>` to see how a
lint works and which variables it accepts.

Lint-specific variables live under `[lint.<id>]` (and merge across global,
project, and per-repo layers).

<br>

#### Examples

```toml
lints = ["-ci-non-lib-all-features"]

[lint.ci-feature-combos]
level = "pedantic"
required_features = ["alloc"]
```

<br>

### `wordmark`

An image, such as a logo or wordmark, to put above the badges of the primary
crate. It is added to the documentation header of its entrypoint, its
`README.md` and the `README.md` of the repo.

* `src` the source of the image (required).
* `alt` the alt text of the image.
* `height` the height of the image.
* `href` a link to wrap the image in.

These are [templates](./templates.md), expanded with the
[`variables`](./variables.md) section.

When a wordmark is set, any standalone `<img ...>` line in the documentation
header is treated as part of the generated header and replaced, so an image
which was added by hand above or between the badges is not duplicated.

A custom [`lib` or `readme`](#lib-and-readme) template can place it with
`wordmark.markdown` or `wordmark.html`.

<br>

#### Examples

```toml
[repo."~/repo/evalite"]
wordmark = { alt = "evalite", src = "https://raw.githubusercontent.com/{{package.repo}}/main/assets/wordmark.svg", height = "64" }
```

<br>

### `license`

Defines the license for the current repo. Use [`[crate.<name>]`](#cratename) for
crates which have another one.

<br>

#### Examples

```toml
license = "MIT/Apache-2.0"
```

<br>

### `authors`

Defines a list of authors that should be present wherever appropriate, such
as in a `Cargo.toml`.

Per-repo options will extend this list.

<br>

#### Examples

```toml
[repo."repos/OxidizeBot"]
authors = ["John-John Tedro <udoprog@tedro.se>"]
```

<br>

### `[crate.<name>]`

Overrides settings for a single crate of the repo, by the name of its package.
Crates without a table use the settings of the repo.

These can be set for a crate:

* [`license`](#license) replaces the license of the repo.
* [`authors`](#authors) extends the authors of the repo.
* [`documentation`](#documentation) replaces the link of the repo, and is
  expanded with the package variables of the crate itself. That of the repo is
  expanded with those of the primary crate.
* [`lib` and `readme`](#lib-and-readme) replace the templates of the repo.
* [`wordmark`](#wordmark) replaces the wordmark of the repo. Unlike that of the
  repo, it is also shown for a crate which isn't the primary one.
* [`[[badge]]`](./badges.md) defines more badges, only for the crate.
* [`badges`, `lib_badges` and `readme_badges`](#badges-lib_badges-and-readme_badges)
  are applied over the selection of the repo.
* [`[variables]`](./variables.md) extends the variables of the repo, only in the
  templates of the crate.
* [`lints`, `[lint.<id>]`](#lints-and-lintid) and [`disabled`](#disabled) for
  the lints `cargo-documentation` and `readme`. All others check the repo as a
  whole, so they are ignored with a warning.
* [`[[version]]`](./versions.md#version) adds replacements beside those of the
  repo, made only when the version of the crate is bumped. The table already
  names the crate, so a `crate` key is ignored with a warning and the
  replacement is kept.

The rest can only be set for the repo, and are ignored with a warning in the
table of a crate:

* [`url`](#url), [`branch`](#branch), [`name`](#name), [`alias`](#alias),
  [`groups`](#groups), [`auto_groups`](#auto_groups) and
  [`cargo_toml`](#cargo_toml) describe the repo.
* [`[workflows]`](./workflows.md) and [`[actions]`](./actions.md) are about the
  CI of the repo.
* [`[[version_group]]`](./versions.md#version_group) names the crates it is
  made of.
* [`os`](#os) picks the repos, and the systems `kick run` uses for them.
* [`[upgrade]`](#upgrade) is used by the one run of `cargo upgrade` for the
  whole workspace.
* [`[package]`](./package.md) describes the packages of the repo, of which
  there is one in each format, named after the primary crate. It takes the
  binaries of every crate, and `binaries.exclude` leaves out any by name.
* [`[build]`](./build.md), [`[deploy]`](./deploy.md) and
  [`[install]`](./install.md) describe what is built and where it goes. Use
  `package` in [`[build]`](./build.md#build-section) to pick the crate.
* Tables for crates can't be nested.

The `README.md` in the root of the repo is that of the primary crate, so it uses
the settings of that crate, including its badges and whether its `readme` lint is
enabled. [Workflow](./workflows.md) templates and deployments are about the repo,
so they never use the variables of a crate.

The table can be used wherever `license` can: at the top level, in a
`[repo."<path>"]` section, and in the global configuration. Those for the same
crate are merged, and a more specific file wins. What is set for a crate always
wins over what is set for the repo, so a `license` in a project's `Kick.toml`
doesn't replace the one a `[crate.<name>]` in your global configuration sets.

`kick check` warns about a crate which the repo doesn't have, if the table is in
the repo's own `Kick.toml` or in a `[repo."<path>"]` section for it. At the top
level of the global configuration, or of a project with several repos, a table
applies to every repo which has the crate, so nothing is said about the others.

A crate which inherits a setting, such as with `license.workspace = true`, is
only reported if the value differs. `kick check --save` never changes
`[workspace.package]`, since other crates share it.

<br>

#### Examples

A workspace where one crate contains data under a license of its own:

```toml
license = "MIT OR Apache-2.0"

[crate.hello-data]
license = "(MIT OR Apache-2.0) AND Unicode-3.0"
```

A crate with a manual of its own, without a badge for docs.rs, and one whose
README is written by hand:

```toml
[crate.hello-cli]
documentation = "https://example.com/{{package.name}}/"
badges = ["-docs.rs"]

[crate.hello-macros]
lints = ["-readme"]
```

<br>

### `documentation`

Defines the documentation link to set in the `Cargo.toml` of published crates
which don't have one. A crate which already has a `documentation` link keeps it.

This is done by the `cargo-documentation` [lint](#lints-and-lintid). Disable it
to leave `documentation` alone, or set `existing` to `"replace"` to change links
which differ from the configured one. A link inherited with
`documentation.workspace = true` is always kept.

<br>

#### Examples

```toml
[repo."repos/OxidizeBot"]
documentation = "{{docs_rs}}/{{package.name}}"
```

Replace links which are already set:

```toml
documentation = "{{docs_rs}}/{{package.name}}"

[lint.cargo-documentation]
existing = "replace"
```

<br>

### `lib` and `readme`

Path to templates:
* `lib` generates the documentation header for `main.rs` or `lib.rs`
  entrypoints.
* `readme` generates the `README.md` file.

<br>

#### Examples

```toml
[repo."repos/rune"]
lib = "data/rune.lib.md"
readme = "data/rune.readme.md"
```

These are [templates](./templates.md). The following
variables are available for expansion, beyond what's defined in the
[`variables`](./variables.md) section:

* `body` the rest of the comment, which does not include the generated
  header.
* `badges` a list of badges, each `{html: string, markdown: string}`.
* `wordmark` the [`wordmark`](#wordmark) of the primary crate, as
  `{html: string, markdown: string}` (optional).
* `header_marker` a header marker that can be used to indicate the end of a
  generated documentation header; this is only set if a trailing documentation
  section is in use (optional).
* `rust_versions.rustc` the rust version detected by running `rustc
  --version` (optional).
* `rust_versions.edition_2018` the rust version that corresponds to the 2018
  edition.
* `rust_versions.edition_2021` the rust version that corresponds to the 2021
  edition.
* The [package variables](./variables.md#package-variables) of the crate.

The following is an example `lib` template stored in `data/rune.lib.md`. Note
that the optional `header_marker` is used here in case a trailing comment is in
use.

```md
<img alt="rune logo" src="https://raw.githubusercontent.com/rune-rs/rune/main/assets/icon.png" />
<br>
{% for badge in badges %}
{{badge.html}}
{% endfor %}
<br>
{% if package.rust_version %}
Minimum support: Rust <b>{{package.rust_version}}+</b>.
<br>
{% endif %}
<br>
<a href="https://rune-rs.github.io"><b>Visit the site 🌐</b></a>
&mdash;
<a href="https://rune-rs.github.io/book/"><b>Read the book 📖</b></a>
<br>
<br>

{{package.description}}
{% if body %}

<br>

{{header_marker -}}
{{body}}
{% endif %}
```

The following is an example `readme` template stored in `data/rune.readme.md`:

```md
<img alt="rune logo" src="https://raw.githubusercontent.com/rune-rs/rune/main/assets/icon.png" />
<br>
<a href="https://rune-rs.github.io"><b>Visit the site 🌐</b></a>
&mdash;
<a href="https://rune-rs.github.io/book/"><b>Read the book 📖</b></a>

# {{package.name}}

{% for badge in badges %}
{{badge.html}}
{% endfor %}
<br>
<br>

{{package.description}}
{% if body %}

<br>

{{body}}
{% endif %}
```

<br>


### `disabled`

A list of kick [modules](#modules) to disable.

#### Examples

```toml
disabled = ["ci"]
```

<br>

### `os`

The operating systems a repo supports, any of `linux`, `windows` and `macos`.
A repo which sets none supports all of them.

With `--supported-os`, commands skip the repos which don't support the
operating system kick is running on.

#### Examples

```toml
[repo."repos/jpv"]
os = ["linux", "windows"]
```

<br>

### `groups`

The groups a repo is part of. A group is used as `@<group>` in [set
expressions](../../sets.md#groups), such as `--set @web`.

Groups add up: a repo is in those set at the top level and those in its own
section. Names consist of the characters `a-z`, `A-Z`, `0-9` and `_`, and can't
be one of the built-in [special sets](../../sets.md#special-sets), like `all`.

#### Examples

```toml
[repo."repos/site"]
groups = ["web", "core"]
```

<br>

### `auto_groups`

Whether a repo is added to groups automatically, which is the default. A repo
whose primary `Cargo.toml` exists (see [`cargo_toml`](#cargo_toml)) is in the
`rust` group.

Setting it to `false` doesn't affect the groups listed in [`groups`](#groups).

#### Examples

```toml
[repo."repos/site"]
auto_groups = false
```

<br>

### `cargo_toml`

The path to the primary `Cargo.toml` of the repo, relative to the repo, for a
repo whose crate isn't at its root.

#### Examples

```toml
[repo."repos/site"]
cargo_toml = "crates/site/Cargo.toml"
```

<br>

### `[upgrade]`

* `exclude` a list of crates [`kick upgrade`](../../dependencies.md#upgrade)
  doesn't upgrade, passed to `cargo upgrade` as `--exclude <crate>`.

#### Examples

```toml
[repo."repos/OxidizeBot".upgrade]
exclude = ["libsqlite3-sys"]
```

<br>

### `discover`

A list of directories to find projects in, so that each doesn't need a
`[repo."<path>"]` section of its own. Every directory directly inside one of
them which holds a `Kick.toml` is a project:

* It is treated as listed in the configuration repo whose `discover` found it,
  so the top-level settings of that repo apply to it, both from inside the
  project and from elsewhere.
* It is one of the [global repos](../config.md#global-configuration), so `--all`
  includes it, also for commands which push, publish or deploy. Only list
  directories whose projects are all yours to act on.

Deeper directories, hidden directories, linked git worktrees and kick's own
configuration directories are skipped. A project doesn't have to be a git
checkout. Its [`url`](#url) is that of its `origin` remote, if it has one.

A project with a `[repo."<path>"]` section anywhere in the global configuration
belongs to where the section is, whatever discovers it. One found by more than
one `discover` belongs to the last of them in load order, so the configuration
repo with the highest [`priority`](#priority) wins, and the settings of the
others don't apply.

Paths may start with `~/`, use environment variables, or be relative to the
directory holding the file. A directory which doesn't exist is ignored. Only
projects on the current machine are found, so a project `kick sync --init`
should clone elsewhere still needs a section.

It is only read from the top level of the global configuration files, including
those under `user.d/` and `repos.d/`. A project `Kick.toml` or a
`[repo."<path>"]` section rejects it as an unsupported key.

<br>

#### Examples

```toml
# ~/.config/kick/repos.d/default/Kick.toml
license = "MIT OR Apache-2.0"
discover = ["~/repo"]
```

<br>

### `priority`

Orders a configuration repo under
[`repos.d/`](../config.md#global-configuration) among the others. Repos are
loaded by ascending priority, so a repo with a higher priority takes precedence
over those with a lower one. Repos of the same priority are loaded by name. It
must be an integer and defaults to `0`.

It is only read from the `Kick.toml` at the root of a repo under `repos.d/`.
Other global configuration files ignore it with a warning, while a project
`Kick.toml` or a `[repo."<path>"]` section rejects it as an unsupported key.

<br>

#### Examples

```toml
# ~/.config/kick/repos.d/private/Kick.toml
priority = 10
```

<br>

## Modules

Modules provide optional functionality that can be disabled on a per-repo basis
through the `disabled` option above.

<br>

### `ci` module

This validates the GitHub workflows in `.github/workflows`, such as:

* Upgrading the actions they use to their latest versions, see
  [actions](./actions.md).
* Reporting actions which are denied through [`[actions.deny]`](./actions.md#actionsdeny).
* Making sure the jobs which test with a specific Rust version through a
  `rust-toolchain` action test with your `rust-version` (if defined in
  `Cargo.toml`), and that a `clippy` job uses `stable`.
* Checking the `name` of a workflow configured in [`[workflows]`](./workflows.md).
* Ensuring CI workflows running Rust builds set top-level `env.RUSTFLAGS` and
  `env.RUSTDOCFLAGS` with `-D warnings` (`ci-deny-warnings`), and removing
  redundant manual `-D warnings` flags from cargo invocations
  (`ci-no-manual-deny-warnings`).

To disable, specify:

```toml
disabled = ["ci"]
```

<br>

### `readme` module

Generates a `README.md` based on what's in the top-level comments of your
primary crate's entrypoint. See the `readme` template above.

```rust
//! This is my crate!
//!
//! ```
//! let a = 42;
//! ```
```

Would become the following `README.md`:

````text
This is my crate!

```rust
let a = 42;
```
````

#### Links

Rustdoc intra-doc links in the documentation, such as `[Foo]` or
`[text](crate::module::function)`, are rewritten to links to the latest version
of the item on docs.rs. The links stay in reference form in the text, with
their definitions added to the bottom of the README.

* Prelude types such as `` [`String`] `` and `` [`Option`] ``, primitives such
  as `` [`u8`] `` or `` [`&str`] ``, and standard library items named by their
  path such as `` [`std::collections::HashMap`] `` link to the standard library
  documentation, unless an item of the crate has the same name.
* With the `rust-src` component installed, any item of `std`, `core` or `alloc`
  and its members can be linked to, such as `[std::alloc::GlobalAlloc::realloc]`,
  and `use std::..` in the crate root brings them into scope. Without it, only
  common items are known, and a link which the sources could have resolved
  fails with a hint, given once per README, to install the component with
  `rustup component add rust-src --toolchain <toolchain>` for the toolchain
  `rustc --print sysroot` reports. The sources are parsed as each `kick check`
  needs them, which takes a few milliseconds per link, so nothing is cached.
* With `rust-src`, names without a path, such as `` [`Vec`] ``,
  `` [`Iterator::map`] `` or `` [`size_of`] ``, are looked up in the prelude
  module `std` has for the crate's `edition` (`std::prelude::rust_2021` and so
  on), and macros such as `` [`println!`] `` at the root of `std`. They link to
  where `std` documents them, such as `std/vec/struct.Vec.html`.
* A `#![no_std]` crate, or one with `#![cfg_attr(.., no_std)]`, names items
  through the prelude of `core` instead and links into `core`. It reaches the
  common items of `alloc`, such as `` [`Vec`] ``, only if it declares
  `extern crate alloc`, and then links into `alloc`.
* Members of primitive types, such as `` [`str::len`] `` or `` [`u32::MAX`] ``,
  link into the page of the primitive type as a method or, when named in upper
  case, an associated constant. They are not checked against the sources.
* Items of dependencies, named by their path such as `[serde::Serialize]` or
  brought into scope with a `use` in the crate root, link to the dependency's
  own docs.rs page. Their sources are read from the workspace for workspace
  members and `path` dependencies, and from the cargo registry cache for
  registry dependencies, preferring the version in `Cargo.lock`. Nothing is
  downloaded.
* Items re-exported with `pub use` from a dependency, such as a derive macro
  from a proc-macro crate, link to where rustdoc inlines them in the
  re-exporting crate, unless the re-export is `#[doc(no_inline)]`. That includes
  what a dependency re-exports from its own dependencies, such as
  `[serde::Serialize]` from `serde_core` or `[tokio::main]` from
  `tokio-macros`, but not from dependencies further away.
* Like rustdoc, a link naming both a trait and a derive macro, such as
  `[clap::Parser]`, links to the trait.

Links that can't be resolved, such as items of dependencies whose sources are
not available, relative paths, or links to the crate's own items in a crate
without a library target, make `kick check` fail instead of producing a README
with broken links. So does defining a label twice, since labels are
case-insensitive and only the first definition counts, as in
`` [`Foo`]: Foo `` followed by `` [`foo`]: foo ``.

To disable, specify:

```toml
disabled = ["readme"]
```
