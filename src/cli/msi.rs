use std::env::consts;
use std::path::Path;

use crate::error::{Context, Message, Result};
use clap::Parser;
use fanfare::Scope;
use kolli::msi;
use relative_path::RelativePath;

use crate::cli::WithRepos;
use crate::config::PackageFile;
use crate::ctxt::Ctxt;
use crate::model::Repo;
use crate::packaging::{self, Packager};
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
        "build .msi",
        format_args!("msi: {opts:?}"),
        |scope, cx, repo| msi(scope, cx, repo, opts, verbose),
    )?;

    Ok(())
}

#[tracing::instrument(skip_all)]
fn msi(scope: &Scope, cx: &Ctxt<'_>, repo: &Repo, opts: &Opts, verbose: bool) -> Result<()> {
    let release = opts.release.version(cx, repo)?;
    let workspace = repo.workspace(cx)?;

    let package = workspace.primary_package()?.ensure_package()?;
    let name = package.name()?;

    let arch = match consts::ARCH {
        "x86_64" => msi::Architecture::X64,
        "x86" => msi::Architecture::X86,
        "aarch64" => msi::Architecture::Arm64,
        arch => {
            return Err(Message::UnsupportedArch {
                arch: arch.to_owned(),
            }
            .into());
        }
    };

    let msi_version = release.msi_version()?;

    let mut builder = msi::Builder::new(name, arch);
    builder.version(&msi_version);

    if let Some(description) = package.description(workspace) {
        builder.description(description);
    }

    let mut packager = MsiPackager {
        builder: &mut builder,
    };

    packaging::install_files(scope, &mut packager, cx, repo, verbose)?;

    let output = opts.output.make_directory(cx, repo, "msi");
    output.write_package(
        scope,
        format_args!("{name}-{release}-{os}-{arch}.msi", os = consts::OS,),
        |_, out| builder.write_to(out).context(Message::MsiBuild),
    )
}

struct MsiPackager<'a> {
    builder: &'a mut msi::Builder,
}

impl Packager for MsiPackager<'_> {
    fn binary_dir(&self) -> &'static str {
        "bin"
    }

    fn ignores_case(&self) -> bool {
        true
    }

    fn add_binary(&mut self, path: &Path, dest: &RelativePath) -> Result<()> {
        self.builder
            .insert_file(dest)
            .from_path(path)
            .context(Message::MsiAddFile)?;
        Ok(())
    }

    fn add_file(&mut self, _file: &PackageFile, path: &Path, dest: &RelativePath) -> Result<()> {
        self.builder
            .insert_file(dest)
            .from_path(path)
            .context(Message::MsiAddFile)?;
        Ok(())
    }
}
