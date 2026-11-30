The `[[badge]]` array defines all possible badges which can be used by a repo.

The exact set of badges being used is defined in the [`badges`, `lib_badges`
and `readme_badges`][lib-readme-badges] repo settings.

The `src`, `href` and `height` options are [handlebars templates][templates],
expanded with the [`variables`](./variables.md) section. Use the `dash_escape`
helper to escape dashes in a shields.io label, as in the examples below.

[lib-readme-badges]: ./toplevel.md#badges-lib_badges-and-readme_badges
[templates]: ./templates.md#handlebars

## `[[badge]]`

Defines a list of *available* badges to use, with the following options:

* `id` the identifier of the badge, used in [`badges`, `lib_badges` and
  `readme_badges`][lib-readme-badges].
* `alt` the alt text of the badge.
* `src` the source image of the badge.
* `href` the link of the badge.
* `height` the height of the badge.
* `enabled` whether or not the badge should be enabled by default. This can be
  overrided in [`badges`, `lib_badges` and `readme_badges`][lib-readme-badges].

Badges can also be defined with the older `[[badges]]` spelling, which is still
accepted. Since `badges` is also the setting which selects badges, a file which
uses that setting has to define its badges with `[[badge]]`, and a file can't
define badges in both `[[badge]]` and `[[badges]]`.

[lib-readme-badges]: ./toplevel.md#badges-lib_badges-and-readme_badges

<br>

#### Examples

```toml
[[badge]]
alt = "github"
src = "https://img.shields.io/badge/github-{{dash_escape package.repo}}-{{colors.github}}?style=for-the-badge&logo=github"
href = "{{github}}/{{package.repo}}"
height = "{{badge_height}}"

[[badge]]
id = "crates.io"
alt = "crates.io"
src = "https://img.shields.io/crates/v/{{package.name}}.svg?style=for-the-badge&color={{colors.crates_io}}&logo=rust"
href = "https://crates.io/crates/{{package.name}}"
height = "{{badge_height}}"

[[badge]]
id = "docs.rs"
alt = "docs.rs"
src = "https://img.shields.io/badge/docs.rs-{{dash_escape package.name}}-{{colors.docs_rs}}?style=for-the-badge&logoColor=white&logo={{docs_rs_image}}"
href = "{{docs_rs}}/{{package.name}}"
height = "{{badge_height}}"

[[badge]]
id = "build"
alt = "build status"
src = "https://img.shields.io/github/actions/workflow/status/{{package.repo}}/ci.yml?branch=main&style=for-the-badge"
href = "{{github}}/{{package.repo}}/actions?query=branch%3Amain"
height = "{{badge_height}}"
enabled = false

[[badge]]
id = "discord"
alt = "chat on discord"
src = "https://img.shields.io/discord/558644981137670144.svg?logo=discord&style=flat-square"
href = "https://discord.gg/v5AeNkT"
height = "{{badge_height}}"
enabled = false
```

<br>
