use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use clap::Parser;
use clap::builder::{OsStringValueParser, TypedValueParser};
use relative_path::{RelativePath, RelativePathBuf};

use crate::ctxt::{Ctxt, Paths};
use crate::model::RepoRef;
use crate::tilde::Tilde;

#[derive(Debug, Default, Parser)]
pub(super) struct OutputOpts {
    /// Output directory to write to. A relative path is relative to each repo,
    /// an absolute one is shared by all selected repos.
    #[clap(long, value_parser = OsStringValueParser::new().try_map(Output::parse))]
    output: Option<Output>,
}

impl OutputOpts {
    /// Make an appropriate output directory.
    pub(super) fn make_directory<'a>(
        &self,
        cx: &Ctxt<'a>,
        repo: &'a RepoRef,
        name: &str,
    ) -> OutputDirectory<'a> {
        self.directory(cx.paths, repo.path(), name)
    }

    fn directory<'a>(
        &self,
        paths: Paths<'a>,
        repo: &RelativePath,
        name: &str,
    ) -> OutputDirectory<'a> {
        let path = match &self.output {
            Some(Output::Absolute(output)) => Output::Absolute(output.clone()),
            Some(Output::Relative(output)) => Output::Relative(repo.join(output)),
            None => {
                let mut path = repo.to_owned();
                path.push("target");
                path.push(name);
                Output::Relative(path)
            }
        };

        OutputDirectory { paths, path }
    }
}

#[derive(Debug, Clone)]
enum Output {
    Absolute(PathBuf),
    Relative(RelativePathBuf),
}

impl Output {
    fn parse(string: OsString) -> Result<Self> {
        let path = PathBuf::from(string);

        if path.is_absolute() {
            return Ok(Self::Absolute(path));
        }

        // Rejects paths such as `C:dir` and `\dir` on Windows, which are
        // neither absolute nor relative to a repo.
        let path = RelativePathBuf::from_path(&path)
            .context("Path must be either absolute or relative")?;

        Ok(Self::Relative(path))
    }
}

pub(super) struct OutputDirectory<'a> {
    paths: Paths<'a>,
    path: Output,
}

impl OutputDirectory<'_> {
    /// Create the path to a file inside of the output directory.
    ///
    /// After calling this function, the output directory is guaranteed to have
    /// been created.
    pub(super) fn make_path(&self, name: impl fmt::Display) -> Result<PathBuf> {
        let mut path = match &self.path {
            Output::Absolute(path) => path.clone(),
            Output::Relative(path) => self.paths.to_path(path),
        };

        if !path.is_dir() {
            fs::create_dir_all(&path)
                .with_context(|| anyhow!("Creating directory: {}", path.tilde()))?;
        }

        path.push(name.to_string());

        tracing::info!("Writing {}", path.tilde());
        Ok(path)
    }

    /// Create a file in the output directory.
    pub(super) fn create_file(&self, name: impl fmt::Display) -> Result<CreatedFile> {
        let path = self.make_path(name)?;

        let file =
            File::create(&path).with_context(|| anyhow!("Creating file: {}", path.tilde()))?;

        Ok(CreatedFile { path, file })
    }
}

pub(super) struct CreatedFile {
    path: PathBuf,
    file: File,
}

impl CreatedFile {
    /// Get the path to the created file.
    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

impl Write for CreatedFile {
    #[inline]
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file.write(buf)
    }

    #[inline]
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use clap::Parser;
    use relative_path::RelativePath;

    use crate::ctxt::Paths;

    use super::OutputOpts;

    fn make_path(root: &Path, output: &Path) -> std::path::PathBuf {
        let opts =
            OutputOpts::try_parse_from(["test".as_ref(), "--output".as_ref(), output.as_os_str()])
                .unwrap();

        let paths = Paths {
            root,
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };

        opts.directory(paths, RelativePath::new("repo"), "gzip")
            .make_path("archive")
            .unwrap()
    }

    #[test]
    fn absolute_output_is_used_as_is() {
        let root = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let output = out.path().join("nested");

        assert_eq!(make_path(root.path(), &output), output.join("archive"));
        assert!(output.is_dir());
        assert!(!root.path().join("repo").exists());
    }

    #[test]
    fn relative_output_is_relative_to_the_repo() {
        let root = tempfile::tempdir().unwrap();
        let output = root.path().join("repo").join("dist");

        assert_eq!(
            make_path(root.path(), Path::new("dist")),
            output.join("archive")
        );
        assert!(output.is_dir());
    }
}
