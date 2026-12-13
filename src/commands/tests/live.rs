//! What is drawn on a terminal, and what is left on it.

use std::sync::mpsc;

use tokio::sync::mpsc as signal;

use super::*;

/// Commands which keep what the terminal shows once each of them has printed
/// something.
struct Watched {
    fake: Arc<Fake>,
    seen: Mutex<Vec<String>>,
}

impl Host for Watched {
    fn prepare(&self, run: &Run, script: Option<(&Path, &RStr)>) -> Result<()> {
        self.fake.prepare(run, script)
    }

    fn status(&self, command: &mut Command) -> Result<ExitStatus> {
        self.fake.status(command)
    }

    fn output(&self, command: &mut Command, tee: Option<CommandOutput>) -> Result<MergedOutput> {
        let result = self.fake.output(command, tee);
        self.seen.lock().unwrap().push(tui::on_terminal());
        result
    }

    fn read(&self, path: &Path) -> Option<Vec<u8>> {
        self.fake.read(path)
    }

    fn remove(&self, path: &Path) -> Result<()> {
        self.fake.remove(path)
    }
}

/// Run in a single repo on a terminal, returning what it shows during each of
/// the commands and what is left in the end.
fn watch(
    columns: u16,
    verbose: u8,
    repo: &str,
    results: &[(i32, &'static str)],
    batch: impl Fn(&SessionConfig<'_, '_>) -> Batch,
) -> (Vec<String>, String) {
    let host = Arc::new(Watched {
        fake: Fake::new(results),
        seen: Mutex::default(),
    });

    let repos = [repo];
    let run = run_repos(verbose, &repos, 1, host.clone(), |_| {}, batch, |_| {});
    let (_, left) = block_on(tui::capture_live_async(columns, verbose, run));
    let seen = std::mem::take(&mut *host.seen.lock().unwrap());
    (seen, left)
}

/// Commands which run until they are told how to end, by the repo they run in.
struct Held {
    started: signal::UnboundedSender<()>,
    results: Mutex<BTreeMap<String, mpsc::Receiver<(i32, &'static str)>>>,
}

impl Host for Held {
    fn prepare(&self, _: &Run, _: Option<(&Path, &RStr)>) -> Result<()> {
        Ok(())
    }

    fn status(&self, _: &mut Command) -> Result<ExitStatus> {
        unreachable!()
    }

    fn output(&self, command: &mut Command, tee: Option<CommandOutput>) -> Result<MergedOutput> {
        assert!(tee.is_none());
        let repo = command.current_dir.as_deref().unwrap();
        let repo = repo.to_string_lossy().into_owned();
        let result = self.results.lock().unwrap().remove(&repo).unwrap();

        self.started.send(()).unwrap();
        let (code, output) = result.recv()?;

        Ok(MergedOutput {
            status: ExitStatus::from_raw(code << 8),
            output: output.as_bytes().to_vec(),
        })
    }

    fn read(&self, _: &Path) -> Option<Vec<u8>> {
        None
    }

    fn remove(&self, _: &Path) -> Result<()> {
        Ok(())
    }
}

/// Run over all of the given repos at once on a terminal, ending their commands
/// one by one in the order of `results`. Returns what it shows while all of them
/// run, then once each has ended, and what is left in the end.
fn watch_several(
    columns: u16,
    repos: &[&str],
    results: &[(&str, i32, &'static str)],
    batch: impl Fn(&SessionConfig<'_, '_>) -> Batch,
) -> (Vec<String>, String) {
    let (started, mut on_started) = signal::unbounded_channel();
    let (reported, mut on_reported) = signal::unbounded_channel();
    let mut held = BTreeMap::new();
    let mut release = Vec::new();

    for &(repo, code, output) in results {
        let (tx, rx) = mpsc::channel();
        held.insert(repo.to_owned(), rx);
        release.push((tx, (code, output)));
    }

    let host = Arc::new(Held {
        started,
        results: Mutex::new(held),
    });

    let reported = |_: &Result<()>| reported.send(()).unwrap();
    let run = run_repos(0, repos, repos.len(), host, |_| {}, batch, reported);

    let watch = async {
        for _ in repos {
            on_started.recv().await.unwrap();
        }

        let mut seen = vec![tui::on_terminal()];

        for (tx, result) in release {
            tx.send(result).unwrap();
            on_reported.recv().await.unwrap();
            seen.push(tui::on_terminal());
        }

        seen
    };

    let both = async { tokio::join!(run, watch).1 };
    block_on(tui::capture_live_async(columns, 0, both))
}

/// An action which is only drawn while it runs, around steps which are shown as
/// commands or skipped.
fn mixed() -> Vec<Step> {
    vec![
        uses("me/node@v1", None),
        Step {
            condition: Some(String::from("false")),
            ..step(Some("Publish"), "cargo publish")
        },
        step(Some("Build"), "cargo build"),
    ]
}

#[test]
fn job_and_its_steps() {
    let results = &[(0, "quiet\n"); 4];
    let (seen, left) = watch(80, 0, ".", results, job(mixed));

    // Nothing is drawn while a command which is shown runs, since it might ask
    // for something.
    assert_eq!(
        seen,
        [
            "\
▸   0.0s  ci / test › me/node@v1 (pre)
⠋   0.0s  run
",
            "\
✓   0.0s  ci / test › me/node@v1 (pre) · exit code 0
▸   0.0s  ci / test › me/node@v1
⠋   0.0s  run
",
            "\
✓   0.0s  ci / test › me/node@v1 (pre) · exit code 0
✓   0.0s  ci / test › me/node@v1 · exit code 0
○         ci / test › Publish · skipped: if: false
          $ cargo build
",
            "\
✓   0.0s  ci / test › me/node@v1 (pre) · exit code 0
✓   0.0s  ci / test › me/node@v1 · exit code 0
○         ci / test › Publish · skipped: if: false
          $ cargo build
          └ exit code 0 in 0.0s
✓   0.0s  ci / test › Build · exit code 0
▸   0.0s  ci / test › me/node@v1 (post)
⠋   0.0s  run
",
        ]
    );

    assert_eq!(
        left,
        "\
✓   0.0s  ci / test › me/node@v1 (pre) · exit code 0
✓   0.0s  ci / test › me/node@v1 · exit code 0
○         ci / test › Publish · skipped: if: false
          $ cargo build
          └ exit code 0 in 0.0s
✓   0.0s  ci / test › Build · exit code 0
✓   0.0s  ci / test › me/node@v1 (post) · exit code 0
✓   0.0s  ci / test · 4 steps run, 1 skipped
✓   0.0s  run
"
    );
}

#[test]
fn output_of_a_shown_command_is_shown_once() {
    let steps = || vec![step(Some("Test"), "cargo test")];

    for verbose in [0, 1] {
        let results = &[(101, "one\nFAILED\n")];
        let (seen, left) = watch(80, verbose, ".", results, job(steps));

        // It is only shown as it comes if asked for.
        let streamed = match verbose {
            0 => "          $ cargo test\n",
            _ => "          $ cargo test\n          │ one\n          │ FAILED\n",
        };

        assert_eq!(seen, [streamed]);

        assert_eq!(
            left,
            "          $ cargo test
          │ one
          │ FAILED
          └ exit code 101 in 0.0s
✗   0.0s  ci / test › Test · exit code 101
✗   0.0s  ci / test · failed
✗   0.0s  run · failed
"
        );
    }
}

#[test]
fn plain_command() {
    let results = &[(0, "one\ntwo")];
    let (seen, left) = watch(80, 0, ".", results, command(&["status"]));
    let shown = "          $ git status\n          │ one\n          │ two\n";

    assert_eq!(seen, [shown]);
    assert_eq!(left, format!("{shown}          └ exit code 0 in 0.0s\n"));
}

#[test]
fn failing_step_on_a_narrow_terminal() {
    let results = &[(0, "quiet\n"), (1, "error: no\n")];
    let (seen, left) = watch(34, 0, "repos/a", results, job(mixed));

    // What is drawn never wraps, since it could not be erased then.
    assert_eq!(
        seen,
        [
            "\
▸   0.0s  repos/a  me/node@v1 (p…
⠋   0.0s  run
",
            "\
✓   0.0s  repos/a  ci / test › me/
node@v1 (pre) · exit code 0
▸   0.0s  repos/a  me/node@v1
⠋   0.0s  run
",
        ]
    );

    assert_eq!(
        left,
        "\
✓   0.0s  repos/a  ci / test › me/
node@v1 (pre) · exit code 0
✗   0.0s  repos/a  ci / test › me/
node@v1 · exit code 1
          repos/a  │ error: no
✗   0.0s  repos/a  ci / test · fai
led
✗   0.0s  repos/a  run · failed
"
    );
}

#[test]
fn command_over_several_repos() {
    let results = &[
        ("repos/b", 2, "two\n"),
        ("repos/c", 0, ""),
        ("repos/a", 0, "one\nsecond"),
    ];
    let repos = &["repos/a", "repos/b", "repos/c"];
    let (seen, left) = watch_several(80, repos, results, command(&["status"]));

    let last = "\
✗ 0.0s repos/b 1/3 · exit code 2
two
✓ 0.0s repos/c 2/3 · exit code 0
✓ 0.0s repos/a 3/3 · exit code 0
one
second
";

    assert_eq!(
        seen,
        [
            "\
▸   0.0s  repos/a  running git status
▸   0.0s  repos/b  running git status
▸   0.0s  repos/c  running git status
⠋   0.0s  run  ────────────────────  0/3
",
            "\
✗ 0.0s repos/b 1/3 · exit code 2
two
▸   0.0s  repos/a  running git status
▸   0.0s  repos/c  running git status
⠋   0.0s  run  ━━━━━━──────────────  1/3 · 1 failed
",
            "\
✗ 0.0s repos/b 1/3 · exit code 2
two
✓ 0.0s repos/c 2/3 · exit code 0
▸   0.0s  repos/a  running git status
⠋   0.0s  run  ━━━━━━━━━━━━━───────  2/3 · 1 failed
",
            last,
        ]
    );

    assert_eq!(left, last);
}

#[test]
fn job_over_several_repos() {
    let steps = || vec![step(Some("Build"), "cargo build")];
    let results = &[("repos/a", 0, "quiet\n"), ("repos/b", 1, "error: no\n")];
    let (seen, left) = watch_several(80, &["repos/a", "repos/b"], results, job(steps));

    assert_eq!(
        seen[..2],
        [
            "          repos/a  $ cargo build
          repos/b  $ cargo build
▸   0.0s  repos/a  ci / test › Build
▸   0.0s  repos/b  ci / test › Build
⠋   0.0s  run  ────────────────────  0/2
",
            "          repos/a  $ cargo build
          repos/b  $ cargo build
          repos/a  └ exit code 0 in 0.0s
✓   0.0s  repos/a  ci / test › Build · exit code 0
✓   0.0s  repos/a  ci / test · 1 step run
✓   0.0s  repos/a  run  1/2
▸   0.0s  repos/b  ci / test › Build
⠋   0.0s  run  ━━━━━━━━━━──────────  1/2
",
        ]
    );

    assert_eq!(
        left,
        "          repos/a  $ cargo build
          repos/b  $ cargo build
          repos/a  └ exit code 0 in 0.0s
✓   0.0s  repos/a  ci / test › Build · exit code 0
✓   0.0s  repos/a  ci / test · 1 step run
✓   0.0s  repos/a  run  1/2
          repos/b  │ error: no
          repos/b  └ exit code 1 in 0.0s
✗   0.0s  repos/b  ci / test › Build · exit code 1
✗   0.0s  repos/b  ci / test · failed
✗   0.0s  repos/b  run  2/2 · failed
"
    );
}
