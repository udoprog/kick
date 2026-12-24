use std::env::consts;
use std::fmt;
use std::io::{self, Cursor};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::error::{Context, Message, Result};
use clap::Parser;
use fanfare::Scope;
use relative_path::RelativePath;
use terrarium::{File, Filesystem};
use time::{OffsetDateTime, PrimitiveDateTime};

use crate::cli::WithRepos;
use crate::config::PackageFile;
use crate::ctxt::Ctxt;
use crate::model::Repo;
use crate::packaging::{self, Infer, Mode, Packager, infer};
use crate::release::ReleaseOpts;

use super::output::OutputOpts;

#[derive(Debug, Clone, Copy)]
pub(crate) enum Kind {
    /// Construct a .tar.gz file.
    Gzip,
    /// Construct a .zip file.
    Zip,
}

impl Kind {
    fn extension(&self) -> &'static str {
        match self {
            Kind::Gzip => "tar.gz",
            Kind::Zip => "zip",
        }
    }
}

#[derive(Debug, Parser)]
pub(crate) struct Opts {
    #[clap(flatten)]
    release: ReleaseOpts,
    /// The architecture to append to the archive.
    ///
    /// If not specified, defaults to the one kick was built for.
    #[arg(long)]
    arch: Option<String>,
    /// The operating system to append to the archive.
    ///
    /// If not specified, defaults to the one kick was built for.
    #[arg(long)]
    os: Option<String>,
    /// The name format to use for the archive.
    ///
    /// If unspecified, the name will be {project}-{release}-{arch}-{os}. This is
    /// a jinja template whose variables use single braces, see the templates
    /// section of the configuration documentation.
    #[arg(long)]
    name: Option<String>,
    #[clap(flatten)]
    output: OutputOpts,
}

pub(crate) fn entry<'repo>(
    with_repos: &mut WithRepos<'repo>,
    ty: Kind,
    opts: &Opts,
    verbose: bool,
) -> Result<()> {
    with_repos.run(
        format!("compress {}", ty.extension()),
        format_args!("compress: {opts:?}"),
        |scope, cx, repo| compress(scope, cx, ty, opts, repo, verbose),
    )?;

    Ok(())
}

#[tracing::instrument(skip_all)]
fn compress(
    scope: &Scope,
    cx: &Ctxt<'_>,
    ty: Kind,
    opts: &Opts,
    repo: &Repo,
    verbose: bool,
) -> Result<()> {
    let workspace = repo.workspace(cx)?;

    let release = opts.release.version(cx, repo)?;
    let package = workspace.primary_package()?.ensure_package()?;
    let name = package.name()?;

    let os = &opts.os.as_deref().unwrap_or(consts::OS);
    let arch = opts.arch.as_deref().unwrap_or(consts::ARCH);

    let name_template = opts.name.as_deref().unwrap_or(DEFAULT_NAME);
    let archive_name = render_name(name_template, name, &release, os, arch)?;

    let mut zip_archive;
    let mut gzip_archive;

    let archive: &mut dyn Archive = match ty {
        Kind::Gzip => {
            gzip_archive = GzipArchive::create();
            &mut gzip_archive
        }
        Kind::Zip => {
            zip_archive = ZipArchive::create();
            &mut zip_archive
        }
    };

    let mut packager = CompressPackager {
        fs: cx.fs,
        files: Vec::new(),
    };
    packaging::install_files(scope, &mut packager, cx, repo, verbose)?;

    let output = opts.output.make_directory(cx, repo, ty.extension());

    let name = format!("{archive_name}.{}", ty.extension());

    output.write_package(scope, name, |scope, out| {
        packager.write_to(scope, archive)?;
        *out = archive.finish()?;
        Ok(())
    })
}

struct ArchiveFile {
    path: PathBuf,
    name: String,
    mode: Mode,
    infer: Infer,
}

struct CompressPackager<'a> {
    fs: &'a Filesystem,
    files: Vec<ArchiveFile>,
}

impl CompressPackager<'_> {
    /// Files are compressed as they are appended.
    fn write_to(&self, scope: &Scope, archive: &mut dyn Archive) -> Result<()> {
        for (n, file) in self.files.iter().enumerate() {
            scope.progress(n, self.files.len());
            scope.activity(&file.name);

            self.fs
                .open(&file.path)
                .with_context(|| Message::OpeningFile(file.path.clone()))
                .and_then(|input| {
                    archive.append_file(
                        input,
                        &file.name,
                        file.mode,
                        file.infer.size,
                        file.infer.mtime,
                    )
                })
                .with_context(|| Message::Path(file.path.clone()))?;
        }

        scope.activity("finishing");
        Ok(())
    }
}

impl Packager for CompressPackager<'_> {
    fn binary_dir(&self) -> &'static str {
        ""
    }

    fn add_binary(&mut self, path: &Path, dest: &RelativePath) -> Result<()> {
        let infer = infer(self.fs, path)?;

        self.files.push(ArchiveFile {
            path: path.to_owned(),
            name: dest.as_str().to_owned(),
            mode: Mode::EXECUTABLE,
            infer,
        });

        Ok(())
    }

    fn add_file(&mut self, file: &PackageFile, path: &Path, dest: &RelativePath) -> Result<()> {
        let infer = infer(self.fs, path)?;

        self.files.push(ArchiveFile {
            path: path.to_owned(),
            name: dest.as_str().to_owned(),
            mode: file.mode.unwrap_or(infer.mode),
            infer,
        });

        Ok(())
    }
}

trait Archive {
    /// Append a file to the archive.
    fn append_file(
        &mut self,
        input: File,
        name: &str,
        mode: Mode,
        size: u64,
        mtime: Option<SystemTime>,
    ) -> Result<()>;

    /// Finish the archive and return the contents as a vector of bytes.
    fn finish(&mut self) -> Result<Vec<u8>>;
}

struct GzipArchive {
    builder: Option<tar::Builder<flate2::write::GzEncoder<Vec<u8>>>>,
}

impl GzipArchive {
    fn create() -> Self {
        let encoder = flate2::GzBuilder::new().write(Vec::new(), flate2::Compression::default());
        let builder = tar::Builder::new(encoder);
        Self {
            builder: Some(builder),
        }
    }
}

impl Archive for GzipArchive {
    fn append_file(
        &mut self,
        mut input: File,
        name: &str,
        mode: Mode,
        size: u64,
        mtime: Option<SystemTime>,
    ) -> Result<()> {
        let builder = self
            .builder
            .as_mut()
            .context(Message::ArchiveAlreadyFinished)?;

        let mut header = tar::Header::new_gnu();
        header.set_size(size);
        header.set_mode(mode.permissions());

        if let Some(m) = mtime
            && let Ok(d) = m.duration_since(SystemTime::UNIX_EPOCH)
        {
            header.set_mtime(d.as_secs());
        }

        builder
            .append_data(&mut header, name, &mut input)
            .context(Message::AppendingToArchive)?;

        Ok(())
    }

    fn finish(&mut self) -> Result<Vec<u8>> {
        let builder = self
            .builder
            .take()
            .context(Message::ArchiveAlreadyFinished)?;
        let encoder = builder.into_inner().context(Message::FinishingArchive)?;
        let inner = encoder.finish().context(Message::FinishingArchive)?;
        Ok(inner)
    }
}

struct ZipArchive {
    zip: Option<zip::ZipWriter<Cursor<Vec<u8>>>>,
}

impl ZipArchive {
    fn create() -> Self {
        Self {
            zip: Some(zip::ZipWriter::new(Cursor::new(Vec::new()))),
        }
    }
}

impl Archive for ZipArchive {
    fn append_file(
        &mut self,
        mut input: File,
        name: &str,
        mode: Mode,
        _: u64,
        mtime: Option<SystemTime>,
    ) -> Result<()> {
        use zip::write::FileOptions;
        use zip::{CompressionMethod, DateTime};

        let zip = self.zip.as_mut().context(Message::ArchiveAlreadyFinished)?;

        let mut options = FileOptions::<()>::default();

        options = options.compression_method(CompressionMethod::Deflated);
        options = options.unix_permissions(mode.permissions());

        if let Some(mtime) = mtime {
            let from = OffsetDateTime::from(mtime);
            let from = PrimitiveDateTime::new(from.date(), from.time());
            options = options.last_modified_time(
                DateTime::try_from(from).context(Message::ZipModificationTime)?,
            );
        }

        zip.start_file(name, options)
            .context(Message::WritingZipArchive)?;
        io::copy(&mut input, zip).context(Message::CopyingFile)?;
        Ok(())
    }

    fn finish(&mut self) -> Result<Vec<u8>> {
        let zip = self.zip.take().context(Message::ArchiveAlreadyFinished)?;
        Ok(zip
            .finish()
            .context(Message::FinishingArchive)?
            .into_inner())
    }
}

/// The default archive name template.
const DEFAULT_NAME: &str = "{project}-{release}-{arch}-{os}";

/// Render the archive name template given to `--name`.
///
/// This is a [minijinja] template whose variable delimiters are single braces,
/// so `{project}` expands a variable and expressions such as `{os | upper}`
/// work. Blocks and comments use `{% ... %}` and `{# ... #}`, and `{{` is a
/// literal `{`.
fn render_name(
    template: &str,
    project: &str,
    release: &dyn fmt::Display,
    os: &str,
    arch: &str,
) -> Result<String> {
    let mut env = minijinja::Environment::new();
    env.set_syntax(
        minijinja::syntax::SyntaxConfig::builder()
            .variable_delimiters("{", "}")
            .block_delimiters("{%", "%}")
            .comment_delimiters("{#", "#}")
            .build()
            .context(Message::ArchiveNameSyntax)?,
    );
    env.set_auto_escape_callback(|_| minijinja::AutoEscape::None);
    env.set_undefined_behavior(minijinja::UndefinedBehavior::Strict);

    // A `{{` would otherwise open a variable whose expression starts with a
    // map literal, so replace it with an expression for a literal brace.
    let source = template.replace("{{", "{'{'}");

    let compiled = env
        .template_from_str(&source)
        .with_context(|| Message::ArchiveNameParse {
            template: template.to_owned(),
        })?;

    compiled
        .render(minijinja::context! {
            project,
            release => release.to_string(),
            os,
            arch,
        })
        .with_context(|| Message::ArchiveNameRender {
            template: template.to_owned(),
        })
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT_NAME, render_name};

    fn render(template: &str) -> crate::error::Result<String> {
        render_name(template, "my_project", &"1.0.0", "linux", "x86_64")
    }

    #[test]
    fn default_name() {
        assert_eq!(
            render(DEFAULT_NAME).unwrap(),
            "my_project-1.0.0-x86_64-linux"
        );
    }

    #[test]
    fn custom_name() {
        assert_eq!(
            render("{ project }_{os}.{arch}").unwrap(),
            "my_project_linux.x86_64"
        );
        assert_eq!(render("static-name").unwrap(), "static-name");
        assert_eq!(render("{os | upper}").unwrap(), "LINUX");
        assert_eq!(
            render("{project}{% if os == 'linux' %}-gnu{% endif %}{# comment #}").unwrap(),
            "my_project-gnu"
        );
    }

    #[test]
    fn literal_braces() {
        assert_eq!(render("{{project}").unwrap(), "{project}");
        assert_eq!(render("{{{project}}").unwrap(), "{my_project}");
        assert_eq!(render("a}b").unwrap(), "a}b");
    }

    #[test]
    fn errors() {
        let error = render("{project}-{nope}")
            .unwrap_err()
            .display_chain()
            .to_string();
        assert!(error.contains("While rendering name template"), "{error}");
        assert!(error.contains("undefined"), "{error}");

        let error = render("{project").unwrap_err().display_chain().to_string();
        assert!(error.contains("While parsing name template"), "{error}");

        let error = render("{}").unwrap_err().display_chain().to_string();
        assert!(error.contains("While parsing name template"), "{error}");
    }
}
