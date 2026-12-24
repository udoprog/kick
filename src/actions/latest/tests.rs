use std::path::Path;
use std::process::Command;

use bstr::BStr;
use chrono::{TimeDelta, TimeZone, Utc};
use fanfare::testing::Recorder;
use nondestructive::yaml;

use super::{
    CACHE_FILE, CACHE_VERSION, CacheFile, Entry, Latest, Options, Tally, failure_warnings,
    parse_uses, read_cache, refresh, write_cache,
};
use crate::testing::{memory, real};

fn latest(refs: &[&str]) -> Latest {
    Latest::from_refs(refs.iter().map(|r| BStr::new(r.as_bytes())))
}

fn get<'a>(out: &'a super::LatestVersions, name: &str) -> Option<&'a Latest> {
    Some(&out.entries.get(name)?.latest)
}

fn some(s: &str) -> Option<String> {
    Some(s.to_owned())
}

#[test]
fn parse_uses_forms() {
    assert_eq!(
        parse_uses("actions/checkout@v4"),
        Some(("actions/checkout", "v4"))
    );
    assert_eq!(
        parse_uses("github/codeql-action/init@v3.1.0"),
        Some(("github/codeql-action", "v3.1.0"))
    );
    assert_eq!(
        parse_uses("owner/repo/.github/workflows/ci.yml@main"),
        Some(("owner/repo", "main"))
    );
    assert_eq!(parse_uses("./.github/actions/local"), None);
    assert_eq!(parse_uses("docker://alpine:3.8"), None);
    assert_eq!(parse_uses("actions/checkout"), None);
    assert_eq!(parse_uses("actions/checkout@"), None);
    assert_eq!(parse_uses("checkout@v4"), None);
    assert_eq!(parse_uses("actions/checkout@${{ matrix.v }}"), None);
}

#[test]
fn tally_workflow() {
    let doc = yaml::from_slice(
        r#"
name: CI
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
    - uses: actions/checkout@v4
    - uses: dtolnay/rust-toolchain@stable
    - run: cargo test
    - uses: ./.github/actions/local
    - uses: docker://alpine:3.8
    - uses: actions/checkout@v4.1.2
  reuse:
    uses: udoprog/workflows/.github/workflows/ci.yml@main
"#,
    )
    .unwrap();

    let mut tally = Tally::default();
    tally.add_workflow(&doc);

    let actions = tally
        .actions
        .iter()
        .map(|(k, v)| (k.as_str(), v.iter().map(String::as_str).collect::<Vec<_>>()))
        .collect::<Vec<_>>();

    assert_eq!(
        actions,
        [
            ("actions/checkout", vec!["v4", "v4.1.2"]),
            ("dtolnay/rust-toolchain", vec!["stable"]),
            ("udoprog/workflows", vec!["main"]),
        ]
    );
}

#[test]
fn latest_major_and_semver() {
    let l = latest(&[
        "refs/heads/main",
        "refs/tags/v1",
        "refs/tags/v10",
        "refs/tags/v9",
        "refs/heads/v11",
        "refs/tags/v1.2.3",
        "refs/tags/v10.0.0",
        "refs/tags/v10.1.0-rc.1",
        "refs/tags/v2.0.0+build",
        "refs/tags/release-20",
        "refs/pull/1/head",
    ]);

    assert_eq!(l.major, some("v11"));
    assert_eq!(l.semver, some("v10.0.0"));
}

#[test]
fn latest_semver_without_prefix() {
    let l = latest(&["refs/tags/1.2.3", "refs/tags/1.10.0", "refs/tags/1.9.9"]);
    assert_eq!(l.major, None);
    assert_eq!(l.semver, some("1.10.0"));
}

#[test]
fn latest_semver_prefers_tags_and_v_prefix() {
    let l = latest(&["refs/heads/v1.0.0", "refs/tags/1.0.0", "refs/tags/v1.0.0"]);
    assert_eq!(l.semver, some("v1.0.0"));
    let l = latest(&["refs/tags/v1.0.0", "refs/tags/1.0.0", "refs/heads/v1.0.0"]);
    assert_eq!(l.semver, some("v1.0.0"));
    let l = latest(&["refs/heads/v1.0.0", "refs/tags/1.0.0"]);
    assert_eq!(l.semver, some("1.0.0"));
}

#[test]
fn upgrade_keeps_ref_style() {
    let l = latest(&["refs/tags/v5", "refs/tags/v5.1.0", "refs/tags/v4.2.2"]);

    assert_eq!(l.upgrade("v4"), Some("v5"));
    assert_eq!(l.upgrade("v4.1.2"), Some("v5.1.0"));
    assert_eq!(l.upgrade("4.1.2"), Some("v5.1.0"));
    assert_eq!(l.upgrade("v5"), None);
    assert_eq!(l.upgrade("v5.1.0"), None);
    // Never downgraded.
    assert_eq!(l.upgrade("v6"), None);
    assert_eq!(l.upgrade("v5.2.0"), None);
    // Neither majors nor full semver.
    assert_eq!(l.upgrade("main"), None);
    assert_eq!(l.upgrade("stable"), None);
    assert_eq!(l.upgrade("v4.1"), None);
    assert_eq!(l.upgrade("v5.2.0-rc.1"), None);
    assert_eq!(l.upgrade("8e5e7e5ab8b370d6c329ec480221332ada57f0ab"), None);

    // Only the kind of version the ref names is used.
    let majors = latest(&["refs/tags/v5"]);
    assert_eq!(majors.upgrade("v4"), Some("v5"));
    assert_eq!(majors.upgrade("v4.1.2"), None);

    let semvers = latest(&["refs/tags/v5.1.0"]);
    assert_eq!(semvers.upgrade("v4"), None);
    assert_eq!(semvers.upgrade("v4.1.2"), Some("v5.1.0"));
}

#[test]
fn latest_ignores_malformed() {
    let l = latest(&[
        "refs/tags/v",
        "refs/tags/v1x",
        "refs/tags/v-1",
        "refs/tags/v1.2",
        "refs/tags/01.2.3",
        "refs/tags/v99999999999999999999999",
    ]);
    assert_eq!(l, Latest::default());
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?} failed");
}

/// Create a fixture action repo at `<root>/<name>` with the given tags and
/// branches.
fn fixture(root: &Path, name: &str, tags: &[&str], branches: &[&str]) {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    git(&dir, &["init", "-q", "-b", "main"]);
    git(&dir, &["commit", "-q", "--allow-empty", "-m", "init"]);

    for tag in tags {
        git(&dir, &["tag", "-a", "-m", tag, tag]);
    }

    for branch in branches {
        git(&dir, &["branch", branch]);
    }
}

fn names(names: &[&str]) -> Tally {
    let mut tally = Tally::default();

    for name in names {
        tally
            .actions
            .entry((*name).to_owned())
            .or_default()
            .insert(String::from("v1"));
    }

    tally
}

#[test]
fn refresh_from_fixture_repos() {
    let remotes = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let fs = real();

    fixture(
        remotes.path(),
        "acme/setup",
        &["v1", "v1.0.0", "v2.1.0", "v3.0.0-beta.1"],
        &["v2"],
    );
    fixture(remotes.path(), "acme/plain", &["0.1.0"], &[]);

    let base = format!("file://{}", remotes.path().display());
    let now = Utc.with_ymd_and_hms(2026, 11, 28, 12, 0, 0).unwrap();

    let options = Options {
        fs: &fs,
        dir: cache.path().join("actions"),
        base: &base,
        now,
        force: false,
    };

    let out = refresh(
        &Recorder::new(),
        &options,
        names(&["acme/setup", "acme/plain", "acme/missing"]),
    )
    .unwrap();

    assert_eq!(
        get(&out, "acme/setup"),
        Some(&Latest {
            major: some("v2"),
            semver: some("v2.1.0"),
        })
    );
    assert_eq!(
        get(&out, "acme/plain"),
        Some(&Latest {
            major: None,
            semver: some("0.1.0"),
        })
    );
    assert_eq!(get(&out, "acme/missing"), None);
    assert_eq!(
        out.failed.keys().map(String::as_str).collect::<Vec<_>>(),
        ["acme/missing"]
    );
    assert_eq!(out.refreshed.len(), 3);

    let cached = read_cache(&fs, &options.dir.join(CACHE_FILE));
    assert_eq!(cached.version, CACHE_VERSION);
    assert_eq!(cached.actions.len(), 2);
    assert_eq!(cached.actions["acme/setup"].fetched_at, now);

    // A new version within the max age is not seen.
    git(&remotes.path().join("acme/setup"), &["tag", "v3"]);

    let options = Options {
        now: now + TimeDelta::hours(1),
        ..options
    };

    let out = refresh(&Recorder::new(), &options, names(&["acme/setup"])).unwrap();
    assert!(out.refreshed.is_empty());
    assert_eq!(get(&out, "acme/setup").unwrap().major, some("v2"));

    // Once it is older, it is.
    let options = Options {
        now: now + TimeDelta::hours(25),
        ..options
    };

    let out = refresh(&Recorder::new(), &options, names(&["acme/setup"])).unwrap();
    assert_eq!(out.refreshed.len(), 1);
    assert_eq!(get(&out, "acme/setup").unwrap().major, some("v3"));

    // Forcing looks it up regardless.
    let options = Options {
        force: true,
        ..options
    };

    let out = refresh(&Recorder::new(), &options, names(&["acme/setup"])).unwrap();
    assert_eq!(out.refreshed.len(), 1);

    // Entries for other actions are kept.
    let cached = read_cache(&fs, &options.dir.join(CACHE_FILE));
    assert!(cached.actions.contains_key("acme/plain"));
}

#[test]
fn refresh_keeps_cached_entry_on_failure() {
    let remotes = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let fs = real();
    let dir = cache.path().join("actions");
    let now = Utc.with_ymd_and_hms(2026, 11, 28, 12, 0, 0).unwrap();

    let old = Entry {
        latest: Latest {
            major: some("v4"),
            semver: some("v4.2.2"),
        },
        fetched_at: now - TimeDelta::days(3),
    };

    let mut file = CacheFile {
        version: CACHE_VERSION,
        ..CacheFile::default()
    };

    file.actions.insert(String::from("acme/gone"), old.clone());
    write_cache(&fs, &dir.join(CACHE_FILE), &file).unwrap();

    let base = format!("file://{}", remotes.path().display());

    let options = Options {
        fs: &fs,
        dir: dir.clone(),
        base: &base,
        now,
        force: false,
    };

    let out = refresh(&Recorder::new(), &options, names(&["acme/gone"])).unwrap();
    assert!(out.failed.contains_key("acme/gone"));
    assert_eq!(out.entries.get("acme/gone"), Some(&old));
    assert_eq!(
        read_cache(&fs, &dir.join(CACHE_FILE)).actions["acme/gone"],
        old
    );
}

/// Offline, actions fall back to what is cached, and those never cached are
/// left alone.
#[test]
fn offline_falls_back_to_cache() {
    let remotes = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let fs = real();
    let dir = cache.path().join("actions");
    let now = Utc.with_ymd_and_hms(2026, 11, 28, 12, 0, 0).unwrap();

    let mut file = CacheFile {
        version: CACHE_VERSION,
        ..CacheFile::default()
    };

    file.actions.insert(
        String::from("acme/cached"),
        Entry {
            latest: Latest {
                major: some("v4"),
                semver: some("v4.2.2"),
            },
            fetched_at: now - TimeDelta::days(3),
        },
    );

    write_cache(&fs, &dir.join(CACHE_FILE), &file).unwrap();

    // Neither exists, so both lookups fail like they would offline.
    let base = format!("file://{}", remotes.path().display());

    let options = Options {
        fs: &fs,
        dir,
        base: &base,
        now,
        force: false,
    };

    let out = refresh(
        &Recorder::new(),
        &options,
        names(&["acme/cached", "acme/never"]),
    )
    .unwrap();
    assert_eq!(out.failed.len(), 2);

    let warnings = failure_warnings(&out);
    assert_eq!(warnings.len(), 2);
    assert!(
        warnings[0].starts_with(
            "acme/cached: Failed to look up the latest version, using the one cached at 2026-11-25 12:00 UTC: "
        ),
        "{}",
        warnings[0]
    );
    assert!(
        warnings[1]
            .starts_with("acme/never: Failed to look up the latest version, not upgrading it: "),
        "{}",
        warnings[1]
    );

    let mut actions = crate::actions::Actions::default();
    actions.cached(&out);

    assert_eq!(
        actions.outdated("acme/cached@v3").map(|(_, uses)| uses),
        Some(String::from("acme/cached@v4"))
    );
    assert_eq!(actions.outdated("acme/never@v1"), None);
}

#[test]
fn unreadable_cache_is_empty() {
    let (fs, dir) = memory();
    let path = dir.join(CACHE_FILE);
    fs.write(&path, b"{ not json").unwrap();
    assert!(read_cache(&fs, &path).actions.is_empty());
    fs.write(&path, br#"{"version": 999, "actions": {}}"#)
        .unwrap();
    assert_eq!(read_cache(&fs, &path).version, 0);
}

#[test]
fn cache_file_format() {
    let now = Utc.with_ymd_and_hms(2026, 11, 28, 12, 0, 0).unwrap();

    let mut file = CacheFile {
        version: CACHE_VERSION,
        ..CacheFile::default()
    };

    file.actions.insert(
        String::from("actions/checkout"),
        Entry {
            latest: Latest {
                major: some("v4"),
                semver: some("v4.2.2"),
            },
            fetched_at: now,
        },
    );

    let json = serde_json::to_value(&file).unwrap();

    assert_eq!(
        json,
        serde_json::json!({
            "version": 1,
            "actions": {
                "actions/checkout": {
                    "major": "v4",
                    "semver": "v4.2.2",
                    "fetched_at": "2026-11-28T12:00:00Z",
                }
            }
        })
    );
}
