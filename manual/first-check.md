# Your first check

**What you'll do:** run `kick check` on a single repository, read what it
reports, and learn why running it is always safe.

You don't need any configuration for this. kick works in any git repository,
and that's how most people start using it.

## Set up a repository to try it on

Any Rust project in git will do. To follow along exactly, make a small one:

```sh
cargo new --lib hello
cd hello
git remote add origin https://github.com/example/hello
```

Give it some crate documentation in `src/lib.rs`, since kick generates the
README from it:

```rust
//! Say hello to the world.
//!
//! ```
//! assert_eq!(hello::greet(), "hello");
//! ```

/// Greet.
pub fn greet() -> &'static str {
    "hello"
}
```

kick uses the `origin` remote to work out where the project lives, which it
needs for things like the `repository` link in `Cargo.toml`. Without an
`origin`, the project is named after its directory.

## Run the check

```sh
kick check
```

kick looks the repository over and prints what it finds:

```text
./README.md: Missing README
./Cargo.toml:
  package.license: missing
  package.readme: missing
  package.repository: missing
  package.description: missing
  package.categories: missing
  package.keywords: missing
  authors: empty
  dependencies: empty
  [package] keys out-of-order, expected: [Name, Version, Authors, Edition, Readme, Repository, License]
./Cargo.toml:
1    [package]
2    name = "hello"
3    version = "0.1.0"
    +authors = []
4    edition = "2024"
5   -
6   -[dependencies]
    +readme = "README.md"
    +repository = "https://github.com/example/hello"
    +license = "MIT/Apache-2.0"
./README.md: New file
    +# hello
    +Say hello to the world.
    +
    +```rust
    +assert_eq!(hello::greet(), "hello");
    +```
INFO kick: Writing to /home/me/.local/state/kick/projects/%2Fhome%2Fme%2Fhello.gz, use `kick changes` to review it later
```

There are two kinds of output here:

* **Findings**, such as `package.description: missing`. These are things kick
  noticed but can't decide for you. You fix them by hand, here by adding a
  `description`, `keywords` and `categories` to `Cargo.toml`.
* **Proposed changes**, shown as diffs. Lines starting with `-` would be
  removed and lines with `+` added. Here kick proposes the missing `readme`,
  `repository` and `license` keys, puts the `[package]` keys in order, drops
  the empty `[dependencies]` table and writes a `README.md`.

The `license` and `authors` kick proposes are its defaults until you configure
your own, which [Configuring a project](configuration.md) shows.

## Nothing was changed

Look at `git status`: nothing changed. Unless you pass `--save`, `kick check`
never touches your files.
The proposed changes were *staged*, which the last line says: they were stored
outside of the repository, to be reviewed or applied later. The next chapter
does exactly that.

This is true of every kick command which proposes changes, so you can run them
freely and decide afterwards.

Since there is something left to do, `kick check` also exits with a failing
status, which lets it [gate CI](fixing.md#checking-in-ci).

## What check looks at

Each part of `kick check` is a module, and each module can be turned off with
[`disabled`](reference/config/toplevel.md#disabled) if it doesn't suit a
project:

* **`readme`**: the README is generated from the crate documentation at the
  top of `src/lib.rs` or `src/main.rs`, so the two never disagree. Code blocks
  become `rust` blocks, and rustdoc links to the crate's own items become links
  to docs.rs. A link kick can't resolve fails the check rather than producing a
  README with a broken link.
* **Cargo.toml**: the package metadata a published crate should have, kept in a
  consistent order, with `repository` taken from the `origin` remote.
* **`ci`**: the GitHub workflows in `.github/workflows`. kick makes sure the
  minimum supported Rust version you declare with `rust-version` is the one CI
  builds with, and flags actions that are outdated or that you have denied.
  [Running GitHub workflows locally](workflows.md#keeping-actions-up-to-date)
  shows how to configure this.
* **Badges** and a wordmark above the crate documentation and README, once you
  [configure them](reference/config/badges.md).

`kick check --url-checks` also fetches every URL the documentation links to and
reports the ones that are broken.

## Next

Apply what kick proposed: [Fixing what check finds](fixing.md).
