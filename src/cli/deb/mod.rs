use std::env::consts::{self, EXE_SUFFIX};
use std::path::Path;

use crate::error::{Context, Message, Result};
use clap::Parser;
use fanfare::Scope;
use kolli::deb;
use relative_path::RelativePath;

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
    let arch = architecture(consts::ARCH)?;

    let mut builder = deb::Builder::new(name, arch);

    if let Some(description) = package.description(workspace) {
        builder.description(description);
    }

    let debian_version = release.debian_version()?;
    builder.version(&debian_version);

    let mut packager = DebianPackager {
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
fn architecture(arch: &str) -> Result<deb::Architecture> {
    match arch {
        "x86_64" => Ok(deb::Architecture::Amd64),
        arch => Err(Message::UnsupportedArch {
            arch: arch.to_owned(),
        }
        .into()),
    }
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
    builder: &'a mut deb::Builder,
}

impl Packager for DebianPackager<'_> {
    fn add_binary(&mut self, name: &str, path: &Path) -> Result<()> {
        let infer = packaging::infer(path)?;

        let file = self
            .builder
            .insert_file(RelativePath::new("usr/bin").join(format!("{name}{EXE_SUFFIX}")))
            .from_path(path)
            .context(Message::DebAddFile)?
            .mode(u32::from(Mode::EXECUTABLE.regular_file()));

        if let Some(mtime) = infer.mtime {
            file.mtime(mtime).context(Message::DebAddFile)?;
        }

        Ok(())
    }

    fn add_file(&mut self, file: &PackageFile, path: &Path, dest: &RelativePath) -> Result<()> {
        let infer = crate::packaging::infer(path)?;
        let mode = file.mode.unwrap_or(infer.mode);

        let file = self
            .builder
            .insert_file(dest)
            .from_path(path)
            .context(Message::DebAddFile)?
            .mode(u32::from(mode.regular_file()));

        if let Some(mtime) = infer.mtime {
            file.mtime(mtime).context(Message::DebAddFile)?;
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use kolli::deb;

    use super::{architecture, relation};
    use crate::config::VersionRequirement;

    #[test]
    fn debian_architectures() {
        assert_eq!(architecture("x86_64").unwrap(), deb::Architecture::Amd64);

        for arch in ["aarch64", "x86", "arm"] {
            let error = architecture(arch).unwrap_err();
            assert_eq!(error.to_string(), format!("Unsupported arch: {arch}"));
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
