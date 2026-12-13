use std::env::consts::EXE_SUFFIX;
use std::path::Path;

use anyhow::bail;
use anyhow::{Context, Result, anyhow};
use clap::Parser;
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
use crate::tilde::Tilde;

#[derive(Default, Debug, Parser)]
pub(crate) struct Opts {
    #[clap(flatten)]
    release: ReleaseOpts,
    #[clap(flatten)]
    output: OutputOpts,
}

pub(crate) fn entry<'repo>(with_repos: &mut WithRepos<'repo>, opts: &Opts) -> Result<()> {
    with_repos.run("build .deb", format_args!("deb: {opts:?}"), |cx, repo| {
        crate::tui::set_step("building .deb package");
        deb(cx, repo, opts)
    })?;

    Ok(())
}

#[tracing::instrument(skip_all)]
fn deb(cx: &Ctxt<'_>, repo: &Repo, opts: &Opts) -> Result<()> {
    let release = opts.release.version(cx, repo)?;
    let workspace = repo.workspace(cx)?;

    let package = workspace.primary_package()?.ensure_package()?;
    let name = package.name()?;
    let arch = deb::Architecture::Amd64;

    let mut builder = deb::Builder::new(name, arch);

    if let Some(description) = package.description() {
        builder.description(description);
    }

    let debian_version = release.debian_version()?;
    builder.version(&debian_version);

    let mut packager = DebianPackager {
        builder: &mut builder,
    };

    let n = packaging::install_files(&mut packager, cx, repo)?;

    if n > 0 {
        bail!("Stopping due to {n} error(s)");
    };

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
    let mut f = output.create_file(format_args!("{name}-{debian_version}-{arch}.deb"))?;
    builder
        .write_to(&mut f)
        .with_context(|| anyhow!("Writing deb to {}", f.path().tilde()))?;
    Ok(())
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
            .from_path(path)?
            .mode(u32::from(Mode::EXECUTABLE.regular_file()));

        if let Some(mtime) = infer.mtime {
            file.mtime(mtime)?;
        }

        Ok(())
    }

    fn add_file(&mut self, file: &PackageFile, path: &Path, dest: &RelativePath) -> Result<()> {
        let infer = crate::packaging::infer(path)?;
        let mode = file.mode.unwrap_or(infer.mode);

        let file = self
            .builder
            .insert_file(dest)
            .from_path(path)?
            .mode(u32::from(mode.regular_file()));

        if let Some(mtime) = infer.mtime {
            file.mtime(mtime)?;
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::relation;
    use crate::config::VersionRequirement;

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
