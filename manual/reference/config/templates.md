Templates are rendered with [minijinja], so they follow jinja2 syntax with its
filters, tests, conditionals and loops:

* [badges], the [`wordmark`][wordmark] and [`documentation`][documentation] in
  `Kick.toml`, and the files used as a [`lib` or `readme`][lib-readme] template.
  These are expanded with the project's [variables].
* [Workflow templates](#workflows), where GitHub's own expressions are kept.
* [systemd unit templates][unit-templates] in `[deploy]`.
* The archive name given to [`kick zip --name` and `kick gzip
  --name`](#archive-names), where variables use single braces.

Output is never escaped, and a line with only a block on it, such as
`{% if body %}`, leaves nothing behind.

Referring to a variable which hasn't been defined is an error. A [package
variable](./variables.md#package-variables) which the `Cargo.toml` doesn't set is
defined, but empty. Use `{{name | default("")}}` for one which might be missing.

Besides the [filters in minijinja], the following are available:

* `dash_escape` replaces every `-` with `--`, which is how shields.io badges
  escape a dash in a label.
* `domain` gives the domain of a URL, such as `docs.rs` for
  `https://docs.rs/kick`. It is empty for anything which is not a URL with a
  domain.

```toml
src = "https://img.shields.io/badge/github-{{package.repo | dash_escape}}-8da0cb"
```

In a `Kick.toml` without a [version](../config.md#version), templates use
[handlebars](#converting-from-handlebars) instead.

<br>

## Conditions

The `if` of a [badge][badges] is an expression like the one in `{% if .. %}`,
without any delimiters:

```toml
if = "package.homepage and package.homepage != package.repository"
```

What is empty, `false` or `0` counts as false.

Use the `domain` filter to test where a URL points, such as to leave out
documentation which is hosted on docs.rs:

```toml
if = "package.documentation and package.documentation | domain != 'docs.rs'"
```

<br>

## Workflows

Both templates and GitHub workflows use `{{ .. }}`. In the `template` of a
[workflow](./workflows.md), `${{ .. }}` is kept as it is, and anything else is
expanded:

```yaml
name: {{ci_name}}

concurrency:
  group: ${{ github.workflow }}-${{ github.ref }}
```

<br>

## Converting from handlebars

Before `Kick.toml` had a [version](../config.md#version), every template but
those of systemd units and archive names used [handlebars]. These are converted
when they are loaded, and `kick config fix` writes what they are converted to:

| Handlebars | Version 1.0 |
|-|-|
| `{{{value}}}`, `{{literal value}}` | `{{value}}` |
| `{{dash_escape value}}` | `{{value \| dash_escape}}` |
| `{{#if a}}`, `{{else if b}}`, `{{else}}`, `{{/if}}` | `{% if a %}`, `{% elif b %}`, `{% else %}`, `{% endif %}` |
| `{{#unless a}}` | `{% if not a %}` |
| `{{#if (eq a b)}}` | `{% if a == b %}` |
| `{{#each badges}}`, `{{this.html}}`, `{{/each}}` | `{% for badge in badges %}`, `{{badge.html}}`, `{% endfor %}` |
| `{{@index}}`, `{{@first}}`, `{{@last}}` | `{{loop.index0}}`, `{{loop.first}}`, `{{loop.last}}` |
| `{{value~}}` | `{{value -}}` |
| `{{{{raw}}}}..{{{{/raw}}}}` | `{% raw %}..{% endraw %}` |

Some things are different from what handlebars did:

* Values are no longer escaped as html, so `{{package.description}}` is used
  exactly as it is written.
* `${{ .. }}` in a workflow template doesn't have to be raw. Handlebars replaced
  it with a lone `$`.
* Once a file has been updated, a variable which isn't defined is an error
  rather than empty.

* Looping over a map gives its keys rather than its values, use
  `{% for key, value in map | items %}` for both.

Partials, `@key`, custom helpers, and variables whose names contain a `-` can't
be converted, and have to be changed by hand.

<br>

## Archive names

The `--name` option to `kick zip` and `kick gzip` is a [minijinja] template
whose variables use single braces instead of double ones, keeping the default
`{project}-{release}-{arch}-{os}` compact and easy to read. The following
variables are available:

* `project` the name of the primary package.
* `release` the release version, see `--version` and related options.
* `arch` the architecture, set with `--arch` or defaulting to the one `kick` was
  built for.
* `os` the operating system, set with `--os` or defaulting to the one `kick` was
  built for.

Everything else is jinja: `{os | upper}` applies a filter, blocks are written
`{% ... %}` and comments `{# ... #}`. Since `{` opens a variable, write `{{` to
get a literal `{`. A lone `}` is literal as is. Referring to an undefined
variable, or leaving one unclosed, is an error.

<br>

#### Examples

```sh
kick zip --name "{project}-{release}-{os}"
kick gzip --name "{project}{% if os == 'linux' %}-gnu{% endif %}-{arch}"
```

[badges]: ./badges.md
[documentation]: ./toplevel.md#documentation
[handlebars]: https://handlebarsjs.com/guide/
[lib-readme]: ./toplevel.md#lib-and-readme
[filters in minijinja]: https://docs.rs/minijinja/latest/minijinja/filters/index.html
[minijinja]: https://docs.rs/minijinja
[unit-templates]: ./deploy.md#templates
[variables]: ./variables.md
[wordmark]: ./toplevel.md#wordmark
