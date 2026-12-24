use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;

use crate::error::{Context, Error, Message, Result};
use clap::Parser;
use clap::builder::{OsStringValueParser, TypedValueParser};
use fanfare::Scope;
use relative_path::{RelativePath, RelativePathBuf};
use terrarium::Filesystem;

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
        self.directory(cx.fs, cx.paths, repo.path(), name)
    }

    fn directory<'a>(
        &self,
        fs: &'a Filesystem,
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

        OutputDirectory { fs, paths, path }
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
        let path = RelativePathBuf::from_path(&path).context(Message::OutputPathInvalid)?;

        Ok(Self::Relative(path))
    }
}

pub(super) struct OutputDirectory<'a> {
    fs: &'a Filesystem,
    paths: Paths<'a>,
    path: Output,
}

impl OutputDirectory<'_> {
    /// Create the path to a file inside of the output directory.
    ///
    /// After calling this function, the output directory is guaranteed to have
    /// been created.
    fn make_path(&self, name: impl fmt::Display) -> Result<PathBuf> {
        let mut path = match &self.path {
            Output::Absolute(path) => path.clone(),
            Output::Relative(path) => self.paths.to_path(path),
        };

        if !self.fs.is_dir(&path) {
            self.fs
                .create_dir_all(&path)
                .with_context(|| Message::CreatingDir(path.clone()))?;
        }

        path.push(name.to_string());
        Ok(path)
    }

    /// Write a package made by `build` to the output directory, and say where
    /// it is and how large it is as what came out of `scope`.
    pub(super) fn write_package(
        &self,
        scope: &Scope,
        name: impl fmt::Display,
        build: impl FnOnce(&Scope, &mut Vec<u8>) -> Result<()>,
    ) -> Result<()> {
        let name = name.to_string();

        let contents = scope.step("compressing").run(|scope| {
            let mut contents = Vec::new();
            build(scope, &mut contents)
                .with_context(|| Message::BuildingPackage { name: name.clone() })?;
            Ok::<_, Error>(contents)
        })?;

        let path = scope.step("writing").run(|scope| {
            let path = self.make_path(&name)?;
            scope.activity(path.tilde());
            self.fs
                .write(&path, &contents)
                .with_context(|| Message::WritingFile(path.clone()))?;
            Ok::<_, Error>(path)
        })?;

        scope.result(format_args!(
            "{}, {}",
            path.tilde(),
            fanfare::bytes(contents.len() as u64)
        ));

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use clap::Parser;
    use fanfare::testing::{Outcome, Recorder};
    use relative_path::RelativePath;
    use terrarium::Filesystem;

    use crate::ctxt::Paths;
    use crate::testing::memory;
    use crate::tilde::Tilde;

    use super::OutputOpts;

    fn make_path(fs: &Filesystem, root: &Path, output: &Path) -> std::path::PathBuf {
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

        opts.directory(fs, paths, RelativePath::new("repo"), "gzip")
            .make_path("archive")
            .unwrap()
    }

    #[test]
    fn absolute_output_is_used_as_is() {
        let (fs, dir) = memory();
        let root = dir.join("root");
        let output = dir.join("out/nested");

        assert_eq!(make_path(&fs, &root, &output), output.join("archive"));
        assert!(fs.is_dir(&output));
        assert!(!fs.exists(root.join("repo")));
    }

    #[test]
    fn relative_output_is_relative_to_the_repo() {
        let (fs, root) = memory();
        let output = root.join("repo").join("dist");

        assert_eq!(
            make_path(&fs, &root, Path::new("dist")),
            output.join("archive")
        );
        assert!(fs.is_dir(&output));
    }

    #[test]
    fn package_is_written_and_told() {
        let (fs, root) = memory();

        let paths = Paths {
            root: &root,
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };

        let output = OutputOpts::default().directory(&fs, paths, RelativePath::new("repo"), "zip");

        let (result, shown) = Recorder::new().record(|scope| {
            scope.step("compress zip").run(|scope| {
                output.write_package(scope, "a.zip", |_, out| {
                    out.resize(1500, 0);
                    Ok(())
                })
            })
        });

        result.unwrap();
        let path = root.join("repo/target/zip/a.zip");
        assert_eq!(fs.read(&path).unwrap().len(), 1500);
        let task = shown.task("compress zip");
        assert_eq!(task.outcome(), Outcome::Ok);
        let told = format!("{}, 1.5 kB", path.tilde());
        assert_eq!(task.result(), Some(told.as_str()));

        let (result, shown) = Recorder::new().record(|scope| {
            scope.step("compress zip").run(|scope| {
                output.write_package(scope, "b.zip", |_, _| {
                    Err(crate::error::Message::FinishingArchive.into())
                })
            })
        });

        assert!(result.is_err());
        assert!(!fs.exists(path.with_file_name("b.zip")));
        let task = shown.task("compress zip");
        assert_eq!(task.outcome(), Outcome::Failed);
        assert_eq!(task.step("compressing").outcome(), Outcome::Failed);
    }
}
