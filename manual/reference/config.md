# The `Kick.toml` reference

This is the reference for every section and key of `Kick.toml`. To learn how to
use them, start with [Configuring a project](../configuration.md) in the
[manual](../README.md).

Configuration for kick is stored in a `Kick.toml` file. Whenever you run a
command, kick searches the current directory and its parent directories for the
outermost `Kick.toml` (closest to the filesystem root), which becomes the root
of the project. Without one, the root is the git checkout of the current
directory.

Configuration is loaded in a hierarchy, and each option can be extended or
overridden on a per-repo basis. This is usually done through a `[repo."<path>"]`
section.

Run `kick inspect` to see the hierarchy kick loaded from the current directory:
every `Kick.toml` in load order and what each one sets, load errors and
warnings, the repos and whether they are selected, and the effective
configuration of the selected repos. Use `kick inspect --json` for a
machine-readable report.

### Version

The `kick` key in the root of the file is the version of the format it uses, as
`<major>.<minor>`. Put it at the top of every `Kick.toml`, and every file under
`user.d/`:

```toml
kick = "1.0"
license = "MIT OR Apache-2.0"
```

| Version | What it means |
|-|-|
| Not set | Templates use [handlebars](./config/templates.md#converting-from-handlebars), as they did before files had a version |
| `1.0` | Templates use [jinja](./config/templates.md), and [badges](./config/badges.md) can have a condition |

Each file has its own version, so one which is outdated can be used together
with one which is not. An outdated file still works, since it is converted while
it is loaded, but every command warns about it:

```text
!   warn Kick.toml uses an outdated configuration format, run `kick config fix` to update to version 1.0
```

There are two ways to update it, both of which add the version to the top of the
file, and convert the templates in it and the ones it refers to. Comments and
formatting are kept.

* `kick config fix` updates every outdated file which is loaded from the current
  directory, including the global configuration. Use `--dry-run` to see what it
  would change, shown as a diff of each file, and `--id <name>` to only update
  the configuration repo `repos.d/<name>/`. A long diff is cut short in a
  terminal, add `--verbose` to see all of it.
* `kick check` proposes to update the `Kick.toml` files of the project, like any
  other change it finds. This is the [`config` lint](./config/toplevel.md#lints-and-lintid),
  and does not include the global configuration.

A template used by several projects is converted along with the first of them,
and left alone when the others are updated. Until they are, they use it with a
warning. If kick can't tell whether a template is already converted, it leaves
the template as it is and warns about it.

A template which can't be converted is reported with its line, and the file
using it is left as it is.

A file with a newer major version than kick supports is an error, update kick to
use it.

### Problems in the configuration

A problem with a setting, such as an unsupported key, a value of the wrong type
or format, a template file which can't be read, or an unknown badge or lint id,
doesn't stop kick. Every command logs a warning naming the file and the key,
ignores that setting as if it was not set, and loads the rest of the
configuration as usual:

```text
!   warn ~/hello/Kick.toml: .build: got unsupported key: binray (ignored)
```

Only the offending setting is ignored: one bad element of a list (such as one
of `features`) or one bad `[repo."<path>"]` section is skipped, and the rest of
the list or of the sections are kept. A setting which is a single value, such as
a command given as a list of arguments, is ignored as a whole.

A configuration file which can't be read or isn't valid TOML is still an error,
and commands refuse to run until it is fixed, since everything it configures
would otherwise be missing. `kick config edit` also refuses to save settings
with problems, and keeps your edits in a temporary file.

## Global configuration

A user-global `Kick.toml` in kick's user configuration directory
(`~/.config/kick/Kick.toml` on Linux) is loaded after the project hierarchy as
the least specific layer, so project and repo configuration takes precedence
over it. Path-valued settings in it may be absolute, start with `~/`, or be
relative to the directory holding the global `Kick.toml` (`~/.config/kick` on
Linux), just like in a project `Kick.toml`. So may `[repo."<path>"]` keys, except
that relative ones are relative to the `root` set with `kick config root`.
Environment variables are interpolated in them (see [Paths and environment
variables](#paths-and-environment-variables)).

Every `*.toml` file under `user.d/` next to the global `Kick.toml`
(`~/.config/kick/user.d/` on Linux), recursively, is loaded after it as a
further global layer with the same schema. Files are loaded sorted by their
path relative to `user.d/`, and later files take precedence over earlier ones;
a `[repo."<path>"]` declared in more than one global file is merged, with the
later file winning per key.

Hidden files and directories (such as `.git`) are skipped, a missing `user.d/`
is not an error, and relative paths in a file resolve against the directory
holding that file. This lets a private checkout at
`~/.config/kick/user.d/private/` declare repos and templates that a public
`~/.config/kick` repository should not contain:

```toml
# ~/.config/kick/user.d/private/repos.toml
[repo."~/repo/army"]
url = "https://example.com/army"
lib = "data/lib.md"  # ~/.config/kick/user.d/private/data/lib.md
```

Every directory `repos.d/<name>/` next to the global `Kick.toml`
(`~/.config/kick/repos.d/` on Linux) that holds a `Kick.toml` is a separate
configuration repo—typically its own git repository, such as a public one and a
private one. Each repo is loaded like the top-level configuration: its
`Kick.toml`, followed by the `*.toml` files under its own `user.d/`.

Directories without a `Kick.toml` and hidden directories are skipped, and a
missing `repos.d/` is not an error. Repos are ordered by an optional top-level
integer [`priority`](config/toplevel.md#priority) in their `Kick.toml` (`0` if
unset), breaking ties by `<name>`. Relative paths in a repo's files resolve
against the directory holding the file.

The global layers are loaded in this order, each taking precedence over the
ones before it, and all of them under the project configuration:

1. The top-level `Kick.toml`.
2. The files under the top-level `user.d/`.
3. Each repo under `repos.d/` by ascending `priority`, then by name: its
   `Kick.toml`, then the files under its `user.d/`.

The top-level settings of the first two apply to every project. Those of a repo
under `repos.d/` only apply to the projects listed in that repo, which are the
ones it has a `[repo."<path>"]` section for, or finds through
[`discover`](config/toplevel.md#discover).

The `[repo."<path>"]` sections of every layer are merged into one set of global
repos, a later layer winning per key:

```toml
# ~/.config/kick/repos.d/public/Kick.toml
license = "MIT OR Apache-2.0"

[repo."~/repo/kick"]
url = "https://github.com/udoprog/kick"
```

```toml
# ~/.config/kick/repos.d/private/Kick.toml
# Loaded after `public`, so its settings win.
priority = 10

[repo."~/repo/army"]
url = "https://example.com/army"
```

`kick info` lists every global configuration file in load order, naming the
repo and priority of the files under `repos.d/`. `kick inspect` reports the
global layers under `User configuration`, and names the repo and priority of
each global file it loaded, along with the `[repo."<path>"]` sections it
declares and the projects its [`discover`](config/toplevel.md#discover) finds.
With `-V`, every command prints the same for each file as it loads it.

Outside any project (no `Kick.toml` or git checkout in the current directory or
its parents), kick acts on the repos declared in the global configuration, and
those it finds through [`discover`](config/toplevel.md#discover).
Inside a project, kick acts on the project's repos instead—unless you pass
`--all`, pass a `-p`/`--path` pointing inside a global repo outside the
project, or pass a `-n`/`--repo-name` that matches a global repo instead of a
project repo (see [`alias`](config/toplevel.md#alias)).

Even inside a project, any global `[repo]` section whose path matches the
project root or one of its repos still applies to it, layered above the rest of
the global configuration and below the project's own configuration. Its `url`
is ignored, since the project decides where its repos live. Other global
`[repo]` sections are ignored inside a project, which `kick inspect` reports.

A linked git worktree uses the `[repo]` sections that match its main checkout,
wherever the worktree is, unless a section names the worktree itself. The same
goes for a main checkout found through `discover`. A separate clone doesn't: add
a section for it, or keep it in a directory listed in `discover`.

Manage global repos with `kick config add`, `kick config ls`, `kick config rm`,
and `kick config mv` (which updates a moved checkout's path). Pass
`--config <path>` to `add` to write into a file under `user.d/`, or
`--id <name>` to scope any subcommand to `repos.d/<name>/` (`--id .` for the
top-level configuration; see
[Managing many repositories](../many-repos.md)).

Manage configuration repos themselves with `kick config repos ls|add|rm|default`,
and move a top-level checkout into `repos.d/<name>/` with
`kick config migrate [<name>]` (see
[Migrating a single checkout](../many-repos.md#migrating-a-single-checkout)).
When the global configuration directory is a git checkout, these commands
commit each file they change, and `kick config sync` synchronizes with the
upstream branch.

```toml
[repo."repos/OxidizeBot"]
name = "oxidize"

[repo."repos/OxidizeBot".upgrade]
exclude = [
   # We avoid touching this dependency since it has a complex set of version-dependent feature flags.
   "libsqlite3-sys"
]
```

The equivalent would be to put the following inside `repos/OxidizeBot/Kick.toml`,
though keeping it in the parent `Kick.toml` avoids adding a kick-specific file
to a repository that does not otherwise use kick:

```toml
# repos/OxidizeBot/Kick.toml
name = "oxidize"

[upgrade]
exclude = [
   # We avoid touching this dependency since it has a complex set of version-dependent feature flags.
   "libsqlite3-sys"
]
```

## Paths and environment variables

Path-valued settings, such as `[repo."<path>"]` keys, `discover` entries,
template paths (`lib`, `readme`, workflow and systemd unit `template`s),
`cargo_toml`, `[[version]]` paths and `[package]` and `[deploy]` file sources,
are interpolated when the configuration is loaded:

* A leading `~` (the whole value, or `~/` at its start) expands to your home
  directory. `~user` is not supported, and a `~` anywhere else, or one that
  comes from the value of a variable, is kept as-is.
* `$VAR` and `${VAR}` expand to the value of the environment variable `VAR`. A
  name is made up of letters, digits and `_`, and does not start with a digit.
* `${VAR:-default}` expands to `default` if `VAR` is unset or empty. The default
  may itself contain `$OTHER` or `${OTHER:-x}`, which are only expanded if the
  default is used. A `~` in a default is not expanded, use `$HOME` instead.
* `$$` is a literal `$`. Any other `$` is an error.

Referencing a variable which is not set without a `:-` fallback is an error
which names the variable, the key and the file it is in. It never silently
expands to an empty string. A variable which is set to an empty string expands
to an empty string.

```toml
lib = "${KICK_TEMPLATES:-$HOME/.config/kick/templates}/lib.md"

[repo."$WORK/OxidizeBot"]
url = "https://github.com/udoprog/OxidizeBot"

[repo."~/src/kick"]
url = "https://github.com/udoprog/kick"
cargo_toml = "costs-$$5/Cargo.toml"  # a directory named `costs-$5`
```

In a project `Kick.toml`, template paths and `[repo."<path>"]` keys may be
absolute, start with `~`, or be relative to the directory holding `Kick.toml`.
Other paths, like `cargo_toml`, must remain relative to the repo once
interpolated.

The global configuration follows the same rules: relative template paths and
`discover` entries resolve against the directory holding the global
`Kick.toml` (or the `user.d/` file setting them), and relative
`[repo."<path>"]` keys against the `root` set with `kick config root`. The
`dest` of a `[deploy]` file is a path on the remote host, so it is not
interpolated locally.

Values are interpolated when they are loaded, not when they are written:
`kick config add` stores keys as `~/...`, and keys you write by hand are kept
as you wrote them.

Any option in the sections below can be set at the top level or overridden per
repository:

* [Repository configuration](./config/toplevel.md)
* [Overriding settings for a single crate with `[crate.<name>]`](./config/toplevel.md#cratename)
* [Defining re-usable `[variables]`](./config/variables.md)
* [Template syntax used in `Kick.toml`, unit templates and archive names](./config/templates.md)
* [Managing `[workflows]`](./config/workflows.md)
* [Managing `[[badge]]`](./config/badges.md)
* [Managing GitHub `[actions]`](./config/actions.md)
* [Building packages using `[package]`](./config/package.md)
* [Describing how projects are built using `[build]`](./config/build.md)
* [Deploying projects using `[deploy]`](./config/deploy.md)
* [Installing projects locally using `[install]`](./config/install.md)
* [Keeping version strings up to date with `[version]`](./config/versions.md)
* [Versioning crates together with `[version_group]`](./config/versions.md#version_group)
