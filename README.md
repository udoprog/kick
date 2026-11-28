# kick

[<img alt="github" src="https://img.shields.io/badge/github-udoprog/kick-8da0cb?style=for-the-badge&logo=github" height="20">](https://github.com/udoprog/kick)
[<img alt="docs.rs" src="https://img.shields.io/badge/docs.rs-kick-66c2a5?style=for-the-badge&logoColor=white&logo=data:image/svg+xml;base64,PHN2ZyByb2xlPSJpbWciIHhtbG5zPSJodHRwOi8vd3d3LnczLm9yZy8yMDAwL3N2ZyIgdmlld0JveD0iMCAwIDUxMiA1MTIiPjxwYXRoIGZpbGw9IiNmNWY1ZjUiIGQ9Ik00ODguNiAyNTAuMkwzOTIgMjE0VjEwNS41YzAtMTUtOS4zLTI4LjQtMjMuNC0zMy43bC0xMDAtMzcuNWMtOC4xLTMuMS0xNy4xLTMuMS0yNS4zIDBsLTEwMCAzNy41Yy0xNC4xIDUuMy0yMy40IDE4LjctMjMuNCAzMy43VjIxNGwtOTYuNiAzNi4yQzkuMyAyNTUuNSAwIDI2OC45IDAgMjgzLjlWMzk0YzAgMTMuNiA3LjcgMjYuMSAxOS45IDMyLjJsMTAwIDUwYzEwLjEgNS4xIDIyLjEgNS4xIDMyLjIgMGwxMDMuOS01MiAxMDMuOSA1MmMxMC4xIDUuMSAyMi4xIDUuMSAzMi4yIDBsMTAwLTUwYzEyLjItNi4xIDE5LjktMTguNiAxOS45LTMyLjJWMjgzLjljMC0xNS05LjMtMjguNC0yMy40LTMzLjd6TTM1OCAyMTQuOGwtODUgMzEuOXYtNjguMmw4NS0zN3Y3My4zek0xNTQgMTA0LjFsMTAyLTM4LjIgMTAyIDM4LjJ2LjZsLTEwMiA0MS40LTEwMi00MS40di0uNnptODQgMjkxLjFsLTg1IDQyLjV2LTc5LjFsODUtMzguOHY3NS40em0wLTExMmwtMTAyIDQxLjQtMTAyLTQxLjR2LS42bDEwMi0zOC4yIDEwMiAzOC4ydi42em0yNDAgMTEybC04NSA0Mi41di03OS4xbDg1LTM4Ljh2NzUuNHptMC0xMTJsLTEwMiA0MS40LTEwMi00MS40di0uNmwxMDItMzguMiAxMDIgMzguMnYuNnoiPjwvcGF0aD48L3N2Zz4K" height="20">](https://docs.rs/kick)
[<img alt="build status" src="https://img.shields.io/github/actions/workflow/status/udoprog/kick/ci.yml?branch=main&style=for-the-badge" height="20">](https://github.com/udoprog/kick/actions?query=branch%3Amain)

Give your projects a good 🦶!

kick is an omnibus project management tool. It keeps every one of your
repositories in shape, with a valid configuration, up-to-date dependencies and
a consistent style, and takes the chores around them off your hands, from
running CI on your own machine to cutting a release.

* **No configuration needed.** Run it in any git repository. A `Kick.toml`
  only changes the defaults, and one in your home configuration applies to all
  of your projects.
* **Nothing happens behind your back.** Every change kick proposes is shown as
  a diff and staged for you to review, and only written with `--save`.
* **The README follows the docs.** It is generated from the crate
  documentation, with rustdoc links rendered as docs.rs links, so the two never
  disagree.
* **One command, every repo.** Check, upgrade or run any command over all of
  your repositories, or a selection by path, name or set, and retry just the
  ones that failed.
* **CI on your machine.** Run the jobs of your GitHub workflows locally, matrix
  included, and keep the actions they use up to date.
* **Ship it.** Bump versions, make release commits and tags, publish
  workspaces in dependency order, build zip, tar.gz, rpm, deb and msi packages,
  and install or deploy over ssh as a systemd service.

**[Read the manual 📖][manual]**, which teaches kick one task at a time.

<br>

## Getting started

Install a prebuilt binary on Linux or macOS (see [Installing kick][installing]
for other ways):

```sh
curl -fsSL https://udoprog.github.io/kick/install.sh | sh
```

Then run it in any git repository:

```text
> kick check
./README.md: Missing README
./Cargo.toml:
  package.description: missing
  ...
./Cargo.toml:
1    [package]
2    name = "hello"
3    version = "0.1.0"
    ...
    +readme = "README.md"
    +repository = "https://github.com/example/hello"
./README.md: New file
    +# hello
    +Say hello to the world.
    ...
INFO kick: Writing to /home/me/.local/state/kick/projects/%2Fhome%2Fme%2Fhello.gz, use `kick changes` to review it later
```

Nothing has been changed yet. Review what kick proposed with `kick changes`,
and apply it with `kick changes --save`, or run `kick check --save` to apply it
straight away. What kick reports but can't fix, like a missing description, is
up to you. [Your first check][first-check] walks through it.

<br>

## Key concepts

* **`Kick.toml`**: kick's configuration. The outermost `Kick.toml` above the
  current directory is the root of the project, which can declare any number of
  repositories, and `~/.config/kick/Kick.toml` holds your own defaults and
  projects. `kick inspect` shows what was loaded. See [Configuring a
  project][configuration] and the [`Kick.toml` reference][reference].
* **Staged changes**: proposed changes are kept outside of the project until
  you save them, and only saved if the files haven't changed since. See [Fixing
  what check finds][fixing].
* **Repos and sets**: every command runs over the selected repos, picked with
  `-p`, `-n` and `--all`, or with sets such as `bad` (where the last run
  failed) and `@dirty`, combined into expressions like `@all - @dirty`. See
  [Managing many repositories][many-repos] and [Repo sets][sets].
* **Wobbly versions**: packaging and release commands take a version like
  `1.2.3`, `nightly` or `%date`, or an expression such as
  `${{github.event.inputs.version}} || %date` picking the first which isn't
  empty. See the [wobbly version specification][wobbly-versions].

[configuration]: https://github.com/udoprog/kick/blob/main/manual/configuration.md
[first-check]: https://github.com/udoprog/kick/blob/main/manual/first-check.md
[fixing]: https://github.com/udoprog/kick/blob/main/manual/fixing.md
[installing]: https://github.com/udoprog/kick/blob/main/manual/installing.md
[manual]: https://github.com/udoprog/kick/blob/main/manual/README.md
[many-repos]: https://github.com/udoprog/kick/blob/main/manual/many-repos.md
[reference]: https://github.com/udoprog/kick/blob/main/manual/reference/config.md
[sets]: https://github.com/udoprog/kick/blob/main/manual/sets.md
[wobbly-versions]: https://github.com/udoprog/kick/blob/main/manual/reference/wobbly-versions.md
