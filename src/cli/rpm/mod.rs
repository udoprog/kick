use std::collections::BTreeSet;
use std::env::consts::{ARCH, EXE_SUFFIX};
use std::fs::File;
use std::io::{BufWriter, Write as _};
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use clap::Parser;
use kolli::rpm;
use relative_path::RelativePath;

use crate::cli::WithRepos;
use crate::config::{PackageFile, VersionConstraint, VersionRequirement, rpm_requires};
use crate::ctxt::Ctxt;
use crate::model::Repo;
use crate::packaging::{self, Mode, Packager};
use crate::release::ReleaseOpts;
use crate::tilde::Tilde;

use super::output::OutputOpts;

const DEFAULT_LICENSE: &str = "MIT OR Apache-2.0";

#[derive(Default, Debug, Parser)]
pub(crate) struct Opts {
    /// Use RPM format version 4 for improved compatibility with older systems.
    #[clap(long)]
    v4: bool,
    #[clap(flatten)]
    release: ReleaseOpts,
    #[clap(flatten)]
    output: OutputOpts,
}

pub(crate) fn entry<'repo>(with_repos: &mut WithRepos<'repo>, opts: &Opts) -> Result<()> {
    with_repos.run("build .rpm", format_args!("rpm: {opts:?}"), |cx, repo| {
        crate::tui::set_step("building .rpm package");
        rpm(cx, repo, opts)
    })?;

    Ok(())
}

#[tracing::instrument(skip_all)]
fn rpm(cx: &Ctxt<'_>, repo: &Repo, opts: &Opts) -> Result<()> {
    let release = opts.release.version(cx, repo)?;
    let workspace = repo.workspace(cx)?;

    let package = workspace.primary_package()?.ensure_package()?;
    let name = package.name()?;

    let license = match package.license() {
        Some(lic) => lic,
        None => {
            tracing::warn!("{name} no package.license: using '{}'", DEFAULT_LICENSE);
            DEFAULT_LICENSE
        }
    };

    let default_description;

    let description = match package.description() {
        Some(desc) => desc,
        None => {
            default_description = format!("No description for Rust package '{name}'");
            tracing::warn!("{name} no package.description: using '{default_description}'");
            default_description.as_str()
        }
    };

    let mut builder = rpm::Builder::new(name, ARCH);
    builder
        .version(&release)
        .license(license)
        .description(description)
        .compression(rpm::Compression::Gzip);

    let mut requires = BTreeSet::new();

    let mut packager = RpmPackager {
        builder: &mut builder,
        requires: &mut requires,
    };

    let n = packaging::install_files(&mut packager, cx, repo)?;

    if n > 0 {
        bail!("Stopping due to {n} error(s)");
    };

    for require in cx.config.get_all(repo, rpm_requires) {
        let dep = builder.insert_depends(&require.package);

        match &require.version {
            VersionRequirement::Any => {}
            VersionRequirement::Constraint(constraint, version) => match constraint {
                VersionConstraint::Gt => {
                    dep.gt(version);
                }
                VersionConstraint::Ge => {
                    dep.ge(version);
                }
                VersionConstraint::Lt => {
                    dep.lt(version);
                }
                VersionConstraint::Le => {
                    dep.le(version);
                }
                VersionConstraint::Eq => {
                    dep.eq(version);
                }
            },
        }
    }

    for require in requires {
        builder.insert_depends(require);
    }

    let output = opts.output.make_directory(cx, repo, "rpm");
    let output_path = output.make_path(format_args!("{name}-{release}-{ARCH}.rpm"))?;

    let mut out = BufWriter::new(File::create(&output_path)?);

    builder
        .write_to(&mut out)
        .with_context(|| anyhow!("Writing rpm to {}", output_path.tilde()))?;

    let mut out = out.into_inner()?;
    out.flush()?;
    Ok(())
}

struct RpmPackager<'a> {
    builder: &'a mut rpm::Builder,
    requires: &'a mut BTreeSet<String>,
}

impl Packager for RpmPackager<'_> {
    fn add_binary(&mut self, name: &str, path: &Path) -> Result<()> {
        self.builder
            .insert_file(RelativePath::new("usr/bin").join(format!("{name}{EXE_SUFFIX}")))
            .from_path(path)?
            .mode(u32::from(Mode::EXECUTABLE.regular_file()));

        self.requires.extend(dylib::find_rpm_requires(path)?);
        Ok(())
    }

    fn add_file(&mut self, file: &PackageFile, path: &Path, dest: &RelativePath) -> Result<()> {
        let infer = packaging::infer(path)?;

        let (mode, is_exe) = if let Some(mode) = file.mode {
            (mode, mode.is_executable())
        } else {
            (infer.mode, infer.is_exe)
        };

        if is_exe {
            self.requires.extend(dylib::find_rpm_requires(path)?);
        }

        self.builder
            .insert_file(dest)
            .from_path(path)
            .context("Adding file to rpm package")?
            .mode(u32::from(mode.regular_file()));

        Ok(())
    }
}
