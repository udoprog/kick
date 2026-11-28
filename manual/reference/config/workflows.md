### `workflows.<id>`

Defines configuration for a workflow defined in the `.github/workflows/<id>.yml`
file, which the [`ci` module](./toplevel.md#ci-module) of `kick check` uses:

* `template` a [handlebars template](./templates.md#handlebars) the workflow is
  written from when the file is missing.
* `name` the `name` the workflow is expected to have, which is reported if it
  differs.
* `branch` the branch the workflow runs on when pushed to, as
  `on.push.branches`.
* `features` a list of features to add to the workflow. The only one is
  `schedule-random-weekly`, which adds a weekly `schedule` at a random time
  picked per repo.
* `disable` set to `true` to leave the workflow alone.

<br>

#### Examples

```toml
[workflows.ci]
template = "data/ci.yml"
name = "CI"
branch = "main"
features = [
    "schedule-random-weekly"
]
```
