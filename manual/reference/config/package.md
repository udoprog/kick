Packaging configuration.

<br>

### General

The following sections describe general types used in several places.

<br>

#### `[package]` section

The package section defines configuration that applies to the entire package.

###### Automatically detect binaries

To automatically detect and include binaries from your Rust project:

```toml
[package]
binaries = true
```

This pulls any binaries associated with your crates that are present in
`target/release`. The target directory is the one cargo reports, so
[`cargo_toml`](toplevel.md#cargo_toml), a workspace, `CARGO_TARGET_DIR` and the
`build.target-dir` setting are all taken into account.

For example, if you have a crate named `foo`, kick looks for
`target/release/foo` (or `foo.exe` on Windows).

Binaries can be excluded with a table configuration in `binaries`:

```toml
[package]
binaries = { exclude = ["web"] }
```

Supported options are:
* `enabled` enables automatic binary detection.
* `exclude` sets a list of binary names to exclude.

#### Version Requirement

A version requirement is either `*` (meaning *any version*), or a string with
the format `<operator> <version>`, where `<operator>` is one of the following:

* `<` requires a version lower than the specified version.
* `<=` requires a version lower than or equal to the specified version.
* `=` requires a version equal to the specified version.
* `>=` requires a version greater than or equal to the specified version.
* `>` requires a version greater than the specified version.

The `<version>` field is passed to the package as written; its exact meaning
depends on the package system in use. For example `5.0`, `1:2.3-4` and `2.0~rc1`
are all accepted. It is separated from the operator by a single space, and may
not be empty or contain whitespace, `,`, `|`, `(` or `)`.

<br>

### `[[package.files]]`

Array which defines the files to copy.

An entry in the array supports the following fields:
* `source` which is the source paths being copied. This can also be a
  [pattern](#patterns), which has to match at least one file.
* `dest` which is the destination path where the file is being copied. If this
  ends with a `/` it is the directory the file is placed in. If the source has
  a wildcard, this will always be the directory where the files are placed.
* `mode` which is the file mode being applied, by default this uses the existing
  file mode.

In `.deb` and `.rpm` packages, files installed under `/etc` are marked as
configuration, so that an upgrade keeps those which were edited.

Two files can't have the same path in the package, such as when a wildcard
matches a file which has an entry of its own, or when `dest` is the path of a
binary. Neither can the path of a file be a directory which another file is in,
such as `share/a` and `share/a/b`. Packaging fails with an error which names both
of them. In `.msi` and `.msix` packages, paths which only differ in case are the
same.

<br>

#### Examples

```toml
[[package.files]]
source = "desktop/se.tedro.JapaneseDictionary.desktop"
dest = "usr/share/applications/"

[[package.files]]
source = "gnome/jpv@tedro.se/*"
dest = "usr/share/gnome-shell/extensions/jpv@tedro.se/"
mode = "0775"
```

<br>

#### Patterns

Files are matched with the same wildcards as Cargo has in the `members` of a
workspace:

* `*` matches any number of characters in a name, including none.
* `**` as a name of its own, such as in `src/**/*.rs`, matches any number of
  directories.
* `?` matches a single character.
* `[..]` matches a single character out of those in the brackets, which can have
  ranges such as `[a-z0-9]`. `[!..]` matches one which is not among them.

A name which has one of these characters in it is written with the character in
brackets, so `pages/[[]id].js` is the file `pages/[id].js`. A `[` without a `]`
to close it is an error.

<br>

### `[[package.rpm.requires]]`

Define an RPM dependency.

Each element has the following fields:
* `package` the name of the package being depended on.
* `version` the [version requirement](#version-requirement) of the specified
  package.

<br>

#### Examples

```toml
[package.rpm]
requires = [
    { package = "tesseract-langpack-jpn" }
]
```

A table-like structure is also supported:

```toml
[package.rpm.requires]
"tesseract-langpack-jpn" = "*"
```

### `[package.deb.depends]`

Define a Debian dependency.

Each element has the following fields:
* `package` the name of the package being depended on.
* `version` the [version requirement](#version-requirement) of the specified
  package.

<br>

#### Examples

```toml
[package.deb]
depends = [
    { package = "tesseract-ocr-jpn" }
]
```

A table-like structure is also supported:

```toml
[package.deb.depends]
"tesseract-ocr-jpn" = "*"
```

<br>

### Full Example

```toml
[[package.files]]
source = "desktop/se.tedro.JapaneseDictionary.desktop"
dest = "usr/share/applications/"

[[package.files]]
source = "desktop/se.tedro.JapaneseDictionary.png"
dest = "usr/share/icons/hicolor/256x256/apps/"

[[package.files]]
source = "desktop/se.tedro.JapaneseDictionary.service"
dest = "usr/share/dbus-1/services/"

[[package.files]]
source = "desktop/se.tedro.japanese-dictionary.plugins.gschema.xml"
dest = "usr/share/glib-2.0/schemas/"

[[package.files]]
source = "gnome/jpv@tedro.se/*"
dest = "usr/share/gnome-shell/extensions/jpv@tedro.se/"

[package.rpm]
requires = [
    { package = "tesseract-langpack-jpn" }
]

[package.deb]
depends = [
    { package = "tesseract-ocr-jpn" }
]
```
