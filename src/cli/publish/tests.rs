use std::collections::{BTreeSet, HashSet};
use std::fs;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

use std::path::{Path, PathBuf};

use relative_path::{RelativePath, RelativePathBuf};
use terrarium::Filesystem;

use crate::cargo::Manifest;
use crate::ctxt::Paths;
use crate::system::Git;
use crate::testing::{memory, real};
use crate::version_groups::{ResolvedGroups, VersionGroup};
use crate::workspace::Crates;

use crate::cli::index::write_for_test;

use super::{
    CircularDev, ManifestBackup, PublishIndex, check_clean_except, check_leftover_backup,
    copy_wasm, is_already_exists, is_packaged, is_waiting_for_index, plan, select,
    strip_dev_dependencies, trug_build_args, trug_module_wasm, unpublished, wasm_artifact,
};

fn workspace(manifests: &[(&str, &str)]) -> Result<Crates> {
    let manifests = manifests
        .iter()
        .map(|(path, toml)| Manifest::parse_for_test(path, toml))
        .collect::<crate::error::Result<Vec<_>>>()?;

    Ok(Crates::from_manifests_for_test(manifests))
}

fn paths() -> Paths<'static> {
    Paths {
        root: Path::new("."),
        current: Some(RelativePath::new("")),
        config: None,
        cache: None,
        redirect: None,
        home: None,
    }
}

fn dev(target: Option<&str>, key: &str, package: &str) -> CircularDev {
    CircularDev {
        target: target.map(str::to_owned),
        key: key.to_owned(),
        package: package.to_owned(),
    }
}

/// Order of crates, and the circular dev-dependencies and dependencies of
/// each.
fn order(crates: &Crates) -> Result<Vec<(String, Vec<CircularDev>, Vec<String>)>> {
    Ok(plan(crates)?
        .into_iter()
        .map(|p| (p.name.to_owned(), p.circular_dev, p.depends_on))
        .collect())
}

const ROOT: &str = r#"
[workspace]
members = ["a", "b"]
"#;

/// `a` depends on `b`, while `b` dev-depends on `a` with an exact version.
const A: &str = r#"
[package]
name = "a"
version = "0.1.0"

[dependencies]
b = { path = "../b", version = "0.1.0" }
"#;

const B: &str = r#"
[package]
name = "b"
version = "0.1.0"

[dependencies]
serde = "1.0"

[dev-dependencies]
a = { path = "../a", version = "=0.1.0" }
anyhow = "1.0"
"#;

#[test]
fn circular_dev_dependency() -> Result<()> {
    let crates = workspace(&[
        ("Cargo.toml", ROOT),
        ("a/Cargo.toml", A),
        ("b/Cargo.toml", B),
    ])?;

    assert_eq!(
        order(&crates)?,
        [
            (
                String::from("b"),
                vec![dev(None, "a", "a")],
                Vec::<String>::new()
            ),
            (String::from("a"), vec![], vec![String::from("b")]),
        ]
    );

    Ok(())
}

const GROUP_ROOT: &str = r#"
[workspace]
members = ["a", "b", "c", "d", "e"]
"#;

/// A crate named `name` with no dependencies.
fn simple(name: &str, publish: bool) -> String {
    let publish = if publish { "" } else { "publish = false\n" };
    format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n{publish}")
}

/// A workspace where `a`, `b` and `e` are in a version group, with `e` not
/// publishable, and `c` and `d` are in no group.
fn group_workspace() -> Result<(Crates, ResolvedGroups)> {
    let a = simple("a", true);
    let b = simple("b", true);
    let c = simple("c", true);
    let d = simple("d", true);
    let e = simple("e", false);

    let crates = workspace(&[
        ("Cargo.toml", GROUP_ROOT),
        ("a/Cargo.toml", &a),
        ("b/Cargo.toml", &b),
        ("c/Cargo.toml", &c),
        ("d/Cargo.toml", &d),
        ("e/Cargo.toml", &e),
    ])?;

    let known = BTreeSet::from(["a", "b", "c", "d", "e"]);
    let releasable = BTreeSet::from(["a", "b", "c", "d"]);
    let config = [VersionGroup {
        name: None,
        crates: vec![String::from("a"), String::from("b"), String::from("e")],
    }];

    let groups = ResolvedGroups::resolve(&config, &known, &releasable)?;
    Ok((crates, groups))
}

/// The names of the crates selected for publishing, in order.
fn selected(
    crates: &Crates,
    named: &[&str],
    skip: &[&str],
    groups: &ResolvedGroups,
) -> Result<Vec<String>> {
    let named = named.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    let skip = skip.iter().map(|s| (*s).to_owned()).collect::<HashSet<_>>();

    Ok(select(plan(crates)?, &named, &skip, groups)
        .into_iter()
        .map(|p| p.name.to_owned())
        .collect())
}

#[test]
fn named_group_member_publishes_group() -> Result<()> {
    let (crates, groups) = group_workspace()?;

    // The unpublishable `e` is not pulled in.
    assert_eq!(selected(&crates, &["b"], &[], &groups)?, ["a", "b"]);
    assert_eq!(
        selected(&crates, &["a", "c"], &[], &groups)?,
        ["a", "b", "c"]
    );
    assert_eq!(selected(&crates, &["e"], &[], &groups)?, ["a", "b"]);
    Ok(())
}

#[test]
fn skip_wins_over_group() -> Result<()> {
    let (crates, groups) = group_workspace()?;

    assert_eq!(selected(&crates, &["a"], &["b"], &groups)?, ["a"]);
    assert_eq!(selected(&crates, &["a"], &["a"], &groups)?, ["b"]);
    assert_eq!(selected(&crates, &[], &["a"], &groups)?, ["b", "c", "d"]);
    Ok(())
}

#[test]
fn no_group_only_publishes_named() -> Result<()> {
    let (crates, _) = group_workspace()?;
    let groups = ResolvedGroups::default();

    assert_eq!(selected(&crates, &["a"], &[], &groups)?, ["a"]);
    assert_eq!(selected(&crates, &[], &[], &groups)?, ["a", "b", "c", "d"]);
    Ok(())
}

#[test]
fn parse_no_group() {
    use clap::Parser;

    let opts = super::Opts::try_parse_from(["publish", "--no-group", "a"]).unwrap();
    assert!(opts.no_group);
    assert_eq!(opts.crates, ["a"]);

    let opts = super::Opts::try_parse_from(["publish", "a"]).unwrap();
    assert!(!opts.no_group);
}

#[test]
fn crates_outside_group_unaffected() -> Result<()> {
    let (crates, groups) = group_workspace()?;

    assert_eq!(selected(&crates, &["c"], &[], &groups)?, ["c"]);
    assert_eq!(selected(&crates, &["d", "c"], &[], &groups)?, ["c", "d"]);
    assert_eq!(selected(&crates, &[], &[], &groups)?, ["a", "b", "c", "d"]);
    Ok(())
}

/// The crates planned for publishing which are not on `index`, with the crates
/// each depends on.
async fn unpublished_names(
    fs: &Filesystem,
    crates: &Crates,
    index: &Path,
) -> Result<Vec<(String, Vec<String>)>> {
    let index = PublishIndex::open(fs, Some(&format!("file://{}", index.display())))?;
    names(crates, &index).await
}

async fn names(crates: &Crates, index: &PublishIndex) -> Result<Vec<(String, Vec<String>)>> {
    Ok(unpublished(crates, plan(crates)?, index)
        .await?
        .into_iter()
        .map(|p| (p.name.to_owned(), p.depends_on))
        .collect())
}

#[tokio::test]
async fn already_published_is_skipped() -> Result<()> {
    let crates = workspace(&[
        ("Cargo.toml", ROOT),
        ("a/Cargo.toml", A),
        ("b/Cargo.toml", B),
    ])?;

    let (fs, dir) = memory();

    // Nothing is published yet.
    assert_eq!(
        unpublished_names(&fs, &crates, &dir).await?,
        [
            (String::from("b"), vec![]),
            (String::from("a"), vec![String::from("b")]),
        ]
    );

    // `b` is published, `a` only in another version. `a` still depends on
    // `b`, which is not staged and so can't fail.
    write_for_test(&fs, &dir, "b", &[("0.0.1", false), ("0.1.0", false)]);
    write_for_test(&fs, &dir, "a", &[("0.0.1", false)]);

    assert_eq!(
        unpublished_names(&fs, &crates, &dir).await?,
        [(String::from("a"), vec![String::from("b")])]
    );

    // A yanked version can't be published again either.
    write_for_test(&fs, &dir, "a", &[("0.1.0", true)]);
    assert!(unpublished_names(&fs, &crates, &dir).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn already_published_inherited_version() -> Result<()> {
    let crates = workspace(&[
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"a\"]\n[workspace.package]\nversion = \"0.2.0\"\n",
        ),
        (
            "a/Cargo.toml",
            "[package]\nname = \"a\"\nversion.workspace = true\n",
        ),
    ])?;

    let (fs, dir) = memory();
    write_for_test(&fs, &dir, "a", &[("0.1.0", false)]);
    assert_eq!(
        unpublished_names(&fs, &crates, &dir).await?,
        [(String::from("a"), vec![])]
    );

    write_for_test(&fs, &dir, "a", &[("0.1.0", false), ("0.2.0", false)]);
    assert!(unpublished_names(&fs, &crates, &dir).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn failed_lookup_is_planned() -> Result<()> {
    let crates = workspace(&[
        ("Cargo.toml", ROOT),
        ("a/Cargo.toml", A),
        ("b/Cargo.toml", B),
    ])?;

    let (fs, dir) = memory();
    write_for_test(&fs, &dir, "a", &[("0.1.0", false)]);
    // An unreadable index entry for `b`.
    fs.write(dir.join("1/b"), "{")?;

    assert_eq!(
        unpublished_names(&fs, &crates, &dir).await?,
        [(String::from("b"), vec![])]
    );
    Ok(())
}

const REGISTRIES_ROOT: &str = r#"
[workspace]
members = ["*"]

[workspace.package]
publish = false
"#;

/// A crate named `name` with the given `publish` field.
fn with_publish(name: &str, publish: &str) -> String {
    format!("{}{publish}\n", simple(name, true))
}

#[test]
fn only_publishable_crates_are_planned() -> Result<()> {
    let forms = [
        ("absent", ""),
        ("yes", "publish = true"),
        ("no", "publish = false"),
        ("empty", "publish = []"),
        ("one", "publish = [\"internal\"]"),
        ("inherited", "publish.workspace = true"),
    ];

    let plan_with = |root: &str| -> Result<Vec<String>> {
        let mut manifests = vec![Manifest::parse_for_test("Cargo.toml", root)?];

        for (name, publish) in forms {
            let toml = with_publish(name, publish);
            manifests.push(Manifest::parse_for_test(
                &format!("{name}/Cargo.toml"),
                &toml,
            )?);
        }

        let crates = Crates::from_manifests_for_test(manifests);
        Ok(plan(&crates)?
            .into_iter()
            .map(|p| p.name.to_owned())
            .collect())
    };

    assert_eq!(plan_with(REGISTRIES_ROOT)?, ["absent", "yes", "one"]);
    assert_eq!(
        plan_with(&REGISTRIES_ROOT.replace("false", "[]"))?,
        ["absent", "yes", "one"]
    );
    assert_eq!(
        plan_with(&REGISTRIES_ROOT.replace("false", "[\"internal\"]"))?,
        ["absent", "yes", "one", "inherited"]
    );
    Ok(())
}

/// A crate of the same name on crates.io says nothing about whether one for
/// another registry is published.
#[tokio::test]
async fn other_registries_are_not_looked_up_on_crates_io() -> Result<()> {
    let forms = [
        ("absent", ""),
        ("cratesio", "publish = [\"crates-io\"]"),
        ("internal", "publish = [\"internal\"]"),
        ("several", "publish = [\"crates-io\", \"internal\"]"),
        ("inherited", "publish.workspace = true"),
    ];

    let root = REGISTRIES_ROOT.replace("false", "[\"internal\"]");
    let mut manifests = vec![Manifest::parse_for_test("Cargo.toml", &root)?];
    let (fs, dir) = memory();

    for (name, publish) in forms {
        let toml = with_publish(name, publish);
        manifests.push(Manifest::parse_for_test(
            &format!("{name}/Cargo.toml"),
            &toml,
        )?);
        write_for_test(&fs, &dir, name, &[("0.1.0", false)]);
    }

    let crates = Crates::from_manifests_for_test(manifests);

    let mut index = PublishIndex::open(&fs, Some(&dir.display().to_string()))?;
    // An index which is asked for is the one of the registry.
    assert!(names(&crates, &index).await?.is_empty());

    index.is_crates_io = true;
    let planned = names(&crates, &index).await?;
    let planned = planned.iter().map(|(name, _)| name.as_str());
    assert_eq!(
        planned.collect::<Vec<_>>(),
        ["internal", "several", "inherited"]
    );
    Ok(())
}

#[test]
fn strips_only_circular_dev_dependency() -> Result<()> {
    let mut manifest = Manifest::parse_for_test("b/Cargo.toml", B)?;
    let removed = strip_dev_dependencies(paths(), &mut manifest, false, &[dev(None, "a", "a")]);
    assert_eq!(removed.len(), 1);

    let output = manifest.to_toml_string();
    assert!(!output.contains("../a"), "{output}");
    // Other dev-dependencies are kept.
    assert!(output.contains("anyhow = \"1.0\""), "{output}");
    assert!(output.contains("serde = \"1.0\""), "{output}");
    Ok(())
}

#[test]
fn path_only_dev_dependency_is_not_an_edge() -> Result<()> {
    // Cargo strips dev-dependencies without a version when packaging, so this
    // is not a cycle at all.
    let b = r#"
[package]
name = "b"
version = "0.1.0"

[dev-dependencies]
a = { path = "../a" }
"#;

    let crates = workspace(&[
        ("Cargo.toml", ROOT),
        ("a/Cargo.toml", A),
        ("b/Cargo.toml", b),
    ])?;

    assert_eq!(
        order(&crates)?,
        [
            (String::from("b"), vec![], vec![]),
            (String::from("a"), vec![], vec![String::from("b")]),
        ]
    );

    Ok(())
}

#[test]
fn target_tables() -> Result<()> {
    // `a` only depends on `b` through a target table, and the circular
    // dev-dependency of `b` is renamed and in a target table too.
    let a = r#"
[package]
name = "a"
version = "0.1.0"

[target.'cfg(any())'.dependencies]
b = { path = "../b", version = "=0.1.0" }
"#;

    let b = r#"
[package]
name = "b"
version = "0.1.0"

[target.'cfg(unix)'.dev-dependencies]
a2 = { package = "a", path = "../a", version = "0.1.0" }
"#;

    let crates = workspace(&[
        ("Cargo.toml", ROOT),
        ("a/Cargo.toml", a),
        ("b/Cargo.toml", b),
    ])?;

    let circular = vec![dev(Some("cfg(unix)"), "a2", "a")];

    assert_eq!(
        order(&crates)?,
        [
            (String::from("b"), circular.clone(), vec![]),
            (String::from("a"), vec![], vec![String::from("b")]),
        ]
    );

    let mut manifest = Manifest::parse_for_test("b/Cargo.toml", b)?;
    let removed = strip_dev_dependencies(paths(), &mut manifest, false, &circular);
    assert_eq!(removed.len(), 1);
    assert!(!manifest.to_toml_string().contains("a2"));
    Ok(())
}

#[test]
fn keeps_dev_dependencies_outside_of_cycle() -> Result<()> {
    // `c` dev-depends on `a`, which is not part of a cycle with `c`, so only
    // the dev-dependency of `b` which closes the cycle is removed and `c` is
    // published after `a`.
    let root = r#"
[workspace]
members = ["a", "b", "c"]
"#;

    let c = r#"
[package]
name = "c"
version = "0.1.0"

[dev-dependencies]
a = { path = "../a", version = "0.1.0" }
"#;

    let crates = workspace(&[
        ("Cargo.toml", root),
        ("c/Cargo.toml", c),
        ("a/Cargo.toml", A),
        ("b/Cargo.toml", B),
    ])?;

    assert_eq!(
        order(&crates)?,
        [
            (String::from("b"), vec![dev(None, "a", "a")], vec![]),
            (String::from("a"), vec![], vec![String::from("b")]),
            (String::from("c"), vec![], vec![String::from("a")]),
        ]
    );

    Ok(())
}

#[test]
fn runtime_cycle_is_an_error() -> Result<()> {
    let b = r#"
[package]
name = "b"
version = "0.1.0"

[build-dependencies]
a = { path = "../a", version = "0.1.0" }
"#;

    let crates = workspace(&[
        ("Cargo.toml", ROOT),
        ("a/Cargo.toml", A),
        ("b/Cargo.toml", b),
    ])?;
    let error = plan(&crates).err().expect("expected an error");
    assert!(error.to_string().contains("cyclic dependencies"), "{error}");
    Ok(())
}

#[test]
fn manifest_backup_restores() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cargo_toml = dir.path().join("Cargo.toml");
    fs::write(&cargo_toml, B)?;

    let mut manifest = Manifest::parse_for_test("Cargo.toml", B)?;
    strip_dev_dependencies(paths(), &mut manifest, false, &[dev(None, "a", "a")]);

    {
        let _backup = ManifestBackup::replace(&real(), dir.path(), &manifest)?;
        assert_ne!(fs::read_to_string(&cargo_toml)?, B);
        // A second publish while the first one is in progress is refused.
        assert!(ManifestBackup::replace(&real(), dir.path(), &manifest).is_err());
        // Dropped without an explicit restore, like on an error or panic.
    }

    assert_eq!(fs::read_to_string(&cargo_toml)?, B);
    // The backup directory is cleaned up.
    assert!(!dir.path().join("target").exists());
    check_leftover_backup(dir.path())?;
    Ok(())
}

#[test]
fn manifest_backup_keeps_changed_manifest() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cargo_toml = dir.path().join("Cargo.toml");
    fs::write(&cargo_toml, B)?;

    let mut manifest = Manifest::parse_for_test("Cargo.toml", B)?;
    strip_dev_dependencies(paths(), &mut manifest, false, &[dev(None, "a", "a")]);

    let mut backup = ManifestBackup::replace(&real(), dir.path(), &manifest)?;
    fs::write(&cargo_toml, "edited")?;

    let error = backup.restore().unwrap_err().to_string();
    let kept = dir.path().join("target/kick-publish/Cargo.toml.keep");
    assert!(error.contains(&cargo_toml.display().to_string()), "{error}");
    assert!(error.contains(&kept.display().to_string()), "{error}");
    drop(backup);

    assert_eq!(fs::read_to_string(&cargo_toml)?, "edited");
    assert_eq!(fs::read_to_string(&kept)?, B);
    // The next publish is refused until it has been sorted out.
    assert!(check_leftover_backup(dir.path()).is_err());
    Ok(())
}

#[test]
fn leftover_backup_is_detected() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cargo_toml = dir.path().join("Cargo.toml");
    fs::write(&cargo_toml, "modified")?;
    fs::write(dir.path().join("Cargo.toml.keep"), B)?;

    let manifest = Manifest::parse_for_test("Cargo.toml", B)?;
    assert!(check_leftover_backup(dir.path()).is_err());
    assert!(ManifestBackup::replace(&real(), dir.path(), &manifest).is_err());
    // Nothing is touched.
    assert_eq!(fs::read_to_string(&cargo_toml)?, "modified");
    assert_eq!(fs::read_to_string(dir.path().join("Cargo.toml.keep"))?, B);
    Ok(())
}

#[test]
fn already_exists() {
    assert!(is_already_exists(
        "error: crate musli-core@0.1.9 already exists on crates.io index\n",
        "musli-core"
    ));
    assert!(is_already_exists(
        "\x1b[1m\x1b[33mwarning\x1b[0m: crate musli@0.1.9 already exists on crates.io index",
        "musli"
    ));
    assert!(!is_already_exists(
        "error: crate musli-core@0.1.9 already exists on crates.io index",
        "musli"
    ));
    assert!(!is_already_exists("   Uploading musli v0.1.9", "musli"));
}

const MODULE_ROOT: &str = r#"
[workspace]
members = ["module", "plain"]
"#;

const MODULE: &str = r#"
[package]
name = "module"
version = "0.1.0"
include = ["src/**", "trug/module.wasm"]

[lib]
crate-type = ["cdylib", "rlib"]

[package.metadata.trug.module]
abi = 1
wasm = "./trug/module.wasm"
"#;

const PLAIN: &str = r#"
[package]
name = "plain"
version = "0.1.0"

[package.metadata.other]
wasm = "x.wasm"
"#;

fn module_wasm(toml: &str) -> Result<Option<RelativePathBuf>> {
    let manifest = Manifest::parse_for_test("Cargo.toml", toml)?;
    Ok(trug_module_wasm(manifest.ensure_package()?)?)
}

fn with_wasm(wasm: &str) -> String {
    format!("[package]\nname = \"m\"\n\n[package.metadata.trug.module]\nwasm = {wasm}\n")
}

#[test]
fn trug_module_in_workspace() -> Result<()> {
    let crates = workspace(&[
        ("Cargo.toml", MODULE_ROOT),
        ("module/Cargo.toml", MODULE),
        ("plain/Cargo.toml", PLAIN),
    ])?;

    let mut modules = Vec::new();

    for planned in plan(&crates)? {
        let wasm = trug_module_wasm(planned.manifest.ensure_package()?)?;
        modules.push((planned.name.to_owned(), wasm));
    }

    modules.sort();

    assert_eq!(
        modules,
        [
            (
                String::from("module"),
                Some(RelativePathBuf::from("trug/module.wasm"))
            ),
            (String::from("plain"), None),
        ]
    );

    assert_eq!(
        trug_build_args("module"),
        [
            "build",
            "-p",
            "module",
            "--lib",
            "--target",
            "wasm32-unknown-unknown",
            "--release",
            "--config",
            "profile.release.opt-level=\"s\"",
            "--config",
            "profile.release.lto=true",
            "--config",
            "profile.release.codegen-units=1",
            "--message-format",
            "json-render-diagnostics",
        ]
    );

    Ok(())
}

#[test]
fn trug_module_wasm_must_stay_in_crate() -> Result<()> {
    for wasm in [
        "\"../module.wasm\"",
        "\"trug/../../module.wasm\"",
        "\"/tmp/module.wasm\"",
        "\"\"",
        "\".\"",
        "1",
    ] {
        assert!(module_wasm(&with_wasm(wasm)).is_err(), "{wasm}");
    }

    assert_eq!(
        module_wasm(&with_wasm("\"module.wasm\""))?,
        Some(RelativePathBuf::from("module.wasm"))
    );
    Ok(())
}

#[test]
fn finds_wasm_artifact_and_copies_it() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let crate_dir = dir.path().join("module");
    let dep_dir = dir.path().join("dep");
    fs::create_dir_all(&crate_dir)?;
    fs::create_dir_all(&dep_dir)?;
    fs::write(crate_dir.join("Cargo.toml"), MODULE)?;
    fs::write(dep_dir.join("Cargo.toml"), PLAIN)?;

    let built = dir.path().join("module.wasm");
    fs::write(&built, b"\0asm")?;

    let message = |manifest: &Path, filename: &Path| {
        serde_json::json!({
            "reason": "compiler-artifact",
            "manifest_path": manifest,
            "target": { "kind": ["cdylib", "rlib"] },
            "filenames": [dir.path().join("libmodule.rlib"), filename],
        })
        .to_string()
    };

    let messages = [
        message(&dep_dir.join("Cargo.toml"), &dir.path().join("dep.wasm")),
        String::from("not json"),
        message(&crate_dir.join("Cargo.toml"), &built),
        serde_json::json!({ "reason": "build-finished", "success": true }).to_string(),
    ]
    .join("\n");

    let artifact = wasm_artifact(&messages, &crate_dir.join("Cargo.toml"));
    assert_eq!(artifact.as_deref(), Some(built.as_path()));

    let wasm = RelativePathBuf::from("trug/module.wasm");
    let to = copy_wasm(&built, &crate_dir, &wasm)?;
    assert_eq!(to, crate_dir.join("trug").join("module.wasm"));
    assert_eq!(fs::read(&to)?, b"\0asm");

    assert_eq!(
        wasm_artifact(&messages, &dep_dir.join("missing.toml")),
        None
    );
    Ok(())
}

#[test]
fn packaged_wasm_is_listed() {
    let wasm = RelativePathBuf::from("trug/module.wasm");
    let list = ".cargo_vcs_info.json\nCargo.toml\nCargo.toml.orig\nsrc/lib.rs\ntrug/module.wasm\n";
    assert!(is_packaged(list, &wasm));
    assert!(!is_packaged("Cargo.toml\nsrc/lib.rs\n", &wasm));
}

fn git(dir: &Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .args(["-c", "user.name=kick", "-c", "user.email=kick@example.com"])
        .args(args)
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();

    assert!(status.success(), "git {args:?}");
}

#[test]
fn clean_except_trug_wasm() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let crate_dir = root.join("module");
    fs::create_dir_all(crate_dir.join("src"))?;
    fs::write(crate_dir.join("Cargo.toml"), MODULE)?;
    fs::write(crate_dir.join("src/lib.rs"), "")?;
    fs::write(root.join("other.txt"), "")?;

    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "initial"]);

    let g = Git::new(PathBuf::from("git"));
    let scope = fanfare::testing::Recorder::new();
    let wasm = ["trug/module.wasm"];

    // Clean.
    check_clean_except(&scope, &g, &crate_dir, "module", &wasm)?;

    // Only the wasm, untracked and not ignored.
    fs::create_dir_all(crate_dir.join("trug"))?;
    fs::write(crate_dir.join("trug/module.wasm"), b"\0asm")?;
    check_clean_except(&scope, &g, &crate_dir, "module", &wasm)?;

    // Changes outside of the crate don't count.
    fs::write(root.join("other.txt"), "changed")?;
    check_clean_except(&scope, &g, &crate_dir, "module", &wasm)?;

    // Untracked, unstaged and staged changes in the crate do.
    fs::write(crate_dir.join("trug/other.wasm"), b"")?;
    let error = check_clean_except(&scope, &g, &crate_dir, "module", &wasm).unwrap_err();
    assert!(
        error.to_string().contains("module/trug/other.wasm"),
        "{error}"
    );
    assert!(
        error
            .hints()
            .iter()
            .any(|h| h.contains("--allow-dirty module")),
        "{error} (hints: {:?})",
        error.hints()
    );
    fs::remove_file(crate_dir.join("trug/other.wasm"))?;

    fs::write(crate_dir.join("src/lib.rs"), "// changed")?;
    assert!(check_clean_except(&scope, &g, &crate_dir, "module", &wasm).is_err());

    git(root, &["add", "module/src/lib.rs"]);
    let error = check_clean_except(&scope, &g, &crate_dir, "module", &wasm).unwrap_err();
    assert!(error.to_string().contains("module/src/lib.rs"), "{error}");
    Ok(())
}

#[test]
fn clean_except_nested_packages() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("outer");
    let nested = root.join("crates/nested");
    fs::create_dir_all(nested.join("src"))?;
    fs::create_dir_all(root.join("src"))?;
    fs::write(root.join("Cargo.toml"), MODULE)?;
    fs::write(nested.join("Cargo.toml"), MODULE)?;

    git(dir.path(), &["init", "-q"]);
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-q", "-m", "initial"]);

    let g = Git::new(PathBuf::from("git"));
    let scope = fanfare::testing::Recorder::new();

    fs::write(nested.join("Cargo.toml"), "# changed")?;
    fs::write(nested.join("src/new.rs"), "")?;
    check_clean_except(&scope, &g, &root, "outer", &[])?;

    let error = check_clean_except(&scope, &g, &nested, "nested", &[]).unwrap_err();
    let error = error.to_string();
    assert!(error.contains("outer/crates/nested/Cargo.toml"), "{error}");
    assert!(error.contains("outer/crates/nested/src/new.rs"), "{error}");

    fs::write(root.join("crates/loose.txt"), "")?;
    let error = check_clean_except(&scope, &g, &root, "outer", &[]).unwrap_err();
    let error = error.to_string();
    assert!(error.contains("outer/crates/loose.txt"), "{error}");
    assert!(!error.contains("nested"), "{error}");
    Ok(())
}

#[test]
fn waits_for_index() {
    assert!(is_waiting_for_index(
        "note: waiting for foo v1.0.0 to be available at registry `crates-io`"
    ));
    assert!(!is_waiting_for_index(
        "   Uploaded foo v1.0.0 to registry `crates-io`"
    ));
}
