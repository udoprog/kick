use std::path::{Path, PathBuf};

use fanfare::testing::Recorder;
use relative_path::RelativePath;

use super::{Packager, collect_files};
use crate::config::PackageFile;
use crate::ctxt::Ctxt;
use crate::error::Result;
use crate::model::Repo;
use crate::testing::with_repo;

const PACKAGE: &str = "[package]\nname = \"tool\"\nversion = \"0.1.0\"\n";

/// Keeps where the files would be installed from.
#[derive(Default)]
struct Collected {
    binaries: Vec<(String, PathBuf)>,
}

impl Packager for Collected {
    fn add_binary(&mut self, name: &str, path: &Path) -> Result<()> {
        self.binaries.push((name.to_owned(), path.to_owned()));
        Ok(())
    }

    fn add_file(&mut self, _: &PackageFile, _: &Path, _: &RelativePath) -> Result<()> {
        Ok(())
    }
}

fn collect(
    cx: &Ctxt<'_>,
    repo: &Repo,
    target_dir: impl FnOnce(&Path) -> PathBuf,
) -> Result<(Collected, usize)> {
    let mut packager = Collected::default();

    let (_, missing) = collect_files(&Recorder::new(), &mut packager, cx, repo, false, target_dir)?;

    Ok((packager, missing))
}

fn exe(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

#[test]
fn binaries_of_a_manifest_in_a_subdirectory() {
    let config = "[repo.app]\ncargo_toml = \"rust/Cargo.toml\"\npackage = { binaries = true }\n";
    let built = format!("rust/target/release/{}", exe("tool"));

    let files = [
        ("rust/Cargo.toml", PACKAGE),
        ("rust/src/main.rs", ""),
        (built.as_str(), ""),
    ];

    with_repo(config, &files, |cx, repo| {
        let (packager, missing) = collect(cx, repo, |dir| {
            assert_eq!(dir, cx.to_path("app/rust"));
            dir.join("target")
        })
        .unwrap();

        assert_eq!(missing, 0);
        assert_eq!(
            packager.binaries,
            [(
                "tool".to_owned(),
                cx.to_path("app/rust/target/release").join(exe("tool"))
            )]
        );
    });
}

#[test]
fn binaries_in_another_target_directory() {
    let config = "[repo.app]\npackage = { binaries = true }\n";
    let old = format!("target/release/{}", exe("tool"));
    let built = format!("elsewhere/release/{}", exe("tool"));

    // An older build in the default directory is not what cargo built.
    let files = [
        ("Cargo.toml", PACKAGE),
        ("src/main.rs", ""),
        (old.as_str(), ""),
        (built.as_str(), ""),
    ];

    with_repo(config, &files, |cx, repo| {
        let elsewhere = cx.to_path("app/elsewhere");
        let (packager, missing) = collect(cx, repo, |_| elsewhere.clone()).unwrap();

        assert_eq!(missing, 0);
        assert_eq!(
            packager.binaries,
            [(
                "tool".to_owned(),
                elsewhere.join("release").join(exe("tool"))
            )]
        );

        let (packager, missing) = collect(cx, repo, |_| cx.to_path("app/missing")).unwrap();
        assert_eq!(missing, 1);
        assert!(packager.binaries.is_empty());
    });
}
