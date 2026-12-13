use std::collections::{BTreeMap, VecDeque};
use std::io::Write;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::ExitStatus;
use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use relative_path::RelativePath;

use crate::cli::WithRepos;
use crate::config::{self, Distribution, Os};
use crate::ctxt::{Ctxt, Paths};
use crate::env::Env;
use crate::model::{Repo, RepoSource};
use crate::overlay::Overlay;
use crate::process::{Command, MergedOutput};
use crate::repo_sets::RepoSets;
use crate::rstr::{RStr, RString};
use crate::shell::Shell;
use crate::system::{Generic, System};
use crate::templates::Templating;
use crate::tui::{self, CommandOutput};
use crate::workflows::{Matrix, Step};

use super::host::Host;
use super::{Batch, Record, Run, RunOn, Session, SessionConfig, build_steps};

/// Commands which end with the given exit codes after printing something, in
/// the order they are run.
#[derive(Default)]
struct Fake {
    results: Mutex<VecDeque<(i32, &'static str)>>,
    /// The scripts which were written and the programs which were run.
    ran: Mutex<Vec<String>>,
}

impl Fake {
    fn new(results: &[(i32, &'static str)]) -> Arc<Self> {
        Arc::new(Self {
            results: Mutex::new(results.iter().copied().collect()),
            ran: Mutex::default(),
        })
    }

    fn run(&self, command: &Command) -> MergedOutput {
        let program = command.command.to_string_lossy().into_owned();
        self.ran.lock().unwrap().push(program);
        let (code, output) = self.results.lock().unwrap().pop_front().unwrap();

        MergedOutput {
            status: ExitStatus::from_raw(code << 8),
            output: output.as_bytes().to_vec(),
        }
    }
}

impl Host for Fake {
    fn prepare(&self, _: &Run, script: Option<(&Path, &RStr)>) -> Result<()> {
        if let Some((_, script)) = script {
            let script = script.to_exposed().into_owned();
            self.ran.lock().unwrap().push(script);
        }

        Ok(())
    }

    fn status(&self, command: &mut Command) -> Result<ExitStatus> {
        Ok(self.run(command).status)
    }

    fn output(&self, command: &mut Command, tee: Option<CommandOutput>) -> Result<MergedOutput> {
        let output = self.run(command);

        if let Some(mut tee) = tee {
            tee.write_all(&output.output)?;
        }

        Ok(output)
    }
}

/// Run over the given repos as `kick run` does, returning what is shown and
/// what is recorded.
fn run(
    verbose: u8,
    repos: &[&str],
    host: &Arc<Fake>,
    configure: impl Fn(&mut SessionConfig<'_, '_>),
    batch: impl Fn(&SessionConfig<'_, '_>) -> Batch,
) -> (String, String) {
    let root = Path::new("/nonexistent");
    let templating = Templating::new().unwrap();
    let defaults = config::defaults();

    let paths = Paths {
        root,
        current: Some(RelativePath::new("")),
        config: None,
        cache: Some(Path::new("/nonexistent/cache")),
        redirect: None,
        home: None,
    };

    let loaded = config::load_all_with(paths, &templating, &defaults, None);
    let mut sets = RepoSets::new(root.join("sets"), root.join("tmp-sets")).unwrap();

    let repos = repos
        .iter()
        .map(|&repo| Repo::new([RepoSource::Config(repo.into())], repo.into(), None))
        .collect::<Vec<_>>();

    let mut system = System::default();
    system.bash.push(Generic::new("bash".into()));

    let cx = Ctxt {
        term: Arc::new(AtomicBool::new(false)),
        system: &system,
        git_credentials: &None,
        os: Os::Linux,
        dist: Distribution::Other,
        paths,
        config: &loaded.config,
        repos: &repos,
        rustc_version: None,
        warnings: Mutex::default(),
        changes: Mutex::default(),
        sets: &mut sets,
        env: &Env::new(),
        overlay: Overlay::new(),
    };

    let alone = repos.len() == 1;
    let mut with_repos = WithRepos::new(cx, 1);
    let mut recorded = Vec::new();

    let body = async |cx: &Ctxt<'_>, repo: &Repo| {
        let mut c = SessionConfig::new(cx, cx.to_path(repo.path()), Shell::Bash);
        c.set_alone(alone);
        c.verbose = verbose;
        c.process_id = 1;
        configure(&mut c);

        let mut session = Session::new(&c);
        session.host = host.clone();

        let mut record = Record::default();
        let result = batch(&c).commit(&mut record, &c, &mut session).await;
        (record, result)
    };

    let mut report = |(record, result): (Record, Result<()>)| {
        recorded.extend(record.into_bytes());
        result
    };

    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();

    let (result, shown) = runtime.block_on(tui::capture_async(verbose, async {
        tui::lines_to_stdout();

        if alone {
            with_repos
                .run_direct_async("run", "", async |cx, repo| report(body(cx, repo).await))
                .await
        } else {
            with_repos
                .run_async("run", "", async |cx, repo| Ok(body(cx, repo).await), report)
                .await
        }
    }));

    result.unwrap();
    (shown, String::from_utf8(recorded).unwrap())
}

fn command(args: &'static [&'static str]) -> impl Fn(&SessionConfig<'_, '_>) -> Batch {
    move |_| Batch::command(Os::Linux, "git", args.iter().copied())
}

fn step(name: Option<&str>, script: &str) -> Step {
    Step {
        name: name.map(str::to_owned),
        run: Some(script.to_owned()),
        ..Step::default()
    }
}

/// The job `ci / test` with the steps returned by `steps`.
fn job(steps: impl Fn() -> Vec<Step>) -> impl Fn(&SessionConfig<'_, '_>) -> Batch {
    move |c| {
        let steps = steps().into_iter().map(Rc::new).collect::<Vec<_>>();
        let steps = build_steps(c, None, None, None, &steps, None).unwrap();

        Batch::new(
            RunOn::Same,
            Os::Linux,
            vec![steps],
            None::<Matrix>,
            Some(String::from("ci / test")),
        )
    }
}

#[test]
fn command_and_what_it_prints() {
    let host = Fake::new(&[(0, " M a\n M b\n")]);
    let (shown, recorded) = run(0, &["."], &host, |_| {}, command(&["status", "a b"]));

    assert_eq!(
        shown,
        "          $ git status 'a b'\n\
         \x20         │  M a\n\
         \x20         │  M b\n\
         \x20         └ exit code 0 in 0.0s\n\
         ✓   0.0s  run\n"
    );

    assert_eq!(recorded, "$ git status 'a b'\n M a\n M b\n└ exit code 0\n");
}

#[test]
fn command_over_several_repos() {
    let host = Fake::new(&[(0, "one\n"), (2, "two")]);
    let (shown, _) = run(0, &["a", "long"], &host, |_| {}, command(&["status"]));

    assert_eq!(
        shown,
        "          a     $ git status\n\
         \x20         a     │ one\n\
         \x20         a     └ exit code 0 in 0.0s\n\
         ✓   0.0s  a     run  1/2\n\
         \x20         long  $ git status\n\
         \x20         long  │ two\n\
         \x20         long  └ exit code 2 in 0.0s\n\
         ✗   0.0s  long  run  2/2 · exit code 2\n"
    );
}

#[test]
fn verbose_command_tells_directory_and_environment() {
    let host = Fake::new(&[(0, "")]);
    let configure = |c: &mut SessionConfig<'_, '_>| c.set_env("KEY", "a b");
    let (shown, _) = run(1, &["a"], &host, configure, command(&["status"]));

    assert_eq!(
        shown,
        "          a  $ (cd a && KEY='a b' GIT_PAGER=cat PAGER=cat git status)\n\
         \x20         a  └ exit code 0 in 0.0s\n\
         ✓   0.0s  a  run\n"
    );
}

#[test]
fn long_lines_are_left_whole() {
    let line: &'static str = Box::leak("x".repeat(5000).into_boxed_str());
    let host = Fake::new(&[(0, line)]);
    let (shown, _) = run(0, &["a"], &host, |_| {}, command(&["show"]));
    let expected = format!("          a  │ {line}\n");
    assert!(shown.contains(&expected), "{shown:?}");
}

fn steps() -> Vec<Step> {
    vec![
        step(Some("Build"), "cargo build\n\ncargo doc\n"),
        Step {
            condition: Some(String::from("false")),
            ..step(Some("Publish"), "cargo publish")
        },
        step(None, "apt install gcc"),
        step(None, "cargo test"),
        step(None, "never"),
    ]
}

#[test]
fn job_and_its_steps() {
    let host = Fake::new(&[(0, "built\n"), (101, "FAILED\n")]);
    let (shown, recorded) = run(0, &["."], &host, |_| {}, job(steps));

    assert_eq!(
        shown,
        "          $ cargo build\n\
         \x20         $ cargo doc\n\
         \x20         └ exit code 0 in 0.0s\n\
         ✓   0.0s  ci / test › Build · exit code 0\n\
         ○         ci / test › Publish · skipped: if: false\n\
         ○         ci / test › apt install gcc · skipped: incompatible with distro\n\
         \x20         $ cargo test\n\
         \x20         │ FAILED\n\
         \x20         └ exit code 101 in 0.0s\n\
         ✗   0.0s  ci / test › cargo test · exit code 101\n\
         ✗   0.0s  ci / test · failed\n\
         ✗   0.0s  run · failed\n"
    );

    assert_eq!(
        recorded,
        "$ cargo build\n\
         $ cargo doc\n\
         └ exit code 0\n\
         ○ Publish · skipped: if: false\n\
         ○ apt install gcc · skipped: incompatible with distro\n\
         $ cargo test\n\
         FAILED\n\
         └ exit code 101\n"
    );

    assert_eq!(
        *host.ran.lock().unwrap(),
        ["cargo build\n\ncargo doc\n", "bash", "cargo test", "bash"]
    );
}

#[test]
fn verbose_job_shows_what_is_printed() {
    let host = Fake::new(&[(0, "built\n")]);
    let steps = || vec![step(Some("Build"), "cargo build")];
    let (shown, _) = run(1, &["."], &host, |_| {}, job(steps));

    assert_eq!(
        shown,
        "          $ cargo build\n\
         \x20         │ built\n\
         \x20         └ exit code 0 in 0.0s\n\
         ✓   0.0s  ci / test › Build · exit code 0\n\
         ✓   0.0s  ci / test · 1 step run\n\
         ✓   0.0s  run\n"
    );
}

#[test]
fn more_verbose_job_shows_what_runs_the_script() {
    let host = Fake::new(&[(0, "")]);
    let steps = || vec![step(None, "cargo build")];
    let (shown, _) = run(2, &["."], &host, |_| {}, job(steps));

    let command = shown.lines().next().unwrap();
    assert!(command.starts_with("          $ GITHUB_ENV="), "{shown}");

    assert!(
        command.ends_with("bash -i /nonexistent/cache/scripts/kick-1-0.bash"),
        "{shown}"
    );

    assert!(
        shown.contains("          │ # bash script:\n          │ cargo build\n"),
        "{shown}"
    );
}

#[test]
fn dry_run_shows_commands_without_running_them() {
    let host = Fake::new(&[]);
    let configure = |c: &mut SessionConfig<'_, '_>| c.dry_run = true;
    let steps = || vec![step(Some("Build"), "cargo build")];
    let (shown, _) = run(0, &["."], &host, configure, job(steps));

    assert_eq!(
        shown,
        "          $ cargo build\n\
         ○         ci / test › Build · skipped: dry run\n\
         ✓   0.0s  ci / test · nothing run, 1 skipped\n\
         ✓   0.0s  run\n"
    );

    let (shown, _) = run(0, &["."], &host, configure, command(&["push"]));

    assert_eq!(
        shown,
        "          $ git push\n\
         ○         git push · skipped: dry run\n\
         ○   0.0s  run · skipped\n"
    );

    assert!(host.ran.lock().unwrap().is_empty());
}

#[test]
fn secrets_are_redacted_unless_exposed() {
    let steps = || {
        vec![Step {
            env: BTreeMap::from([(String::from("TOKEN"), String::from("${{ github.token }}"))]),
            ..step(Some("Login"), "login ${{ github.token }}")
        }]
    };

    let with_secret = |_: &SessionConfig<'_, '_>| {
        let secret = RString::redacted("hunter2").unwrap();
        Batch::command(Os::Linux, "login", [&secret])
    };

    for verbose in 0..=2 {
        for exposed in [false, true] {
            let configure = |c: &mut SessionConfig<'_, '_>| {
                c.exposed = exposed;
                c.github_token = RString::redacted("hunter2").map(Box::from);
            };

            let host = Fake::new(&[(0, ""), (0, "")]);
            let (script, recorded) = run(verbose, &["."], &host, configure, job(steps));
            let (command, _) = run(verbose, &["."], &host, configure, with_secret);

            assert_eq!(script.contains("login hunter2"), exposed, "{script}");
            assert_eq!(script.contains("hunter2"), exposed, "{script}");
            assert_eq!(recorded.contains("hunter2"), exposed, "{recorded}");
            assert_eq!(
                command.contains("$ ") && command.contains("login hunter2"),
                exposed,
                "{command}"
            );
            assert_eq!(command.contains("hunter2"), exposed, "{command}");

            if verbose == 2 {
                assert!(script.contains("TOKEN="), "{script}");
                assert_eq!(script.contains("TOKEN=hunter2"), exposed, "{script}");
            }
        }
    }
}
