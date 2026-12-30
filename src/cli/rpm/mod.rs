use std::collections::BTreeSet;
use std::env::consts::ARCH;
use std::path::Path;

use crate::error::{Context, Message, Result};
use clap::Parser;
use fanfare::Scope;
use kolli::rpm;
use relative_path::RelativePath;
use terrarium::Filesystem;

use crate::cli::WithRepos;
use crate::config::{PackageFile, VersionConstraint, VersionRequirement, rpm_requires};
use crate::ctxt::Ctxt;
use crate::model::Repo;
use crate::packaging::{self, Mode, Packager};
use crate::release::ReleaseOpts;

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

pub(crate) fn entry<'repo>(
    with_repos: &mut WithRepos<'repo>,
    opts: &Opts,
    verbose: bool,
) -> Result<()> {
    with_repos.run(
        "build .rpm",
        format_args!("rpm: {opts:?}"),
        |scope, cx, repo| rpm(scope, cx, repo, opts, verbose),
    )?;

    Ok(())
}

#[tracing::instrument(skip_all)]
fn rpm(scope: &Scope, cx: &Ctxt<'_>, repo: &Repo, opts: &Opts, verbose: bool) -> Result<()> {
    let release = opts.release.version(cx, repo)?;
    let workspace = repo.workspace(cx)?;

    let package = workspace.primary_package()?.ensure_package()?;
    let name = package.name()?;

    let license = match package.license(workspace) {
        Some(lic) => lic,
        None => {
            tracing::warn!("{name} no package.license: using '{}'", DEFAULT_LICENSE);
            DEFAULT_LICENSE
        }
    };

    let default_description;

    let description = match package.description(workspace) {
        Some(desc) => desc,
        None => {
            default_description = format!("No description for Rust package '{name}'");
            tracing::warn!("{name} no package.description: using '{default_description}'");
            default_description.as_str()
        }
    };

    let version = release.rpm_version();

    let mut builder = rpm::Builder::new(name, ARCH);
    builder
        .version(&version)
        .license(license)
        .description(packaging::multi_line(description))
        .compression(rpm::Compression::Gzip);

    let mut requires = BTreeSet::new();

    let mut packager = RpmPackager {
        fs: cx.fs,
        builder: &mut builder,
        requires: &mut requires,
    };

    packaging::install_files(scope, &mut packager, cx, repo, verbose)?;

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
    output.write_package(
        scope,
        format_args!("{name}-{version}-{ARCH}.rpm"),
        |_, out| builder.write_to(out).context(Message::RpmBuild),
    )
}

struct RpmPackager<'a> {
    fs: &'a Filesystem,
    builder: &'a mut rpm::Builder,
    requires: &'a mut BTreeSet<String>,
}

impl Packager for RpmPackager<'_> {
    fn binary_dir(&self) -> &'static str {
        "usr/bin"
    }

    fn add_binary(&mut self, path: &Path, dest: &RelativePath) -> Result<()> {
        self.builder
            .insert_file(dest)
            .from_filesystem(self.fs, path)
            .context(Message::RpmAddFile)?
            .mode(u32::from(Mode::EXECUTABLE.regular_file()));

        self.requires.extend(
            dylib::find_rpm_requires(path)
                .with_context(|| Message::FindDylibRequires(path.to_owned()))?,
        );
        Ok(())
    }

    fn add_file(&mut self, file: &PackageFile, path: &Path, dest: &RelativePath) -> Result<()> {
        let infer = packaging::infer(self.fs, path)?;

        let (mode, is_exe) = if let Some(mode) = file.mode {
            (mode, mode.is_executable())
        } else {
            (infer.mode, infer.is_exe)
        };

        if is_exe {
            self.requires.extend(
                dylib::find_rpm_requires(path)
                    .with_context(|| Message::FindDylibRequires(path.to_owned()))?,
            );
        }

        let file = self
            .builder
            .insert_file(dest)
            .from_filesystem(self.fs, path)
            .context(Message::RpmAddFile)?
            .mode(u32::from(mode.regular_file()));

        if packaging::is_config(dest) {
            file.config();
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::io::Read;
    use std::time::{Duration, SystemTime};

    use kolli::rpm;
    use relative_path::RelativePath;

    use super::RpmPackager;
    use crate::config::PackageFile;
    use crate::packaging::Packager;
    use crate::testing;

    // Only files which aren't executable, since the requirements of those which
    // are get read from disk.
    #[test]
    fn packages_files_from_the_filesystem() {
        let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let (fs, path) = testing::memory_file(b"contents", modified);

        let file = PackageFile {
            mode: Some("640".parse().unwrap()),
            ..PackageFile::default()
        };

        let mut builder = rpm::Builder::new("tool", "noarch");
        builder.version("1.0.0");
        let mut requires = BTreeSet::new();

        RpmPackager {
            fs: &fs,
            builder: &mut builder,
            requires: &mut requires,
        }
        .add_file(&file, &path, RelativePath::new("usr/share/tool/notes"))
        .unwrap();

        let mut out = Vec::new();
        builder.write_to(&mut out).unwrap();

        let mut reader = rpm::Reader::new(out.as_slice()).unwrap();
        let mut files = reader.files().unwrap();
        let mut found = Vec::new();

        while let Some(mut file) = files.next_file().unwrap() {
            if !matches!(file.kind(), rpm::FileKind::File) {
                continue;
            }

            let mut contents = Vec::new();
            file.read_to_end(&mut contents).unwrap();
            assert_eq!(contents, b"contents");
            assert_eq!(file.mtime(), 1_700_000_000);
            found.push((file.path().to_owned(), file.mode()));
        }

        assert_eq!(found, [("usr/share/tool/notes".to_owned(), 0o100640)]);
        assert!(requires.is_empty());
    }
}
