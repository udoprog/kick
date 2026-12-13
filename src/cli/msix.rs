use std::env::consts::{self, EXE_SUFFIX};
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use clap::Parser;
use kolli::msix;
use relative_path::RelativePath;

use crate::cli::WithRepos;
use crate::config::PackageFile;
use crate::ctxt::Ctxt;
use crate::model::Repo;
use crate::packaging::{self, Packager};
use crate::release::ReleaseOpts;
use crate::tilde::Tilde;

use super::output::OutputOpts;

#[derive(Default, Debug, Parser)]
pub(crate) struct Opts {
    #[clap(flatten)]
    release: ReleaseOpts,
    #[clap(flatten)]
    output: OutputOpts,
    /// `Identity/@Publisher` distinguished name (e.g. `CN=Acme Corp`).
    ///
    /// When omitted, defaults to `CN=<name>` with Microsoft's unsigned-package
    /// OID so the package can be installed via `Add-AppxPackage -AllowUnsigned`.
    #[arg(long)]
    publisher: Option<String>,
    /// Include Microsoft's unsigned-package OID in `Publisher` even when
    /// `--publisher` is specified.
    #[arg(long)]
    unsigned: bool,
}

pub(crate) fn entry<'repo>(with_repos: &mut WithRepos<'repo>, opts: &Opts) -> Result<()> {
    with_repos.run("build .msix", format_args!("msix: {opts:?}"), |cx, repo| {
        crate::tui::set_step("building .msix package");
        msix(cx, repo, opts)
    })?;

    Ok(())
}

#[tracing::instrument(skip_all)]
fn msix(cx: &Ctxt<'_>, repo: &Repo, opts: &Opts) -> Result<()> {
    let release = opts.release.version(cx, repo)?;
    let workspace = repo.workspace(cx)?;

    let package = workspace.primary_package()?.ensure_package()?;
    let name = package.name()?;

    let arch = match consts::ARCH {
        "x86_64" => msix::Architecture::X64,
        "x86" => msix::Architecture::X86,
        "aarch64" => msix::Architecture::Arm64,
        arch => bail!("Unsupported arch: {arch}"),
    };

    let msi_version = release.msi_version()?;

    let mut builder = msix::Builder::new(name, arch);
    builder.version(&msi_version);

    if let Some(description) = package.description() {
        builder.description(description);
    }

    if let Some(publisher) = &opts.publisher {
        builder.publisher(publisher);
    }

    if opts.unsigned {
        builder.allow_unsigned(true);
    }

    let mut packager = MsixPackager {
        builder: &mut builder,
    };

    let n = packaging::install_files(&mut packager, cx, repo)?;

    if n > 0 {
        bail!("Stopping due to {n} error(s)");
    }

    let output = opts.output.make_directory(cx, repo, "msix");
    let mut f = output.create_file(format_args!(
        "{name}-{release}-{os}-{arch}.msix",
        os = consts::OS,
    ))?;

    builder
        .write_to(&mut f)
        .with_context(|| anyhow!("Writing msix to {}", f.path().tilde()))?;
    Ok(())
}

struct MsixPackager<'a> {
    builder: &'a mut msix::Builder,
}

impl Packager for MsixPackager<'_> {
    fn add_binary(&mut self, name: &str, path: &Path) -> Result<()> {
        self.builder
            .insert_binary(RelativePath::new("bin").join(format!("{name}{EXE_SUFFIX}")))
            .from_path(path)?;
        Ok(())
    }

    fn add_file(&mut self, _file: &PackageFile, path: &Path, dest: &RelativePath) -> Result<()> {
        self.builder
            .insert_file(dest)
            .from_path(path)
            .context("Adding file to msix package")?;
        Ok(())
    }
}
