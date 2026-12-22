# Installing kick

**What you'll do:** install the `kick` binary, check that it works, and learn
how to keep it up to date.

kick is a single binary with no runtime dependencies. Prebuilt binaries are
published for x86_64 Linux, aarch64 macOS and x86_64 Windows on every
[release](https://github.com/udoprog/kick/releases).

## With the install script

On Linux and macOS, the quickest way is the install script:

```sh
curl -fsSL https://udoprog.github.io/kick/install.sh | sh
```

It downloads the latest release for your platform and puts `kick` in
`~/.local/bin`. Two environment variables change what it does:

* `KICK_INSTALL_DIR` installs somewhere else, such as
  `KICK_INSTALL_DIR=~/bin`.
* `KICK_VERSION` installs a specific release instead of the latest, using a
  release tag such as `0.3.13`.

```sh
curl -fsSL https://udoprog.github.io/kick/install.sh | KICK_VERSION=0.3.13 sh
```

If the directory isn't on your `PATH`, the script says so. Add it to your shell
profile, for example with `export PATH="$HOME/.local/bin:$PATH"`.

## By hand

Download the archive for your platform from the
[releases page](https://github.com/udoprog/kick/releases), unpack it and put
the `kick` binary somewhere on your `PATH`. This is the way to install kick on
Windows, which the install script doesn't support.

## From source

With a recent Rust toolchain, build and install it with cargo:

```sh
cargo install --locked --git https://github.com/udoprog/kick
```

Note that the crate named `kick` on crates.io is a different project, so
`cargo install kick` does not install this one.

## Check that it works

```sh
kick --version
kick info
```

`kick info` lists the paths kick uses on your machine. The main one to note for
now is `Global config`, your user-global `Kick.toml` configuration file, which
[Configuring a project](configuration.md#your-own-defaults-the-global-configuration)
covers:

```text
Os: Linux
Dist: Fedora
Root: .
Current: 
Config: ~/.config/kick
Cache: ~/.cache/kick
Global config: ~/.config/kick/Kick.toml (absent)
```

You may also see a warning that no GitHub token was found. Most commands do not
need one. Commands that call the GitHub API (`kick gh`) require a token, and
other commands that fetch from GitHub face stricter rate limits without one.
Run `kick login --help` to see how to provide a token: through the
`GITHUB_TOKEN` environment variable, the `--github-token` option, or a token
saved with `kick login`.

The token is shown as `***` in what the programs which kick runs print, such as
`cargo`, `git` and `ssh`, and so is the password git has for GitHub. kick can't
hide it in what a program writes straight to your terminal: an editor, `ssh`
logging into a host, or the package manager run by `kick run --fix`.

## Keeping kick up to date

kick updates itself:

```sh
kick self-update
```

This replaces the running binary with the
[latest release](https://github.com/udoprog/kick/releases/latest) for your
platform, unless it is already up to date.

## Next

Run kick on a repository: [Your first check](first-check.md).
