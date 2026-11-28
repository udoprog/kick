# The kick manual

kick keeps your Rust projects in shape. It checks that a repository's README,
`Cargo.toml`, CI workflows and badges are what they should be and proposes
fixes, runs your GitHub workflows on your own machine, runs commands over many
repositories at once, and takes care of versioning, publishing, packaging,
installing and deploying.

This manual teaches kick one task at a time. Each chapter says what you will
do, walks you through it with small examples you can run, shows what to
expect, and points you to where to go next. Read it in order the first time;
later, jump to the chapter for the task at hand.

## Getting started

1. [Installing kick](installing.md): get the `kick` binary and keep it up to
   date.
2. [Your first check](first-check.md): run `kick check` in a repository and
   read what it reports.
3. [Fixing what check finds](fixing.md): review and apply the changes kick
   proposes, with `--save` and `kick changes`.
4. [Configuring a project](configuration.md): write a `Kick.toml`, find out
   what kick loaded, and keep your own defaults in the global configuration.

## Working with many repositories

5. [Managing many repositories](many-repos.md): declare repos, pick which ones
   a command runs over, and run commands across all of them.
6. [Repo sets](sets.md): remember groups of repos, retry the ones that failed,
   and combine sets into expressions.

## Everyday maintenance

7. [Running GitHub workflows locally](workflows.md): run a CI job on your
   machine, keep actions up to date, and use kick inside GitHub Actions.
8. [Keeping dependencies up to date](dependencies.md): find who depends on
   what, spot outdated dependencies, and upgrade them.
9. [Versioning and publishing](versioning.md): bump versions, tag releases,
   and publish crates in dependency order.

## Shipping

10. [Packaging](packaging.md): build `.zip`, `.tar.gz`, `.rpm`, `.deb` and
    `.msi` packages.
11. [Installing and deploying](deploying.md): install a project on your
    machine, or deploy it to a server over ssh as a systemd service.

## Reference

* [The `Kick.toml` reference](reference/config.md): every configuration
  section and key.
* [The wobbly version specification](reference/wobbly-versions.md): the
  version expressions `--version` and `KICK_VERSION` accept.
* `kick --help` and `kick <command> --help` describe every command and option.
