Maintain actions.

### The latest versions of actions

`kick check` upgrades the actions used by workflows to their latest versions,
which it keeps in a cache in kick's cache directory, such as
`~/.cache/kick/actions/latest.json` on Linux. They are found by listing the
tags and branches of each action's repo on GitHub, `https://github.com/<owner>/<repo>`,
without fetching anything else, and are looked up again once they are more than
a day old.

From those refs two versions are picked for each action:

* The latest major version, the highest `vN` among refs named like `v4`.
* The latest version, the highest among refs named like `v4.2.2` or `4.2.2`.
  Pre-releases are not considered.

Each action reference keeps its version format. A major version such as
`actions/checkout@v4` is upgraded to the latest major version, and a full
version such as `actions/checkout@v4.1.2` to the latest full version. Any other
ref, such as a branch like `@main` or a commit hash, is left alone, and actions
are never downgraded.

If an action can't be looked up, for example when offline, when its repo is gone
or when rate limited, `kick check` warns about it and uses the version cached
for it, or doesn't upgrade it if there is none. Failing to look up actions never
fails the check.

`kick actions latest` prints the latest versions of the actions used by each
repo, looking them up through the cache like `kick check` does. With `--refresh`
every action is looked up again however recently it was cached.

To exclude actions whose ref is not an action version (such as
`dtolnay/rust-toolchain`, where the ref selects a Rust toolchain version), set
`exclude` under `[lint.ci-action-versions]`:

```toml
[lint.ci-action-versions]
exclude = ["dtolnay/rust-toolchain"]
```

### `[actions.latest]` (deprecated)

> **Deprecated:** the latest versions of actions now come from the cache
> described above. `kick check` warns about every configuration file in use
> which sets `[actions.latest]`.

Define the version of an action that should be used.

While it is present, any use of the action is changed to this version instead
of the latest version from the cache, so remove it to have the action upgraded
from the cache.

<br>

#### Examples

```toml
[actions]
latest = [
    { name = "actions/checkout", version = "v4" },
    { name = "actions/download-artifact", version = "v4" },
    { name = "actions/upload-artifact", version = "v4" }
]
```

A table-like structure is also supported:

```toml
[actions.latest]
"actions/checkout" = "v4"
"actions/download-artifact" = "v4"
"actions/upload-artifact" = "v4"
```

### `[actions.deny]`

Deny the use of a particular action, with a reason stating why it is denied.

<br>

#### Examples

```toml
[actions]
deny = [
    { name = "actions-rs/cargo", reason = "Using `run` is less verbose and faster" },
    { name = "actions-rs/toolchain", reason = "Using `run` is less verbose and faster" }
]
```

A table-like structure is also supported:

```toml
[actions.deny]
"actions-rs/cargo" = "Using `run` is less verbose and faster"
"actions-rs/toolchain" = "Using `run` is less verbose and faster"
```
