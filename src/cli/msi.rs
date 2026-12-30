use std::env::consts;
use std::path::Path;

use crate::error::{Context, Message, Result};
use clap::Parser;
use fanfare::Scope;
use kolli::msi;
use relative_path::RelativePath;
use terrarium::Filesystem;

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
        builder.description(msi_description(description));
    }

    let mut packager = MsiPackager {
        fs: cx.fs,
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

/// Replace characters which are not in Windows-1252, the code page of the
/// package.
fn msi_description(description: &str) -> String {
    let is_known = |c| {
        matches!(c, '\0'..='\x7f' | '\u{a0}'..='\u{ff}')
            || "€‚ƒ„…†‡ˆ‰Š‹ŒŽ‘’“”•–—˜™š›œžŸ".contains(c)
    };

    description.replace(|c| !is_known(c), "?")
}

struct MsiPackager<'a> {
    fs: &'a Filesystem,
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
            .from_filesystem(self.fs, path)
            .context(Message::MsiAddFile)?;
        Ok(())
    }

    fn add_file(&mut self, _file: &PackageFile, path: &Path, dest: &RelativePath) -> Result<()> {
        self.builder
            .insert_file(dest)
            .from_filesystem(self.fs, path)
            .context(Message::MsiAddFile)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Read};
    use std::time::SystemTime;

    use kolli::msi;
    use relative_path::RelativePath;

    use super::{MsiPackager, msi_description};
    use crate::config::PackageFile;
    use crate::packaging::Packager;
    use crate::testing;

    #[test]
    fn packages_files_from_the_filesystem() {
        let (fs, path) = testing::memory_file(b"contents", SystemTime::UNIX_EPOCH);

        let mut builder = msi::Builder::new("tool", msi::Architecture::X64);
        builder.version("1.0.0");

        let mut packager = MsiPackager {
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

        let mut reader = msi::Reader::new(Cursor::new(out)).unwrap();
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
        assert_eq!(found, ["tool/bin/tool.exe", "tool/share/notes.txt"]);
    }

    #[test]
    fn descriptions_are_in_the_code_page() {
        for (description, expected) in [
            ("A tool\nfor things", "A tool\nfor things"),
            ("Grüße – “€”", "Grüße – “€”"),
            ("A good 🦶!", "A good ?!"),
            ("道具", "??"),
            ("a\u{80}b", "a?b"),
        ] {
            assert_eq!(msi_description(description), expected);
        }
    }

    #[test]
    fn replaced_descriptions_are_accepted() {
        let description = (0..=0x2fff).filter_map(char::from_u32).collect::<String>();

        let mut builder = msi::Builder::new("tool", msi::Architecture::X64);
        builder
            .version("1.0.999")
            .description(msi_description(&description));
        builder.write_to(Vec::new()).unwrap();
    }
}
