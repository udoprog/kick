use std::env::consts;
use std::path::Path;

use crate::error::{Context, Message, Result};
use clap::Parser;
use fanfare::Scope;
use kolli::msix;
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

pub(crate) fn entry<'repo>(
    with_repos: &mut WithRepos<'repo>,
    opts: &Opts,
    verbose: bool,
) -> Result<()> {
    with_repos.run(
        "build .msix",
        format_args!("msix: {opts:?}"),
        |scope, cx, repo| msix(scope, cx, repo, opts, verbose),
    )?;

    Ok(())
}

#[tracing::instrument(skip_all)]
fn msix(scope: &Scope, cx: &Ctxt<'_>, repo: &Repo, opts: &Opts, verbose: bool) -> Result<()> {
    let release = opts.release.version(cx, repo)?;
    let workspace = repo.workspace(cx)?;

    let package = workspace.primary_package()?.ensure_package()?;
    let name = package.name()?;

    let arch = match consts::ARCH {
        "x86_64" => msix::Architecture::X64,
        "x86" => msix::Architecture::X86,
        "aarch64" => msix::Architecture::Arm64,
        arch => {
            return Err(Message::UnsupportedArch {
                arch: arch.to_owned(),
            }
            .into());
        }
    };

    let msi_version = release.msi_version()?;

    let mut builder = msix::Builder::new(name, arch);
    builder.version(&msi_version);

    if let Some(description) = package.description(workspace) {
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

    packaging::install_files(scope, &mut packager, cx, repo, verbose)?;

    let output = opts.output.make_directory(cx, repo, "msix");
    output.write_package(
        scope,
        format_args!("{name}-{release}-{os}-{arch}.msix", os = consts::OS,),
        |_, out| builder.write_to(out).context(Message::MsixBuild),
    )
}

struct MsixPackager<'a> {
    builder: &'a mut msix::Builder,
}

impl Packager for MsixPackager<'_> {
    fn binary_dir(&self) -> &'static str {
        "bin"
    }

    fn ignores_case(&self) -> bool {
        true
    }

    fn add_binary(&mut self, path: &Path, dest: &RelativePath) -> Result<()> {
        self.builder
            .insert_binary(dest)
            .from_path(path)
            .context(Message::MsixAddFile)?;
        Ok(())
    }

    fn add_file(&mut self, _file: &PackageFile, path: &Path, dest: &RelativePath) -> Result<()> {
        self.builder
            .insert_file(dest)
            .from_path(path)
            .context(Message::MsixAddFile)?;
        Ok(())
    }
}
