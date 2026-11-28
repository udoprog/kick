# Packaging

**What you'll do:** describe what goes into a package of your project once, and
build `.tar.gz`, `.zip`, `.rpm`, `.deb` and `.msi` packages from it.

kick builds packages itself, so you don't need `rpmbuild`, `dpkg-deb` or an
archiver for any of them. Only `.msi` packages need an external tool, WiX.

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
  a wildcard such as `"assets/*"`, and `dest` is where they go. Set `mode`, such
  as `mode = "0755"`, to change a file's mode, which is otherwise kept as it is.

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
INFO kick::packaging: Adding binary `tool`: ./target/release/tool
INFO kick::packaging: Adding regular file ./desktop/tool.desktop to usr/share/applications/tool.desktop
INFO kick::cli::output: Writing ./dist/tool-0.1.0-x86_64-linux.tar.gz
```

The archive is named `{project}-{release}-{arch}-{os}`. The release is the
crate's version unless you give one with `--version` or `KICK_VERSION`, which
take any [wobbly version](reference/wobbly-versions.md), such as `--version
%date` for a dated nightly. `--arch` and `--os` override the platform in the
name, and `--name` changes the name altogether. It's a template whose variables
use single braces:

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

`kick msi` builds an `.msi` installer with [WiX](https://wixtoolset.org/), from
a single `wix/<name>.wsx` file in the repo. kick defines variables your `.wsx`
should use, so one file works for every version and platform:

* `Root`: the root directory of the project. Use it for every file you refer
  to.
* `Version`: the version of the package, in the format MSI expects.
* `Platform`: `x86` or `x64`, for the `Platform` attribute of the `Package`
  element.
* `Win64`: for elements with a `Win64` attribute.
* `ProgramFilesFolder`: the program files folder of the platform.
* `BinaryName`: the name of the main binary.
* `BinaryPath`: the path to the main binary, without the `Root` prefix.

For a complete example, see the
[`wix` directory of the `jpv` project](https://github.com/udoprog/jpv/tree/main/wix).

## Packaging in CI

Packages are usually built by a release workflow, one platform per job, and
uploaded to a GitHub release with `kick gh release --upload "dist/*"`.
[Running GitHub workflows locally](workflows.md#using-kick-in-github-actions)
walks through kick's own.

## Next

Put your project on a machine: [Installing and deploying](deploying.md).
