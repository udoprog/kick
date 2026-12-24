The `variables` section defines an arbitrary collection of extra variables that
can be used in templates. These are the [templates](./templates.md)
in `Kick.toml`, such as [badges](./badges.md), not systemd unit templates.

These are overridden on a per-repo basis in the following ways:

* Arrays are extended.
* Maps are extended; conflicting keys are overridden in the order in which they
  are defined.

Variables for a single crate are set in
[`[crate.<name>.variables]`](./toplevel.md#cratename), and are merged over those
of the repo in the same way.

<br>

#### Examples

```toml
[variables]
github = "https://github.com"
docs_rs = "https://docs.rs"
docs_rs_image = "data:image/svg+xml;base64,PHN2ZyByb2xlPSJpbWciIHhtbG5zPSJodHRwOi8vd3d3LnczLm9yZy8yMDAwL3N2ZyIgdmlld0JveD0iMCAwIDUxMiA1MTIiPjxwYXRoIGZpbGw9IiNmNWY1ZjUiIGQ9Ik00ODguNiAyNTAuMkwzOTIgMjE0VjEwNS41YzAtMTUtOS4zLTI4LjQtMjMuNC0zMy43bC0xMDAtMzcuNWMtOC4xLTMuMS0xNy4xLTMuMS0yNS4zIDBsLTEwMCAzNy41Yy0xNC4xIDUuMy0yMy40IDE4LjctMjMuNCAzMy43VjIxNGwtOTYuNiAzNi4yQzkuMyAyNTUuNSAwIDI2OC45IDAgMjgzLjlWMzk0YzAgMTMuNiA3LjcgMjYuMSAxOS45IDMyLjJsMTAwIDUwYzEwLjEgNS4xIDIyLjEgNS4xIDMyLjIgMGwxMDMuOS01MiAxMDMuOSA1MmMxMC4xIDUuMSAyMi4xIDUuMSAzMi4yIDBsMTAwLTUwYzEyLjItNi4xIDE5LjktMTguNiAxOS45LTMyLjJWMjgzLjljMC0xNS05LjMtMjguNC0yMy40LTMzLjd6TTM1OCAyMTQuOGwtODUgMzEuOXYtNjguMmw4NS0zN3Y3My4zek0xNTQgMTA0LjFsMTAyLTM4LjIgMTAyIDM4LjJ2LjZsLTEwMiA0MS40LTEwMi00MS40di0uNnptODQgMjkxLjFsLTg1IDQyLjV2LTc5LjFsODUtMzguOHY3NS40em0wLTExMmwtMTAyIDQxLjQtMTAyLTQxLjR2LS42bDEwMi0zOC4yIDEwMiAzOC4ydi42em0yNDAgMTEybC04NSA0Mi41di03OS4xbDg1LTM4Ljh2NzUuNHptMC0xMTJsLTEwMiA0MS40LTEwMi00MS40di0uNmwxMDItMzguMiAxMDIgMzguMnYuNnoiPjwvcGF0aD48L3N2Zz4K"
colors = { github = "8da0cb", crates_io = "fc8d62", docs_rs = "66c2a5", site = "e78ac3", manual = "b7410e" }
badge_height = 20
```

<br>

## Package variables

Templates can also use the following variables, which are taken from the
`[package]` section of the `Cargo.toml` being processed. Fields inherited with
`<field>.workspace = true` have the value from `[workspace.package]`. Fields
which are not set are empty.

* `package.name`, `package.version`, `package.edition`, `package.rust_version`,
  `package.description`, `package.license`, `package.readme`,
  `package.repository`, `package.homepage` and `package.documentation`.
* `package.authors`, `package.keywords` and `package.categories`, which are
  lists.
* `package.repo` the `owner/name` of the repo, if it is hosted on GitHub.

The following don't come from the `Cargo.toml`:

* `rust_versions` has `rustc`, the version of your `rustc` if there is one, and
  `edition_2018` and `edition_2021`, the first versions with those editions.
* `random` has a `minute`, an `hour` and a `day` of the week from 0 to 6, which are
  picked per repo and stay the same, such as for the `schedule` of a
  [workflow](./workflows.md).

Run `kick variables` to see the variables of each repo, without those set for a
single crate.
