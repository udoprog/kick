use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::thread::{self, JoinHandle};

use clap::Parser;
use fanfare::testing::Outcome;

use crate::cli::WithRepos;
use crate::config::{self, Distribution, Os};
use crate::ctxt::{Ctxt, Paths};
use crate::env::Env;
use crate::error::Result;
use crate::model::{Repo, RepoSource};
use crate::octokit;
use crate::overlay::Overlay;
use crate::repo_sets::RepoSets;
use crate::system::System;
use crate::templates::Templating;
use crate::terminal;

use super::{Command, Opts};

/// A repo whose crate has the version 0.1.0.
fn repo(name: &str, url: Option<&str>) -> Repo {
    let source = RepoSource::Config(name.into());
    Repo::new([source], name.into(), url.map(|url| url.parse().unwrap()))
}

fn github(name: &str) -> Repo {
    repo(name, Some(&format!("https://github.com/example/{name}")))
}

fn discovered(name: &str) -> Repo {
    let url = format!("https://github.com/example/{name}");
    let source = RepoSource::Discovered(String::from("~/src"));
    Repo::new([source], name.into(), Some(url.parse().unwrap()))
}

/// Run `kick gh` with the given arguments as if it was interrupted, so that
/// it stops ahead of the first repo and never contacts GitHub.
fn gh(repos: &[Repo], args: &[&str]) -> Result<()> {
    run(repos, args, None)
}

/// Run `kick gh` with the given arguments against `server`, or as if it was
/// interrupted if there is none.
fn run(repos: &[Repo], args: &[&str], server: Option<&Server>) -> Result<()> {
    run_in(&fanfare::testing::Recorder::new(), repos, args, server)
}

fn run_in(
    scope: &fanfare::Scope,
    repos: &[Repo],
    args: &[&str],
    server: Option<&Server>,
) -> Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");

    for repo in repos {
        let path = repo.path().to_path(&root);
        fs::create_dir_all(&path).unwrap();
        fs::write(
            path.join("Cargo.toml"),
            format!(
                "[package]\nname = \"{}\"\nversion = \"0.1.0\"\n",
                repo.path()
            ),
        )
        .unwrap();
        fs::write(path.join("a.zip"), [7; 20_000]).unwrap();
    }

    let templating = Templating::new().unwrap();
    let defaults = config::defaults();

    let paths = Paths {
        root: &root,
        current: None,
        config: None,
        cache: None,
        redirect: None,
        home: Some(&root),
    };

    let loaded = config::load_all_with(paths, &templating, &defaults, None);
    assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);

    let mut sets = RepoSets::new(dir.path().join("sets"), dir.path().join("tmp-sets")).unwrap();

    let cx = Ctxt {
        term: Arc::new(AtomicBool::new(server.is_none())),
        system: &System::default(),
        git_credentials: &None,
        os: Os::Linux,
        dist: Distribution::Other,
        paths,
        config: &loaded.config,
        repos,
        rustc_version: None,
        warnings: std::sync::Mutex::new(Vec::new()),
        changes: std::sync::Mutex::new(Vec::new()),
        sets: &mut sets,
        env: &Env::new(),
        overlay: Overlay::new(),
    };

    let mut with_repos = WithRepos::new(scope, cx, 1);
    let client = match server {
        Some(server) => octokit::Client::with_url(&server.url).unwrap(),
        None => octokit::Client::new(octokit::Auth::None).unwrap(),
    };
    let opts = Opts::try_parse_from(["gh"].iter().chain(args)).unwrap();

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    runtime.block_on(async {
        match &opts.command {
            Command::Workflows(opts) => {
                super::workflows::entry(opts, &mut with_repos, &client).await
            }
            Command::Trigger(opts) => super::trigger::entry(opts, &mut with_repos, &client).await,
            Command::Release(opts) => super::release::entry(opts, &mut with_repos, &client).await,
            _ => panic!("not a command which changes anything"),
        }
    })
}

struct Request {
    /// The method, path and size of the body.
    line: String,
    body: Vec<u8>,
}

/// Answers each request with the next of the given responses.
struct Server {
    url: String,
    handle: JoinHandle<Vec<Request>>,
}

impl Server {
    fn new(responses: &'static [(u16, &'static str)]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());

        let handle = thread::spawn(move || {
            responses
                .iter()
                .map(|&(status, body)| respond(&listener, status, body))
                .collect()
        });

        Self { url, handle }
    }

    fn requests(self) -> Vec<Request> {
        self.handle.join().unwrap()
    }
}

fn respond(listener: &TcpListener, status: u16, body: &str) -> Request {
    let (stream, _) = listener.accept().unwrap();
    let mut stream = BufReader::new(stream);
    let mut request = String::new();
    stream.read_line(&mut request).unwrap();

    let mut len = 0;

    loop {
        let mut header = String::new();
        stream.read_line(&mut header).unwrap();

        if header.trim().is_empty() {
            break;
        }

        if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
            len = value.trim().parse().unwrap();
        }
    }

    let mut sent = vec![0; len];
    stream.read_exact(&mut sent).unwrap();

    write!(
        stream.get_mut(),
        "HTTP/1.1 {status} Status\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();

    let request = request.trim_end().trim_end_matches(" HTTP/1.1");

    Request {
        line: format!("{request} {len}"),
        body: sent,
    }
}

const RELEASE: &str = r#"{
    "id": 1, "tag_name": "0.1.0", "draft": false, "prerelease": false,
    "target_commitish": "abc", "assets": [{"name": "a.zip", "id": 2}]
}"#;

const RELEASE_ARGS: &[&str] = &["release", "--sha", "abc", "--upload", "*.zip"];

#[test]
fn release_shows_uploads() {
    let server = Server::new(&[
        (404, ""),
        (201, r#"{"object": {"sha": "abc"}}"#),
        (404, ""),
        (201, RELEASE),
        (204, ""),
        (201, r#"{"name": "a.zip", "id": 3}"#),
    ]);

    let repos = [github("alpha")];
    let (result, shown) = terminal::capture(0, |scope| {
        run_in(scope, &repos, RELEASE_ARGS, Some(&server))
    });
    result.unwrap();

    let task = shown.group("gh release").task("~/alpha");
    assert_eq!(task.result(), Some("released 0.1.0 with 1 asset uploaded"));
    assert_eq!(task.step("tagging 0.1.0").result(), Some("created"));
    assert_eq!(task.step("uploading a.zip").result(), Some("20.0 kB"));

    let requests = server.requests();
    let repo = "/repos/example/alpha";

    let expected = [
        format!("GET {repo}/git/refs/tags%2F0.1.0 0"),
        format!("POST {repo}/git/refs "),
        format!("GET {repo}/releases 0"),
        format!("POST {repo}/releases "),
        format!("DELETE {repo}/releases/assets/2 0"),
        format!("POST {repo}/releases/1/assets?name=a.zip 20000"),
    ];

    assert_eq!(requests.len(), expected.len());

    for (request, expected) in requests.iter().zip(&expected) {
        let line = &request.line;
        assert!(line.starts_with(expected), "{line} != {expected}");
    }

    assert_release_request(&requests[3]);
}

/// GitHub refuses a `target_commitish` whose workflows differ from the default
/// branch unless the token may modify workflows, which `GITHUB_TOKEN` can't.
fn assert_release_request(request: &Request) {
    let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
    assert_eq!(body["tag_name"], "0.1.0");
    assert_eq!(body.get("target_commitish"), None);
}

const RELEASES: &str = r#"[{
    "id": 1, "tag_name": "0.1.0", "draft": false, "prerelease": false,
    "target_commitish": "main", "assets": []
}]"#;

#[test]
fn trigger_prints_what_was_triggered() {
    let server = Server::new(&[(204, "")]);

    let repos = [github("alpha")];
    let args = ["trigger", "ci", "--ref", "main", "-f", "who=you"];
    let (result, shown) = terminal::capture(0, |scope| run_in(scope, &repos, &args, Some(&server)));
    result.unwrap();

    let task = shown.group("gh trigger").task("~/alpha");
    assert_eq!(task.outcome(), Outcome::Ok);
    assert_eq!(
        shown.list().items(),
        ["~/alpha: Triggered workflow `ci.yml` on `main` with who=you"]
    );

    let requests = server.requests();
    let expected = "POST /repos/example/alpha/actions/workflows/ci.yml/dispatches ";
    assert!(
        requests[0].line.starts_with(expected),
        "{}",
        requests[0].line
    );
}

#[test]
fn unchanged_release_is_not_updated() {
    let server = Server::new(&[(200, r#"{"object": {"sha": "abc"}}"#), (200, RELEASES)]);

    let repos = [github("alpha")];
    run(&repos, &["release", "--sha", "abc"], Some(&server)).unwrap();

    let requests = server.requests();
    assert!(requests.iter().all(|r| r.line.starts_with("GET ")));
}

#[test]
fn changed_release_is_updated() {
    let server = Server::new(&[
        (200, r#"{"object": {"sha": "abc"}}"#),
        (200, RELEASES),
        (200, RELEASE),
    ]);

    let repos = [github("alpha")];
    let args = ["release", "--sha", "abc", "--draft"];
    run(&repos, &args, Some(&server)).unwrap();

    let requests = server.requests();
    let update = &requests[2];
    let expected = "PATCH /repos/example/alpha/releases/1 ";
    assert!(update.line.starts_with(expected), "{}", update.line);
    assert_release_request(update);
}

#[test]
fn failed_upload_stands_out() {
    let server = Server::new(&[
        (200, r#"{"object": {"sha": "abc"}}"#),
        (404, ""),
        (201, RELEASE),
        (204, ""),
        (500, "no room"),
    ]);

    let repos = [github("alpha")];
    let (_, shown) = terminal::capture(0, |scope| {
        run_in(scope, &repos, RELEASE_ARGS, Some(&server))
    });

    let task = shown.group("gh release").task("~/alpha");
    assert_eq!(task.outcome(), Outcome::Failed);
    assert_eq!(task.step("tagging 0.1.0").result(), Some("up to date"));
    assert_eq!(task.step("uploading a.zip").outcome(), Outcome::Failed);
    assert_eq!(task.causes(), ["500 Internal Server Error: no room"]);

    server.requests();
}

#[tokio::test]
async fn download_reports_what_is_received() {
    let server = Server::new(&[(200, "hello")]);
    let client = octokit::Client::with_url(&server.url).unwrap();
    let mut reported = Vec::new();

    let bytes = client
        .download(&server.url, |done, total| reported.push((done, total)))
        .await
        .unwrap();

    assert_eq!(bytes, b"hello");
    assert_eq!(reported.first(), Some(&(0, Some(5))));
    assert_eq!(reported.last(), Some(&(5, Some(5))));
}

fn error(repos: &[Repo], args: &[&str]) -> String {
    gh(repos, args).unwrap_err().report()
}

fn allow<'a>(args: &[&'a str], phrase: &'a str) -> Vec<&'a str> {
    [args, &["--allow-dangerous", phrase]].concat()
}

const COMMANDS: &[(&[&str], &str)] = &[
    (&["release"], "release-2-repos"),
    (&["trigger", "ci"], "trigger-2-repos"),
    (&["workflows", "--disable"], "disable-workflows-in-2-repos"),
];

#[test]
fn more_than_one_repo_needs_exact_phrase() {
    let repos = [github("alpha"), github("beta")];

    for &(args, phrase) in COMMANDS {
        let pass = format!("\n\nHint: pass `--allow-dangerous {phrase}` to go ahead\n");

        let error = self::error(&repos, args);
        assert!(error.starts_with("Error: Refusing to "), "{error}");
        assert!(error.ends_with(&pass), "{error}");

        for wrong in [phrase.replace('2', "3"), phrase.replace("-2-repos", "")] {
            let error = self::error(&repos, &allow(args, &wrong));
            assert!(error.contains("is not the phrase needed"), "{error}");
            assert!(error.ends_with(&pass), "{error}");
        }

        gh(&repos, &allow(args, phrase)).unwrap();
    }
}

#[test]
fn one_repo_needs_no_phrase() {
    for &(args, _) in COMMANDS {
        gh(&[github("alpha")], args).unwrap();
    }

    let args = ["release", "--upload", "dist/*", "--github-action"];
    gh(&[github("alpha")], &args).unwrap();
}

#[test]
fn only_selected_repos_on_github_count() {
    let disabled = github("gamma");
    disabled.disable();

    let mut repos = vec![
        github("alpha"),
        repo("local", None),
        repo("other", Some("https://example.com/example/other")),
        disabled,
    ];

    for &(args, _) in COMMANDS {
        gh(&repos, args).unwrap();
    }

    repos.push(github("beta"));

    for &(args, phrase) in COMMANDS {
        let error = self::error(&repos, args);
        assert!(error.contains(phrase), "{error}");

        for name in ["local", "other", "gamma"] {
            assert!(!error.contains(name), "{error}");
        }
    }
}

#[test]
fn listing_and_enabling_workflows_never_ask() {
    let repos = [github("alpha"), github("beta")];

    for args in [
        &["workflows"][..],
        &["workflows", "--list"],
        &["workflows", "--enable"],
        &["workflows", "--list", "--enable"],
    ] {
        gh(&repos, args).unwrap();
    }

    for args in [
        &["workflows", "--list", "--disable"][..],
        &["workflows", "--enable", "--disable"],
    ] {
        assert!(gh(&repos, args).is_err());
    }
}

#[test]
fn refusal_lists_what_would_happen() {
    let repos = [github("alpha"), discovered("beta")];

    assert_eq!(
        error(&repos, &["release"]),
        "Error: Refusing to create or update releases in 2 repos on GitHub:\n  \
         ~/alpha: example/alpha, tag 0.1.0\n  \
         ~/beta (found through `discover`): example/beta, tag 0.1.0\n\n\
         Hint: pass `--allow-dangerous release-2-repos` to go ahead\n"
    );

    let error = self::error(&repos, &["release", "--version", "v1.2.0", "--delete"]);
    assert!(
        error.contains("alpha: example/alpha, tag v1.2.0, deletes its existing release\n"),
        "{error}"
    );

    assert_eq!(
        self::error(&repos, &["trigger", "ci"]),
        "Error: Refusing to trigger a workflow in 2 repos on GitHub:\n  \
         ~/alpha: example/alpha, `ci.yml` on its default branch\n  \
         ~/beta (found through `discover`): example/beta, `ci.yml` on its default branch\n\n\
         Hint: pass `--allow-dangerous trigger-2-repos` to go ahead\n"
    );

    let error = self::error(&repos, &["trigger", "ci", "--ref", "next"]);
    assert!(
        error.contains("example/alpha, `ci.yml` on `next`\n"),
        "{error}"
    );

    assert_eq!(
        self::error(&repos, &["workflows", "--disable"]),
        "Error: Refusing to disable every workflow in 2 repos on GitHub:\n  \
         ~/alpha: example/alpha\n  \
         ~/beta (found through `discover`): example/beta\n\n\
         Hint: pass `--allow-dangerous disable-workflows-in-2-repos` to go ahead\n"
    );
}
