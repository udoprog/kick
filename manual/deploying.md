# Installing and deploying

**What you'll do:** install a project on your own machine with `kick install`,
deploy it to a server over ssh as a systemd service with `kick deploy`, and
move what you typed on the command line into `Kick.toml`.

Both commands build the project the same way, from the
[`[build]`](reference/config/build.md) section, and then install the binary.
An install is the simple case of a deployment, so everything you learn about one
applies to the other.

## Install locally

In a Cargo project with a binary, with no configuration at all:

```sh
kick install
```

This builds with `cargo build --release` and installs the binary of the primary
crate into `~/.local/bin` (or `$XDG_BIN_HOME` if set). The binary is the
crate's only bin target, as Cargo finds them: `[[bin]]` entries, `src/main.rs`
and `src/bin/`. A crate with several bin targets needs `binary` set in
[`[build]`](reference/config/build.md) to say which one is installed.
To see what it would do first, add `--dry-run`:

```sh
kick install --dry-run
```

```text
cargo build --release
# install:
#   binary: tool
#   cargo profile: release
#   sudo: no
#   bin_dir: /home/me/.local/bin
# installs:
#   /home/me/src/tool/target/release/tool -> /home/me/.local/bin/tool (0755)
# local commands (if nothing is installed yet):
#   mkdir -p /home/me/.local/bin
#   install -m 0755 /home/me/src/tool/target/release/tool /home/me/.local/bin/tool
...
```

A dry run doesn't look at what is already installed, so it prints every command
a first install would run. For real, the binary is only replaced when it differs
from the installed one.

Run it for real and you see what kick is on. Each step leaves a line with how
long it took as it completes, followed by the total:

```text
    info    Compiling tool v0.1.0 (/home/me/src/tool)
    info     Finished `release` profile [optimized] target(s) in 48.03s
✓  48.1s building · release profile
✓   0.0s localhost › comparing with what is installed · 1 of 1 file to install
✓   0.0s localhost › installing /home/me/.local/bin/tool · new
✓   0.1s localhost · changed 1 of 1 file
✓  48.2s kick install .
```

See [follow what kick is doing](many-repos.md#follow-what-kick-is-doing) for how
to read these, and pass `--verbose` to see every command which is run.

## Describe the build

Most projects need a little more than `cargo build --release`. Suppose the
binary embeds a web frontend built with [trug] (a Rust WebAssembly bundler) and
enabled by a Cargo feature named `bundle`. Write that down in `Kick.toml`:

```toml
[build]
trug = true
features = ["bundle"]
```

Now `kick install` runs `trug build --release` and then `cargo build --release
--features bundle`, showing trug's progress along with its own. If the
`Trug.toml` isn't in the root of the project, say where it is:

```toml
[build]
trug = { config = "web/Trug.toml" }
features = ["bundle"]
```

Anything else which has to run before the build goes in `pre_build`, or on the
command line while trying it out:

```sh
kick install --pre-build "trunk build --release" --features bundle
```

`[build]` also takes the `binary` and `package`
to build in a workspace, and a cargo `profile`. To run something with the
installed binary afterwards, add it to `post_install` in
[`[install]`](reference/config/install.md):

```toml
[install]
post_install = ["tool --refresh"]
```

[trug]: https://github.com/udoprog/trug

## Deploy to a server

`kick deploy` builds the same way, then sends the binary to a host over SSH,
installs it, and installs and starts a systemd service unit for it:

```sh
kick deploy --host moore
```

That installs `target/release/tool` as `/usr/local/bin/tool`, and installs and
starts a `tool.service` from a built-in unit template, again with no
configuration.

A service usually runs as its own user, with some arguments:

```sh
kick deploy --host moore --user integration --service-user tool --args "--bind 0.0.0.0:3004"
```

There are two users here, and they're rarely the same:

* `--user` is who kick logs into the host as to deploy. It needs `sudo`, and
  that `sudo` must not ask for a password because there is no terminal to type
  it into. Give the user a `NOPASSWD` entry in sudoers (see
  [sudo and interactivity](reference/config/deploy.md#sudo-and-interactivity)).
* `--service-user` is who the service runs as. `--group` defaults to the same
  name.

Before building anything, kick logs into the host to check that it can, that
the commands it needs are there, and that `sudo` works without a password, so
you don't find out after a long build. Use `--dry-run` to see the unit it would
install and the commands it would run on a host where nothing is installed yet,
without changing anything:

```text
# /etc/systemd/system/tool.service:
#   [Unit]
#   Description=tool service
#   After=network-online.target
#   Wants=network-online.target
#
#   [Service]
#   Type=simple
#   User=tool
#   Group=tool
#   ExecStart=/usr/local/bin/tool --bind 0.0.0.0:3004
#   Restart=always
#   RestartSec=5
#
#   [Install]
#   WantedBy=multi-user.target
```

Run it for real and kick asks the host what is already installed, over the
connection it already has. It then uploads and installs what differs, stopping
the service while its binary is replaced, starts the service again and checks
that it's running:

```text
✓   0.4s checking access to moore · logged in as integration
✓  48.1s building · release profile
✓   0.1s moore › comparing with what is installed · 1 of 2 files to install
✓   1.3s moore › uploading 1 file · 12.4 MB
✓   0.1s moore › stopping tool · binary changed
✓   0.0s moore › installing /usr/local/bin/tool · changed
✓   0.1s moore › enabling tool
✓   0.1s moore › restarting tool · binary changed
✓   1.1s moore › checking that tool is active · active
✓   2.9s moore · changed 1 of 2 files, tool restarted
✓  51.4s kick deploy .
```

Deploy again without changing anything, and nothing is installed or restarted.
Since nothing is installed unless the upload succeeded, a failed deployment
leaves the running service alone.

## Deploy several projects

Run over [more than one repo](many-repos.md), `kick deploy` deploys each of
them. Outside a project that is every repo in your global configuration, so a
deployment of more than one repo over ssh has to be allowed. Without that, kick
lists the repos with the profile and hosts each would use and the option to
pass, before building anything or contacting a host:

```sh
kick deploy --all
```

```text
✗  error Refusing to deploy 2 repos over ssh:   repos/tool: integration@moore   repos/web: profile `server`, moore, dahl
Hint: pass `--allow-dangerous deploy-2-repos` to go ahead
```

```sh
kick deploy --all --allow-dangerous deploy-2-repos
```

One repo needs no option however many hosts it has.
[Local deployments](reference/config/deploy.md#local-deployments) don't count,
and neither do repos which can't be deployed, such as those without a host. The
phrase has to match exactly, so one for another number of repos is refused and
you get to see what changed. `--dry-run` doesn't need it and tells you the
phrase to use, and `kick install` never asks.

## Write it down

Once a deployment stops fitting on one line, it goes in
[`[deploy]`](reference/config/deploy.md), next to the `[build]` it shares with
`kick install`:

```toml
[build]
trug = true
features = ["bundle"]

[deploy]
host = "moore"
user = "integration"

[deploy.systemd]
args = ["--bind", "0.0.0.0:3004"]
user = "tool"
group = "tool"
```

Now a plain `kick deploy` does the same thing. Check what kick makes of the
configuration with `kick inspect`, which ends with the effective `[build]`,
`[install]` and `[deploy]` of the repo.

From here, the [deployment reference](reference/config/deploy.md) covers what
you'll need next:

* [Several hosts](reference/config/deploy.md#deploying-to-more-than-one-host):
  `host = ["moore", "dahl"]` builds once and deploys to each in turn.
* [Profiles](reference/config/deploy.md#profiles): named ways of deploying the
  same project, such as to a server or to your own machine, selected with
  `--to <profile>`.
* [Local deployments](reference/config/deploy.md#local-deployments): installing
  a service on the machine you're on, as a systemd user unit (running under
  your own account without `sudo`).
* [Your own unit template](reference/config/deploy.md#templates), extra
  [files](reference/config/deploy.md#deployfiles) and
  [commands run on the host](reference/config/deploy.md#target-commands).

## Next

That's the tour. For everything else, see the
[`Kick.toml` reference](reference/config.md) and `kick <command> --help`, or go
back to the [manual's contents](README.md).
