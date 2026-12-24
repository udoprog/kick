# Packaging

**What you'll do:** describe what goes into a package of your project once, and
build `.tar.gz`, `.zip`, `.rpm`, `.deb`, `.msi`, and `.msix` packages from it.

kick builds every package format directly, with no external packaging tools
(`rpmbuild`, `dpkg-deb`, `tar`, or WiX) required.

## Describe the package

Packages are described by the [`[package]`](reference/config/package.md)
section of `Kick.toml`. Take a binary crate named `tool` which ships a desktop
file:

```toml
[package]
binaries = true

[[package.files]]
source = "desktop/tool.desktop"
dest = "usr/share/applications/"
```

* `binaries = true` includes the binaries of your crates, as built into
  `target/release`. Leave one out with `binaries = { exclude = ["web"] }`.
* Each `[[package.files]]` entry copies files into the package. `source` may be
  a [pattern](reference/config/package.md#patterns) such as `"assets/*"`, and
  `dest` is where they go: a directory if it ends with a `/`, otherwise the path
  of the file. Set Unix file permissions with `mode` (such as `mode = "0755"`),
  or omit it to preserve the source file's permissions.

kick packages what is already built, so build first:

```sh
cargo build --release
```

## Build archives

```sh
kick gzip --output dist
kick zip --output dist
```

```text
✓   0.0s collecting files · 2 files
✓   0.2s compressing
✓   0.2s kick compress tar.gz . · ./dist/tool-0.1.0-x86_64-linux.tar.gz, 1.2 MB
```

The last line says where the package is and how large it is. Every packaging
command lists the files it includes with `--verbose`.

A relative `--output` is relative to each repo, not to the directory you run kick
from. An absolute one is used as given, so all selected repos write to the same
directory. This applies to every packaging command.

The archive is named `{project}-{release}-{arch}-{os}`. The release defaults to
the crate's version unless you pass `--version` or set `KICK_VERSION`, which
accept any [wobbly version](reference/wobbly-versions.md) (such as `--version
%date` for a dated nightly build). `--arch` and `--os` override the platform in
the filename, and `--name` replaces the filename template altogether, using
single braces for variables:

```sh
kick gzip --output dist --version 1.0.0 --name "{project}-{release}-{os}"
```

That writes `dist/tool-1.0.0-linux.tar.gz`. See
[archive names](reference/config/templates.md#archive-names) for everything the
template can do.

## Build Linux packages

```sh
kick rpm --output dist --version 1.0.0
kick deb --output dist --version 1.0.0
```

These write `dist/tool-1.0.0-x86_64.rpm` and `dist/tool-1.0.0-amd64.deb`, with
the same binaries and files as the archives. The package
metadata, such as its license and description, comes from `Cargo.toml`.

Files installed under `/etc` are configuration files, so an upgrade keeps those
which were edited.

Debian doesn't allow uppercase letters or `_` in the name of a package, so the
crate `My_Tool` is installed as `my-tool`. The maintainer is the first of the
`authors` in `Cargo.toml` of the form `Name <email>`.

Packages often depend on system packages. Declare them per format, with a
[version requirement](reference/config/package.md#version-requirement) such as
`">= 4.1.1"` or `"*"` for any version:

```toml
[package.rpm.requires]
"tesseract-langpack-jpn" = ">= 4.1.1"

[package.deb.depends]
"tesseract-ocr-jpn" = ">= 4.1.1"
```

`kick rpm --v4` builds an RPM v4 package, for older systems.

## Build Windows installers

```sh
kick msi --output dist --version 1.0.0
kick msix --output dist --version 1.0.0
```

These build `.msi` and `.msix` packages directly from your `[package]`
configuration and `Cargo.toml` metadata, writing files such as
`dist/tool-1.0.0-windows-x86_64.msi` and `dist/tool-1.0.0-windows-x86_64.msix`.
Binaries are placed under `bin/`, and any `[[package.files]]` entries are added
at their configured destinations.

Build an `.msix` on Windows: its binaries have to end in `.exe`, and anything else
is an error.

An `.msi` is installed for all users, which needs an administrator. It replaces a
lower version of the package, and refuses to replace a higher one. Packages are
the same if the crates have the same name. One built by kick 0.6.0 or earlier is
not replaced, so uninstall it first.

Windows only takes numeric versions, so a pre-release is told apart by its number,
which has to be below 999. `1.0.0-rc.1` and `1.0.0-rc.2` are different versions,
while `1.0.0-alpha` and `1.0.0-beta` are the same one, and
`1.0.0-nightly.20261222` is an error. The major and minor version can be at most
255, and the patch version at most 64.

For `.msix`, pass `--publisher "CN=Your Name"` to set the package publisher
identity. This is a distinguished name, with attributes separated by a comma and
a space, such as `CN=Your Name, C=SE`. When omitted, kick defaults to `CN=<name>` with Microsoft's
unsigned-package OID so the package can be installed locally with
`Add-AppxPackage -AllowUnsigned`. Pass `--unsigned` to include that OID even
when `--publisher` is set.

## Packaging in CI

Packages are usually built by a release workflow, one platform per job, and
uploaded to a GitHub release with `kick gh release --upload "dist/*"`.
[Running GitHub workflows locally](workflows.md#using-kick-in-github-actions)
walks through kick's own.

## Next

Put your project on a machine: [Installing and deploying](deploying.md).
