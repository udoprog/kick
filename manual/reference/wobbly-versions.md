# The wobbly version specification

A *wobbly version* is kick's flexible version format for packaging and release
commands (`--version` and `KICK_VERSION`).

In its simplest form, a version is a plain version number, a date, or a tag
name, such as `1.2.3`, `2023-12-11`, or `nightly1`.

In CI environments, you often need to pick between multiple version sources—for
example, a GitHub Actions workflow input that evaluates to an empty string when
the workflow runs on a schedule or tag push.

A wobbly version expression handles this by listing candidate versions
separated by `||`:

```text
%custom || ${{github.event.inputs.release}} || %date
```

kick evaluates the candidates left to right and picks the first non-empty
value. A missing variable (such as `%custom` above) counts as empty. In a
GitHub Actions workflow, `${{github.event.inputs.release}}` may also evaluate
to an empty string when not triggered manually. For a `workflow_dispatch` job,
it might look like this:

```yaml
on:
  schedule:
  - cron: '0 0 * * *'
  workflow_dispatch:
    inputs:
      version:
        description: 'Version to release'
        required: true
        default: 'nightly'
        type: choice
        options:
        - nightly
        - "%date"

# If the `version` input is not available through a `workflow_dispatch`, defaults to a dated release.
env:
  KICK_VERSION: "${{github.event.inputs.version}} || %date"
  RUST_LOG: kick=trace
```

Several formats are accepted for the version itself:

* A version number, optionally with custom tags, like `1.2.3-pre1`. Any tag
  makes it a pre-release, as in semantic versioning, so `1.2.3-rc.1` and
  `1.2.3-beta` are older than `1.2.3`. A number after a `.` is the number of the
  tag, so packages of `1.2.3-rc.1` and `1.2.3-rc1` have the same version.
* A calendar date (`YYYY-MM-DD`), optionally with custom tags, like
  `2023-12-11-pre1`. A tag suffixed with a number makes it a pre-release, while
  one without, as in `2023-12-11-beta`, doesn't.
* An alphabetical name, like `nightly`. A name suffixed with a number, like
  `nightly1`, is treated as a pre-release. Where a numeric version is required it
  is one of `0.0.0`, which `kick deb` only accepts for a name with a number.

A version or date can be prefixed with a name, matching the `<crate>-<version>`
tags created by `kick version --commit`:

* `trug-0.1.4` is the version `0.1.4` named `trug`.
* `trug-module-v0.1.1` is the version `v0.1.1` named `trug-module`.

A name consists of identifiers separated by `-`, and is only parsed as a name
prefix when followed by a version number or date—so `nightly1` and
`beta-patch1` are still parsed as tag names.

Packaging commands use the version without its name prefix (so packages built
from `trug-0.1.4` use version `0.1.4`), while `kick gh release` creates the
release for the full tag `trug-0.1.4` and `kick define --format json` includes
`name`. `kick version --verify` uses the name to pick which crate or version
group to check against; see
[Checking the version being released](../versioning.md#checking-the-version-being-released).

If a tag contains a variable and that variable is missing (like
`1.2.3-%custom`), only the tag portion is omitted.

By default, these variables are built in:

* `%date` - The current date.
* `%{github.tag}` - The tag name from `GITHUB_REF` (set by GitHub Actions), if
  available.
* `%{github.head}` - The branch name from `GITHUB_REF`, if available.

You can also define custom variables with `--define <key>=<value>`. An empty
value is treated as undefined.
