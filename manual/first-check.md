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

Give it some crate-level documentation (the `//!` comments at the top of
`src/lib.rs`), since kick generates `README.md` from it:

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

kick reads the git `origin` remote to determine where the project lives, which
it uses for fields like `repository` in `Cargo.toml`. Without an `origin`
remote, the project is named after its directory.

## Run the check

```sh
kick check
```

kick looks the repository over and prints what it finds:

```text
warning: missing README
  --> ./README.md
note: lint `readme` — run `kick lint show readme` to configure or disable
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
    +
    +Say hello to the world.
    +
    +```rust
    +assert_eq!(hello::greet(), "hello");
    +```
✓   0.0s kick check .
    info Writing to ~/.local/state/kick/projects/%2Fhome%2Fme%2Fhello.gz, use `kick changes` to review it later
```

There are two kinds of output here:

* **Findings**, such as `package.description: missing`. These are things kick
  noticed. It proposes a change for those it can fix, and leaves the rest to
  you, here adding a `description`, `keywords` and `categories` to
  `Cargo.toml`. The `note:` line names the [lint](reference/config/toplevel.md#lints-and-lintid)
  which found them.
* **Proposed changes**, shown as diffs. Lines starting with `-` would be
  removed and lines with `+` added. Here kick proposes the missing `readme`,
  `repository` and `license` keys, puts the `[package]` keys in order, drops
  the empty `[dependencies]` table and writes a `README.md`.

The `license` and `authors` kick proposes are its defaults until you configure
your own, which [Configuring a project](configuration.md) shows.

## Nothing was changed

Look at `git status`: nothing changed. Unless you pass `--save`, `kick check`
never modifies your files.

Instead, as the last line shows, kick *stages* the proposed changes—saving them
outside the repository so you can review or apply them later. The next chapter
walks through that workflow.

Every kick command that proposes file edits works this way, so you can run them
safely and decide afterwards.

When findings or unsaved changes remain, `kick check` exits with a non-zero
status so it can [gate CI](fixing.md#checking-in-ci).

## What check looks at

`kick check` covers the following. The `readme` and `ci` modules can be turned off
with [`disabled`](reference/config/toplevel.md#disabled) if they don't suit a
project:

* **`readme`**: generates `README.md` from the crate documentation at the top
  of `src/lib.rs` or `src/main.rs`, keeping both in sync. Code blocks become
  `rust` blocks without the lines rustdoc hides, and rustdoc intra-doc links to
  your crate's items (such as `[greet]`) become docs.rs links. Any link kick
  cannot resolve fails the check instead of leaving a broken link in the README.
* **Cargo.toml**: checks package metadata expected for a published crate,
  orders the `[package]` keys consistently, and fills in `repository` from the
  `origin` remote. A missing `documentation` link is filled in once you
  [configure one](reference/config/toplevel.md#documentation). Fields inherited
  with `<field>.workspace = true` are checked in `[workspace.package]`, but only
  reported, since other crates share them.
* **`ci`**: checks GitHub workflows in `.github/workflows`. kick verifies that
  your declared minimum supported Rust version (`rust-version`) matches what CI
  builds with, and flags outdated or denied actions. See
  [Running GitHub workflows locally](workflows.md#keeping-actions-up-to-date).
* **Badges** and an optional wordmark (logo or banner image) above the crate
  documentation and README, once you [configure them](reference/config/badges.md).

`kick check --url-checks` also fetches every URL the documentation links to.
Each one which is broken, can't be reached or doesn't answer within 30 seconds
is reported on stderr with the file, line and column which link to it:

```text
✗  error bad url `https://example.com/missing`: 404 Not Found
      at ./src/lib.rs:1:10
    note //! See [the guide](https://example.com/missing).
```

## Next

Apply what kick proposed: [Fixing what check finds](fixing.md).
