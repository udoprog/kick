# Running GitHub workflows locally

**What you'll do:** run the jobs of a GitHub workflow on your own machine, keep
the actions your workflows use up to date, trigger workflows on GitHub, and use
kick inside GitHub Actions.

Waiting for CI to tell you that `cargo fmt` fails is slow. kick reads your
`.github/workflows/*.yml` and `*.yaml` files and runs their steps locally, so you find out
before you push.

## Run a job

Take a repository with this `.github/workflows/ci.yml`:

```yaml
name: CI

on:
  pull_request: {}
  push:
    branches:
      - main

jobs:
  test:
    runs-on: ${{matrix.os}}
    strategy:
      matrix:
        os: [ubuntu-latest, windows-latest]
    steps:
    - uses: actions/checkout@v4
    - run: cargo test
  fmt:
    runs-on: ubuntu-latest
    steps:
    - run: cargo fmt --check
```

List the jobs kick found, including every combination in their build matrix:

```sh
kick run --list-jobs
```

```text
▸ .
  ci
    ├─ test {os=ubuntu-latest}
    ├─ test {os=windows-latest}
    └─ fmt
```

Run one with `--job`. Add `--dry-run` first to see what would run without
running it:

```sh
kick run --job fmt --dry-run
```

```text
○        ci / fmt › cargo fmt --check · skipped: dry run
✓   0.3s ci / fmt · nothing run, 1 skipped
✓   0.3s kick job fmt .
```

With `--verbose` (`-V`) each step's command is printed too.

Drop `--dry-run` and the steps run, in the repository, with your own toolchain.
`kick run --workflow ci` runs every job of a workflow. If there is no job or
workflow by that name in any of the repos, kick fails and lists the ones there
are.

A workflow which kick can't read, such as one where `runs-on` is the output of
another job, is skipped with a warning. kick fails if it is the one you ask for,
or if the repo has no other. With both `ci.yml` and `ci.yaml` only the first is
used, which `kick run` and `kick check` warn about.

Every step leaves a line with its result and time, or why it was skipped. What a
step prints is only shown if it fails:

```text
○        ci / test {os=ubuntu-latest} › actions/checkout@v4 · skipped: already in the checkout
✗   3.2s ci / test {os=ubuntu-latest} › cargo test · exit code 101
$ cargo test
error: test failed, to rerun pass `--lib`
ended with exit code 101
✗   3.5s kick job test . · failed
```

With `--verbose` (`-V`) it is always shown, along with the commands run by
actions. With `-VV` each command is shown as it is run on your system, including
its environment and the script which contains the step.

Secrets which kick knows of are shown as `***`, both in commands and in what
they print, and are recorded like that for `kick execution show`. These are the
GitHub token and the password git has for GitHub. Each line of a secret with
several lines is hidden by itself if it has at least four characters. Give
`--exposed` to see and record them as they are. With `--interactive` a command
writes straight to your terminal, so kick can't hide what it prints.

A few things to know about how jobs run:

* `actions/checkout` steps are skipped: you are already in the checkout. Neither
  it nor the toolchain actions below are downloaded.
* `dtolnay/rust-toolchain` and `actions-rs/toolchain` steps install the
  toolchain they ask for with `rustup toolchain install`, with its components
  and targets, and select it for the steps after them in the job by setting
  `RUSTUP_TOOLCHAIN` in their environment, also when they run through WSL. Your
  default toolchain is left as it is. Other `rust-toolchain` actions are
  skipped, and the Rust toolchain you have is used.
* Other `uses:` steps are real actions. kick downloads them, caches them and
  runs them with the `env:` of the step. An action can also be in a directory of
  its repository, such as `actions/cache/restore@v4`.
* A `run:` step stops at the first command which fails, and fails with it. As on
  GitHub this goes for every command of a pipeline if the step has
  `shell: bash`, and otherwise only for the last one. Bash still loads your
  startup files first, so that steps have your `PATH`, and what a step runs isn't
  saved to your history. This has two exceptions if your startup files set
  `HISTFILE`: a `shell` which is interactive itself, such as `bash -i {0}`, and
  with bash 5.0 or older a step whose first command isn't valid syntax.
* A step with `shell: pwsh` or `powershell` stops at the first cmdlet which
  fails. A program which fails doesn't stop it, as on GitHub, but the step fails
  if the last program did.
* The shells are `bash`, `sh`, `pwsh`, `powershell` and `python`. Any other
  command can be used if it has `{0}` where the path of the script goes, such as
  `bash -el {0}` or `perl {0}`. It is looked up in the same `PATH`, and the
  script is left as it is: whether it stops at the first command which fails is
  up to the options of the command. A step with any other `shell`, such as
  `cmd`, fails.
* `defaults.run` of the workflow and of the job set the `shell` and the
  `working-directory` of `run:` steps which don't have their own. The job wins
  over the workflow for each of the two. Steps of an action don't use them.
* Every step gets the `env:` of the workflow and of the job, also those which are
  actions. The closest one wins: a step over its job, and a job over the
  workflow. What a step writes to `$GITHUB_ENV` is for every step after it, and
  wins over the job but not over the `env:` of a step.
* What a step or an action writes to `$GITHUB_OUTPUT` is available as
  `steps.<id>.outputs.<name>` in the steps after it. This file and `$GITHUB_ENV`
  take `KEY=value`, and `KEY<<DELIMITER` for values of several lines. A step
  which writes anything else to them fails. The GitHub token is still shown as
  `***` where a later step uses what was written.
* What a step writes to `$GITHUB_PATH` comes first in the `PATH` of the steps
  after it, the latest one before the others, so a tool which an action installs
  is used over one you already have. The rest is the `PATH` set by `env:` or `-E`
  if there is one, and otherwise your own.
* These files, `$RUNNER_TEMP` and the scripts of the steps are in a directory
  which is only for that repo and that run, and is removed at the end also if a
  step fails. If kick is killed, the next `kick run` or `kick github-action`
  removes it. `--keep` leaves it for good, and `-VV` shows where it is.
  `$RUNNER_TEMP` is emptied as each job starts, so a step can leave files there
  for later steps of the same job.
* Expressions can read `github.workspace`, which is the directory of the repo,
  `github.server_url`, `github.token`, `github.repository` and
  `github.repository_owner` if the repo is on GitHub, `github.action_path` in an
  action, and `runner.os`, `runner.arch`, `runner.temp` and `runner.tool_cache`.
  Paths are those of the system the step runs on, such as `/mnt/c/repo` for
  `C:\repo` in WSL. kick warns once about any other name under `github` and
  `runner` which is read, such as `github.sha`, since it is empty.
* Expressions follow the rules of GitHub: text is compared without case, values
  of different types are compared as numbers, and `!` applies only to what comes
  right after it. The functions are `contains`, `startsWith`, `endsWith`,
  `format`, `join`, `toJSON`, `fromJSON` and `hashFiles`, along with `success()`
  and `always()`, which hold, and `failure()` and `cancelled()`, which don't.
* `hashFiles` hashes the files in the directory of the repo as they are, also
  those which git ignores. It can differ from the hash on GitHub, where there is
  only what was checked out and what earlier steps made.
* Numbers and booleans in `env:` and `with:` become text the way they do on
  GitHub. Quote a version such as `"3.10"`, since `3.10` is the number `3.1`.
* A step whose `if:` doesn't hold is skipped. For an action that covers
  everything it does: each step of a composite action, and what a Node action
  runs before and after itself. The shell, Node version or action it asks for
  doesn't have to be available, and an expression kick can't evaluate is shown
  as it is written.
* `runs-on` decides where a job runs. A job for your own operating system runs
  directly; on Windows, a Linux job can run under WSL (Windows Subsystem for
  Linux). A job kick can't run on your machine is skipped with a warning, such
  as the `windows-latest` half of `test` on Linux. In a list of labels such as
  `[self-hosted, linux]`, the first one which names a system counts.
* A job which calls a reusable workflow with `uses:` isn't supported, and is
  skipped with a warning. `kick check` still keeps the version of the workflow it
  calls up to date.
* `--same-os` ignores `runs-on` and runs every job on the current system.
* The matrix of a job is expanded the way GitHub does it, with `exclude` and
  `include`. A value which is a mapping is read as `matrix.<key>.<name>`.
  Booleans and numbers stay what they are, so a step with `if: matrix.flag` is
  skipped where `flag` is `false`, and `3.10` is `3.1` unless it is quoted.
* `--matrix-filter os=ubuntu-latest` only runs the matrix combinations with
  that value, and `--matrix-ignore <key>` drops a matrix variable. Jobs whose
  matrix has no such variable aren't filtered, but a filter which matches nothing
  in any of the jobs is an error.
* If your machine lacks something a job needs, such as a C compiler, the OpenSSL
  headers or the Node version an action asks for, kick warns with the command
  which installs it as a `Hint: run: …`. `--fix` runs those commands for you,
  most of them with `sudo`.
* `-E KEY=value` sets an environment variable for the steps, and `-E KEY` passes
  one through from your environment. It replaces what the workflow or the job
  sets, but not the `env:` of a step or what has been written to `$GITHUB_ENV`.

Since `kick run` works over repos like every other command, `kick run --job
fmt` from a projects root checks formatting everywhere, and
[`--set bad`](sets.md#retry-what-failed) reruns it where it failed.

A single action can be run on its own with `kick github-action`, giving its
inputs as `key=value`.

## Keeping actions up to date

`kick check` also looks after your workflows. It upgrades every action they use
to its latest version, so nobody has to chase `actions/checkout` releases
through every repository by hand. For the workflow above, once
`actions/checkout` `v5` is out:

```text
./.github/workflows/ci.yml: [ci-action-versions] Outdated action: got `v4` but the latest is `v5`
note: lint `ci-action-versions` — run `kick lint show ci-action-versions` to configure or disable
./.github/workflows/ci.yml:
13         matrix:
14           os: [ubuntu-latest, windows-latest]
15       steps:
16  -    - uses: actions/checkout@v4
    +    - uses: actions/checkout@v5
17       - run: cargo test
```

The upgrade is a [staged change](fixing.md) like any other. Each action
reference keeps its version format: `@v4` upgrades to the latest major version,
`@v4.1.2` upgrades to the latest full version (such as `@v5.0.1`), and branches
such as `@main` or commit hashes are left alone. Actions are never downgraded.

kick finds the latest versions by listing the tags and branches of each action's
repository on GitHub, and keeps them in a cache (`~/.cache/kick/actions/latest.json` on
Linux) which it refreshes once a day. Offline, it uses what it has cached, and
a lookup which fails never fails the check. To see what it knows:

```sh
kick actions latest
```

```text
actions/checkout: major v5, semver v5.0.1 (as of 2026-11-28 12:00 UTC), used at v4
```

`kick actions latest --refresh` looks every action up again right away, such as
when a release came out an hour ago.

Some actions you'd rather not see at all. Deny them, with the reason, in
[`[actions.deny]`](reference/config/actions.md#actionsdeny):

```toml
[actions.deny]
"actions-rs/cargo" = "Using `run` is less verbose and faster"
```

`kick check` reports every use of a denied action with your reason, since
replacing it is up to you. Put the section in your
[global configuration](configuration.md#your-own-defaults-the-global-configuration)
and it applies to every repo.

`kick check` also keeps the Rust version a job tests with in sync with
`rust-version` (your minimum supported Rust version) in `Cargo.toml`. For a
crate with `rust-version = "1.85"` and an `msrv` job using
`dtolnay/rust-toolchain@1.80`, it proposes `@1.85`:

```text
./.github/workflows/ci.yml: [ci] Outdated rust version in rust-toolchain action: got `1.80` but expected `1.85`
```

## Trigger a workflow on GitHub

With a GitHub token [set up](installing.md#check-that-it-works), `kick gh
trigger` starts a workflow which has a `workflow_dispatch` trigger, in every
selected repo. Name the workflow by its file, with or without the extension, or
by its id, and pass its inputs with `-f <key>=<value>`:

```bash
kick gh trigger release -f version=1.2.0 -f channel=stable
```

```text
repos/alpha: Triggered workflow `release.yml` on `main` with channel=stable, version=1.2.0
```

It runs on the repo's default branch on GitHub, or the branch or tag given with
`--ref <ref>`. A repo where the dispatch fails reports the error, and the
others are still triggered.

A dispatch reaches GitHub at once, so one which covers more than one repo has to
be allowed. Without that, kick lists the repos and the option to pass, and
triggers nothing:

```text
✗  error Refusing to trigger a workflow in 2 repos on GitHub:   repos/alpha: example/alpha, `release.yml` on its default branch   repos/beta: example/beta, `release.yml` on its default branch
Hint: pass `--allow-dangerous trigger-2-repos` to go ahead
```

Repos [found through `discover`](many-repos.md#discover-a-whole-directory) are
marked, and those which aren't on GitHub don't count. The phrase has to match
exactly. Two other commands ask in the same way when they cover more than one
repo:

* `kick gh release`, which [creates a release](#using-kick-in-github-actions),
  with a phrase like `release-2-repos`.
* `kick gh workflows --disable`, which disables every workflow of a repo, with a
  phrase like `disable-workflows-in-2-repos`. `--list` and `--enable` never ask.

## Using kick in GitHub Actions

kick runs in CI too. The `udoprog/actions@kick` action installs it:

```yaml
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
    - uses: udoprog/actions@kick
    - run: kick --version
```

kick's own release workflow (trimmed slightly) shows how it fits into CI. Every
job agrees on the release version through `KICK_VERSION`, a
[wobbly version](reference/wobbly-versions.md) (kick's fallback version
expression) that picks the manual run's version input or falls back to the
pushed tag. Each platform builds a package with
[`kick gzip` or `kick zip`](packaging.md), and the final job creates the GitHub
release and uploads the archives:

```yaml
env:
  KICK_VERSION: "${{github.event.inputs.version}} || %{github.tag}"

jobs:
  build:
    runs-on: ${{ matrix.os }}
    strategy:
      matrix:
        include:
        - {os: windows-latest, method: zip}
        - {os: macos-latest, method: gzip}
        - {os: ubuntu-latest, method: gzip}
    steps:
    - uses: udoprog/actions@kick
    - uses: actions/checkout@v7
    - uses: dtolnay/rust-toolchain@stable
    - run: cargo build --release
    - run: kick ${{matrix.method}} --output dist
    - uses: actions/upload-artifact@v7
      with:
        name: dist-${{matrix.os}}
        path: dist

  publish:
    permissions: write-all
    needs: build
    runs-on: ubuntu-latest
    steps:
    - uses: udoprog/actions@kick
    - uses: actions/download-artifact@v8
      with: {pattern: "dist-*", merge-multiple: true, path: dist}
    - run: kick gh release --upload "dist/*" --github-action
      env:
        GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}
```

A workflow like this releases the one repo it runs in. If `kick gh release`
selects more than one repo it needs `--allow-dangerous`, as
[above](#trigger-a-workflow-on-github).

To use the resolved version in other steps, `kick define --github-action`
writes it to the step's outputs:

```yaml
    - run: kick define --github-action
      id: release
    - run: echo ${{steps.release.outputs.version}}  # such as 2026-11-28
    - run: echo ${{steps.release.outputs.pre}}      # yes for a pre-release, else no
```

## Next

Keep your dependencies current: [Keeping dependencies up to date](dependencies.md).
