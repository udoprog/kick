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
one by its path relative to the directory and its url:

```toml
# ~/projects/Kick.toml
branch = "main"

[repo."repos/alpha"]
url = "https://github.com/example/alpha"

[repo."repos/beta"]
url = "https://github.com/example/beta"
```

Since this `Kick.toml` is the outermost one, `~/projects` is the root for any
command run inside of it, and the settings in it apply to every repo. The
directory itself can be a git repository too, which is a good way to keep the
list and shared configuration, such as templates, under version control. For a
complete example, see the owner's
[`projects` repository](https://github.com/udoprog/projects).

Git submodules are not repos to kick: a repository only becomes one by being
declared. A root without any declared repos is a single repository, which is
what you used in the earlier chapters.

### In your global configuration

If you'd rather keep your checkouts wherever they are, register them in your
[global configuration](configuration.md#your-own-defaults-the-global-configuration)
instead. `kick config add` does it for you from inside a checkout, taking the
url from its `origin` remote:

```sh
cd ~/src/alpha
kick config add
```

```text
Registered /home/me/src/alpha (https://github.com/example/alpha) in /home/me/.config/kick/Kick.toml
```

It writes an entry like this, keeping any formatting and comments already in the
file:

```toml
[repo."~/src/alpha"]
url = "https://github.com/example/alpha"
```

The rest of the family manages the list:

```sh
kick config list
kick config add ~/src/beta --url https://github.com/example/beta
kick config move ~/src/beta ~/work/beta            # after moving the checkout yourself
kick config transfer public private ~/src/beta     # move its config to another config repo
kick config edit ~/src/beta                        # edit its settings in $VISUAL or $EDITOR
kick config remove ~/src/beta
```

If you split your global configuration over several repositories under
`repos.d/<name>/` next to the global `Kick.toml`, `--id <name>` picks the one a
command acts on, and `--id .` picks the top-level configuration (the global
`Kick.toml` and its `user.d/`):

```sh
kick config --id work add ~/src/gamma --url https://github.com/example/gamma
kick config --id work list
```

Without `--id`, `list` shows the projects of every location, naming the repo
each comes from, and `remove`, `move` and `edit` find the file declaring the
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
kick config repos list                  # every location, its path, priority, remote and the default
kick config repos add work              # a new repos.d/work/ with an empty Kick.toml, made a git repository
kick config repos add shared https://github.com/example/kick-shared   # or clone one
kick config repos default work          # write `default = "work"` to config.toml
kick config repos default               # show the default and how it was picked
kick config repos default --clear       # remove it from config.toml again
kick config root ~/repo                 # set `root = "~/repo"` in config.toml for relative repo keys
kick config repos remove work
```

`add` refuses a name which already exists. `remove` deletes the repo's
directory, so it refuses a repo which isn't a git checkout of its own, has
uncommitted changes, or has commits which are on no remote, unless you pass
`--force`; if `config.toml` named it as the default, that setting goes too.

If the top-level directory is itself a git checkout, it sees each repo under
`repos.d/` as untracked, which keeps it dirty and stops `kick config sync`, so
add `/repos.d/` to its `.gitignore`; kick points this out when it adds a repo.

If your global configuration directory (`~/.config/kick` on Linux) is a git
checkout, say to share it between machines, each of these commits the file it
changed, with a message naming the command such as `kick config add
~/src/beta`. Only that file is committed. `kick config sync` then brings the
checkout up to date with its upstream branch: it fast-forwards if you are
behind, pushes if you are ahead, and if both have new commits it rebases yours
onto the upstream before pushing, aborting the rebase if it conflicts:

```sh
kick config sync
```

With repos under `repos.d/`, `kick config sync` synchronizes the top-level
directory if it is a git checkout and each repo which is a checkout of its own;
`--id <name>` synchronizes just one.

On a new machine, `kick init` sets the directory up from such a repository by
cloning it into place:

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

When you run kick *outside* of any project, that is with no `Kick.toml` or git
checkout in the current directory or its parents, it acts on these global
repos. Inside of a project it acts on the project's own repos, unless you ask
for the global ones with `--all`.

## Splitting public and private configuration

Say you keep `~/.config/kick` in a public repository, and want somewhere for
the projects and settings you can't publish. Put each in a configuration repo
of its own under `repos.d/`. Top-level settings in a `repos.d/<name>/Kick.toml`
only apply to the repositories listed in that configuration repo, so you can
for example enable `crates-io` and `docs-rs` badges in `public` without them
applying to repositories in `private`. If a repository is listed in more than
one configuration repo, the one with the higher
[priority](reference/config.md#global-configuration) wins:

```sh
kick config repos add public https://github.com/example/kick-public
kick config repos add private               # new, with an empty Kick.toml
```

```toml
# ~/.config/kick/repos.d/private/Kick.toml
priority = 10
authors = ["Jane Doe <jane@private.example.com>"]
```

Pick where `kick config add` writes by default, and name the other with `--id`
when a project belongs there:

```sh
kick config repos default public
kick config add ~/src/alpha                 # into repos.d/public
kick config --id private add ~/work/secret  # into repos.d/private
kick config repos list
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

Everything at the top level moves, `.git` included, so the history, the
remote and any uncommitted or untracked files come along. What kick keeps
there as machine-local state stays: `.github-token`, `sets/`, `changes.gz`,
`executions/`, `config.toml` and `repos.d/` itself. kick warns if the checkout
tracks one of them, since the moved checkout then sees it as deleted. Unless
`config.toml` already names another repo as the default, `default = "<name>"`
is set in it, so `kick config add` keeps writing to the same configuration.

The entries are moved into a hidden `repos.d/.migrate-<name>/` first, which
kick doesn't load, and that is renamed into place once all of them are there;
if a move fails, the ones already moved are moved back. `migrate` refuses if
there is no top-level `Kick.toml`, if `repos.d/<name>/` exists, or if the
top level isn't a git checkout of its own (or is a linked worktree), unless
you pass `--force` for the last.

Afterwards the top level is no longer a checkout, so the `/repos.d/` entry its
`.gitignore` needed is unnecessary; kick points it out, and you can remove it
from the moved `.gitignore` and commit that. kick versions before support for
`repos.d/` don't load it, so upgrade kick on every machine sharing the
configuration before migrating.

## Clone what's missing

On a new machine, `kick sync --init` clones every declared repo which doesn't
exist yet, from its `url`, and checks out its `branch`:

```sh
kick sync --init
```

Run without `--init`, `kick sync` fetches each repository's `branch` and
fast-forwards to it, refusing repositories with uncommitted changes. Both need a
`branch` to be configured, which is why the example above sets `branch = "main"`
for every repo. A repo with a different branch overrides it in its own
`[repo."<path>"]` section.

## Run a command over every repo

From the root, every kick command runs over every repo. `kick check` reports
each file by its path from the root:

```text
repos/alpha/README.md: Missing README
repos/beta/README.md: Missing README
...
```

All of the changes it proposes are staged together, and `kick changes --save`
applies them across every repository at once.

Your own commands run the same way with `kick run`:

```sh
kick run git status --short
```

```text
# In repos/alpha
git status --short
# In repos/beta
git status --short
?? notes.txt
```

Each repo is announced, then the command is run in it. Commands run with stdin
closed, so a tool that prompts for input gets end of input instead of stalling
the run, and with `PAGER` and `GIT_PAGER` set to `cat`, so `git log` prints
straight through instead of opening a pager per repo. Pass `--interactive` when
you do want to answer prompts.

## Pick the repos to run over

Inside of one of the repos, kick only runs over that one. Elsewhere it runs
over all of them. To narrow it down:

* `-p`/`--path` selects by directory. A path to an existing directory, such as
  `-p .` or `-p ~/projects/repos/alpha/src`, selects the repo containing it.
  Anything else is matched against the repo paths from the root, with `*`
  wildcards: `-p repos/alpha` or `-p 'repos/*'`.
* `-n`/`--repo-name` selects by name, such as `-n alpha`. A repo's name is its
  [`alias`](reference/config/toplevel.md#alias) if it has one, else its
  [`name`](reference/config/toplevel.md#name), else the last part of its
  directory. A name which matches no repo, or more than one, is an error.
* `--all` runs over every repo even from inside of one. Inside of a project
  this means the repos in your global configuration, if it declares any.

`-p` and `-n` can be repeated and combined, selecting every repo either one
matches:

```sh
kick run -p repos/alpha -n beta git log --oneline -1
```

The options are the same for every kick command, so `kick check -n alpha` or
`kick inspect -p 'repos/*'` work just the same. `kick inspect` lists every
repo with whether the selection includes it and why, which is the quickest way
to check a selection before running something over it.

## Check on CI everywhere

With a GitHub token [set up](installing.md#check-that-it-works), `kick gh
status` shows the latest run of every workflow in every repo: each file in the
repo's `.github/workflows`, plus any workflow configured in `Kick.toml`:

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

A workflow which has never run is listed as `no runs`.

When one fails, `kick gh logs` prints the logs of the failed jobs of the latest
run. Only the last 100 lines of each are shown: `--tail <N>` shows the last
`<N>` lines instead, and `--full` shows whole logs.

## Next

Remember groups of repos and retry the ones that failed: [Repo sets](sets.md).
