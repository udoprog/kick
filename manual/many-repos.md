# Managing many repositories

**What you'll do:** tell kick about several repositories, clone the ones you
don't have yet, pick which ones a command runs over, and run your own commands
across all of them.

Everything kick does works over a collection of repositories as easily as over
one. That's where it saves the most time: one `kick check` keeps every project
consistent, and one `kick run` asks the same question of all of them.

## Declare your repositories

kick only acts on repositories you declare. There are two places to do it.

### In a projects directory

Make a directory to hold your repositories, with a `Kick.toml` declaring each
one by its relative path and its URL:

```toml
# ~/projects/Kick.toml
kick = "1.0"
branch = "main"

[repo."repos/alpha"]
url = "https://github.com/example/alpha"

[repo."repos/beta"]
url = "https://github.com/example/beta"
```

Because this `Kick.toml` is the outermost one, `~/projects` is the root for any
command run inside it, and its top-level settings apply to every repo. The
directory itself can also be a git repository, which is a convenient way to
version-control the repo list and shared templates. For a real-world example,
see the [`projects` repository](https://github.com/udoprog/projects).

Git submodules are not repos to kick: a repository only becomes one by being
declared. A root without any declared repos is a single repository, which is
what you used in the earlier chapters.

### In your global configuration

If you'd rather keep your checkouts wherever they are, register them in your
[global configuration](configuration.md#your-own-defaults-the-global-configuration)
instead. `kick config add` does it for you from inside a checkout, taking the
url from its `origin` remote (without the `.git` suffix if it's on GitHub):

```sh
cd ~/src/alpha
kick config add
```

```text
Registered ~/src/alpha (https://github.com/example/alpha) in ~/.config/kick/Kick.toml
```

It writes an entry like this, keeping any formatting and comments already in the
file:

```toml
[repo."~/src/alpha"]
url = "https://github.com/example/alpha"
```

Other `kick config` subcommands manage the list:

```sh
kick config ls
kick config add ~/src/beta --url https://github.com/example/beta
kick config mv ~/src/beta ~/work/beta              # after moving the checkout yourself
kick config transfer public private ~/src/beta     # move its config to another config repo
kick config edit ~/src/beta                        # edit its settings in $VISUAL or $EDITOR
kick config rm ~/src/beta
```

#### Discover a whole directory

If you keep your checkouts side by side in one directory, list that directory
instead of registering each of them:

```toml
# ~/.config/kick/Kick.toml
kick = "1.0"
discover = ["~/src"]
```

Every directory directly inside `~/src` which holds a `Kick.toml` is now a
global repo, with the url of its `origin` remote. A new checkout is picked up
as soon as it has a `Kick.toml`, and one you move or delete leaves nothing to
clean up. See the [`discover` reference](reference/config/toplevel.md#discover)
for what is skipped.

Two things to keep in mind:

* Everything discovered is part of `--all`, also for commands which push,
  publish or deploy. Only list directories whose projects are all yours to act
  on.
* `kick sync --init` can only clone what is registered, since there is nothing
  to discover before a project is checked out. Register the projects you want
  to [clone on another machine](#clone-whats-missing).

You can use both. Run `kick config add` in a discovered project to register it
too, which also gives it a place for settings of its own.

`kick config ls` lists discovered projects after the registered ones, with the
entry which found them:

```text
~/src/alpha
  url: https://github.com/example/alpha
  discovered by: `discover = ["~/src"]` in ~/.config/kick/Kick.toml
~/src/beta
  discovered by: `discover = ["~/src"]` in ~/.config/kick/Kick.toml
```

The other `kick config` subcommands change a section, so for a project like
`~/src/beta`, which has none, they tell you what discovered it instead.

#### Several configuration repositories

If you split your global configuration over several repositories under
`repos.d/<name>/` next to the global `Kick.toml`, `--id <name>` picks the one a
command acts on, and `--id .` picks the top-level configuration (the global
`Kick.toml` and its `user.d/`):

```sh
kick config --id work add ~/src/gamma --url https://github.com/example/gamma
kick config --id work ls
```

Without `--id`, `ls` shows the projects of every location, naming the repo
each comes from, and `rm`, `mv` and `edit` find the file declaring the
project wherever it is, asking for `--id` if more than one does. `add` writes
to the default location, which is, in order:

1. the repo named by `default = "<name>"` (or `"."`) in the machine-local
   `config.toml` next to the global `Kick.toml`;
2. the top-level configuration, if its `Kick.toml` exists or there are no
   repos;
3. the repo named `default`;
4. the only repo, if there is exactly one.

Otherwise `add` asks you to pick one with `--id`.

`kick config repos` manages the repos themselves:

```sh
kick config repos ls                    # every location, its path, priority, remote and the default
kick config repos add work              # a new repos.d/work/ with an empty Kick.toml, made a git repository
kick config repos add shared https://github.com/example/kick-shared   # or clone one
kick config repos default work          # write `default = "work"` to config.toml
kick config repos default               # show the default and how it was picked
kick config repos default --clear       # remove it from config.toml again
kick config root ~/repo                 # set `root = "~/repo"` in config.toml for relative repo keys
kick config repos rm work
```

`add` refuses a name which already exists. `rm` deletes the repo's
directory, so it refuses a repo which isn't a git checkout of its own, has
uncommitted changes, or has commits which are on no remote, unless you pass
`--force`; if `config.toml` named it as the default, that setting goes too.

If the top-level directory is itself a git checkout, it sees each repo under
`repos.d/` as untracked, which keeps it dirty and stops `kick config sync`, so
add `/repos.d/` to its `.gitignore`; kick points this out when it adds a repo.

If your global configuration directory (`~/.config/kick` on Linux) is a git
checkout—for example, to share it between machines—each `kick config` command
commits only the file it changed, with a message naming the command (such as
`kick config add ~/src/beta`).

`kick config sync` keeps the checkout in sync with its upstream branch. It
fast-forwards if you are behind, pushes if you are ahead, and rebases before
pushing if both sides have new commits (aborting the rebase on conflict):

```sh
kick config sync
```

With repos under `repos.d/`, `kick config sync` synchronizes the top-level
directory (if it is a git checkout) along with each repo that is its own
checkout. Pass `--id <name>` to synchronize just one.

On a new machine, `kick init` clones a configuration repository into place:

```sh
kick init https://github.com/example/kick-config
```

```text
Cloned https://github.com/example/kick-config into ~/.config/kick
Run `kick config sync` to bring it up to date with its upstream later
```

The directory must be missing or empty. If it already holds something, `kick
init` refuses, unless you pass `--force`, which moves the existing directory
aside to `~/.config/kick.bak-<timestamp>` before cloning; nothing is deleted.
kick warns if the repository has no `Kick.toml` at its root, but keeps the
clone.

`kick init --id <name> <url>` clones a repository into `repos.d/<name>/`
instead, next to whatever the directory already holds, the same as `kick config
repos add <name> <url>`; with `--force` an existing repo of that name is moved
aside to a hidden `repos.d/.<name>.bak-<timestamp>`, which kick doesn't load.

When you run kick *outside* any project (with no `Kick.toml` or git checkout in
the current directory or its parents), it acts on these global repos. Inside a
project, it acts on the project's own repos unless you pass `--all` to target
the global ones.

## Splitting public and private configuration

Say you keep `~/.config/kick` in a public repository, and want somewhere for
the projects and settings you can't publish. Put each in a configuration repo
of its own under `repos.d/`. Top-level settings in a `repos.d/<name>/Kick.toml`
only apply to the repositories listed in that configuration repo, or found by
its [`discover`](#discover-a-whole-directory), so you can for example enable
`crates-io` and `docs-rs` badges in `public` without them applying to
repositories in `private`. If a repository is listed in more than
one configuration repo, the one with the higher
[priority](reference/config.md#global-configuration) wins:

```sh
kick config repos add public https://github.com/example/kick-public
kick config repos add private               # new, with an empty Kick.toml
```

```toml
# ~/.config/kick/repos.d/private/Kick.toml
kick = "1.0"
priority = 10
authors = ["Jane Doe <jane@private.example.com>"]
```

Pick where `kick config add` writes by default, and name the other with `--id`
when a project belongs there:

```sh
kick config repos default public
kick config add ~/src/alpha                 # into repos.d/public
kick config --id private add ~/work/secret  # into repos.d/private
kick config repos ls
```

Give the private repo a remote of its own (`git remote add origin <url>` in
`repos.d/private/`), and `kick config sync` keeps both up to date. On another
machine, `kick init --id public <url>` and `kick init --id private <url>` bring
them back, and `kick config repos default public` restores the default, since
`config.toml` is machine-local and isn't in either repository.

### Migrating a single checkout

If `~/.config/kick` is itself the checkout of your configuration, `kick config
migrate` moves it into `repos.d/<name>/` (`repos.d/default/` without a name),
so it sits next to the others. Try it with `--dry-run` first, which prints
every move and changes nothing:

```sh
kick config migrate public --dry-run
kick config migrate public
```

```text
Moving ~/.config/kick/.git to ~/.config/kick/repos.d/public/.git
Moving ~/.config/kick/.gitignore to ~/.config/kick/repos.d/public/.gitignore
Moving ~/.config/kick/Kick.toml to ~/.config/kick/repos.d/public/Kick.toml
Moving ~/.config/kick/user.d to ~/.config/kick/repos.d/public/user.d
Keeping ~/.config/kick/.github-token as machine-local
Keeping ~/.config/kick/sets as machine-local
Moved the configuration checkout to ~/.config/kick/repos.d/public
Set `default = "public"` in ~/.config/kick/config.toml
```

Everything at the top level moves, including `.git`, so your history, remote,
and any uncommitted or untracked files come along. Machine-local state stays
behind: `.github-token`, `sets/`, `changes.gz`, `executions/`, `config.toml`,
and `repos.d/` itself. kick warns if the checkout tracks any of those, since
the moved checkout will see them as deleted.

Unless `config.toml` already sets another default repo, `migrate` sets
`default = "<name>"` so `kick config add` continues writing to the same
configuration.

The files are first moved into a hidden `repos.d/.migrate-<name>/` directory
(which kick ignores) and renamed into place once everything succeeds; if any
move fails, earlier moves are rolled back. `migrate` refuses to run if there is
no top-level `Kick.toml`, if `repos.d/<name>/` already exists, or if the top
level is not a standalone git checkout (use `--force` to override the last
check).

Afterwards the top level is no longer a checkout, so the `/repos.d/` entry its
`.gitignore` needed is unnecessary; kick points it out, and you can remove it
from the moved `.gitignore` and commit that. kick versions before support for
`repos.d/` don't load it, so upgrade kick on every machine sharing the
configuration before migrating.

## Clone what's missing

On a new machine, `kick sync --init` clones every declared repo which doesn't
exist yet, from its `url`, and checks out its `branch`. Repos you only
[discover](#discover-a-whole-directory) aren't declared, so they are not cloned:

```sh
kick sync --init
```

A repo can also be declared for a directory which already holds files without
being a git repository. Cloning into it replaces every file which is also in the
repository, and git has no copy of the old one, so that has to be allowed.
Without it, kick lists the directories with some of what is in them and the
option to pass, and neither clones nor fetches anything:

```text
✗  error Refusing to overwrite files in 1 directory which is not a repository:   repos/alpha: `README.md`, `notes.txt`, `src`
Hint: pass `--allow-dangerous overwrite-1-directories` to go ahead
```

```sh
kick sync --init --allow-dangerous overwrite-1-directories
```

The phrase has to match exactly. Missing and empty directories don't count, nor
do those which already are repositories. `kick execution continue`, which
repeats the repos a sync failed for, asks in the same way and takes the same
option, even if the first run was allowed to overwrite files.

Run without `--init`, `kick sync` fetches each repository's `branch` and
fast-forwards to it, refusing repositories with uncommitted changes. Both need a
`branch` to be configured, which is why the example above sets `branch = "main"`
for every repo. A repo with a different branch overrides it in its own
`[repo."<path>"]` section.

For each repository it says what came out of it, such as `updated by 3 commits`,
`up to date` or `left alone since it is 1 commit ahead`.

Syncing a repository fails if fetching from its remote does. When `--init` fails,
it removes the `.git` it created, so running it again starts over. It doesn't
remove any files, including ones written by a checkout which failed partway.

If a repository has another branch or a detached `HEAD` checked out, only its
local `branch` is fast-forwarded (or created, if it is missing). What is checked
out stays as it is. Syncing that repository fails if `branch` has diverged from
the remote, or needs updating while it is checked out in another worktree.

## Run a command over every repo

From the root, every kick command runs over every repo. `kick check` reports
each file by its path from the root:

```text
warning: missing README
  --> repos/alpha/README.md
...
warning: missing README
  --> repos/beta/README.md
...
```

All of the changes it proposes are staged together, and `kick changes --save`
applies them across every repository at once.

Your own commands run the same way with `kick run`:

```sh
kick run -V git status --short
```

```text
...
✓   0.0s repos/alpha git status --short 1/2 · exit code 0
$ (cd repos/alpha && GIT_PAGER=cat PAGER=cat git status --short)
✓   0.0s repos/beta  git status --short 2/2 · exit code 0
$ (cd repos/beta && GIT_PAGER=cat PAGER=cat git status --short)
?? notes.txt
✓   0.0s kick git status --short · 2 ok
```

The command runs in up to 8 repos at once, or as many as given with `-j` or
`KICK_PARALLELISM`. While repos are running they appear
in the live progress view. What a command prints is only shown if it fails, so
pass `--verbose` (`-V`) when the output is what you are after, as above. Each
repo's command and output are printed together once it is done, so output from
parallel repos never interleaves. All of this is written to stderr, so use
`2>&1` to pipe it to `less` or `grep`. With `--interactive` a command writes
straight to your terminal, on the streams it chooses, and secrets in what it
prints aren't replaced with `***` as they otherwise are.

Commands run with stdin closed, so a tool that prompts for input gets end of
input instead of stalling the run, and with `PAGER` and `GIT_PAGER` set to
`cat`, so `git log` prints straight through instead of opening a pager per repo.
Pass `--interactive` when you do want to answer prompts.

### Continue where a run stopped

If the command fails for some of the repos, or is interrupted, continue with
the ones which are left:

```sh
kick execution show
kick execution continue
```

`show` tells how each repo went, and `continue` runs the same command again for
those which failed or weren't reached. Each repo is recorded as soon as it is
done, so this works even if kick was killed. It runs in the git worktree the
command was started in, and refuses to if that is gone.

What is recorded includes the values of variables passed with `-E`, since they
are needed to continue. It is kept for up to 14 days, in files only you can
read. To keep a secret out of them, pass only the name of a variable which is
already set, as in `-E TOKEN`, and set it again when you continue.

## Follow what kick is doing

Commands which take a while show what each repo is on as they run, with the
whole at the bottom. `kick upgrade` looks like this halfway through:

```text
✗   1.1s repos/beta  cargo upgrade · exit code 101
error: the crate `serde-jsn` could not be found in registry index.
✗   1.1s repos/beta  upgrade 1/3 · failed
▸   1.2s repos/alpha cargo upgrade · checking alpha's dependencies
▸   1.2s repos/gamma cargo upgrade · checking gamma's dependencies
⠴   1.2s kick upgrade ━━━━━━────────────── 1/3 · 1 failed
```

Every line starts with what came of it and how long it took, followed by the
repo, unless there is only one:

* `▸` is running. What it is on right now comes after the `·`, along with how
  far it has come if that is known, such as `3/12`. These lines are gone once
  kick is done.
* `✓` is done, followed by what came out of it if there is something to tell. A
  step which takes no time and has nothing to tell leaves no line.
* `✗` failed. What the command printed is shown below it.
* `○` was skipped, followed by why.
* `■` was cancelled, such as by Ctrl-C.
* `!` is a warning.

A step can have parts, which are named after it, as in `building › trug`.

When there are several repos, a step which went well has no line of its own in
the live view, only the repo's line does. It has one without a terminal, and with
`--verbose`. This is how everything built with
[fanfare](https://udoprog.github.io/fanfare/#/manual/) looks, see [reading the
output](https://udoprog.github.io/fanfare/#/manual/look).

### See the commands

kick runs other programs to do its work, such as `cargo` and `git`. Pass
`--verbose` (`-V`) to print each of them, with what it printed and how it ended,
as the step which ran it is over:

```sh
kick upgrade -V
```

```text
✓   1.6s repos/alpha cargo upgrade · 1 file changed
$ (cd repos/alpha && cargo upgrade)
    Updating 'https://github.com/rust-lang/crates.io-index' index
ended with exit code 0
✓   1.6s repos/alpha upgrade 1/2
```

What comes after the `$` is the command as it was run, quoted so that you can
paste it into a shell to run it again. It includes the directory if that isn't
the one you are in, and any environment variables kick sets. Secrets are
replaced in it, so a command which takes one can't be pasted as it is.

Small things kick looks up for itself, such as `git rev-parse` or `rustc
--version`, are left out. Pass `-VV` to see those too.

`--verbose` also prints which configuration files are loaded.

### Logs

To look into a problem, `--debug` adds kick's debug logs and `--trace` its trace
logs, and both show what programs print even if they succeed. Add `--verbose` for
the commands themselves. Give the flags after the command, as in `kick upgrade
--debug`. `RUST_LOG` picks what is logged in finer detail, such as
`RUST_LOG=kick=trace`. See fanfare's [logs](https://udoprog.github.io/fanfare/#/manual/logs).

### Without a terminal

What kick does is shown on stderr. Results, such as the findings and diffs of
`kick check` or what `kick deps` lists, go to stdout.

When stderr is not a terminal, as on CI or when it is redirected, kick draws
nothing that is running. Only the lines which are left behind are printed, in
order. The same goes if `TERM` is `dumb`. To get that on a terminal, pass
`--no-tui`, or set `KICK_NO_TUI=1` or `KICK_PLAIN=1`:

```sh
kick upgrade --no-tui
```

Any value of either variable other than an empty one, `0` or `false` counts.
`--no-tui` leaves the colors as they are. `KICK_PLAIN` and `KICK_COLOR`, below,
are kick's names for variables which every fanfare application has, see its
[settings](https://udoprog.github.io/fanfare/#/manual/settings).

### Stop a run

The first Ctrl-C asks kick to stop: it starts on no more repos, and `kick
publish` publishes no more crates. A command which is running gets the Ctrl-C
from your terminal too, and kick waits for one which carries on. A second Ctrl-C
ends kick right away. At a prompt which reads what you type, such as the token of
`kick login` or the profile of `kick deploy`, it takes two. [`--set
bad`](sets.md#retry-what-failed) picks the repos which failed or were never
reached.

### Colors

kick colors what it writes to a terminal, and decides this for stdout and stderr
separately. The lines left behind, reports such as those of `kick check`, and
`--help` and usage errors all go by it. The first of these which applies changes
that:

1. `KICK_COLOR` set to `always`, `1`, `true` or `yes` turns colors on, and
   `never`, `0`, `false` or `no` turns them off. `auto` colors terminals only,
   and nothing if `TERM` is `dumb`, whatever the variables below say. Case does
   not matter, and any other value is ignored.
2. `NO_COLOR` set to anything but an empty value turns colors off.
3. `CLICOLOR_FORCE` or `FORCE_COLOR`, set to anything but an empty value, `0` or
   `false`, turns colors on.
4. `TERM` set to `dumb` turns colors off.

For example, to keep the colors of the lines left behind on the way to a pager:

```sh
KICK_COLOR=always kick upgrade 2>&1 | less -R
```

## Pick the repos to run over

Inside one of the repos, kick runs only over that repo. Elsewhere it runs over
all of them. To narrow the selection:

* `-p`/`--path` selects by directory. A path to an existing directory, such as
  `-p .` or `-p ~/projects/repos/alpha/src`, selects the repo containing it.
  Anything else is matched against repo paths relative to the root, using the
  wildcards `*`, `?` and `[..]`: `-p repos/alpha` or `-p 'repos/*'`.
* `-n`/`--repo-name` selects by name, such as `-n alpha`. A repo's name is its
  [`alias`](reference/config/toplevel.md#alias) if set, otherwise its
  [`name`](reference/config/toplevel.md#name), otherwise its directory name. A
  name matching zero repos or more than one is an error.
* `--all` runs over every repo even when invoked inside one. Inside a project,
  it selects the repos in your global configuration, declared or discovered, if
  there are any.

`-p` and `-n` can be repeated and combined, selecting every repo either one
matches:

```sh
kick run -V -p repos/alpha -n beta git log --oneline -1
```

The options are the same for every kick command, so `kick check -n alpha` or
`kick inspect -p 'repos/*'` work just the same. `kick inspect` lists every
repo with whether the selection includes it and why, which is the quickest way
to check a selection before running something over it.

## Check on CI everywhere

With a GitHub token [set up](installing.md#check-that-it-works), `kick gh
status` looks up the latest run of every workflow in every repo: each file in the
repo's `.github/workflows`, plus any workflow configured in `Kick.toml`. It prints a
line for each repo, followed by the jobs which failed:

```text
repos/alpha: ok (1 workflows)
repos/beta: ok (2 workflows, 1 without runs)
```

`--verbose` shows each run, and `--jobs` its jobs too:

```sh
kick gh status --verbose
```

```text
repos/alpha: https://github.com/example/alpha
  Workflow `ci` (success):
    git: *2ab2ad7 (main)
    time: 2025-11-28
repos/beta: https://github.com/example/beta
  Workflow `ci` (success):
    git: *4062549 (main)
    time: 2025-11-29
  Workflow `release` (no runs)
```

An asterisk marks a run of the commit you have checked out, and a workflow which has
never run is listed as `no runs`. The list goes to stdout,
without colors, and the command fails if a latest run did, or if it timed out.
One which was cancelled or waits for approval is shown as such without failing
the command.

When one fails, `kick gh logs` prints the logs of the failed jobs of the latest
run. Only the last 100 lines of each are shown: `--tail <N>` shows the last
`<N>` lines instead, and `--full` shows whole logs.

## Next

Remember groups of repos and retry the ones that failed: [Repo sets](sets.md).
