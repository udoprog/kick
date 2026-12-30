use std::env::consts;
use std::path::Path;

use crate::error::{Context, Message, Result};
use clap::Parser;
use fanfare::Scope;
use kolli::deb;
use relative_path::RelativePath;
use terrarium::Filesystem;

use crate::cli::WithRepos;
use crate::config::PackageFile;
use crate::config::VersionConstraint;
use crate::config::VersionRequirement;
use crate::config::deb_depends;
use crate::ctxt::Ctxt;
use crate::model::Repo;
use crate::packaging::{self, Mode, Packager};
use crate::release::ReleaseOpts;

use super::output::OutputOpts;

/// The ABI which binaries are built for, where it makes a difference.
const ABI: &str = if cfg!(target_abi = "eabihf") {
    "eabihf"
} else if cfg!(target_abi = "eabi") {
    "eabi"
} else {
    ""
};

#[derive(Default, Debug, Parser)]
pub(crate) struct Opts {
    #[clap(flatten)]
    release: ReleaseOpts,
    #[clap(flatten)]
    output: OutputOpts,
}

pub(crate) fn entry<'repo>(
    with_repos: &mut WithRepos<'repo>,
    opts: &Opts,
    verbose: bool,
) -> Result<()> {
    with_repos.run(
        "build .deb",
        format_args!("deb: {opts:?}"),
        |scope, cx, repo| deb(scope, cx, repo, opts, verbose),
    )?;

    Ok(())
}

#[tracing::instrument(skip_all)]
fn deb(scope: &Scope, cx: &Ctxt<'_>, repo: &Repo, opts: &Opts, verbose: bool) -> Result<()> {
    let release = opts.release.version(cx, repo)?;
    let workspace = repo.workspace(cx)?;

    let package = workspace.primary_package()?.ensure_package()?;
    let name = package.name()?;
    let arch = architecture(consts::ARCH, ABI, cfg!(target_endian = "little"))?;

    let mut builder = deb::Builder::new(debian_name(name), arch);

    if let Some(description) = package.description(workspace) {
        builder.description(packaging::multi_line(description));
    }

    let mut authors = package.authors(workspace).into_iter().flatten();

    if let Some(maintainer) = authors.find_map(|author| maintainer(author.as_str()?)) {
        builder.maintainer(maintainer);
    }

    let debian_version = release.debian_version()?;
    builder.version(&debian_version);

    let mut packager = DebianPackager {
        fs: cx.fs,
        builder: &mut builder,
    };

    packaging::install_files(scope, &mut packager, cx, repo, verbose)?;

    for dep in cx.config.get_all(repo, deb_depends) {
        let builder = builder.insert_depends(&dep.package);

        match &dep.version {
            VersionRequirement::Any => {}
            VersionRequirement::Constraint(constraint, version) => {
                let relation = relation(*constraint);
                builder.version(format_args!("{relation} {version}"));
            }
        }
    }

    let output = opts.output.make_directory(cx, repo, "deb");
    output.write_package(
        scope,
        format_args!("{name}-{debian_version}-{arch}.deb"),
        |_, out| builder.write_to(out).context(Message::DebBuild),
    )
}

/// The Debian architecture of a Rust one, which are the ones packages can be
/// built for.
fn architecture(arch: &str, abi: &str, little_endian: bool) -> Result<deb::Architecture> {
    match (arch, abi) {
        ("x86_64", _) => Ok(deb::Architecture::Amd64),
        ("x86", _) => Ok(deb::Architecture::I386),
        ("aarch64", _) => Ok(deb::Architecture::Arm64),
        ("arm", "eabihf") => Ok(deb::Architecture::Armhf),
        ("arm", "eabi") => Ok(deb::Architecture::Armel),
        ("loongarch64", _) => Ok(deb::Architecture::Loong64),
        ("powerpc64", _) if little_endian => Ok(deb::Architecture::Ppc64el),
        ("powerpc64", _) => Ok(deb::Architecture::Ppc64),
        ("riscv64", _) => Ok(deb::Architecture::Riscv64),
        ("s390x", _) => Ok(deb::Architecture::S390x),
        _ => Err(Message::UnsupportedArch {
            arch: arch.to_owned(),
        }
        .into()),
    }
}

/// The name of a crate as Debian policy asks for it.
fn debian_name(name: &str) -> String {
    name.to_lowercase().replace('_', "-")
}

/// The author of a crate if it can be a maintainer, which has the form
/// `Name <email>`.
fn maintainer(author: &str) -> Option<&str> {
    let author = author.trim();
    let (name, email) = author.strip_suffix('>')?.split_once(" <")?;

    let is_invalid = |c: char| matches!(c, '<' | '>') || c.is_control();

    let is_valid = !name.trim().is_empty()
        && !name.contains(is_invalid)
        && email.contains('@')
        && !email.contains(|c: char| is_invalid(c) || c.is_whitespace());

    is_valid.then_some(author)
}

/// Debian spells the strict relations `<<` and `>>`.
fn relation(constraint: VersionConstraint) -> &'static str {
    match constraint {
        VersionConstraint::Gt => ">>",
        VersionConstraint::Ge => ">=",
        VersionConstraint::Lt => "<<",
        VersionConstraint::Le => "<=",
        VersionConstraint::Eq => "=",
    }
}

struct DebianPackager<'a> {
    fs: &'a Filesystem,
    builder: &'a mut deb::Builder,
}

impl Packager for DebianPackager<'_> {
    fn binary_dir(&self) -> &'static str {
        "usr/bin"
    }

    fn add_binary(&mut self, path: &Path, dest: &RelativePath) -> Result<()> {
        let infer = packaging::infer(self.fs, path)?;

        let file = self
            .builder
            .insert_file(dest)
            .from_filesystem(self.fs, path)
            .context(Message::DebAddFile)?
            .mode(u32::from(Mode::EXECUTABLE.regular_file()));

        if let Some(mtime) = infer.mtime {
            file.mtime(mtime).context(Message::DebAddFile)?;
        }

        Ok(())
    }

    fn add_file(&mut self, file: &PackageFile, path: &Path, dest: &RelativePath) -> Result<()> {
        let infer = packaging::infer(self.fs, path)?;
        let mode = file.mode.unwrap_or(infer.mode);

        let file = self
            .builder
            .insert_file(dest)
            .from_filesystem(self.fs, path)
            .context(Message::DebAddFile)?
            .mode(u32::from(mode.regular_file()));

        if packaging::is_config(dest) {
            file.config();
        }

        if let Some(mtime) = infer.mtime {
            file.mtime(mtime).context(Message::DebAddFile)?;
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::time::{Duration, SystemTime};

    use kolli::deb;
    use relative_path::RelativePath;

    use super::{DebianPackager, architecture, debian_name, maintainer, relation};
    use crate::config::{PackageFile, VersionRequirement};
    use crate::packaging::Packager;
    use crate::testing;

    #[test]
    fn packages_files_from_the_filesystem() {
        let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let (fs, path) = testing::memory_file(b"contents", modified);

        let file = PackageFile {
            mode: Some("640".parse().unwrap()),
            ..PackageFile::default()
        };

        let mut builder = deb::Builder::new("tool", deb::Architecture::Amd64);
        builder.version("1.0.0");

        let mut packager = DebianPackager {
            fs: &fs,
            builder: &mut builder,
        };

        packager
            .add_binary(&path, RelativePath::new("usr/bin/tool"))
            .unwrap();
        packager
            .add_file(&file, &path, RelativePath::new("usr/share/tool/notes"))
            .unwrap();

        let mut out = Vec::new();
        builder.write_to(&mut out).unwrap();

        let mut reader = deb::Reader::new(out.as_slice()).unwrap();
        let mut files = reader.files().unwrap();
        let mut found = Vec::new();

        while let Some(mut file) = files.next_file().unwrap() {
            if !matches!(file.kind(), deb::FileKind::File) {
                continue;
            }

            let mut contents = Vec::new();
            file.read_to_end(&mut contents).unwrap();
            assert_eq!(contents, b"contents", "{}", file.path());
            assert_eq!(file.mtime(), 1_700_000_000, "{}", file.path());
            found.push((file.path().to_owned(), file.mode() & 0o7777));
        }

        found.sort();

        assert_eq!(
            found,
            [
                ("usr/bin/tool".to_owned(), 0o755),
                ("usr/share/tool/notes".to_owned(), 0o640),
            ]
        );
    }

    #[test]
    fn debian_architectures() {
        for (arch, abi, little_endian, expected) in [
            ("x86_64", "", true, deb::Architecture::Amd64),
            ("x86", "", true, deb::Architecture::I386),
            ("aarch64", "", true, deb::Architecture::Arm64),
            ("arm", "eabihf", true, deb::Architecture::Armhf),
            ("arm", "eabi", true, deb::Architecture::Armel),
            ("loongarch64", "", true, deb::Architecture::Loong64),
            ("powerpc64", "", true, deb::Architecture::Ppc64el),
            ("powerpc64", "", false, deb::Architecture::Ppc64),
            ("riscv64", "", true, deb::Architecture::Riscv64),
            ("s390x", "", false, deb::Architecture::S390x),
        ] {
            let actual = architecture(arch, abi, little_endian).unwrap();
            assert_eq!(actual, expected, "{arch} {abi}");
        }

        for arch in ["arm", "mips", "wasm32"] {
            let error = architecture(arch, "", true).unwrap_err();
            assert_eq!(error.to_string(), format!("Unsupported arch: {arch}"));
        }
    }

    #[test]
    fn debian_names() {
        for (name, expected) in [
            ("tool", "tool"),
            ("my_tool", "my-tool"),
            ("My-Tool_2", "my-tool-2"),
        ] {
            assert_eq!(debian_name(name), expected);
        }
    }

    #[test]
    fn maintainers() {
        for author in ["Jane Doe <jane@example.com>", " Jane <jane@localhost> "] {
            assert_eq!(maintainer(author), Some(author.trim()));
        }

        for author in [
            "",
            "Jane Doe",
            "jane@example.com",
            "<jane@example.com>",
            " <jane@example.com>",
            "Jane Doe <>",
            "Jane Doe <jane>",
            "Jane Doe <jane@example.com> (she)",
            "Jane <a@example.com> <b@example.com>",
            "Jane\nDoe <jane@example.com>",
        ] {
            assert_eq!(maintainer(author), None, "{author:?}");
        }
    }

    #[test]
    fn debian_relations() {
        for (input, expected) in [
            ("> 1.0", ">>"),
            (">= 1.0", ">="),
            ("< 1.0", "<<"),
            ("<= 1.0", "<="),
            ("= 1.0", "="),
        ] {
            let requirement = input.parse::<VersionRequirement>();
            assert!(
                matches!(&requirement, Ok(VersionRequirement::Constraint(c, _)) if relation(*c) == expected),
                "{input}: {requirement:?}"
            );
        }
    }
}
