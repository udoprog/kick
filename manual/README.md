# The kick manual

kick is a command-line tool for maintaining Rust repositories. It checks your
README, `Cargo.toml`, CI workflows, and badges, and stages proposed fixes for
review. It also runs GitHub Actions workflows locally, runs commands across
multiple repositories at once, and handles versioning, publishing, packaging,
installing, and deploying.

This manual teaches kick one task at a time. Each chapter explains what you
will do, walks through small runnable examples, shows what to expect, and links
to the next step. Read the chapters in order the first time; later, jump
directly to the task you need.

## Getting started

1. [Installing kick](installing.md): get the `kick` binary and keep it up to
   date.
2. [Your first check](first-check.md): run `kick check` in a repository and
   read what it reports.
3. [Fixing what check finds](fixing.md): review and apply the changes kick
   proposes, with `--save` and `kick changes`.
4. [Configuring a project](configuration.md): write a `Kick.toml`, inspect
   what kick loaded, and store shared defaults in your global configuration.

## Working with many repositories

5. [Managing many repositories](many-repos.md): declare repositories, choose
   which ones a command targets, run commands across all of them, and follow
   what they do with `--verbose`.
6. [Repo sets](sets.md): save named groups of repositories, retry the ones
   that failed, and combine sets into expressions.

## Everyday maintenance

7. [Running GitHub workflows locally](workflows.md): run a CI job on your
   machine, keep actions up to date, and use kick inside GitHub Actions.
8. [Keeping dependencies up to date](dependencies.md): find who depends on
   what, spot outdated dependencies, and upgrade them.
9. [Versioning and publishing](versioning.md): bump versions, tag releases,
   and publish crates in dependency order.

## Shipping

10. [Packaging](packaging.md): build `.zip`, `.tar.gz`, `.rpm`, `.deb`, `.msi`,
    and `.msix` packages.
11. [Installing and deploying](deploying.md): install a project on your
    machine, or deploy it to a server over SSH as a systemd service.

## Reference

* [The `Kick.toml` reference](reference/config.md): every configuration
  section and key.
* [The wobbly version specification](reference/wobbly-versions.md): flexible
  version expressions accepted by `--version` and `KICK_VERSION`.
* `kick --help` and `kick <command> --help` describe every command and option.
