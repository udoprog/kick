### `workflows.<id>`

Configures a workflow in `.github/workflows/<id>.yml` or `<id>.yaml`, used by the
[`ci` module](./toplevel.md#ci-module) of `kick check`:

* `template` a [template](./templates.md#workflows) the workflow is written from
  when the file is missing, as `<id>.yml`.
* `name` the `name` the workflow is expected to have, which is reported if it
  differs, and added if the workflow has none.
* `branch` the branch the workflow runs on when pushed to, as
  `on.push.branches`. An `on` which is an event or a list of them becomes a
  mapping to hold it.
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
