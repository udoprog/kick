Build configuration.

The `[build]` section describes how the project is built, and is shared by
[`kick install`](./install.md) and [`kick deploy`](./deploy.md). Both build the
project the same way before installing the binary, so you only configure the
build once.

<br>

### No configuration needed

A Cargo project builds without any configuration with:

```sh
cargo build --release
```

After which `target/release/<binary>` is installed for the bin targets of the
primary crate of the project: every one of them by `kick install`, like
`cargo install`, and the only one by `kick deploy`. If `cargo_toml` points to a
manifest in a subdirectory, cargo is run in that directory instead. The target directory is
the one cargo reports, so a workspace, `CARGO_TARGET_DIR` and the
`build.target-dir` setting are all taken into account.

<br>

### `[build]` section

* `binary` the name of the binary which is installed. Without it, the bin
  targets of the crate being built are used: `package` if that is set, and
  otherwise the primary crate of the project, which is the crate named after the
  project or else the package at the root of the repo. `kick install` installs
  every one of them, like `cargo install`, while `kick deploy`, and an install
  with a [systemd unit](./install.md), install the only one, since a unit runs
  a single binary. Bin targets are found as Cargo finds them: the `[[bin]]`
  entries of the manifest, and unless `autobins = false`, `src/main.rs` (named
  after the package), `src/bin/<name>.rs` and `src/bin/<name>/main.rs`. Set it
  to install only one bin target, to say which one a deployment or a unit runs
  when the crate has several, or for a workspace whose binary is in a member
  crate.
* `package` the cargo package to build, passed as `--package <package>`. By
  default cargo builds whatever it builds from the root, which for a workspace
  are its `default-members`.
* `profile` the cargo profile to build with. Defaults to `release`, which builds
  with `--release`, while any other profile builds with `--profile <profile>`
  and is picked up from the directory cargo puts that profile in.
* `features` a list of features to enable, passed as `--features`.
* `pre_build` a list of [commands](#commands) run before the build, for
  anything cargo doesn't do on its own like generating a file which the binary
  embeds.
* `trug` builds a web frontend with [trug] after `pre_build`, see
  [Building a frontend with trug](#building-a-frontend-with-trug).
* `commands` a list of [commands](#commands) which *replace* the generated
  `cargo build`, for when the build is not a plain `cargo build`. `pre_build`
  and `trug` still run first, `features` is ignored with a warning, and the binary is
  still picked up from the target directory.

<br>

#### Layering

The `[build]` section is shared, but an install or a deployment can adjust it
with a `build` table of its own, which is layered over it: what it sets wins,
and lists like `features` and `pre_build` are added to. A
[profile](./deploy.md#profiles) can do the same, so the layers are, from least
to most specific:

* `[build]`
* `[install.build]` or `[deploy.build]`
* `[install.profiles.<name>.build]` or `[deploy.profiles.<name>.build]`

As with every other section, `[repo."<name>".build]` overrides it for a single
repo.

```toml
[build]
binary = "track"
trug = true
features = ["bundle"]

# A development deployment which builds quickly.
[deploy.profiles.dev.build]
profile = "dev"
```

<br>

#### Building a frontend with trug

A binary which embeds a web frontend built with [trug] needs the frontend to be
built before it is compiled. Turn that on with:

```toml
[build]
trug = true
features = ["bundle"]
```

Which is the same as running the following, in the root of the repo:

```sh
trug build --release
cargo build --release --features bundle
```

Use a table to configure the build, which also turns it on:

```toml
[build.trug]
config = "web/Trug.toml"
release = true
```

* `config` the `Trug.toml` to build with, relative to the root of the repo.
  Defaults to the one trug finds in the root.
* `release` whether to make a release build. Defaults to `true`, unless the
  cargo `profile` is `dev`.

When layered, options which are not set are kept from the less specific layer,
and `trug = false` turns the build off:

```toml
[deploy.profiles.api.build]
trug = false
```

While trug runs, kick shows the step it is on, what cargo is compiling and how
far along a download is. Each step leaves a line with how long it took, unless
it was close to instant, and the last one tells the size of what was built:

```text
✓   3.1s building › trug › cargo
✓   4.9s building › trug › wasm-opt
✓   8.0s building › trug · dist: wasm 17.2 kB, js 5.1 kB, css 20 B
```

This needs trug 0.4.0 or later, which is
[installed](https://github.com/udoprog/trug#install) separately. A frontend
built with something else, such as `trunk`, is built through `pre_build`.

[trug]: https://github.com/udoprog/trug

<br>

#### Commands

Commands are configured in one way everywhere in the `[build]`, `[install]` and
`[deploy]` sections. An entry is either:

* A string, such as `"trunk build --release"`.
* A list of arguments, such as `["sh", "-c", "echo hello"]`, in case an argument
  contains whitespace.
* A table with the command as `command`, in either of the forms above, and
  `sudo = true` to run it under the `sudo` prefix of the install script. This is
  only available for the [commands run on the target](./deploy.md#target-commands).

Where a command runs decides how a string is interpreted:

* Commands which `kick` runs itself, which are `pre_build`, `commands` here and
  [`commands`](./install.md#install-section) in `[install]`, are run in the root
  of the repo and are *not* run through a shell. A string is split on whitespace
  and shell syntax such as `&&` or `$VAR` is not available.
* Commands which are part of the install script, which are `post_install` and
  `post_start`, are command lines for the shell running that script, so a string
  is used exactly as written. A list of arguments is quoted for the shell.

<br>

### Options

Both `kick install` and `kick deploy` take the following options:

* `<binary>` overrides `binary`.
* `--package <package>` overrides `package`.
* `--profile <profile>` overrides `profile`. Note that this is the cargo build
  profile; the install or deploy profile is selected with `--to`.
* `--features <features>` adds to `features`, can be used more than once and
  takes comma-separated lists.
* `--pre-build <command>` adds to `pre_build`, can be used more than once.
* `--no-build` skips building altogether, which is what you want when the
  binary has already been built.

<br>

### Examples

A project whose web frontend is built by [trug] and embedded in the binary:

```toml
[build]
trug = true
features = ["bundle"]
```

Which builds with:

```sh
trug build --release
cargo build --release --features bundle
```

A workspace whose binary is in `crates/kanban`, built with a custom profile:

```toml
[build]
binary = "kanban"
package = "kanban"
profile = "release-lto"
```

Which builds with `cargo build --profile release-lto --package kanban` and
installs `target/release-lto/kanban`.

Replacing the build command outright:

```toml
[build]
trug = true
commands = [["cargo", "xtask", "build", "--dist"]]
```
