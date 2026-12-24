use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsStr;
use std::io::Write;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use crate::error::{Context, Error, Message, Result};
use fanfare::Scope;
use fanfare::testing::{DescribedNode, Outcome};
use relative_path::RelativePath;

use crate::action::ActionKind;
use crate::cli::WithRepos;
use crate::config::{self, Distribution, Os};
use crate::ctxt::{Ctxt, Paths};
use crate::env::{Env, GithubToken, SecretString};
use crate::model::{Repo, RepoSource};
use crate::overlay::Overlay;
use crate::process::{Command, CommandOutput, MergedOutput};
use crate::repo_sets::RepoSets;
use crate::rstr::{RStr, RString};
use crate::shell::Shell;
use crate::system::{Generic, Node, NodeVersion, System};
use crate::templates::Templating;
use crate::terminal::{self, Shown};
use crate::workflows::{Matrix, Step, Tree};

use super::host::Host;
use super::sessions::Claim;
use super::{
    ActionConfig, ActionRunner, ActionRunners, Batch, Record, Run, RunKind, RunOn, Session,
    SessionConfig, StepEnv, build_steps,
};

/// Commands which end with the given exit codes after printing something, in
/// the order they are run.
#[derive(Default)]
struct Fake {
    results: Mutex<VecDeque<(i32, &'static [u8])>>,
    /// The scripts which were written and the programs which were run.
    ran: Mutex<Vec<String>>,
    /// The scripts as they were written, with what kick adds to them.
    scripts: Mutex<Vec<String>>,
    /// Why the batches which failed did.
    errors: Mutex<Vec<String>>,
    /// The scripts which write to a file, which one, and what.
    writes: Vec<(&'static str, FileKind, &'static str)>,
    files: Mutex<BTreeMap<PathBuf, &'static str>>,
    /// The files and directories which were set up for each of the runs.
    made: Mutex<Vec<BTreeSet<PathBuf>>>,
    removed: Mutex<Vec<PathBuf>>,
    /// The directories which were claimed, and whether they are to be kept.
    claimed: Mutex<Vec<(PathBuf, bool)>>,
    /// What was in `$RUNNER_TEMP` as each of the runs started.
    temps: Mutex<Vec<Vec<&'static str>>>,
    /// The `PATH` of the commands which were run, if it was set.
    paths: Mutex<Vec<Option<String>>>,
}

/// A file which a step can write to.
#[derive(Clone, Copy)]
enum FileKind {
    Env,
    Output,
    Path,
    /// A file in `$RUNNER_TEMP`.
    Temp,
}

impl Fake {
    fn new(results: &[(i32, &'static str)]) -> Arc<Self> {
        Self::with_writes(results, &[])
    }

    /// Scripts are told by what they contain, and those of actions by the name
    /// of their file.
    fn with_writes(
        results: &[(i32, &'static str)],
        writes: &[(&'static str, FileKind, &'static str)],
    ) -> Arc<Self> {
        Arc::new(Self {
            results: Mutex::new(results.iter().map(|&(c, o)| (c, o.as_bytes())).collect()),
            writes: writes.to_vec(),
            ..Self::default()
        })
    }

    /// Commands which print what isn't necessarily text.
    fn with_bytes(results: &[(i32, &'static [u8])]) -> Arc<Self> {
        Arc::new(Self {
            results: Mutex::new(results.iter().copied().collect()),
            ..Self::default()
        })
    }

    fn run(&self, command: &Command) -> MergedOutput {
        let program = command.command.to_string_lossy().into_owned();
        self.ran.lock().unwrap().push(program);

        let path = command.env.iter().rev().find(|(key, _)| key == "PATH");
        let path = path.map(|(_, value)| value.to_exposed_lossy().into_owned());
        self.paths.lock().unwrap().push(path);

        let (code, output) = self.results.lock().unwrap().pop_front().unwrap();

        MergedOutput {
            status: ExitStatus::from_raw(code << 8),
            output: output.to_vec(),
        }
    }
}

impl Host for Fake {
    fn claim(&self, dir: &Path, keep: bool) -> Result<Claim> {
        self.claimed.lock().unwrap().push((dir.to_owned(), keep));
        Ok(Claim::default())
    }

    fn prepare(&self, run: &Run, script: Option<(&Path, &RStr)>) -> Result<()> {
        let source = match (&run.run, script) {
            (RunKind::Node { script_file, .. }, _) => {
                script_file.file_name().map(OsStr::to_string_lossy)
            }
            (RunKind::Shell { script, .. }, Some(_)) => Some(script.to_exposed()),
            _ => None,
        };

        let made = run.files().chain(run.dirs());
        let made = made.chain(script.map(|(path, _)| path));
        let made = made.map(Path::to_owned).collect();
        self.made.lock().unwrap().push(made);

        let mut files = self.files.lock().unwrap();
        files.retain(|path, _| run.files().all(|file| file != path));

        let temp = run.temp_path.as_deref();
        let in_temp = files.iter();
        let in_temp = in_temp.filter(|(path, _)| temp.is_some_and(|temp| path.starts_with(temp)));
        let in_temp = in_temp.map(|(_, &contents)| contents).collect();
        self.temps.lock().unwrap().push(in_temp);

        for &(writer, kind, contents) in &self.writes {
            let path = match kind {
                FileKind::Env => run.env_file.as_deref().map(Path::to_owned),
                FileKind::Output => run.output_file.as_deref().map(Path::to_owned),
                FileKind::Path => run.path_file.as_deref().map(Path::to_owned),
                FileKind::Temp => temp.map(|temp| temp.join("file")),
            };

            if source.as_deref() == Some(writer) {
                files.insert(path.unwrap(), contents);
            }
        }

        if let (RunKind::Shell { script, .. }, Some((_, written))) = (&run.run, script) {
            let exposed = |script: &RStr| script.to_exposed().into_owned();
            self.ran.lock().unwrap().push(exposed(script));
            self.scripts.lock().unwrap().push(exposed(written));
        }

        Ok(())
    }

    fn status(&self, _: &Scope, command: &mut Command) -> Result<ExitStatus> {
        Ok(self.run(command).status)
    }

    fn output(&self, command: &mut Command, tee: Option<CommandOutput>) -> Result<MergedOutput> {
        let output = self.run(command);

        if let Some(mut tee) = tee {
            // NB: What is printed can be split anywhere.
            for piece in output.output.chunks(3) {
                tee.write_all(piece).unwrap();
            }
        }

        Ok(output)
    }

    fn read(&self, path: &Path) -> Option<Vec<u8>> {
        let files = self.files.lock().unwrap();
        files.get(path).map(|contents| contents.as_bytes().to_vec())
    }

    fn remove(&self, path: &Path) -> Result<()> {
        let mut files = self.files.lock().unwrap();
        files.retain(|file, _| !file.starts_with(path));
        self.removed.lock().unwrap().push(path.to_owned());
        Ok(())
    }
}

/// Why `me/docker@v1` can't be used.
const UNUSABLE: &str = "Processing action.yml: Unsupported .runs.using: docker";

/// Why `shell: cmd` can't be used.
const UNSUPPORTED_CMD: &str = "Unsupported shell: cmd, expected `bash`, `sh`, `pwsh`, \
    `powershell`, `python` or a command with `{0}`";

/// An expression which kick can't evaluate.
const UNKNOWN: &str = "${{ unknown('Cargo.lock') }}";

/// The actions which are available without fetching them.
fn actions() -> ActionRunners {
    let script = |name: &str| Rc::from(Path::new("/nonexistent").join(name));

    let node = |pre_if: Option<&str>, post_if: Option<&str>| ActionKind::Node {
        main: script("main.js"),
        pre: Some(script("pre.js")),
        pre_if: pre_if.map(str::to_owned),
        post: Some(script("post.js")),
        post_if: post_if.map(str::to_owned),
        node_version: 20,
    };

    let composite = |steps: Vec<Step>| ActionKind::Composite {
        steps: steps.into_iter().map(Rc::new).collect(),
    };

    let who_is_me = || BTreeMap::from([(String::from("WHO"), String::from("me"))]);

    let actions = [
        ("me/node@v1", node(None, None)),
        ("me/picky@v1", node(Some("false"), Some("failure()"))),
        (
            "me/composite@v1",
            composite(vec![
                step(None, "echo ${{ inputs.who }}"),
                Step {
                    condition: Some(String::from("inputs.who == 'you'")),
                    ..step(None, "echo you")
                },
                uses("me/node@v1", None),
            ]),
        ),
        (
            "me/env@v1",
            composite(vec![
                step(None, "echo ${{ env.WHO }} ${{ env.OTHER }}"),
                Step {
                    env: who_is_me(),
                    ..step(None, "echo ${{ env.WHO }} ${{ env.OTHER }}")
                },
                Step {
                    env: who_is_me(),
                    ..uses("me/node@v1", None)
                },
            ]),
        ),
        (
            "me/writes@v1",
            composite(vec![
                Step {
                    id: Some(RStr::new("inner").as_rc()),
                    ..step(None, "write in action")
                },
                step(None, "echo in action ${{ env.A }}"),
            ]),
        ),
        (
            "me/nested@v1",
            composite(vec![Step {
                id: Some(RStr::new("nested").as_rc()),
                ..uses("me/writes@v1", None)
            }]),
        ),
        (
            "me/nested-node@v1",
            composite(vec![Step {
                id: Some(RStr::new("nested").as_rc()),
                ..uses("me/node@v1", None)
            }]),
        ),
        (
            "me/old@v1",
            ActionKind::Node {
                main: script("main.js"),
                pre: None,
                pre_if: None,
                post: None,
                post_if: None,
                node_version: 99,
            },
        ),
        (
            "me/unusable@v1",
            composite(vec![
                uses("me/docker@v1", Some("inputs.who == 'you'")),
                step(None, "echo after"),
            ]),
        ),
        (
            "me/hash@v1",
            composite(vec![step(None, "echo ${{ inputs.hash }}")]),
        ),
        (
            "me/shell@v1",
            composite(vec![Step {
                shell: Some(String::from("bash")),
                ..step(None, "echo action")
            }]),
        ),
        ("me/repo/sub@v1", composite(vec![step(None, "echo sub")])),
        (
            "me/system@v1",
            composite(vec![step(None, "echo action ${{ runner.os }}")]),
        ),
        ("me/unknown@v1", composite(vec![step(None, "echo unknown")])),
        (
            "me/paths@v1",
            composite(vec![step(
                None,
                "echo ${{ github.action_path }} ${{ inputs.path }} ${{ runner.tool_cache }}",
            )]),
        ),
        (
            "me/outer@v1",
            composite(vec![uses("me/composite@v1", Some("true"))]),
        ),
    ];

    let mut runners = ActionRunners::default();

    for (name, kind) in actions {
        let mut defaults = BTreeMap::from([(String::from("who"), String::from("nobody"))]);

        if name == "me/hash@v1" {
            defaults.insert(String::from("hash"), UNKNOWN.to_owned());
        }

        if name == "me/paths@v1" {
            let path = String::from("${{ github.action_path }}/file");
            defaults.insert(String::from("path"), path);
        }

        let outputs = match name {
            "me/old@v1" | "me/unknown@v1" => &[("hash", UNKNOWN)][..],
            "me/system@v1" => &[("os", "${{ runner.os }}")],
            "me/writes@v1" => &[
                ("a", "${{ steps.inner.outputs.a }}"),
                ("b", "${{ inputs.who }} ${{ env.A }}"),
            ],
            "me/nested-node@v1" => &[("a", "nested ${{ steps.nested.outputs.a }}")],
            "me/nested@v1" => &[("a", "nested ${{ steps.nested.outputs.a }}")],
            _ => &[],
        };

        let outputs = outputs.iter();
        let outputs = outputs.map(|&(k, v)| (k.to_owned(), v.to_owned()));
        let outputs = outputs.collect();

        let dir = Rc::<Path>::from(Path::new("/nonexistent"));
        let runner = ActionRunner::new(kind, defaults, outputs, dir.clone(), dir);
        runners.insert(name.to_owned(), runner);
    }

    let error = Err::<(), _>(Error::from(Message::ActionUnsupportedRunsUsing {
        using: String::from("docker"),
    }))
    .context(Message::ProcessingActionPath(String::from("action.yml")))
    .unwrap_err();
    runners.insert_error(String::from("me/docker@v1"), error);
    runners
}

/// Run over the given repos as `kick run` does, returning what is shown and
/// what is recorded.
fn run(
    verbose: u8,
    repos: &[&str],
    host: &Arc<Fake>,
    configure: impl Fn(&mut SessionConfig<'_, '_>),
    batch: impl Fn(&SessionConfig<'_, '_>) -> Batch,
) -> (Shown, String) {
    let reported = |result: &Result<()>| {
        if let Err(error) = result {
            host.errors
                .lock()
                .unwrap()
                .push(error.display_chain().to_string());
        }
    };

    let run = |scope| {
        run_repos(
            scope,
            verbose,
            repos,
            1,
            host.clone(),
            configure,
            batch,
            reported,
        )
    };
    let (recorded, shown) = block_on(terminal::capture_async(verbose, run));
    (shown, recorded)
}

/// How each of the repos run over ended: its result, and what is shown with it
/// if it fails or with `--verbose`.
fn told_repos(shown: &Shown) -> Vec<(&str, Outcome<'_>, Option<&str>, String)> {
    let tasks = shown.group("run").tasks();
    let tasks = tasks.iter();
    tasks
        .map(|t| (t.name(), t.outcome(), t.result(), output(t)))
        .collect()
}

/// How each step of `node` ended, and its result.
fn told<'a>(node: &DescribedNode<'a>) -> Vec<(&'a str, Outcome<'a>, Option<&'a str>)> {
    let steps = node.steps();
    let steps = steps.iter();
    steps.map(|s| (s.name(), s.outcome(), s.result())).collect()
}

/// What is shown with `node` if it fails or with `--verbose`, without the
/// last line ending.
fn output(node: &DescribedNode<'_>) -> String {
    let output = String::from_utf8_lossy(node.output());
    output.strip_suffix('\n').unwrap_or(&output).to_owned()
}

/// The repo run over, if only one.
fn only(shown: &Shown) -> DescribedNode<'_> {
    let tasks = shown.group("run").tasks();
    assert_eq!(tasks.len(), 1, "{shown}");
    tasks[0]
}

/// The job `ci / test` run over the only repo.
fn ran_job(shown: &Shown) -> DescribedNode<'_> {
    only(shown).step("ci / test")
}

fn block_on<T>(f: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(f)
}

/// Run over up to `parallelism` repos at once, returning what is recorded.
/// Calls `reported` with how it went as each of the repos is done.
async fn run_repos(
    scope: Scope,
    verbose: u8,
    repos: &[&str],
    parallelism: usize,
    host: Arc<dyn Host>,
    configure: impl Fn(&mut SessionConfig<'_, '_>),
    batch: impl Fn(&SessionConfig<'_, '_>) -> Batch,
    reported: impl Fn(&Result<()>),
) -> String {
    let fs = terrarium::Filesystem::from(terrarium::Memory::new());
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

    let loaded = config::load_all_with(&fs, paths, &templating, &defaults, None);
    let mut sets = RepoSets::new(&fs, "/sets", "/tmp-sets").unwrap();

    let repos = repos
        .iter()
        .map(|&repo| Repo::new([RepoSource::Config(repo.into())], repo.into(), None))
        .collect::<Vec<_>>();

    let mut system = System::default();
    let mut bash = Generic::new("bash".into());
    bash.add_path("/msys".into());
    system.bash.push(bash);

    let version = NodeVersion {
        major: 20,
        minor: 0,
        patch: 0,
    };

    system.node.push(Node::new("node".into(), version));

    let mut env = Env::new();
    let token = SecretString::new(String::from("hunter2"));
    env.github_tokens.push(GithubToken::cli(token));

    let cx = Ctxt {
        fs: &fs,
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
        env: &env,
        overlay: Overlay::new(&fs),
    };

    terminal::add_secrets(&cx.secrets());

    let alone = repos.len() == 1;
    let mut with_repos = WithRepos::new(&scope, cx, &mut sets, parallelism);
    let mut recorded = Vec::new();

    let body = async |scope: &Scope, cx: &Ctxt<'_>, repo: &Repo| {
        let mut c = SessionConfig::new(cx, cx.to_path(repo.path()), Shell::Bash);
        c.set_alone(alone);
        c.verbose = verbose;
        configure(&mut c);

        let mut session = Session::new(&c);
        session.host = host.clone();
        session.runners = actions();

        let mut record = Record::default();
        let result = batch(&c).commit(scope, &mut record, &c, &mut session).await;
        (record, result)
    };

    let mut report = |(record, result): (Record, Result<()>)| {
        recorded.extend(record.into_bytes());
        reported(&result);
        result
    };

    let result = if alone {
        with_repos
            .run_direct_async("run", "", async |scope, cx, repo| {
                report(body(scope, cx, repo).await)
            })
            .await
    } else {
        with_repos
            .run_async(
                "run",
                "",
                async |scope, cx, repo| Ok(body(scope, cx, repo).await),
                report,
            )
            .await
    };

    result.unwrap();
    String::from_utf8_lossy(&recorded).into_owned()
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

fn uses(action: &str, condition: Option<&str>) -> Step {
    Step {
        uses: Some(RStr::new(action).as_rc()),
        condition: condition.map(str::to_owned),
        ..Step::default()
    }
}

/// The job `ci / test` with the steps returned by `steps`.
fn job(steps: impl Fn() -> Vec<Step>) -> impl Fn(&SessionConfig<'_, '_>) -> Batch {
    move |c| {
        let steps = steps().into_iter().map(Rc::new).collect::<Vec<_>>();
        let steps = build_steps(c, None, None, None, &steps, None, &StepEnv::default()).unwrap();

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
        told_repos(&shown),
        [(
            ".",
            Outcome::Ok,
            None,
            String::from("$ git status 'a b'\n M a\n M b\nended with exit code 0")
        )]
    );

    assert_eq!(recorded, "$ git status 'a b'\n M a\n M b\n└ exit code 0\n");
}

#[test]
fn command_over_several_repos() {
    let host = Fake::new(&[(0, "one\n"), (2, "two")]);
    let (shown, recorded) = run(0, &["a", "long"], &host, |_| {}, command(&["status"]));

    assert_eq!(
        told_repos(&shown),
        [
            ("a", Outcome::Ok, Some("exit code 0"), String::from("one")),
            (
                "long",
                Outcome::Failed,
                Some("exit code 2"),
                String::from("two")
            ),
        ]
    );

    assert_eq!(
        recorded,
        "$ git status\none\n└ exit code 0\n$ git status\ntwo\n└ exit code 2\n"
    );

    // There is nothing to put in the directory of the session.
    assert_eq!(*host.claimed.lock().unwrap(), []);
}

#[test]
fn command_over_several_repos_with_empty_output() {
    let host = Fake::new(&[(0, ""), (1, "")]);
    let (shown, _) = run(0, &["a", "long"], &host, |_| {}, command(&["status"]));

    assert_eq!(
        told_repos(&shown),
        [
            ("a", Outcome::Ok, Some("exit code 0"), String::new()),
            ("long", Outcome::Failed, Some("exit code 1"), String::new()),
        ]
    );
}

#[test]
fn verbose_command_over_several_repos() {
    let host = Fake::new(&[(0, "one\n"), (2, "two\n")]);
    let configure = |c: &mut SessionConfig<'_, '_>| c.set_env("KEY", "a b");
    let (shown, _) = run(1, &["a", "long"], &host, configure, command(&["status"]));

    let ran = |repo: &str, output: &str| {
        format!("$ (cd {repo} && KEY='a b' GIT_PAGER=cat PAGER=cat git status)\n{output}")
    };

    assert_eq!(
        told_repos(&shown),
        [
            ("a", Outcome::Ok, Some("exit code 0"), ran("a", "one")),
            (
                "long",
                Outcome::Failed,
                Some("exit code 2"),
                ran("long", "two")
            ),
        ]
    );
}

#[test]
fn command_over_several_repos_not_started() {
    struct Missing;

    impl Host for Missing {
        fn claim(&self, _: &Path, _: bool) -> Result<Claim> {
            unreachable!()
        }

        fn prepare(&self, _: &Run, _: Option<(&Path, &RStr)>) -> Result<()> {
            Ok(())
        }

        fn status(&self, _: &Scope, _: &mut Command) -> Result<ExitStatus> {
            unreachable!()
        }

        fn output(&self, _: &mut Command, _: Option<CommandOutput>) -> Result<MergedOutput> {
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "No such file or directory",
            ))
            .context(Message::Executing {
                program: String::from("status"),
                command: String::from("status"),
            })
        }

        fn read(&self, _: &Path) -> Option<Vec<u8>> {
            None
        }

        fn remove(&self, _: &Path) -> Result<()> {
            Ok(())
        }
    }

    let run = |scope| {
        run_repos(
            scope,
            0,
            &["a", "b"],
            1,
            Arc::new(Missing),
            |_| {},
            command(&["status"]),
            |_| {},
        )
    };
    let (recorded, shown) = block_on(terminal::capture_async(0, run));
    let not_started = Some("not started: No such file or directory");

    assert_eq!(
        told_repos(&shown),
        [
            ("a", Outcome::Failed, not_started, String::new()),
            ("b", Outcome::Failed, not_started, String::new()),
        ]
    );
    assert_eq!(
        recorded,
        "$ git status\n└ not started: No such file or directory\n\
         $ git status\n└ not started: No such file or directory\n"
    );
}

#[test]
fn verbose_command_tells_directory_and_environment() {
    let host = Fake::new(&[(0, "")]);
    let configure = |c: &mut SessionConfig<'_, '_>| c.set_env("KEY", "a b");
    let (shown, _) = run(1, &["a"], &host, configure, command(&["status"]));

    assert_eq!(
        told_repos(&shown),
        [(
            "a",
            Outcome::Ok,
            None,
            String::from(
                "$ (cd a && KEY='a b' GIT_PAGER=cat PAGER=cat git status)\nended with exit code 0"
            )
        )]
    );
}

#[test]
fn long_lines_are_left_whole() {
    let line: &'static str = Box::leak("x".repeat(5000).into_boxed_str());
    let host = Fake::new(&[(0, line)]);
    let (shown, _) = run(0, &["a"], &host, |_| {}, command(&["show"]));
    let output = output(&shown.group("run").task("a"));
    assert!(output.lines().any(|l| l == line), "{output:?}");

    let host = Fake::new(&[(0, line), (0, "")]);
    let (shown, _) = run(0, &["a", "b"], &host, |_| {}, command(&["show"]));
    let output = self::output(&shown.group("run").task("a"));
    assert!(output.lines().any(|l| l == line), "{output:?}");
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

    let job = ran_job(&shown);
    assert_eq!(only(&shown).outcome(), Outcome::Failed);
    assert_eq!(job.outcome(), Outcome::Failed);

    assert_eq!(
        told(&job),
        [
            ("Build", Outcome::Ok, Some("exit code 0")),
            ("Publish", Outcome::Skipped("if: false"), None),
            (
                "apt install gcc",
                Outcome::Skipped("incompatible with distro"),
                None
            ),
            ("cargo test", Outcome::Failed, Some("exit code 101")),
        ]
    );

    assert_eq!(
        output(&job.step("Build")),
        "$ cargo build\n$ cargo doc\nended with exit code 0"
    );
    assert_eq!(
        output(&job.step("cargo test")),
        "$ cargo test\nFAILED\nended with exit code 101"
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

    let job = ran_job(&shown);
    assert_eq!(job.result(), Some("1 step run"));
    assert_eq!(told(&job), [("Build", Outcome::Ok, Some("exit code 0"))]);
    assert_eq!(
        output(&job.step("Build")),
        "$ cargo build\nbuilt\nended with exit code 0"
    );
}

#[test]
fn more_verbose_job_shows_what_runs_the_script() {
    let host = Fake::new(&[(0, "")]);
    let steps = || vec![step(None, "cargo build")];
    let configure = |c: &mut SessionConfig<'_, '_>| c.id = String::from("1");
    let (shown, _) = run(2, &["."], &host, configure, job(steps));
    let output = output(&ran_job(&shown).step("cargo build"));

    let command = output.lines().next().unwrap();
    assert!(command.starts_with("$ GITHUB_ENV="), "{output}");

    assert!(
        command.ends_with("bash +o history -i /nonexistent/cache/sessions/1/kick-0.bash"),
        "{output}"
    );

    assert!(command.contains(" HISTFILE='' "), "{output}");

    assert!(
        output.contains("\n# bash script:\nunset HISTFILE; set -e; cargo build\n"),
        "{output}"
    );
}

#[test]
fn scripts_stop_at_the_first_command_which_fails() {
    const SOURCE: &str = "
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
    - run: |
        false | true
        echo
    - run: asks for it
      shell: bash
    - uses: me/shell@v1
";

    let host = Fake::new(&[(0, ""); 3]);
    let (shown, _) = run(0, &["."], &host, |_| {}, workflow(SOURCE));

    assert_eq!(
        *host.scripts.lock().unwrap(),
        [
            "unset HISTFILE; set -e; false | true\necho\n",
            "unset HISTFILE; set -eo pipefail; asks for it",
            "unset HISTFILE; set -eo pipefail; echo action",
        ]
    );

    // What kick adds is only of interest when showing how the script is run.
    assert!(!shown.to_string().contains("set -e"), "{shown}");
    assert!(!shown.to_string().contains("HISTFILE"), "{shown}");
}

#[test]
fn dry_run_shows_commands_without_running_them() {
    let host = Fake::new(&[]);
    let configure = |c: &mut SessionConfig<'_, '_>| c.dry_run = true;
    let steps = || vec![step(Some("Build"), "cargo build")];
    let (shown, _) = run(0, &["."], &host, configure, job(steps));

    let job = ran_job(&shown);
    assert_eq!(job.result(), Some("nothing run, 1 skipped"));
    assert_eq!(output(&job), "$ cargo build");
    assert_eq!(told(&job), [("Build", Outcome::Skipped("dry run"), None)]);

    let (shown, _) = run(0, &["."], &host, configure, command(&["push"]));

    let only = only(&shown);
    assert_eq!(output(&only), "$ git push");
    assert_eq!(
        told(&only),
        [("git push", Outcome::Skipped("dry run"), None)]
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
            let (script, command) = (script.to_string(), command.to_string());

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

#[test]
fn secrets_in_what_is_printed_are_redacted_unless_exposed() {
    const PRINTED: &[u8] = b"\x1b[1mhunter2\x1b[0m \xff hunter\nhunter2";
    const REDACTED: &str = "\x1b[1m***\x1b[0m \u{fffd} hunter\n***";

    let steps = || vec![step(None, "print it")];

    for verbose in 0..=2 {
        for exposed in [false, true] {
            for code in [0, 1] {
                for repos in [&["."][..], &["a", "b"]] {
                    let configure = |c: &mut SessionConfig<'_, '_>| c.exposed = exposed;
                    let printed = String::from_utf8_lossy(PRINTED).into_owned();
                    let expected = if exposed { &*printed } else { REDACTED };

                    let results = [(code, PRINTED); 2];
                    let host = Fake::with_bytes(&results);
                    let (job, job_recorded) = run(verbose, repos, &host, configure, job(steps));

                    let host = Fake::with_bytes(&results);
                    let (command, command_recorded) =
                        run(verbose, repos, &host, configure, command(&["show"]));

                    // What a step prints is only shown if asked for or if it
                    // fails.
                    let is_shown = verbose > 0 || code != 0;
                    let is_command_shown = is_shown || repos.len() == 1;

                    for (shown, recorded, is_shown, is_recorded) in [
                        (job.to_string(), job_recorded, is_shown, is_shown),
                        (
                            command.to_string(),
                            command_recorded,
                            is_command_shown,
                            true,
                        ),
                    ] {
                        assert_eq!(recorded.contains(expected), is_recorded, "{recorded}");
                        assert!(exposed || !recorded.contains("hunter2"), "{recorded}");
                        assert!(exposed || !shown.contains("hunter2"), "{shown}");

                        if is_shown {
                            let last = if exposed { "hunter2" } else { "***" };
                            assert!(shown.contains(last), "{shown}");
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn secrets_which_cannot_be_encoded_are_redacted() {
    const SOURCE: &str = "
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
    - run: write it
    - run: login ${{ env.A }}
      name: As ${{ env.A }}
    - run: login ${{ env.A }}
      if: false
";

    let writes = [("write it", FileKind::Env, "A=sn\u{f6}storm\n")];

    for verbose in 0..=2 {
        for code in [0, 1] {
            let configure = |c: &mut SessionConfig<'_, '_>| c.secrets.insert("sn\u{f6}storm");
            let results = [(0, ""), (code, "got sn\u{f6}storm\n")];
            let host = Fake::with_writes(&results, &writes);
            let batch = workflow(SOURCE);
            let (shown, recorded) = run(verbose, &["nonexistent"], &host, configure, batch);
            let shown = shown.to_string();

            assert!(shown.contains("As ***"), "{shown}");
            assert!(!shown.contains("storm"), "{shown}");
            assert!(!recorded.contains("storm"), "{recorded}");
            assert!(!host.errors.lock().unwrap().concat().contains("storm"));
            assert_eq!(host.ran.lock().unwrap()[2], "login sn\u{f6}storm");
        }
    }
}

#[test]
fn secrets_in_errors_are_redacted_unless_exposed() {
    let steps = || vec![uses("hunter2", None)];

    for exposed in [false, true] {
        let configure = |c: &mut SessionConfig<'_, '_>| c.exposed = exposed;
        let host = Fake::new(&[]);
        let (shown, recorded) = run(0, &["."], &host, configure, job(steps));
        let shown = shown.to_string();
        let errors = host.errors.lock().unwrap().concat();

        assert_eq!(errors.contains("hunter2"), exposed, "{errors}");
        assert_eq!(errors.contains("***"), !exposed, "{errors}");
        assert!(exposed || !shown.contains("hunter2"), "{shown}");
        assert!(exposed || !recorded.contains("hunter2"), "{recorded}");
    }
}

/// Run a job which uses the given action under a condition.
fn run_use(action: &str, condition: Option<&str>) -> (Shown, Vec<String>) {
    let host = Fake::new(&[(0, ""); 8]);
    let steps = || vec![uses(action, condition)];
    let (shown, _) = run(0, &["."], &host, |_| {}, job(steps));
    let ran = host.ran.lock().unwrap().clone();
    (shown, ran)
}

#[test]
fn node_action_runs_if_its_condition_holds() {
    for condition in [None, Some("true"), Some("${{ runner.os == 'Linux' }}")] {
        let (shown, ran) = run_use("me/node@v1", condition);

        let job = ran_job(&shown);
        assert_eq!(job.result(), Some("3 steps run"));

        assert_eq!(
            told(&job),
            [
                ("me/node@v1 (pre)", Outcome::Ok, Some("exit code 0")),
                ("me/node@v1", Outcome::Ok, Some("exit code 0")),
                ("me/node@v1 (post)", Outcome::Ok, Some("exit code 0")),
            ]
        );

        assert_eq!(ran, ["node", "node", "node"]);
    }
}

#[test]
fn node_action_is_skipped_unless_its_condition_holds() {
    let (shown, ran) = run_use("me/node@v1", Some("runner.os == 'Windows'"));

    let job = ran_job(&shown);
    assert_eq!(job.result(), Some("nothing run, 3 skipped"));

    let skipped = Outcome::Skipped("if: runner.os == 'Windows'");
    assert_eq!(
        told(&job),
        [
            ("me/node@v1 (pre)", skipped, None),
            ("me/node@v1", skipped, None),
            ("me/node@v1 (post)", skipped, None),
        ]
    );

    assert!(ran.is_empty(), "{ran:?}");
}

#[test]
fn pre_and_post_have_conditions_of_their_own() {
    let (shown, ran) = run_use("me/picky@v1", Some("true"));

    let job = ran_job(&shown);
    assert_eq!(job.result(), Some("1 step run, 2 skipped"));

    assert_eq!(
        told(&job),
        [
            ("me/picky@v1 (pre)", Outcome::Skipped("if: false"), None),
            ("me/picky@v1", Outcome::Ok, Some("exit code 0")),
            (
                "me/picky@v1 (post)",
                Outcome::Skipped("if: failure()"),
                None
            ),
        ]
    );

    assert_eq!(ran, ["node"]);
}

#[test]
fn composite_action_runs_if_its_condition_holds() {
    for action in ["me/composite@v1", "me/outer@v1"] {
        let (_, ran) = run_use(action, Some("true"));
        assert_eq!(ran, ["echo nobody", "bash", "node", "node", "node"]);
    }
}

#[test]
fn every_step_of_a_skipped_composite_action_is_skipped() {
    for action in ["me/composite@v1", "me/outer@v1"] {
        let (shown, ran) = run_use(action, Some("failure()"));

        let job = ran_job(&shown);
        assert_eq!(job.result(), Some("nothing run, 5 skipped"));

        let told = told(&job);
        let outcomes = told.iter().map(|&(_, outcome, _)| outcome);
        assert!(
            outcomes.eq([Outcome::Skipped("if: failure()"); 5]),
            "{shown}"
        );
        assert!(ran.is_empty(), "{ran:?}");
    }
}

#[test]
fn builtin_action_runs_if_its_condition_holds() {
    let (_, ran) = run_use("dtolnay/rust-toolchain@stable", Some("true"));
    assert_eq!(ran, ["rustup"]);

    let (shown, ran) = run_use("dtolnay/rust-toolchain@stable", Some("false"));

    assert_eq!(
        told(&ran_job(&shown)),
        [(
            "rust toolchain (builtin) › install toolchain",
            Outcome::Skipped("if: false"),
            None
        )]
    );
    assert!(ran.is_empty(), "{ran:?}");
}

/// Run the given step followed by one which prints something.
fn run_before_another(first: impl Fn() -> Step) -> (Shown, Arc<Fake>) {
    let host = Fake::new(&[(0, "")]);
    let steps = || vec![first(), step(None, "echo next")];
    let (shown, _) = run(0, &["."], &host, |_| {}, job(steps));
    (shown, host)
}

#[test]
fn skipped_step_needs_nothing() {
    for shell in ["powershell", "cmd"] {
        let (shown, host) = run_before_another(|| Step {
            shell: Some(shell.to_owned()),
            condition: Some(String::from("runner.os == 'Windows'")),
            ..step(None, "dir")
        });

        let expected = ("dir", Outcome::Skipped("if: runner.os == 'Windows'"), None);
        assert_eq!(told(&ran_job(&shown))[0], expected);
        assert_eq!(*host.ran.lock().unwrap(), ["echo next", "bash"]);
    }

    for action in ["me/old@v1", "me/docker@v1", "./path", "docker://alpine:3"] {
        let (shown, host) = run_before_another(|| uses(action, Some("false")));
        let expected = (action, Outcome::Skipped("if: false"), None);
        assert_eq!(told(&ran_job(&shown))[0], expected);
        assert_eq!(*host.ran.lock().unwrap(), ["echo next", "bash"]);
    }
}

#[test]
fn step_which_is_not_skipped_fails_without_what_it_needs() {
    let with_shell = |shell: &str| Step {
        shell: Some(shell.to_owned()),
        condition: Some(String::from("true")),
        ..step(None, "dir")
    };

    for (first, expected) in [
        (with_shell("powershell"), "PowerShell not available"),
        (with_shell("pwsh"), "PowerShell Core (`pwsh`) not available"),
        (with_shell("cmd"), UNSUPPORTED_CMD),
        (
            with_shell("bash -e"),
            "Unsupported shell: bash -e, expected `bash`, `sh`, `pwsh`, `powershell`, `python` \
             or a command with `{0}`",
        ),
        (
            uses("me/old@v1", Some("true")),
            "Could not find node 99 on the system, alternatives: 20.0.0",
        ),
        (uses("me/docker@v1", None), UNUSABLE),
        (
            uses("./path", Some("true")),
            "Bad action `./path`: Expected <owner>/<repo>@<version> or \
             <owner>/<repo>/<path>@<version>",
        ),
    ] {
        let (_, host) = run_before_another(|| first.clone());
        assert_eq!(*host.errors.lock().unwrap(), [expected]);
        assert!(host.ran.lock().unwrap().is_empty());
    }
}

/// Steps with an expression which can't be evaluated, and what is shown for
/// them if they are skipped.
fn steps_with_unknown() -> Vec<(Step, &'static str)> {
    let unknown = |key: &str| BTreeMap::from([(key.to_owned(), UNKNOWN.to_owned())]);

    vec![
        (
            step(None, "echo ${{ unknown('Cargo.lock') }}"),
            "echo ${{ unknown('Cargo.lock') }}",
        ),
        (step(Some(UNKNOWN), "echo"), UNKNOWN),
        (
            Step {
                working_directory: Some(UNKNOWN.to_owned()),
                ..step(Some("On ${{ runner.os }}"), "echo")
            },
            "On Linux",
        ),
        (
            Step {
                env: unknown("KEY"),
                ..step(None, "echo ${{ runner.os }}")
            },
            "echo Linux",
        ),
        (
            Step {
                with: unknown("who"),
                ..uses("me/composite@v1", None)
            },
            "me/composite@v1",
        ),
        (uses("me/hash@v1", None), "me/hash@v1"),
    ]
}

#[test]
fn skipped_step_is_shown_as_written_if_it_cannot_be_evaluated() {
    for (step, expected) in steps_with_unknown() {
        let (shown, host) = run_before_another(|| Step {
            condition: Some(String::from("runner.os == 'Windows'")),
            ..step.clone()
        });

        let (name, outcome, _) = told(&ran_job(&shown))[0];
        assert_eq!(name, expected);
        assert!(
            matches!(outcome, Outcome::Skipped(reason) if reason.starts_with("if: ")),
            "{shown}"
        );
        assert!(host.errors.lock().unwrap().is_empty(), "{shown}");
        assert_eq!(*host.ran.lock().unwrap(), ["echo next", "bash"]);
    }
}

#[test]
fn step_which_is_not_skipped_fails_if_it_cannot_be_evaluated() {
    for (step, _) in steps_with_unknown() {
        let (_, host) = run_before_another(|| step.clone());
        let errors = host.errors.lock().unwrap();
        assert!(
            errors[0].contains("Missing function `unknown`"),
            "{errors:?}"
        );
        assert!(host.ran.lock().unwrap().is_empty());
    }
}

#[test]
fn condition_which_depends_on_what_cannot_be_evaluated_fails() {
    for (condition, fails) in [
        ("env.KEY == 'a'", true),
        ("contains(env.*, 'a')", true),
        ("env.KEY_ID == 'a'", false),
    ] {
        let (shown, host) = run_before_another(|| Step {
            env: BTreeMap::from([(String::from("KEY"), UNKNOWN.to_owned())]),
            condition: Some(condition.to_owned()),
            ..step(None, "echo")
        });

        let errors = host.errors.lock().unwrap();
        assert_eq!(errors.len(), usize::from(fails), "{shown}");
        assert_eq!(host.ran.lock().unwrap().is_empty(), fails, "{shown}");
    }
}

#[test]
fn secrets_of_a_skipped_step_are_redacted() {
    let configure = |c: &mut SessionConfig<'_, '_>| {
        c.github_token = RString::redacted("hunter2").map(Box::from);
    };

    let skipped = |script: &str| Step {
        condition: Some(String::from("false")),
        ..step(None, script)
    };

    let steps = || {
        vec![
            skipped("login ${{ github.token }}"),
            skipped("login ${{ github.token }} ${{ unknown('a') }}"),
        ]
    };

    let host = Fake::new(&[]);
    let (shown, recorded) = run(0, &["."], &host, configure, job(steps));

    let told = told(&ran_job(&shown));
    let names = told.iter().map(|&(name, _, _)| name);
    assert!(
        names.eq(["login ***", "login ${{ github.token }} ${{ unknown('a') }}"]),
        "{shown}"
    );

    let shown = shown.to_string();
    assert!(!shown.contains("hunter2"), "{shown}");
    assert!(!recorded.contains("hunter2"), "{recorded}");
}

#[test]
fn steps_before_one_which_cannot_be_run_are_run() {
    let host = Fake::new(&[(0, "")]);
    let steps = || vec![step(None, "echo first"), uses("me/docker@v1", None)];
    run(0, &["."], &host, |_| {}, job(steps));
    assert_eq!(*host.errors.lock().unwrap(), [UNUSABLE]);
    assert_eq!(*host.ran.lock().unwrap(), ["echo first", "bash"]);
}

#[test]
fn skipped_step_of_a_composite_action_needs_nothing() {
    let (shown, ran) = run_use("me/unusable@v1", None);

    let skipped = Outcome::Skipped("if: inputs.who == 'you'");
    let expected = ("me/unusable@v1 › me/docker@v1", skipped, None);
    assert_eq!(told(&ran_job(&shown))[0], expected);
    assert_eq!(ran, ["echo after", "bash"]);
}

/// Use the given action with an environment, showing what is run with it.
fn run_use_with_env(action: &str, env: &[(&str, &str)]) -> String {
    let host = Fake::new(&[(0, ""); 8]);

    let steps = || {
        let env = env.iter().map(|&(k, v)| (k.to_owned(), v.to_owned()));

        vec![Step {
            env: env.collect(),
            with: BTreeMap::from([(String::from("extra"), String::from("input"))]),
            ..uses(action, None)
        }]
    };

    let (shown, _) = run(1, &["."], &host, |_| {}, job(steps));
    shown.to_string()
}

#[test]
fn node_action_sees_the_environment_of_its_step() {
    let env = [("A", "${{ runner.os }}"), ("INPUT_WHO", "you")];
    let shown = run_use_with_env("me/node@v1", &env);

    // The inputs of an action can't be changed through its environment.
    assert_eq!(shown.matches("A=Linux ").count(), 3, "{shown}");
    assert_eq!(shown.matches("INPUT_WHO=nobody ").count(), 3, "{shown}");
    assert_eq!(shown.matches("INPUT_EXTRA=input ").count(), 3, "{shown}");
}

#[test]
fn steps_of_a_composite_action_see_the_environment_of_its_step() {
    let env = [("WHO", "you"), ("OTHER", "b")];
    let shown = run_use_with_env("me/env@v1", &env);

    assert!(shown.contains("$ echo you b\n"), "{shown}");
    assert!(shown.contains("$ echo me b\n"), "{shown}");

    // The inputs of the composite action are not for the actions it uses.
    assert_eq!(shown.matches(" WHO=me ").count(), 3, "{shown}");
    assert_eq!(shown.matches("OTHER=b ").count(), 3, "{shown}");
    assert!(!shown.contains("INPUT_EXTRA="), "{shown}");
}

#[test]
fn environment_of_a_step_is_only_for_that_step() {
    let host = Fake::new(&[(0, ""); 3 + 1]);

    let steps = || {
        vec![
            Step {
                env: BTreeMap::from([(String::from("A"), String::from("b"))]),
                ..uses("me/node@v1", None)
            },
            step(None, "echo '${{ env.A }}'"),
        ]
    };

    let (shown, _) = run(0, &["."], &host, |_| {}, job(steps));
    let shown = shown.to_string();
    assert!(shown.contains("$ echo ''\n"), "{shown}");
}

#[test]
fn builtin_action_sees_the_environment_of_its_step() {
    let env = [("RUSTUP_HOME", "/rustup")];
    let shown = run_use_with_env("dtolnay/rust-toolchain@stable", &env);
    assert!(shown.contains("RUSTUP_HOME=/rustup "), "{shown}");
}

/// The only job of the given workflow, which is the only one of the repo.
fn workflow(source: &str) -> impl Fn(&SessionConfig<'_, '_>) -> Batch {
    move |c| {
        let repo = c.cx.repos().next().unwrap();
        let path = c.cx.to_path(repo.path().join(".github/workflows/ci.yml"));
        let source = source.as_bytes().to_vec();
        c.cx.overlay.write(&path, source, 0).unwrap();

        let workflows = c.load_github_workflows(repo).unwrap();
        let workflow = workflows.iter().next().unwrap();
        let job = workflow.jobs().next().unwrap();
        let matrix = job.matrices().next().unwrap();
        matrix.build(None, true, &Os::Linux).unwrap()
    }
}

#[test]
fn step_is_skipped_if_a_matrix_value_is_false() {
    const SOURCE: &str = "
jobs:
  test:
    runs-on: ubuntu-latest
    strategy: {matrix: {flag: [false], v: [3.10]}}
    steps:
    - run: echo flag
      if: matrix.flag
    - run: echo no flag ${{ matrix.v }}
      if: ${{ !matrix.flag }}
";

    let host = Fake::new(&[(0, "")]);
    run(0, &["repo"], &host, |_| {}, workflow(SOURCE));
    assert_eq!(*host.ran.lock().unwrap(), ["echo no flag 3.1", "bash"]);
}

/// Run the only job of a workflow, returning its scripts as they are
/// written, and the commands which run them.
fn run_scripts(source: &str) -> (Vec<String>, Vec<String>) {
    let host = Fake::new(&[(0, ""); 8]);
    let configure = |c: &mut SessionConfig<'_, '_>| c.id = String::from("1");
    let (shown, _) = run(2, &["repo"], &host, configure, workflow(source));
    assert_eq!(*host.errors.lock().unwrap(), [""; 0]);

    let shown = shown.to_string();
    let commands = shown.lines().filter(|line| line.contains("GITHUB_ENV="));
    let commands = commands.map(str::to_owned).collect();
    let scripts = host.scripts.lock().unwrap().clone();
    (scripts, commands)
}

#[test]
fn defaults_of_the_workflow_and_the_job_are_used_by_scripts() {
    const SOURCE: &str = "
defaults: {run: {shell: bash, working-directory: outer}}
jobs:
  test:
    runs-on: ubuntu-latest
    strategy: {matrix: {dir: [a]}}
    env: {SUB: b}
    defaults: {run: {working-directory: '${{ matrix.dir }}/${{ env.SUB }}'}}
    steps:
    - run: echo job
    - run: echo step
      shell: sh
      working-directory: own
    - uses: me/composite@v1
";

    let (scripts, commands) = run_scripts(SOURCE);

    assert_eq!(
        scripts,
        [
            "unset HISTFILE; set -eo pipefail; echo job",
            "echo step",
            // The steps of an action are left alone.
            "unset HISTFILE; set -e; echo nobody",
        ]
    );

    assert!(commands[0].contains("(cd repo/a/b && "), "{commands:?}");
    assert!(commands[0].contains(" -i /"), "{commands:?}");
    assert!(commands[1].contains("(cd repo/own && "), "{commands:?}");
    assert!(
        commands[1].contains("bash -i -c 'exec sh -e \"$0\"' /nonexistent/cache/sessions/1/"),
        "{commands:?}"
    );
    assert!(commands[2].contains("(cd repo && "), "{commands:?}");
}

#[test]
fn defaults_of_a_job_leave_what_they_do_not_set_to_the_workflow() {
    const SOURCE: &str = "
defaults: {run: {shell: bash, working-directory: outer}}
jobs:
  test:
    runs-on: ubuntu-latest
    defaults: {run: {shell: sh}}
    steps:
    - run: echo
";

    let (scripts, commands) = run_scripts(SOURCE);
    assert_eq!(scripts, ["echo"]);
    assert!(commands[0].contains("(cd repo/outer && "), "{commands:?}");
}

#[test]
fn default_shell_which_is_not_supported_fails_only_steps_which_run() {
    const SOURCE: &str = "
defaults: {run: {shell: cmd}}
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
    - run: dir a
      if: false
    - run: echo
      shell: bash
    - run: dir b
";

    let host = Fake::new(&[(0, "")]);
    run(0, &["repo"], &host, |_| {}, workflow(SOURCE));
    assert_eq!(*host.ran.lock().unwrap(), ["echo", "bash"]);
    assert_eq!(*host.errors.lock().unwrap(), [UNSUPPORTED_CMD]);
}

#[test]
fn shell_can_be_a_command() {
    const SOURCE: &str = "
defaults: {run: {shell: 'bash -el {0}'}}
jobs:
  test:
    runs-on: ubuntu-latest
    strategy: {matrix: {shell: [perl]}}
    steps:
    - run: conda info
    - run: print(1)
      shell: python
    - run: print 1
      shell: ${{ matrix.shell }}  -w {0} --file={0}
    - run: dir
      shell: pwsh -Command \"& '{0}'\" \"\" \\\"
";

    let (scripts, commands) = run_scripts(SOURCE);

    // The options are up to the command, so nothing is added.
    assert_eq!(scripts, ["conda info", "print(1)", "print 1", "dir"]);

    const START: &str = "bash -i -c 'export HISTFILE=; exec \"$0\" \"$@\"' ";
    const DIR: &str = "/nonexistent/cache/sessions/1";

    for (command, expected) in commands.iter().zip([
        format!("bash -el {DIR}/kick-0.sh"),
        format!("python {DIR}/kick-1.py"),
        format!("perl -w {DIR}/kick-2 --file={DIR}/kick-2"),
        format!("pwsh -Command '& '\\''{DIR}/kick-3.ps1'\\''' '' '\"'"),
    ]) {
        let expected = format!("{START}{expected}");
        assert!(command.contains(&expected), "{command}\n{expected}");
    }

    assert_eq!(commands.len(), 4);
}

#[test]
fn secrets_in_the_command_of_a_shell_are_redacted() {
    let host = Fake::new(&[(0, "")]);
    let steps = || {
        vec![Step {
            shell: Some(String::from(
                "${{ github.token }} --with=${{ github.token }} {0}",
            )),
            ..step(None, "echo")
        }]
    };

    let (shown, recorded) = run(2, &["."], &host, |_| {}, job(steps));
    let shown = shown.to_string();
    assert!(shown.contains("--with=***"), "{shown}");
    assert!(shown.contains("# *** script:"), "{shown}");
    assert!(!shown.contains("hunter2"), "{shown}");
    assert!(!recorded.contains("hunter2"), "{recorded}");
}

const ENV_OF_EVERY_LEVEL: &str = "
env: {WORKFLOW: 1, JOB: workflow, STEP: workflow, WHO: workflow}
jobs:
  test:
    runs-on: ubuntu-latest
    strategy: {matrix: {kind: [a]}}
    env: {JOB: 'job ${{ matrix.kind }} ${{ env.WORKFLOW }}', STEP: job}
    steps:
    - run: echo '${{ env.WORKFLOW }}, ${{ env.JOB }}, ${{ env.STEP }}'
      env: {STEP: step}
    - uses: me/node@v1
      env: {STEP: step}
    - uses: me/env@v1
    - uses: dtolnay/rust-toolchain@stable
";

#[test]
fn environment_of_the_workflow_and_the_job_reaches_every_step() {
    let host = Fake::new(&[(0, ""); 10]);
    let batch = workflow(ENV_OF_EVERY_LEVEL);
    let (shown, _) = run(2, &["nonexistent"], &host, |_| {}, batch);
    let shown = shown.to_string();

    let commands = shown.lines().filter(|line| line.contains(" $ "));
    let commands = commands.collect::<Vec<_>>();
    assert_eq!(commands.len(), 10, "{shown}");

    let count = |variable: &str| {
        let variable = format!(" {variable} ");
        commands.iter().filter(|c| c.contains(&variable)).count()
    };

    assert_eq!(count("WORKFLOW=1"), 10, "{shown}");
    assert_eq!(count("JOB='job a 1'"), 10, "{shown}");
    assert_eq!(count("STEP=step"), 4, "{shown}");
    assert_eq!(count("STEP=job"), 6, "{shown}");

    // Two of the steps in the composite action set it themselves, of which one
    // uses an action that runs three commands.
    assert_eq!(count("WHO=me"), 4, "{shown}");
    assert_eq!(count("WHO=workflow"), 6, "{shown}");

    let ran = host.ran.lock().unwrap();
    assert_eq!(ran[0], "echo '1, job a 1, step'");
}

#[test]
fn environment_asked_for_replaces_that_of_the_workflow() {
    const SOURCE: &str = "
env: {A: workflow, CARGO_MANIFEST_DIR: workflow, UNSET_BY_KICK_TESTS: workflow, STEP: workflow}
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
    - run: echo '${{ env.A }} ${{ env.UNSET_BY_KICK_TESTS }} ${{ env.STEP }}'
      env: {STEP: step}
";

    let configure = |c: &mut SessionConfig<'_, '_>| {
        c.set_env("A", "asked");
        c.set_env("STEP", "asked");
        c.env_passthrough = BTreeSet::from([
            String::from("CARGO_MANIFEST_DIR"),
            String::from("UNSET_BY_KICK_TESTS"),
        ]);
    };

    let host = Fake::new(&[(0, "")]);
    let (shown, _) = run(2, &["nonexistent"], &host, configure, workflow(SOURCE));
    let shown = shown.to_string();

    assert!(shown.contains(" A=asked "), "{shown}");
    assert!(shown.contains(" STEP=step "), "{shown}");
    assert!(!shown.contains("CARGO_MANIFEST_DIR=workflow "), "{shown}");
    assert_eq!(host.ran.lock().unwrap()[0], "echo 'asked workflow step'");
}

/// Run a workflow whose scripts write to files, returning the scripts which
/// were run and the command of each step.
fn run_with_writes(
    source: &'static str,
    writes: &[(&'static str, FileKind, &'static str)],
    configure: impl Fn(&mut SessionConfig<'_, '_>),
) -> (Vec<String>, Vec<String>) {
    let host = Fake::with_writes(&[(0, ""); 16], writes);
    let (shown, _) = run(2, &["nonexistent"], &host, configure, workflow(source));
    let shown = shown.to_string();
    assert_eq!(*host.errors.lock().unwrap(), [""; 0], "{shown}");

    let commands = shown.lines().filter(|line| line.contains(" $ "));
    let commands = commands.map(str::to_owned).collect();

    let ran = host.ran.lock().unwrap();
    let scripts = ran.iter().filter(|ran| ran.contains(' '));
    (scripts.cloned().collect(), commands)
}

#[test]
fn outputs_of_a_step_reach_later_steps() {
    const SOURCE: &str = "
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
    - run: write it
      id: first
    - run: echo ${{ steps.first.outputs.a }}
";

    let writes = [("write it", FileKind::Output, "a=b\n")];
    let (scripts, _) = run_with_writes(SOURCE, &writes, |_| {});
    assert_eq!(scripts, ["write it", "echo b"]);
}

#[test]
fn outputs_of_a_node_action_reach_later_steps() {
    const SOURCE: &str = "
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
    - uses: me/node@v1
    - uses: me/node@v1
      id: first
    - uses: me/nested-node@v1
      id: second
    - run: echo '${{ join(steps.first.outputs.*) }}'
    - run: echo '${{ join(steps.second.outputs.*) }}'
    - run: echo '${{ steps.nested.outputs.a }}'
";

    // Only the main script can give the step outputs.
    let writes = [
        ("pre.js", FileKind::Output, "a=pre\nb=pre\n"),
        ("main.js", FileKind::Output, "a=b\n"),
        ("post.js", FileKind::Output, "a=post\n"),
    ];

    let (scripts, _) = run_with_writes(SOURCE, &writes, |_| {});
    assert_eq!(scripts, ["echo 'b'", "echo 'nested b'", "echo ''"]);
}

#[test]
fn outputs_of_a_composite_action_reach_later_steps() {
    const SOURCE: &str = "
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
    - uses: me/writes@v1
    - uses: me/writes@v1
      id: first
      with: {who: you}
    - uses: me/nested@v1
      id: second
    - uses: me/writes@v1
      id: skipped
      if: false
    - run: echo '${{ steps.first.outputs.a }}, ${{ steps.first.outputs.b }}'
    - run: echo '${{ steps.second.outputs.a }}'
    - run: echo '${{ join(steps.skipped.outputs.*) }}${{ steps.skipped.outputs.b }}'
    - run: echo '${{ steps.inner.outputs.a }}${{ steps.nested.outputs.a }}'
";

    let writes = [
        ("write in action", FileKind::Output, "a=from action\n"),
        ("echo in action ", FileKind::Env, "A=b\n"),
    ];

    let (scripts, _) = run_with_writes(SOURCE, &writes, |_| {});

    assert_eq!(
        scripts[scripts.len() - 4..],
        [
            "echo 'from action, you b'",
            "echo 'nested from action'",
            "echo ''",
            "echo ''",
        ]
    );
}

#[test]
fn outputs_which_cannot_be_evaluated_fail_if_they_can_be_used() {
    let with_id = |id: Option<&str>, condition: Option<&str>| Step {
        id: id.map(|id| RStr::new(id).as_rc()),
        ..uses("me/unknown@v1", condition)
    };

    for (id, condition, fails) in [
        (Some("id"), None, true),
        (Some("id"), Some("false"), false),
        (None, None, false),
    ] {
        let host = Fake::new(&[(0, ""); 2]);
        let steps = || vec![with_id(id, condition), step(None, "echo next")];
        run(0, &["."], &host, |_| {}, job(steps));

        let errors = host.errors.lock().unwrap();
        assert_eq!(errors.len(), usize::from(fails), "{errors:?}");

        if let Some(error) = errors.first() {
            assert!(error.starts_with("Output `hash` of step `id`: "), "{error}");
        }
    }
}

#[test]
fn secrets_in_the_outputs_of_an_action_are_redacted() {
    const SOURCE: &str = "
env: {A: '${{ github.token }}'}
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
    - uses: me/writes@v1
      id: first
    - run: login ${{ steps.first.outputs.b }}
";

    let host = Fake::new(&[(0, ""); 3]);
    let (shown, recorded) = run(2, &["nonexistent"], &host, |_| {}, workflow(SOURCE));
    let shown = shown.to_string();
    assert!(shown.contains("login nobody ***"), "{shown}");
    assert!(!shown.contains("hunter2"), "{shown}");
    assert!(!recorded.contains("hunter2"), "{recorded}");
    assert_eq!(host.ran.lock().unwrap()[4], "login nobody hunter2");
}

#[test]
fn what_is_written_to_the_environment_is_between_the_job_and_the_step() {
    const SOURCE: &str = "
env: {A: workflow, B: workflow}
jobs:
  test:
    runs-on: ubuntu-latest
    env: {B: job}
    steps:
    - run: write it
      env: {A: first}
    - run: echo ${{ env.A }} ${{ env.B }} ${{ env.C }}
    - run: echo ${{ env.A }} ${{ env.B }} ${{ env.C }} ${{ env.D }}
      env: {A: step, D: 'from ${{ env.C }}'}
      if: env.C == 'c'
    - run: echo ${{ env.A }}
";

    let writes = [("write it", FileKind::Env, "A=a\nB=b\nC=c\n")];
    let (scripts, commands) = run_with_writes(SOURCE, &writes, |_| {});

    assert_eq!(
        scripts,
        ["write it", "echo a b c", "echo step b c from c", "echo a"]
    );

    for (command, expected) in commands.iter().zip([
        &[" A=first ", " B=job "][..],
        &[" A=a ", " B=b ", " C=c "],
        &[" A=step ", " B=b ", " C=c ", " D='from c' "],
        &[" A=a ", " B=b ", " C=c "],
    ]) {
        for expected in expected {
            assert!(command.contains(expected), "{expected}: {command}");
        }

        assert_eq!(command.matches(" A=").count(), 1, "{command}");
    }
}

#[test]
fn what_an_action_writes_to_the_environment_is_for_every_later_step() {
    const SOURCE: &str = "
env: {A: workflow}
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
    - uses: me/writes@v1
    - run: echo after ${{ env.A }}
    - uses: me/writes@v1
      env: {A: step}
    - run: echo last ${{ env.A }}
";

    let writes = [("write in action", FileKind::Env, "A=action\n")];
    let (scripts, commands) = run_with_writes(SOURCE, &writes, |_| {});

    assert_eq!(
        scripts,
        [
            "write in action",
            "echo in action action",
            "echo after action",
            "write in action",
            "echo in action step",
            "echo last action",
        ]
    );

    for (command, expected) in commands
        .iter()
        .zip(["workflow", "action", "action", "step", "step", "action"])
    {
        let expected = format!(" A={expected} ");
        assert!(command.contains(&expected), "{expected}: {command}");
    }
}

#[test]
fn what_an_action_writes_to_the_environment_reaches_its_later_scripts() {
    const SOURCE: &str = "
env: {A: workflow, B: workflow}
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
    - uses: me/node@v1
      with: {who: you}
      env: {B: step}
    - uses: dtolnay/rust-toolchain@stable
";

    let written = "A=pre\nB=pre\nINPUT_WHO=pre\nGITHUB_ENV=pre\n";
    let writes = [("pre.js", FileKind::Env, written)];
    let (_, commands) = run_with_writes(SOURCE, &writes, |_| {});
    let [pre, main, rustup, post] = &commands[..] else {
        panic!("{commands:?}");
    };

    assert!(pre.contains(" A=workflow "), "{pre}");

    for command in [main, post] {
        assert!(command.contains(" A=pre "), "{command}");
        assert!(command.contains(" B=step "), "{command}");
        assert!(command.contains(" INPUT_WHO=you "), "{command}");
        assert!(!command.contains("GITHUB_ENV=pre "), "{command}");
    }

    assert!(rustup.contains(" A=pre "), "{rustup}");
    assert!(rustup.contains(" B=pre "), "{rustup}");
}

#[test]
fn toolchain_action_selects_the_toolchain_of_later_steps() {
    const SOURCE: &str = "
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
    - run: before
    - uses: dtolnay/rust-toolchain@stable
      with: {toolchain: 1.77.0}
    - run: after
";

    let (_, commands) = run_with_writes(SOURCE, &[], |_| {});
    let [before, rustup, after] = &commands[..] else {
        panic!("{commands:?}");
    };

    assert!(!before.contains("RUSTUP_TOOLCHAIN"), "{before}");
    let install = " rustup toolchain install 1.77.0 --profile minimal --no-self-update)";
    assert!(rustup.ends_with(install), "{rustup}");
    assert!(!rustup.contains(" default "), "{rustup}");
    assert!(after.contains(" RUSTUP_TOOLCHAIN=1.77.0 "), "{after}");
}

#[test]
fn toolchain_action_installs_components_and_targets() {
    const SOURCE: &str = "
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
    - uses: dtolnay/rust-toolchain@stable
      with: {components: 'clippy, rustfmt', targets: 'a, b ,c'}
    - uses: actions-rs/toolchain@v1
      with: {target: ' a, b'}
    - uses: dtolnay/rust-toolchain@stable
      with: {targets: ' a '}
";

    let (_, commands) = run_with_writes(SOURCE, &[], |_| {});

    for (command, expected) in commands.iter().zip([
        " install stable -c clippy,rustfmt -t a,b,c --profile ",
        " install stable -t a,b --profile ",
        " install stable -t a --profile ",
    ]) {
        assert!(command.contains(expected), "{expected}: {command}");
    }

    assert_eq!(commands.len(), 3);
}

#[test]
fn actions_which_are_never_run_are_not_fetched() {
    const SOURCE: &str = "
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
    - uses: actions/checkout@v4
    - uses: me/rust-toolchain@v1
    - uses: dtolnay/rust-toolchain@1.80
    - uses: actions-rs/toolchain@v1
    - run: echo after
    - uses: actions/missing@v1
";

    // NB: The cache can't be written, so nothing can be fetched.
    let host = Fake::new(&[(0, ""); 3]);
    let (shown, _) = run(0, &["."], &host, |_| {}, workflow(SOURCE));

    let job = ran_job(&shown);
    let told = told(&job);
    let checkout = Outcome::Skipped("already in the checkout");
    let toolchain = Outcome::Skipped("the installed toolchain is used");
    assert_eq!(told[0], ("actions/checkout@v4", checkout, None));
    assert_eq!(told[1], ("me/rust-toolchain@v1", toolchain, None));

    let ran = host.ran.lock().unwrap();
    assert_eq!(*ran, ["rustup", "rustup", "echo after", "bash"]);

    let errors = host.errors.lock().unwrap();
    let expected = "Failed to sync GitHub action actions/missing@v1: ";
    assert!(errors[0].starts_with(expected), "{errors:?}");
}

#[test]
fn skipped_toolchain_action_selects_no_toolchain() {
    const SOURCE: &str = "
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
    - uses: dtolnay/rust-toolchain@stable
      if: false
    - run: after
";

    let (_, commands) = run_with_writes(SOURCE, &[], |_| {});
    let [after] = &commands[..] else {
        panic!("{commands:?}");
    };

    assert!(!after.contains("RUSTUP_TOOLCHAIN"), "{after}");
}

#[test]
fn what_is_written_to_the_environment_replaces_what_is_asked_for() {
    const SOURCE: &str = "
env: {A: workflow}
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
    - run: write it
    - run: echo ${{ env.A }}
";

    let writes = [("write it", FileKind::Env, "A=a\nB=b\n")];

    let (scripts, commands) = run_with_writes(SOURCE, &writes, |c| {
        c.set_env("A", "asked");
        c.set_env("B", "asked");
    });

    assert_eq!(scripts, ["write it", "echo a"]);
    assert!(commands[0].contains(" A=asked "), "{commands:?}");
    assert!(commands[0].contains(" B=asked "), "{commands:?}");
    assert!(commands[1].contains(" A=a "), "{commands:?}");
    assert!(commands[1].contains(" B=b "), "{commands:?}");
}

#[test]
fn secrets_in_the_environment_of_a_workflow_are_redacted() {
    const SOURCE: &str = "
env: {TOKEN: 'a ${{ secrets.GITHUB_TOKEN }}'}
jobs:
  test:
    runs-on: ubuntu-latest
    env: {SAME: '${{ github.token }}', NESTED: '${{ env.TOKEN }}'}
    steps:
    - run: echo
    - uses: me/node@v1
";

    for exposed in [false, true] {
        let configure = |c: &mut SessionConfig<'_, '_>| c.exposed = exposed;
        let host = Fake::new(&[(0, ""); 4]);
        let (shown, recorded) = run(2, &["nonexistent"], &host, configure, workflow(SOURCE));
        let shown = shown.to_string();

        let expected = if exposed {
            ["TOKEN='a hunter2'", "NESTED='a hunter2'", "SAME=hunter2"]
        } else {
            ["TOKEN='a ***'", "NESTED='a ***'", "SAME='***'"]
        };

        for expected in expected {
            assert_eq!(shown.matches(expected).count(), 4, "{shown}");
        }

        assert_eq!(shown.contains("hunter2"), exposed, "{shown}");
        assert_eq!(recorded.contains("hunter2"), exposed, "{recorded}");
    }
}

#[test]
fn secrets_which_are_written_are_redacted() {
    const SOURCE: &str = "
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
    - run: write it
      id: first
    - run: login ${{ steps.first.outputs.a }} ${{ env.A }}
      name: As ${{ env.A }}
      working-directory: ${{ env.A }}
    - uses: me/node@v1
      with: {who: '${{ steps.first.outputs.a }}'}
";

    let writes = [
        ("write it", FileKind::Output, "a=the hunter2 of many\n"),
        ("write it", FileKind::Env, "A<<EOF\nline\nhunter2!\nEOF\n"),
        ("write it", FileKind::Path, "/hunter2/bin\n"),
    ];

    for verbose in 0..=2 {
        for exposed in [false, true] {
            let configure = |c: &mut SessionConfig<'_, '_>| c.exposed = exposed;
            let host = Fake::with_writes(&[(0, ""); 5], &writes);
            let batch = workflow(SOURCE);
            let (shown, recorded) = run(verbose, &["nonexistent"], &host, configure, batch);
            let shown = shown.to_string();

            assert_eq!(*host.errors.lock().unwrap(), [""; 0], "{shown}");
            assert_eq!(shown.contains("hunter2"), exposed, "{shown}");
            assert_eq!(recorded.contains("hunter2"), exposed, "{recorded}");

            if verbose == 2 && !exposed {
                assert_eq!(shown.matches("/***/bin").count(), 4, "{shown}");
                assert!(shown.contains("INPUT_WHO='the *** of many'"), "{shown}");
            }

            let ran = host.ran.lock().unwrap();
            assert_eq!(ran[2], "login the hunter2 of many line\nhunter2!");
        }
    }
}

#[test]
fn step_fails_if_what_it_writes_is_invalid() {
    const SOURCE: &str = "
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
    - run: write it
    - run: echo next
";

    for (kind, contents, expected) in [
        (
            FileKind::Env,
            "hunter2\n",
            "What was written to `$GITHUB_ENV`: Expected `KEY=value` or `KEY<<DELIMITER`, got `***`",
        ),
        (
            FileKind::Output,
            "a<<EOF\nb\n",
            "What was written to `$GITHUB_OUTPUT`: Missing the delimiter `EOF`",
        ),
    ] {
        let host = Fake::with_writes(&[(0, ""); 2], &[("write it", kind, contents)]);
        let (shown, _) = run(0, &["nonexistent"], &host, |_| {}, workflow(SOURCE));

        assert_eq!(*host.errors.lock().unwrap(), [expected]);

        let job = shown.group("run").task("nonexistent").step("ci / test");
        assert_eq!(job.step("write it").outcome(), Outcome::Failed);
        assert_eq!(*host.ran.lock().unwrap(), ["write it", "bash"]);
    }
}

/// Run a single action as `kick github-action` does.
fn action(
    name: &'static str,
    inputs: &'static [(&'static str, &'static str)],
) -> impl Fn(&SessionConfig<'_, '_>) -> Batch {
    move |c| {
        let name = RStr::new(name);

        let inputs = inputs
            .iter()
            .map(|&(key, value)| (key.to_owned(), RString::from(value)))
            .collect();

        ActionConfig::new(&c.cx.os, name)
            .with_inputs(inputs)
            .repo_from_name()
            .new_use_batch(c, name)
            .unwrap()
    }
}

#[test]
fn single_action_gets_its_inputs() {
    let host = Fake::new(&[(0, ""); 4]);
    let batch = action("me/composite@v1", &[("who", "${{ you }}")]);
    let (shown, _) = run(0, &["."], &host, |_| {}, batch);

    let only = only(&shown);
    let ok = Some("exit code 0");

    assert_eq!(
        told(&only),
        [
            ("me/composite@v1", Outcome::Ok, ok),
            (
                "me/composite@v1",
                Outcome::Skipped("if: inputs.who == 'you'"),
                None
            ),
            ("me/composite@v1 › me/node@v1 (pre)", Outcome::Ok, ok),
            ("me/composite@v1 › me/node@v1", Outcome::Ok, ok),
            ("me/node@v1 (post)", Outcome::Ok, ok),
        ]
    );

    let echo = only.steps()[0];
    assert_eq!(output(&echo), "$ echo ${{ you }}\nended with exit code 0");

    let host = Fake::new(&[(0, ""); 3]);
    let batch = action("me/node@v1", &[("who", "you")]);
    let (shown, _) = run(1, &["."], &host, |_| {}, batch);
    let shown = shown.to_string();

    assert_eq!(shown.matches("INPUT_WHO=you ").count(), 3, "{shown}");
    assert_eq!(*host.ran.lock().unwrap(), ["node", "node", "node"]);
}

#[test]
fn single_action_in_a_directory_knows_its_repo() {
    let host = Fake::new(&[(0, "")]);
    let (shown, _) = run(2, &["."], &host, |_| {}, action("me/repo/sub@v1", &[]));
    let shown = shown.to_string();

    let repo = " GITHUB_ACTION_REPOSITORY=me/repo ";
    assert!(shown.contains(repo), "{shown}");
    assert_eq!(host.ran.lock().unwrap()[0], "echo sub");
}

#[test]
fn single_action_can_be_dry_run() {
    let host = Fake::new(&[]);
    let configure = |c: &mut SessionConfig<'_, '_>| c.dry_run = true;
    let batch = action("me/node@v1", &[("who", "you")]);
    let (shown, _) = run(0, &["."], &host, configure, batch);

    let only = only(&shown);
    let skipped = Outcome::Skipped("dry run");

    assert_eq!(
        told(&only),
        [
            ("me/node@v1 (pre)", skipped, None),
            ("me/node@v1", skipped, None),
            ("me/node@v1 (post)", skipped, None),
        ]
    );
    assert_eq!(
        output(&only),
        "$ node /nonexistent/pre.js\n$ node /nonexistent/main.js\n$ node /nonexistent/post.js"
    );
    assert!(host.ran.lock().unwrap().is_empty());
}

#[test]
fn paths_which_are_written_come_first() {
    const SOURCE: &str = "
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
    - run: echo before
    - run: write some
    - uses: me/node@v1
    - run: echo after
";

    let writes = [
        ("write some", FileKind::Path, "/first\n/second\n"),
        ("main.js", FileKind::Path, "/third\n"),
    ];

    let host = Fake::with_writes(&[(0, ""); 6], &writes);
    run(0, &["."], &host, |_| {}, workflow(SOURCE));
    assert_eq!(*host.errors.lock().unwrap(), [""; 0]);

    let system = std::env::var("PATH").unwrap();
    let bash = format!("/msys:{system}");
    let paths = host.paths.lock().unwrap();

    // The action runs a script before its main one, and one at the end.
    let expected = [
        bash.clone(),
        bash.clone(),
        format!("/second:/first:{system}"),
        format!("/second:/first:{system}"),
        format!("/third:/second:/first:{bash}"),
        format!("/third:/second:/first:{system}"),
    ];

    let expected = expected.map(Some);
    assert_eq!(paths[..], expected);
}

#[test]
fn paths_which_are_written_come_before_the_path_which_is_set() {
    const STEPS: &str = "
    steps:
    - run: write it
    - run: echo after
    - run: echo step
      env: {PATH: '/step:/bin'}
";

    let sources = [
        (
            format!("jobs:\n  test:\n    runs-on: ubuntu-latest{STEPS}"),
            None,
        ),
        (
            format!(
                "jobs:\n  test:\n    runs-on: ubuntu-latest\n    env: {{PATH: '/job:/bin'}}{STEPS}"
            ),
            Some("/job:/bin"),
        ),
    ];

    let system = std::env::var("PATH").unwrap();

    for (source, job) in sources {
        for asked in [None, Some("/asked:/bin"), Some("")] {
            let configure = |c: &mut SessionConfig<'_, '_>| {
                if let Some(asked) = asked {
                    c.set_env("PATH", asked);
                }
            };

            let host = Fake::with_writes(&[(0, ""); 3], &[("write it", FileKind::Path, "/new\n")]);
            run(0, &["."], &host, configure, workflow(&source));
            assert_eq!(*host.errors.lock().unwrap(), [""; 0]);

            let set = asked.or(job).unwrap_or(&system);
            let rest = if set.is_empty() {
                String::new()
            } else {
                format!(":{set}")
            };

            let expected = [
                format!("/msys{rest}"),
                format!("/new:/msys{rest}"),
                String::from("/new:/msys:/step:/bin"),
            ];

            assert_eq!(host.paths.lock().unwrap()[..], expected.map(Some));
        }
    }
}

#[test]
fn what_is_written_stays_on_its_system() {
    const SOURCE: &str = "
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
    - run: echo '${{ env.A }}'
    - run: write it
    - run: echo '${{ env.A }}'
";

    let writes = [
        ("write it", FileKind::Env, "A=b\n"),
        ("write it", FileKind::Path, "/new\n"),
    ];

    // The same job on two systems.
    let configure = |c: &mut SessionConfig<'_, '_>| c.run_on = vec![(RunOn::Same, Os::Mac)];
    let host = Fake::with_writes(&[(0, ""); 6], &writes);
    run(0, &["."], &host, configure, workflow(SOURCE));
    assert_eq!(*host.errors.lock().unwrap(), [""; 0]);

    let ran = host.ran.lock().unwrap();
    let scripts = ran.iter().filter(|ran| ran.contains(' '));
    let of_job = ["echo ''", "write it", "echo 'b'"];
    assert_eq!(scripts.collect::<Vec<_>>(), [of_job, of_job].concat());

    let paths = host.paths.lock().unwrap();
    let paths = paths.iter().map(|path| path.as_deref().unwrap());
    let is_new = paths.map(|path| path.starts_with("/new:"));
    let of_job = [false, false, true];
    assert_eq!(is_new.collect::<Vec<_>>(), [of_job, of_job].concat());
}

#[test]
fn steps_see_the_system_which_they_run_on() {
    const SOURCE: &str = "
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
    - run: echo ${{ runner.os }}
    - run: echo linux
      if: runner.os == 'Linux'
    - run: echo mac
      if: runner.os == 'macOS'
    - uses: me/system@v1
      id: system
    - run: echo output ${{ steps.system.outputs.os }}
";

    // The same job on two systems.
    let configure = |c: &mut SessionConfig<'_, '_>| c.run_on = vec![(RunOn::Same, Os::Mac)];
    let host = Fake::new(&[(0, ""); 8]);
    run(0, &["."], &host, configure, workflow(SOURCE));
    assert_eq!(*host.errors.lock().unwrap(), [""; 0]);

    let ran = host.ran.lock().unwrap();
    let scripts = ran.iter().filter(|ran| ran.contains(' '));
    let mut scripts = scripts.map(String::as_str).collect::<Vec<_>>();
    scripts.sort();

    assert_eq!(
        scripts,
        [
            "echo Linux",
            "echo action Linux",
            "echo action macOS",
            "echo linux",
            "echo mac",
            "echo macOS",
            "echo output Linux",
            "echo output macOS",
        ]
    );
}

/// The cache of tools which steps outside of actions use.
const TOOLS: &str = "/nonexistent/cache/state/tools";

/// Steps which use all of the files and directories there are.
fn steps_with_files() -> Vec<Step> {
    vec![
        Step {
            id: Some(RStr::new("same").as_rc()),
            ..step(None, "echo one")
        },
        step(None, "echo two"),
        uses("me/node@v1", None),
    ]
}

#[test]
fn sessions_share_nothing_but_tools() {
    const REPOS: &[&str] = &["a", "b", "c"];

    let host = Fake::new(&[(0, ""); 15]);
    let batch = job(steps_with_files);
    let run = |scope| run_repos(scope, 0, REPOS, 3, host.clone(), |_| {}, batch, |_| {});
    block_on(terminal::capture_async(0, run));

    let removed = host.removed.lock().unwrap();
    let sessions = removed.iter().filter(|path| !path.ends_with("temp"));
    let sessions = sessions.collect::<BTreeSet<_>>();
    assert_eq!(sessions.len(), REPOS.len(), "{removed:?}");

    let made = host.made.lock().unwrap();
    assert_eq!(made.len(), 15);

    for session in sessions {
        let of_session = |paths: &&BTreeSet<PathBuf>| paths.iter().any(|p| p.starts_with(session));
        let runs = made.iter().filter(of_session).collect::<Vec<_>>();
        assert_eq!(runs.len(), 5);

        for path in runs.into_iter().flatten() {
            let is_tools = path.ends_with("tools");
            assert_ne!(is_tools, path.starts_with(session), "{path:?}");
        }
    }
}

#[test]
fn what_a_session_made_is_removed_unless_kept() {
    for (code, keep) in [(0, false), (1, false), (0, true), (1, true)] {
        let host = Fake::new(&[(0, ""), (code, ""), (0, ""), (0, ""), (0, "")]);

        let configure = |c: &mut SessionConfig<'_, '_>| {
            c.id = String::from("1");
            c.keep = keep;
        };

        run(0, &["."], &host, configure, job(steps_with_files));
        assert_eq!(host.errors.lock().unwrap().len(), code as usize);

        let session = Path::new("/nonexistent/cache/sessions/1");
        let mut removed = vec![session.join("temp")];
        removed.extend((!keep).then(|| session.to_owned()));
        assert_eq!(*host.removed.lock().unwrap(), removed);

        // Once, before the first step.
        let claimed = [(session.to_owned(), keep)];
        assert_eq!(*host.claimed.lock().unwrap(), claimed);

        let made = host.made.lock().unwrap();

        let expected = ["env", "kick-same-0.bash", "output", "path", "temp"];
        let expected = expected.map(|name| session.join(name));
        let expected = expected.into_iter().chain([PathBuf::from(TOOLS)]);
        assert_eq!(made[0], expected.collect());
        assert!(made[1].contains(&session.join("kick-1.bash")), "{made:?}");
    }
}

#[test]
fn temporary_files_are_kept_until_the_next_job() {
    let writes = [("write it", FileKind::Temp, "left")];
    let host = Fake::with_writes(&[(0, ""); 10], &writes);

    let steps = || {
        vec![
            step(None, "write it"),
            step(None, "echo after"),
            uses("me/node@v1", None),
        ]
    };

    // The same job on two systems.
    let configure = |c: &mut SessionConfig<'_, '_>| c.run_on = vec![(RunOn::Same, Os::Mac)];
    run(0, &["."], &host, configure, job(steps));
    assert_eq!(*host.errors.lock().unwrap(), [""; 0]);

    let of_job = [&[][..], &["left"], &["left"], &["left"], &["left"]];
    assert_eq!(*host.temps.lock().unwrap(), [of_job, of_job].concat());
}

#[test]
fn names_which_github_documents_are_set() {
    const SCRIPT: &str = "echo ${{ github.server_url }} ${{ github.workspace }} \
        ${{ github.repository }} ${{ github.repository_owner }} ${{ runner.os }} \
        ${{ runner.temp }} ${{ env.RUNNER_TEMP }} ${{ runner.tool_cache }} ${{ runner.arch }}";

    let configure = |c: &mut SessionConfig<'_, '_>| {
        c.repository = Some((String::from("me"), String::from("repo")));
        c.workspace = PathBuf::from("/work/repo");
    };

    let host = Fake::new(&[(0, "")]);
    let batch = job(|| vec![step(None, SCRIPT)]);
    let (shown, _) = run(2, &["nonexistent"], &host, configure, batch);
    let shown = shown.to_string();
    assert_eq!(*host.errors.lock().unwrap(), [""; 0]);

    let made = host.made.lock().unwrap();
    let temp = made[0].iter().find(|path| path.ends_with("temp")).unwrap();
    let temp = temp.display();
    let arch = super::env::runner_arch(std::env::consts::ARCH).unwrap_or_default();

    let expected =
        format!("echo https://github.com /work/repo me/repo me Linux {temp} {temp} {TOOLS} {arch}");
    assert_eq!(host.ran.lock().unwrap()[0], expected);

    let server = " GITHUB_SERVER_URL='https://github.com' ";
    assert!(shown.contains(server), "{shown}");
    let workspace = " GITHUB_WORKSPACE=/work/repo ";
    assert!(shown.contains(workspace), "{shown}");
    assert!(!shown.contains("doesn't set it"), "{shown}");
}

#[test]
fn composite_action_sees_its_path() {
    let (shown, ran) = run_use("me/paths@v1", None);
    let expected = "echo /nonexistent /nonexistent/file /nonexistent/tools";
    assert_eq!(ran[0], expected, "{shown}");
}

const WORKSPACE_IN_ENV: &str = "
env: {A: '${{ github.workspace }}/a'}
jobs:
  test:
    runs-on: ubuntu-latest
    env: {B: '${{ github.workspace }}/b ${{ github.sha }}'}
    steps:
    - run: echo '${{ env.A }} ${{ env.B }} ${{ github.workspace }}'
  other:
    runs-on: ubuntu-latest
    env: {C: '${{ github.run_id }}'}
    steps:
    - run: echo
";

#[test]
fn environment_of_the_workflow_and_the_job_sees_the_workspace() {
    let host = Fake::new(&[(0, "")]);
    let batch = workflow(WORKSPACE_IN_ENV);
    let repo = "/work/repo";
    let configure = |c: &mut SessionConfig<'_, '_>| c.workspace = PathBuf::from(repo);
    let (shown, _) = run(0, &["repo"], &host, configure, batch);
    let shown = shown.to_string();

    let ran = host.ran.lock().unwrap();
    assert_eq!(ran[0], format!("echo '{repo}/a {repo}/b  {repo}'"));

    // Nothing is told about jobs which aren't run.
    assert_eq!(shown.matches("`github.sha`").count(), 1, "{shown}");
    assert!(!shown.contains("github.run_id"), "{shown}");
}

#[test]
fn expressions_see_the_system_and_the_paths_of_wsl() {
    let configure = |c: &mut SessionConfig<'_, '_>| c.workspace = PathBuf::from(r"C:\repo");

    let batch = |c: &SessionConfig<'_, '_>| {
        let env = BTreeMap::from([(String::from("A"), RString::from(r"C:\repo/a"))]);
        let env = super::Env::new(c, None, None, &StepEnv::from_job(env)).unwrap();
        let script =
            "${{ github.workspace }} ${{ env.GITHUB_WORKSPACE }} ${{ env.A }} ${{ runner.os }}";

        let script_on = |run_on, os: Os| {
            let step = Rc::new(Step::default());
            let run = super::schedule::ScheduleRun::new(script.into(), step, None, env.clone());
            let run = run
                .build(&Tree::new(), &BTreeMap::new(), run_on, &os)
                .unwrap();
            let is_path = run.env_is_file.contains("GITHUB_WORKSPACE");
            assert!(is_path, "WSL is to translate the variable");
            let variable = |key: &str| run.env[key].to_exposed_lossy().into_owned();

            let RunKind::Shell { script, .. } = &run.run else {
                panic!("expected a script");
            };

            let script = script.to_exposed().into_owned();
            (script, variable("GITHUB_WORKSPACE"), variable("A"))
        };

        let (script, workspace, a) = script_on(RunOn::Same, Os::Windows);
        assert_eq!(script, r"C:\repo C:\repo C:\repo/a Windows");
        assert_eq!((&*workspace, &*a), (r"C:\repo", r"C:\repo/a"));

        let (script, workspace, a) = script_on(RunOn::Wsl(Distribution::Ubuntu), Os::Linux);
        assert_eq!(script, "/mnt/c/repo /mnt/c/repo /mnt/c/repo/a Linux");
        assert_eq!((&*workspace, &*a), (r"C:\repo", "/mnt/c/repo/a"));

        Batch::command(Os::Linux, "git", ["status"])
    };

    let host = Fake::new(&[(0, "")]);
    run(0, &["repo"], &host, configure, batch);
    assert_eq!(*host.errors.lock().unwrap(), [""; 0]);
}

#[test]
fn names_which_are_not_set_are_warned_about_once() {
    let steps = || {
        vec![
            step(None, "echo ${{ github.sha }} ${{ github.token }}"),
            step(
                None,
                "echo ${{ github.sha }} ${{ runner.name }} ${{ env.NO }}",
            ),
            Step {
                condition: Some(String::from("github.event_name == 'push'")),
                env: BTreeMap::from([(String::from("A"), String::from("${{ github.actor }}"))]),
                ..step(None, "echo ${{ github.run_id }}")
            },
        ]
    };

    let host = Fake::new(&[(0, ""); 2]);
    let (shown, _) = run(0, &["repo"], &host, |_| {}, job(steps));
    let shown = shown.to_string();

    let warnings = shown.lines().filter(|line| line.contains("doesn't set it"));
    let names = warnings.filter_map(|line| line.split('`').nth(1));
    let names = names.collect::<Vec<_>>();
    let expected = ["github.sha", "runner.name", "github.event_name"];
    assert_eq!(names, expected, "{shown}");
}

#[test]
fn token_which_is_missing_is_not_warned_about() {
    let host = Fake::new(&[(0, "")]);
    let configure = |c: &mut SessionConfig<'_, '_>| c.github_token = None;
    let batch = job(|| vec![step(None, "echo '${{ github.token }}'")]);
    let (shown, _) = run(0, &["repo"], &host, configure, batch);

    assert_eq!(host.ran.lock().unwrap()[0], "echo ''");
    let shown = shown.to_string();
    assert!(!shown.contains("doesn't set it"), "{shown}");
}
