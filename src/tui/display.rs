//! The state of what is running, and the lines it is shown as.
//!
//! Every line is laid out in the same columns: a symbol, a time, the repo if
//! there are several, and what it is about. Lines which are left behind stand
//! on their own, since those of several repos are interleaved.

use std::time::{Duration, Instant};

use unicode_width::UnicodeWidthStr;

use super::line::{Line, Style, format_bytes, format_duration, shorten_start};

const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Widest progress bar.
const BAR_WIDTH: usize = 20;

/// Narrowest progress bar which still says something.
const MIN_BAR_WIDTH: usize = 5;

/// The label of a command is not cut off further than this to make room for how
/// far it has come.
const MIN_LABEL_WIDTH: usize = 8;

const TIME_WIDTH: usize = 6;

/// Where the repo starts, after the symbol and the time.
const INDENT: usize = 1 + 1 + TIME_WIDTH + 2;

/// Longer names of repos are not padded for.
const MAX_REPO_WIDTH: usize = 32;

/// Steps which complete faster than this leave no line of their own, since it
/// would only say that they took no time.
const QUICK_STEP: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Count {
    Items(u64, u64),
    Bytes(u64, Option<u64>),
}

impl Count {
    fn render(self) -> String {
        match self {
            Count::Items(done, total) => format!("{done}/{total}"),
            Count::Bytes(done, None) => format_bytes(done),
            Count::Bytes(done, Some(total)) => {
                format!("{}/{}", format_bytes(done), format_bytes(total))
            }
        }
    }
}

/// Lines attached to a task or step, shown below it once it finishes.
enum Attachment {
    Command {
        host: Option<String>,
        command: String,
    },
    /// Output printed verbatim on its own lines below the completion line.
    Output(Vec<u8>),
    /// Failure output indented with a gutter below a failed step.
    FailureOutput(Vec<u8>),
}

/// Compact completion line for a command run across repos:
/// `✓ 0.0s repos/a 1/3 · exit code 0` or `✗ 0.0s repos/b 1/3 · exit code 2`.
struct Completion {
    detail: Option<String>,
}

/// A task, or a step of its parent.
pub(super) struct Node {
    id: u64,
    parent: Option<u64>,
    /// The repo of a task, or the name of a step.
    name: String,
    started: Instant,
    pub(super) detail: Option<String>,
    pub(super) count: Option<Count>,
    /// What came out of it.
    pub(super) result: Option<String>,
    /// Compact completion header, replacing the padded task/step line.
    completion: Option<Completion>,
    /// Statuses of commands which failed.
    failures: Vec<String>,
    /// Commands and output to show below the line this leaves behind.
    attachments: Vec<Attachment>,
    /// What to do about it if it fails.
    pub(super) hint: Option<String>,
    /// Whether any of its steps left a line.
    told: bool,
    /// Whether any of its steps ran.
    ran: bool,
    /// Whether any of its steps were skipped.
    skipped: bool,
}

impl Node {
    fn new(id: u64, parent: Option<u64>, name: &str, started: Instant) -> Self {
        Self {
            id,
            parent,
            name: name.to_owned(),
            started,
            detail: None,
            count: None,
            result: None,
            completion: None,
            failures: Vec::new(),
            attachments: Vec::new(),
            hint: None,
            told: false,
            ran: false,
            skipped: false,
        }
    }

    pub(super) fn set_completion(&mut self, detail: Option<String>) {
        self.completion = Some(Completion { detail });
    }

    pub(super) fn attach_command(&mut self, host: Option<&str>, command: String) {
        self.attachments.push(Attachment::Command {
            host: host.map(str::to_owned),
            command,
        });
    }

    pub(super) fn attach_output(&mut self, output: &[u8]) {
        if !output.is_empty() {
            self.attachments.push(Attachment::Output(output.to_owned()));
        }
    }

    pub(super) fn fail(&mut self, status: String, output: &[u8]) {
        self.failures.push(status);

        if !output.is_empty() {
            self.attachments
                .push(Attachment::FailureOutput(output.to_owned()));
        }
    }

    /// Whether it had steps, none of which ran.
    fn only_skipped(&self) -> bool {
        self.skipped
            && !self.ran
            && self.result.is_none()
            && self.completion.is_none()
            && self.failures.is_empty()
    }

    /// What is said about it once it is over.
    fn outcome(&self, ok: bool) -> Option<String> {
        let mut out = self.result.clone();

        if !ok {
            let status = self.failures.last().map_or("failed", String::as_str);

            out = Some(match out {
                Some(result) => format!("{result} · {status}"),
                None => status.to_owned(),
            });
        }

        out
    }
}

/// Tasks running under a common label, as of one command over several repos.
pub(super) struct Display {
    pub(super) id: u64,
    label: String,
    total: usize,
    completed: usize,
    failed: usize,
    started: Instant,
    /// Tasks and their running steps, in the order they were started.
    nodes: Vec<Node>,
    next_id: u64,
    repo_width: usize,
}

impl Display {
    pub(super) fn new(id: u64, label: String, total: usize, now: Instant) -> Self {
        Self {
            id,
            label,
            total,
            completed: 0,
            failed: 0,
            started: now,
            nodes: Vec::new(),
            next_id: 1,
            repo_width: 0,
        }
    }

    fn add(&mut self, parent: Option<u64>, name: &str, now: Instant) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        self.nodes.push(Node::new(id, parent, name, now));
        id
    }

    pub(super) fn start_task(&mut self, repo: &str, now: Instant) -> u64 {
        self.align(repo);
        self.add(None, repo, now)
    }

    /// Make room for the name of a repo.
    pub(super) fn align(&mut self, repo: &str) {
        let mut line = Line::default();
        line.push(Style::Repo, self.repo(repo).unwrap_or_default());
        self.repo_width = self.repo_width.max(line.width());
    }

    pub(super) fn start_step(&mut self, parent: u64, name: &str, now: Instant) -> u64 {
        self.add(Some(parent), name, now)
    }

    pub(super) fn get_mut(&mut self, id: u64) -> Option<&mut Node> {
        self.nodes.iter_mut().find(|n| n.id == id)
    }

    fn get(&self, id: u64) -> Option<&Node> {
        self.nodes.iter().find(|n| n.id == id)
    }

    /// Take out a task or step along with anything still running in it.
    pub(super) fn remove(&mut self, id: u64) -> Option<Node> {
        let index = self.nodes.iter().position(|n| n.id == id)?;
        let node = self.nodes.remove(index);
        let mut removed = vec![id];

        // NB: A step always comes after what it is part of.
        self.nodes.retain(|n| {
            let keep = n.parent.is_none_or(|parent| !removed.contains(&parent));

            if !keep {
                removed.push(n.id);
            }

            keep
        });

        Some(node)
    }

    /// Change a step and everything it is part of.
    fn mark(&mut self, mut next: Option<u64>, f: impl Fn(&mut Node)) {
        while let Some(node) = next.and_then(|id| self.get_mut(id)) {
            f(node);
            next = node.parent;
        }
    }

    /// The task something is part of, and the names of the steps leading to it.
    fn path(&self, id: u64) -> (Option<u64>, Vec<&str>) {
        let mut names = Vec::new();
        let mut next = Some(id);

        while let Some(node) = next.and_then(|id| self.get(id)) {
            if node.parent.is_none() {
                names.reverse();
                return (Some(node.id), names);
            }

            names.push(node.name.as_str());
            next = node.parent;
        }

        names.reverse();
        (None, names)
    }

    /// The repo as it is named, or `None` if there is no need to since it is
    /// the only one.
    fn repo<'a>(&self, name: &'a str) -> Option<&'a str> {
        match name.trim() {
            "" | "." => (self.total > 1).then_some("."),
            name => Some(name),
        }
    }

    fn push_repo(&self, line: &mut Line, task: Option<&Node>, width: usize) {
        let Some(repo) = task.and_then(|task| self.repo(&task.name)) else {
            return;
        };

        let end = INDENT.saturating_add(self.repo_width.min(width));
        line.push(Style::Repo, repo).pad_to(end);
        line.push(Style::Plain, "  ");
    }

    /// End a step, returning the lines it leaves behind.
    ///
    /// It took `took` if that is known, or else until `now`.
    pub(super) fn finish_step(
        &mut self,
        id: u64,
        ok: bool,
        took: Option<Duration>,
        now: Instant,
    ) -> Vec<Line> {
        let (task, names) = self.path(id);
        let path = names.join(" › ");

        let Some(node) = self.remove(id) else {
            return Vec::new();
        };

        let took = took.unwrap_or_else(|| now.saturating_duration_since(node.started));
        let quick = took < QUICK_STEP;

        // A step which only had others to skip didn't do anything either.
        if !(ok && quick && node.only_skipped()) {
            self.mark(node.parent, |node| node.ran = true);
        }

        if ok
            && quick
            && node.result.is_none()
            && node.completion.is_none()
            && node.failures.is_empty()
            && node.attachments.is_empty()
        {
            return Vec::new();
        }

        if let Some(task) = task.and_then(|id| self.get_mut(id)) {
            task.told = true;
        }

        let task = task.and_then(|id| self.get(id));
        let line = match &node.completion {
            Some(completion) => self.render_completion(
                task,
                Some(&path),
                ok,
                took,
                completion.detail.as_deref(),
                false,
            ),
            None => {
                let mut line = finished(ok, took);
                self.push_repo(&mut line, task, MAX_REPO_WIDTH);
                line.push(if ok { Style::Plain } else { Style::Failure }, path);
                push_outcome(&mut line, node.outcome(ok), ok);
                line
            }
        };

        let mut lines = vec![line];
        self.push_attachments(&mut lines, task, &node, ok);
        lines
    }

    /// Leave a line for a step of `parent` which is not run.
    pub(super) fn skip_step(&mut self, parent: u64, name: &str, reason: &str) -> Vec<Line> {
        let (task, mut names) = self.path(parent);
        names.push(name);
        let path = names.join(" › ");
        self.mark(Some(parent), |node| node.skipped = true);

        let mut line = Line::default();
        line.push(Style::Dim, "○").pad_to(INDENT);
        self.push_repo(&mut line, task.and_then(|id| self.get(id)), MAX_REPO_WIDTH);
        line.push(Style::Plain, path);
        line.push(Style::Dim, format!(" · skipped: {reason}"));
        vec![line]
    }

    /// End a task, returning the lines it leaves behind. One which went well
    /// only leaves a line if `always` is set or if its steps did.
    pub(super) fn finish_task(
        &mut self,
        id: u64,
        ok: bool,
        always: bool,
        now: Instant,
    ) -> Vec<Line> {
        self.completed = self.completed.saturating_add(1);

        if !ok {
            self.failed = self.failed.saturating_add(1);
        }

        let Some(node) = self.remove(id) else {
            return Vec::new();
        };

        if ok
            && !always
            && !node.told
            && node.result.is_none()
            && node.completion.is_none()
            && node.failures.is_empty()
            && node.attachments.is_empty()
        {
            return Vec::new();
        }

        let took = now.saturating_duration_since(node.started);

        let line = match &node.completion {
            Some(completion) => self.render_completion(
                Some(&node),
                None,
                ok,
                took,
                completion.detail.as_deref(),
                true,
            ),
            None => {
                // Nothing which never ran is told as if it went well.
                let skipped = ok && node.only_skipped();

                let mut line = if skipped {
                    let mut line = Line::default();
                    line.push(Style::Dim, "○");
                    push_time(&mut line, took);
                    line
                } else {
                    finished(ok, took)
                };

                self.push_repo(&mut line, Some(&node), MAX_REPO_WIDTH);
                line.push(if ok { Style::Bold } else { Style::Failure }, &self.label);

                if self.total > 1 {
                    line.push(Style::Dim, format!("  {}/{}", self.completed, self.total));
                }

                if skipped {
                    line.push(Style::Dim, " · skipped");
                } else {
                    push_outcome(&mut line, node.outcome(ok), ok);
                }

                line
            }
        };

        let mut lines = vec![line];
        self.push_attachments(&mut lines, Some(&node), &node, ok);
        lines
    }

    fn render_completion(
        &self,
        task: Option<&Node>,
        step: Option<&str>,
        ok: bool,
        took: Duration,
        detail: Option<&str>,
        count: bool,
    ) -> Line {
        let mut line = Line::default();

        if ok {
            line.push(Style::Success, "✓");
        } else {
            line.push(Style::Failure, "✗");
        }

        line.push(Style::Dim, format!(" {}", format_duration(took)));

        if let Some(repo) = task.and_then(|task| self.repo(&task.name)) {
            line.push(Style::Plain, " ");
            line.push(Style::Repo, repo);
        }

        if let Some(step) = step {
            line.push(Style::Plain, " ");
            line.push(if ok { Style::Plain } else { Style::Failure }, step);
        }

        if count && self.total > 1 {
            line.push(Style::Dim, format!(" {}/{}", self.completed, self.total));
        }

        push_outcome(&mut line, detail.map(str::to_owned), ok);
        line
    }

    fn push_attachments(&self, lines: &mut Vec<Line>, task: Option<&Node>, node: &Node, ok: bool) {
        for attachment in &node.attachments {
            match attachment {
                Attachment::Command { host, command } => {
                    let mut line = Line::default();

                    if node.completion.is_none() {
                        line.pad_to(INDENT);
                        self.push_repo(&mut line, task, MAX_REPO_WIDTH);
                    }

                    push_command(&mut line, host.as_deref(), &CommandEvent::Started(command));
                    lines.push(line);
                }
                Attachment::Output(output) => {
                    let output = output.strip_suffix(b"\n").unwrap_or(output);

                    if output.is_empty() {
                        continue;
                    }

                    for text in output.split(|&b| b == b'\n') {
                        let mut line = Line::default();
                        line.push_output(text);
                        lines.push(line);
                    }
                }
                Attachment::FailureOutput(output) => {
                    let output = output.strip_suffix(b"\n").unwrap_or(output);

                    if output.is_empty() {
                        continue;
                    }

                    for text in output.split(|&b| b == b'\n') {
                        let mut line = Line::default();
                        line.pad_to(INDENT);
                        self.push_repo(&mut line, task, MAX_REPO_WIDTH);
                        push_gutter(&mut line, None, text);
                        lines.push(line);
                    }
                }
            }
        }

        if let Some(hint) = node.hint.as_ref().filter(|_| !ok) {
            let mut line = Line::default();
            line.pad_to(INDENT);
            self.push_repo(&mut line, task, MAX_REPO_WIDTH);
            line.push(Style::Bold, hint);
            lines.push(line);
        }
    }

    /// The start of a line about a command run as part of a task or step.
    pub(super) fn command_line(&self, id: u64) -> Line {
        let (task, _) = self.path(id);
        let mut line = Line::default();
        line.pad_to(INDENT);
        self.push_repo(&mut line, task.and_then(|id| self.get(id)), MAX_REPO_WIDTH);
        line
    }

    /// What is shown while running: a line for everything going on, followed by
    /// one for the whole.
    pub(super) fn render(&self, now: Instant, tick: usize, width: usize, max: usize) -> Vec<Line> {
        // Anything which has steps running is told by those.
        let mut active = self
            .nodes
            .iter()
            .filter(|node| !self.nodes.iter().any(|n| n.parent == Some(node.id)))
            .filter_map(|node| self.render_active(node, now, width))
            .collect::<Vec<_>>();

        if active.len() > max {
            let shown = max.saturating_sub(1);
            let hidden = active.len().saturating_sub(shown);
            active.truncate(shown);

            if max > 0 {
                let mut line = Line::default();
                line.pad_to(INDENT);
                line.push(Style::Dim, format!("… and {hidden} more"));
                active.push(line);
            }
        }

        active.push(self.render_total(now, tick, width));

        for line in &mut active {
            line.truncate(width);
        }

        active
    }

    fn render_active(&self, node: &Node, now: Instant, width: usize) -> Option<Line> {
        let (task, names) = self.path(node.id);
        let task = task.and_then(|id| self.get(id));

        let mut line = Line::default();
        line.push(Style::Active, "▸");
        push_time(&mut line, now.saturating_duration_since(node.started));

        let named = task.and_then(|task| self.repo(&task.name)).is_some();

        if let Some(repo) = task.and_then(|task| self.repo(&task.name)) {
            let max = MAX_REPO_WIDTH.min(width / 3).max(1);
            line.push(Style::Repo, shorten_start(repo, max));
            line.pad_to(INDENT.saturating_add(self.repo_width.min(max)));
            line.push(Style::Plain, "  ");
        }

        let mut separate = false;

        if !names.is_empty() {
            let room = width.saturating_sub(line.width());
            line.push(Style::Plain, shorten_path(&names, room));
            separate = true;
        }

        if let Some(count) = node.count {
            if separate {
                line.push(Style::Plain, " ");
            }

            line.push(Style::Success, count.render());
            separate = true;
        }

        if let Some(detail) = &node.detail {
            if separate {
                line.push(Style::Dim, " · ");
            }

            line.push(Style::Dim, detail);
            separate = true;
        }

        (named || separate).then_some(line)
    }

    fn render_total(&self, now: Instant, tick: usize, width: usize) -> Line {
        let mut line = Line::default();
        let spinner = SPINNER
            .get(tick.checked_rem(SPINNER.len()).unwrap_or_default())
            .unwrap_or(&"");

        line.push(Style::Active, spinner);
        push_time(&mut line, now.saturating_duration_since(self.started));

        let mut counts = Line::default();

        if self.total > 1 {
            counts.push(Style::Success, format!("{}/{}", self.completed, self.total));
        }

        if self.failed > 0 {
            if self.total > 1 {
                counts.push(Style::Dim, " · ");
            }

            counts.push(Style::Failure, format!("{} failed", self.failed));
        }

        let mut label = Line::default();
        label.push(Style::Bold, &self.label);

        if counts.width() > 0 {
            let room = width
                .saturating_sub(line.width())
                .saturating_sub(counts.width())
                .saturating_sub(2);

            label.truncate(room.max(MIN_LABEL_WIDTH));
        }

        line.append(label);

        if self.total > 1 {
            let room = width
                .saturating_sub(line.width())
                .saturating_sub(counts.width())
                .saturating_sub(4)
                .min(BAR_WIDTH);

            if room >= MIN_BAR_WIDTH {
                let filled = self
                    .completed
                    .min(self.total)
                    .saturating_mul(room)
                    .checked_div(self.total)
                    .unwrap_or(room);

                line.push(Style::Plain, "  ");
                line.push(Style::Success, "━".repeat(filled));
                line.push(Style::Dim, "─".repeat(room.saturating_sub(filled)));
            }
        }

        if counts.width() > 0 {
            line.push(Style::Plain, "  ");
            line.append(counts);
        }

        line
    }
}

/// The names of nested steps in up to `max` columns if possible, leaving out the
/// start of what the last one is part of.
fn shorten_path(names: &[&str], max: usize) -> String {
    let path = names.join(" › ");

    let Some((last, outer)) = names.split_last() else {
        return path;
    };

    if path.width() <= max || outer.is_empty() {
        return path;
    }

    let room = max.saturating_sub(last.width()).saturating_sub(3);

    if room < 2 {
        return (*last).to_owned();
    }

    format!("{} › {last}", shorten_start(&outer.join(" › "), room))
}

fn finished(ok: bool, took: Duration) -> Line {
    let mut line = Line::default();

    if ok {
        line.push(Style::Success, "✓");
    } else {
        line.push(Style::Failure, "✗");
    }

    push_time(&mut line, took);
    line
}

fn push_time(line: &mut Line, time: Duration) {
    let time = format_duration(time);
    line.push(Style::Dim, format!(" {time:>TIME_WIDTH$}  "));
}

fn push_outcome(line: &mut Line, outcome: Option<String>, ok: bool) {
    if let Some(outcome) = outcome {
        line.push(Style::Dim, " · ");
        line.push(if ok { Style::Plain } else { Style::Failure }, outcome);
    }
}

/// How a command in progress is shown.
pub(super) enum CommandEvent<'a> {
    Started(&'a str),
    Output(&'a [u8]),
    Ended(&'a str, bool, Duration),
    NotStarted(&'a str),
}

/// Add what a command is up to, naming the host it runs on unless it is this
/// one.
pub(super) fn push_command(line: &mut Line, host: Option<&str>, event: &CommandEvent<'_>) {
    match *event {
        CommandEvent::Started(command) => {
            push_host(line, host);
            line.push(Style::Active, "$");
            line.push(Style::Plain, " ");
            line.push_command(command);
        }
        CommandEvent::Output(output) => push_gutter(line, host, output),
        CommandEvent::Ended(status, ok, took) => {
            push_host(line, host);
            line.push(Style::Dim, "└ ");
            line.push(if ok { Style::Dim } else { Style::Failure }, status);
            line.push(Style::Dim, format!(" in {}", format_duration(took)));
        }
        CommandEvent::NotStarted(error) => {
            push_host(line, host);
            line.push(Style::Dim, "└ ");
            line.push(Style::Failure, format!("not started: {error}"));
        }
    }
}

fn push_host(line: &mut Line, host: Option<&str>) {
    if let Some(host) = host {
        line.push(Style::Repo, host);
        line.push(Style::Plain, " ");
    }
}

fn push_gutter(line: &mut Line, host: Option<&str>, output: &[u8]) {
    push_host(line, host);
    line.push(Style::Dim, "│ ");
    line.push_output(output);
}
