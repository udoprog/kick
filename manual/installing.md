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
* `KICK_VERSION` installs a specific release instead of the latest. Releases
  are tagged by date, such as `2026-05-04`.

```sh
curl -fsSL https://udoprog.github.io/kick/install.sh | KICK_VERSION=2026-05-04 sh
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

`kick info` lists the paths kick uses on your machine. The interesting one for
now is `Global config`, the user-global `Kick.toml` you'll meet in
[Configuring a project](configuration.md#your-own-defaults-the-global-configuration):

```text
Os: Linux
Dist: Fedora
Root: /home/me/repo/hello
Current: 
Config: /home/me/.config/kick
Cache: /home/me/.cache/kick
Global config: /home/me/.config/kick/Kick.toml (absent)
```

You will also see a warning that no GitHub token was found. Most commands don't
need one; the ones that talk to the GitHub API do (`kick gh`), and others
fetching from GitHub are rate limited without one. Run `kick login --help` for
how to set one up: either the `GITHUB_TOKEN` environment variable, the
`--github-token` option, or a token saved with `kick login`.

## Keeping kick up to date

kick updates itself:

```sh
kick update
```

This replaces the running binary with the
[latest release](https://github.com/udoprog/kick/releases/latest) for your
platform, unless it is already up to date.

## Next

Run kick on a repository: [Your first check](first-check.md).
