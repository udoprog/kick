use std::env::consts;
use std::path::Path;

use crate::error::{Context, Message, Result};
use clap::Parser;
use fanfare::Scope;
use kolli::msix;
use relative_path::RelativePath;
use terrarium::Filesystem;

use crate::cli::WithRepos;
use crate::config::PackageFile;
use crate::ctxt::Ctxt;
use crate::model::Repo;
use crate::packaging::{self, Packager};
use crate::release::ReleaseOpts;

use super::output::OutputOpts;

/// Most characters in the description of a package.
const MAX_DESCRIPTION: usize = 2048;

#[derive(Default, Debug, Parser)]
pub(crate) struct Opts {
    #[clap(flatten)]
    release: ReleaseOpts,
    #[clap(flatten)]
    output: OutputOpts,
    /// `Identity/@Publisher` distinguished name (e.g. `CN=Acme Corp`).
    ///
    /// Attributes are separated by `, ` with a space after the comma, and their
    /// types are written as in Microsoft's schema, such as `CN`, `O` and `C`. A
    /// value with any of `,+="<>#;` in it is quoted: `CN="Acme, Inc.", C=US`.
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
        // An empty one is left out.
        builder.description(msix_description(description));
    }

    if let Some(publisher) = &opts.publisher {
        builder.publisher(publisher);
    }

    if opts.unsigned {
        builder.allow_unsigned(true);
    }

    let mut packager = MsixPackager {
        fs: cx.fs,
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

/// Make a description one which the schema allows.
fn msix_description(description: &str) -> String {
    // These are not allowed in XML.
    let description = description.replace(['\u{fffe}', '\u{ffff}'], " ");

    let mut description = packaging::single_line(&description)
        .chars()
        .take(MAX_DESCRIPTION)
        .collect::<String>();

    description.truncate(description.trim_end().len());
    description
}

struct MsixPackager<'a> {
    fs: &'a Filesystem,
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
        if !dest
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        {
            return Err(Message::MsixNotExe.into());
        }

        self.builder
            .insert_binary(dest)
            .from_filesystem(self.fs, path)
            .context(Message::MsixAddFile)?;
        Ok(())
    }

    fn add_file(&mut self, _file: &PackageFile, path: &Path, dest: &RelativePath) -> Result<()> {
        self.builder
            .insert_file(dest)
            .from_filesystem(self.fs, path)
            .context(Message::MsixAddFile)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Read};
    use std::path::Path;
    use std::time::SystemTime;

    use kolli::msix;
    use relative_path::RelativePath;

    use super::{MAX_DESCRIPTION, MsixPackager, msix_description};
    use crate::config::PackageFile;
    use crate::packaging::Packager;
    use crate::testing;

    #[test]
    fn packages_files_from_the_filesystem() {
        let (fs, path) = testing::memory_file(b"contents", SystemTime::UNIX_EPOCH);

        let mut builder = msix::Builder::new("tool", msix::Architecture::X64);
        builder.version("1.0.0.0");

        let mut packager = MsixPackager {
            fs: &fs,
            builder: &mut builder,
        };

        packager
            .add_binary(&path, RelativePath::new("bin/tool.exe"))
            .unwrap();
        packager
            .add_file(
                &PackageFile::default(),
                &path,
                RelativePath::new("share/notes.txt"),
            )
            .unwrap();

        let mut out = Vec::new();
        builder.write_to(&mut out).unwrap();

        let mut reader = msix::Reader::new(Cursor::new(out)).unwrap();
        let mut files = reader.files().unwrap();
        let mut found = Vec::new();

        while let Some(mut file) = files.next_file().unwrap() {
            let mut contents = Vec::new();
            file.read_to_end(&mut contents).unwrap();

            if contents == b"contents" {
                found.push(file.path().to_owned());
            }
        }

        found.sort();
        assert_eq!(found, ["bin/tool.exe", "share/notes.txt"]);
    }

    #[test]
    fn descriptions_fit_the_schema() {
        assert_eq!(msix_description("\nA tool\n\tfor 🦶\n"), "A tool for 🦶");
        assert_eq!(msix_description("a\u{ffff}b\u{fffe}"), "a b");
        assert_eq!(msix_description(" \n"), "");

        let long = "🦶".repeat(MAX_DESCRIPTION);
        assert_eq!(msix_description(&long), long);
        assert_eq!(msix_description(&format!("{long}a")), long);

        // Shortened right after a space.
        let word = "a".repeat(MAX_DESCRIPTION - 1);
        assert_eq!(msix_description(&format!("{word} b")), word);
    }

    #[test]
    fn binaries_have_to_be_for_windows() {
        let (fs, _) = testing::memory();
        let mut builder = msix::Builder::new("tool", msix::Architecture::X64);

        let error = MsixPackager {
            fs: &fs,
            builder: &mut builder,
        }
        .add_binary(Path::new("tool"), RelativePath::new("bin/tool"))
        .unwrap_err();

        assert_eq!(
            error.to_string(),
            "An msix package can only have binaries built for Windows, which end in `.exe`"
        );
    }
}
