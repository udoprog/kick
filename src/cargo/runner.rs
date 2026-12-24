//! Running `cargo` commands integrated with Cargo's JSON message stream and
//! kick's TUI.

use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use fanfare::Scope;
use musli::Decode;

use crate::error::{Context, Error, Message as ErrorMessage, Result};
use crate::process::{self, Command, CommandLog, OsArg};
use crate::rstr::Secrets;
use crate::terminal;

const JSON_SUBCOMMANDS: &[&str] = &[
    "build", "b", "check", "c", "test", "t", "bench", "doc", "d", "clippy", "fix", "install",
    "run", "r", "rustc", "rustdoc",
];

const CARGO_STATUS_VERBS: &[&str] = &[
    "Archiving",
    "Blocking",
    "Checking",
    "Compiling",
    "Dirty",
    "Documenting",
    "Downloaded",
    "Downloading",
    "Fetching",
    "Finished",
    "Fresh",
    "Installed",
    "Installing",
    "Locking",
    "Packaged",
    "Packaging",
    "Published",
    "Removing",
    "Replaced",
    "Running",
    "Unpacking",
    "Updated",
    "Updating",
    "Uploaded",
    "Uploading",
    "Upgrading",
    "Verifying",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Message {
    CompilerArtifact(CompilerArtifact),
    CompilerMessage(CompilerMessage),
    BuildScriptExecuted(BuildScriptExecuted),
    BuildFinished(BuildFinished),
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompilerArtifact {
    pub(crate) package_id: Option<String>,
    pub(crate) manifest_path: Option<String>,
    pub(crate) target: Target,
    pub(crate) filenames: Vec<String>,
    pub(crate) executable: Option<String>,
    pub(crate) fresh: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Decode)]
#[musli(Text)]
pub(crate) struct Target {
    #[musli(default)]
    pub(crate) name: String,
    #[musli(default)]
    pub(crate) kind: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompilerMessage {
    pub(crate) package_id: Option<String>,
    pub(crate) manifest_path: Option<String>,
    pub(crate) target: Target,
    pub(crate) message: Diagnostic,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Decode)]
#[musli(Text)]
pub(crate) struct Diagnostic {
    #[musli(default)]
    pub(crate) rendered: Option<String>,
    #[musli(default)]
    pub(crate) level: Option<String>,
    #[musli(default)]
    pub(crate) message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BuildScriptExecuted {
    pub(crate) package_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BuildFinished {
    pub(crate) success: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Decode)]
#[musli(Text)]
pub(crate) struct Metadata {
    pub(crate) target_directory: String,
}

// Single-pass wire representation for Cargo's `--message-format=json*` lines so
// unknown fields and unknown `reason` values are skipped without buffering.
#[derive(Decode)]
#[musli(Text)]
struct RawMessage {
    reason: String,
    #[musli(default)]
    package_id: Option<String>,
    #[musli(default)]
    manifest_path: Option<String>,
    #[musli(default)]
    target: Target,
    #[musli(default)]
    filenames: Vec<String>,
    #[musli(default)]
    executable: Option<String>,
    #[musli(default)]
    fresh: bool,
    #[musli(default)]
    message: Option<Diagnostic>,
    #[musli(default)]
    success: bool,
}

pub(crate) fn decode_message(line: &str) -> Result<Message, musli::json::Error> {
    let raw: RawMessage = musli::json::from_str(line)?;

    let message = match raw.reason.as_str() {
        "compiler-artifact" => Message::CompilerArtifact(CompilerArtifact {
            package_id: raw.package_id,
            manifest_path: raw.manifest_path,
            target: raw.target,
            filenames: raw.filenames,
            executable: raw.executable,
            fresh: raw.fresh,
        }),
        "compiler-message" => Message::CompilerMessage(CompilerMessage {
            package_id: raw.package_id,
            manifest_path: raw.manifest_path,
            target: raw.target,
            message: raw.message.unwrap_or_default(),
        }),
        "build-script-executed" => Message::BuildScriptExecuted(BuildScriptExecuted {
            package_id: raw.package_id,
        }),
        "build-finished" => Message::BuildFinished(BuildFinished {
            success: raw.success,
        }),
        _ => Message::Other,
    };

    Ok(message)
}

pub(crate) fn decode_metadata(bytes: &[u8]) -> Result<Metadata, musli::json::Error> {
    musli::json::from_slice(bytes)
}

#[derive(Default)]
pub(crate) struct RunOptions<'a> {
    pub(crate) step_prefix: Option<&'a str>,
    pub(crate) quiet: bool,
    pub(crate) on_stderr_line: Option<&'a mut (dyn FnMut(&str) + Send)>,
}

pub(crate) struct RunOutput {
    pub(crate) status: ExitStatus,
    pub(crate) messages: Vec<Message>,
}

pub(crate) fn is_cargo_command(command: &Command) -> bool {
    cargo_args_start(command).is_some()
}

pub(crate) fn run(scope: &Scope, command: &mut Command) -> Result<RunOutput> {
    run_with(scope, command, RunOptions::default())
}

/// Takes care of what a command prints: shown as it comes with `--verbose`,
/// and otherwise held back until it is known whether the command failed.
struct Printed {
    scope: Scope,
    log: CommandLog,
    /// What is hidden in all of it. The messages which are returned have it.
    secrets: Arc<Secrets>,
    quiet: bool,
    held: Mutex<Vec<u8>>,
}

impl Printed {
    fn new(scope: &Scope, log: CommandLog, quiet: bool) -> Self {
        Self {
            scope: scope.clone(),
            log,
            secrets: terminal::secrets(),
            quiet,
            held: Mutex::new(Vec::new()),
        }
    }

    /// Say what cargo is doing.
    fn activity(&self, activity: &str) {
        self.scope.activity(self.secrets.hide(activity));
    }

    fn print(&self, bytes: &[u8]) {
        if self.log.is_shown() {
            _ = self.log.output().write_all(bytes);
        } else if !self.quiet {
            let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
            held.extend_from_slice(bytes);

            if !bytes.is_empty() && !bytes.ends_with(b"\n") {
                held.push(b'\n');
            }
        }
    }

    /// Print what cargo is doing, which the live display already shows.
    fn print_status(&self, bytes: &[u8]) {
        if self.log.is_shown() {
            self.print(bytes);
        } else if !self.quiet && !terminal::is_live() {
            self.show(bytes);
        }
    }

    /// Show what is worth it even if all goes well, as logs of the scope.
    fn show(&self, bytes: &[u8]) {
        let _logs = self.scope.span().entered();
        let bytes = self.secrets.hide_bytes(bytes);

        for line in String::from_utf8_lossy(&bytes).lines() {
            tracing::info!(target: "kick", "{line}");
        }
    }

    fn finish(self, status: ExitStatus) {
        let held = self.held.into_inner().unwrap_or_else(|e| e.into_inner());
        // NB: Every diagnostic ends with an empty line, to separate them.
        let held = held.trim_ascii_end();

        if !held.is_empty() && (status.success() || !self.quiet) {
            self.scope.output(self.secrets.hide_bytes(held));
        }

        if !status.success() && !self.quiet {
            self.scope.result(process::describe_status(status));
        }
    }
}

/// Run a `cargo` command with stdout and stderr piped so output never
/// interleaves with kick's TUI, decoding Cargo's JSON messages via `musli::json`.
pub(crate) fn run_with(
    scope: &Scope,
    command: &mut Command,
    opts: RunOptions<'_>,
) -> Result<RunOutput> {
    let colored = terminal::is_stderr_colored();
    let (mut cmd, json_mode) = prepare_command(command, colored);

    if let Some(stdin) = command.take_stdin() {
        cmd.stdin(stdin);
    }

    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    let mut child = cmd.spawn(scope)?;

    let stdout = child.stdout()?;
    let stderr = child.stderr()?;

    let printed = Printed::new(scope, child.log().clone(), opts.quiet);
    let messages = read_output(stdout, stderr, json_mode, opts, &printed);
    let status = child.wait()?;
    printed.finish(status);
    let messages = messages?;

    Ok(RunOutput { status, messages })
}

/// Read stdout and stderr to their end at the same time, returning the messages
/// in stdout if `json_mode` is set.
fn read_output(
    stdout: impl Read,
    stderr: impl Read + Send,
    json_mode: bool,
    mut opts: RunOptions<'_>,
    printed: &Printed,
) -> Result<Vec<Message>> {
    let step_prefix = opts.step_prefix;
    let dispatch = tracing::dispatcher::get_default(|dispatch| dispatch.clone());
    let warnings = AtomicUsize::new(0);
    let errors = AtomicUsize::new(0);

    let (stdout_res, stderr_res) = thread::scope(|threads| {
        let on_stderr_line = &mut opts.on_stderr_line;
        let warnings_ref = &warnings;
        let errors_ref = &errors;

        let stderr_handle = threads.spawn(move || -> Result<()> {
            let _dispatch = tracing::dispatcher::set_default(&dispatch);
            let mut reader = BufReader::new(stderr);
            let mut buf = Vec::new();

            loop {
                buf.clear();

                if reader
                    .read_until(b'\n', &mut buf)
                    .context(ErrorMessage::CargoReadOutput)?
                    == 0
                {
                    break;
                }

                let text = String::from_utf8_lossy(&buf);

                if let Some(cb) = on_stderr_line.as_deref_mut() {
                    cb(&text);
                }

                let plain = strip_ansi(&text);
                let trimmed = plain.trim();

                if let Some(status) = parse_cargo_status(trimmed) {
                    let w = warnings_ref.load(Ordering::Relaxed);
                    let e = errors_ref.load(Ordering::Relaxed);
                    printed.activity(&format_step(step_prefix, &status, w, e));
                    printed.print_status(&buf);
                } else {
                    printed.print(&buf);
                }
            }

            Ok(())
        });

        let stdout_res = (|| -> Result<Vec<Message>> {
            let mut reader = BufReader::new(stdout);
            let mut buf = Vec::new();
            let mut messages = Vec::new();

            loop {
                buf.clear();

                if reader
                    .read_until(b'\n', &mut buf)
                    .context(ErrorMessage::CargoReadOutput)?
                    == 0
                {
                    break;
                }

                if json_mode {
                    let line = String::from_utf8_lossy(&buf);
                    let trimmed = line.trim();

                    if trimmed.is_empty() {
                        continue;
                    }

                    match decode_message(trimmed) {
                        Ok(Message::CompilerMessage(msg)) => {
                            match msg.message.level.as_deref() {
                                Some("warning") => {
                                    warnings.fetch_add(1, Ordering::Relaxed);
                                }
                                Some("error") => {
                                    errors.fetch_add(1, Ordering::Relaxed);
                                }
                                _ => {}
                            }

                            if let Some(rendered) = &msg.message.rendered {
                                printed.print(rendered.as_bytes());
                            }

                            messages.push(Message::CompilerMessage(msg));
                        }
                        Ok(Message::CompilerArtifact(artifact)) => {
                            if !artifact.fresh && !artifact.target.name.is_empty() {
                                let w = warnings.load(Ordering::Relaxed);
                                let e = errors.load(Ordering::Relaxed);
                                let label = format_artifact_step(&artifact.target);
                                printed.activity(&format_step(step_prefix, &label, w, e));
                            }

                            messages.push(Message::CompilerArtifact(artifact));
                        }
                        Ok(Message::BuildScriptExecuted(script)) => {
                            if let Some(pkg) = script.package_id.as_deref().and_then(short_pkg_name)
                            {
                                let w = warnings.load(Ordering::Relaxed);
                                let e = errors.load(Ordering::Relaxed);
                                printed.activity(&format_step(
                                    step_prefix,
                                    &format!("ran build script ({pkg})"),
                                    w,
                                    e,
                                ));
                            }

                            messages.push(Message::BuildScriptExecuted(script));
                        }
                        Ok(Message::BuildFinished(finished)) => {
                            messages.push(Message::BuildFinished(finished));
                        }
                        Ok(Message::Other) => {}
                        Err(_) => printed.print(&buf),
                    }
                } else {
                    printed.print(&buf);
                }
            }

            Ok(messages)
        })();

        let stderr_res = stderr_handle
            .join()
            .unwrap_or_else(|_| Err(Error::from(ErrorMessage::CargoStderrPanicked)));

        (stdout_res, stderr_res)
    });

    let messages = stdout_res?;
    stderr_res?;
    Ok(messages)
}

/// Prepare a cloned command with `--message-format=json*` injected for
/// supported Cargo subcommands unless already specified.
fn prepare_command(command: &Command, colored: bool) -> (Command, bool) {
    let mut cmd = command.clone_config();

    if colored
        && std::env::var_os("CARGO_TERM_COLOR").is_none()
        && !cmd
            .env
            .iter()
            .any(|(k, _)| k.as_os_str() == OsStr::new("CARGO_TERM_COLOR"))
    {
        cmd.env("CARGO_TERM_COLOR", "always");
    }

    let Some(start) = cargo_args_start(&cmd) else {
        return (cmd, false);
    };

    let Some((subcommand_idx, subcommand)) = find_subcommand(&cmd.args, start) else {
        return (cmd, false);
    };

    if !JSON_SUBCOMMANDS.contains(&subcommand) {
        return (cmd, false);
    }

    let after_subcommand = subcommand_idx.saturating_add(1);
    let tail = cmd.args.get(after_subcommand..).unwrap_or_default();

    let scan_end = tail
        .iter()
        .position(|a| a.to_string_lossy() == "--")
        .map(|pos| after_subcommand.saturating_add(pos))
        .unwrap_or(cmd.args.len());

    let sub_args = cmd.args.get(after_subcommand..scan_end).unwrap_or_default();

    if let Some(existing) = find_message_format(sub_args) {
        return (cmd, existing.starts_with("json"));
    }

    let format = if colored {
        "--message-format=json-diagnostic-rendered-ansi"
    } else {
        "--message-format=json"
    };

    // For `cargo run`, everything after the first positional argument belongs
    // to the program.
    let insert_at = after_subcommand.min(cmd.args.len());
    cmd.args.insert(insert_at, OsArg::from(format));
    (cmd, true)
}

fn cargo_args_start(command: &Command) -> Option<usize> {
    let program = command.command.to_string_lossy();

    if is_binary_named(&program, "cargo") {
        return Some(0);
    }

    if is_binary_named(&program, "rustup") {
        let mut idx = 0usize;

        while let Some(arg) = command.args.get(idx) {
            let arg = arg.to_string_lossy();

            if arg == "run" {
                idx = idx.saturating_add(1);

                while let Some(flag) = command.args.get(idx) {
                    if flag.to_string_lossy().starts_with('-') {
                        idx = idx.saturating_add(1);
                    } else {
                        break;
                    }
                }

                // Skip `<toolchain>`.
                idx = idx.saturating_add(1);

                if command
                    .args
                    .get(idx)
                    .is_some_and(|a| a.to_string_lossy() == "--")
                {
                    idx = idx.saturating_add(1);
                }

                if command
                    .args
                    .get(idx)
                    .is_some_and(|a| is_binary_named(&a.to_string_lossy(), "cargo"))
                {
                    return Some(idx.saturating_add(1));
                }

                return None;
            }

            if arg.starts_with('-') {
                idx = idx.saturating_add(1);
                continue;
            }

            return None;
        }
    }

    None
}

fn is_binary_named(program: &str, expected: &str) -> bool {
    let path = Path::new(program);
    let stem = path.file_stem().and_then(OsStr::to_str).unwrap_or(program);
    stem.eq_ignore_ascii_case(expected)
}

fn find_subcommand(args: &[OsArg], start: usize) -> Option<(usize, &'static str)> {
    let mut idx = start;

    if args
        .get(idx)
        .is_some_and(|a| a.to_string_lossy().starts_with('+'))
    {
        idx = idx.saturating_add(1);
    }

    while let Some(arg) = args.get(idx) {
        let s = arg.to_string_lossy();

        match s.as_ref() {
            "--color" | "-C" | "--config" | "-Z" => {
                idx = idx.saturating_add(2);
                continue;
            }
            s if s.starts_with('-') => {
                idx = idx.saturating_add(1);
                continue;
            }
            other => {
                let matched = JSON_SUBCOMMANDS.iter().copied().find(|&c| c == other)?;
                return Some((idx, matched));
            }
        }
    }

    None
}

fn find_message_format(args: &[OsArg]) -> Option<String> {
    let mut idx = 0usize;

    while let Some(arg) = args.get(idx) {
        let arg = arg.to_string_lossy();

        if let Some(rest) = arg.strip_prefix("--message-format=") {
            return Some(rest.to_owned());
        }

        if arg == "--message-format" {
            return args
                .get(idx.saturating_add(1))
                .map(|v| v.to_string_lossy().into_owned());
        }

        idx = idx.saturating_add(1);
    }

    None
}

fn short_pkg_name(package_id: &str) -> Option<&str> {
    if let Some((_, fragment)) = package_id.rsplit_once('#') {
        return Some(fragment.split('@').next().unwrap_or(fragment));
    }

    package_id.split_whitespace().next()
}

fn format_artifact_step(target: &Target) -> String {
    match target.kind.first().map(String::as_str) {
        Some("bin") => format!("built {} (bin)", target.name),
        Some("test") => format!("built {} (test)", target.name),
        Some("example") => format!("built {} (example)", target.name),
        _ => format!("built {}", target.name),
    }
}

pub(crate) fn parse_cargo_status(trimmed: &str) -> Option<String> {
    let (verb, rest) = trimmed.split_once(' ')?;

    if !CARGO_STATUS_VERBS.contains(&verb) {
        return None;
    }

    let verb_lower = verb.to_ascii_lowercase();
    let rest = rest.trim();

    if rest.is_empty() {
        Some(verb_lower)
    } else {
        Some(format!("{verb_lower} {rest}"))
    }
}

fn format_step(prefix: Option<&str>, step: &str, warnings: usize, errors: usize) -> String {
    let mut out = match prefix {
        Some(prefix) if !prefix.is_empty() => format!("{prefix} · {step}"),
        _ => step.to_owned(),
    };

    match (warnings, errors) {
        (0, 0) => {}
        (w, 0) => {
            let noun = if w == 1 { "warning" } else { "warnings" };
            out.push_str(&format!(" ({w} {noun})"));
        }
        (0, e) => {
            let noun = if e == 1 { "error" } else { "errors" };
            out.push_str(&format!(" ({e} {noun})"));
        }
        (w, e) => {
            let w_noun = if w == 1 { "warning" } else { "warnings" };
            let e_noun = if e == 1 { "error" } else { "errors" };
            out.push_str(&format!(" ({w} {w_noun}, {e} {e_noun})"));
        }
    }

    out
}

pub(crate) fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                // CSI: ESC [ ... final byte in 0x40..=0x7E.
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                // OSC (e.g. OSC 8 hyperlinks): ESC ] ... (BEL | ST).
                Some(']') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\x07' || next == '\u{9c}' {
                            break;
                        }
                        if next == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                // DCS / SOS / PM / APC string sequences: ESC (P|X|^|_) ... ST.
                Some('P' | 'X' | '^' | '_') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\u{9c}' {
                            break;
                        }
                        if next == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                // 2-byte escape sequence.
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
        } else if c != '\r' {
            out.push(c);
        }
    }

    out
}

#[allow(
    clippy::disallowed_methods,
    reason = "cargo says where the manifests are"
)]
pub(crate) fn find_wasm_artifact(messages: &[Message], manifest: &Path) -> Option<PathBuf> {
    let manifest = std::fs::canonicalize(manifest).unwrap_or_else(|_| manifest.to_owned());
    let mut found = None;

    for message in messages {
        let Message::CompilerArtifact(artifact) = message else {
            continue;
        };

        let Some(path) = artifact.manifest_path.as_deref() else {
            continue;
        };

        let path = Path::new(path);

        if path != manifest && std::fs::canonicalize(path).ok().as_deref() != Some(&manifest) {
            continue;
        }

        for filename in &artifact.filenames {
            if filename.ends_with(".wasm") {
                found = Some(PathBuf::from(filename));
            }
        }
    }

    found
}

#[cfg(test)]
mod tests {
    use fanfare::testing::Recorder;

    use super::*;

    #[test]
    fn decodes_compiler_artifact() {
        let line = r#"{"reason":"compiler-artifact","package_id":"path+file:///repo#kick@0.3.1","manifest_path":"/repo/Cargo.toml","target":{"kind":["bin"],"crate_types":["bin"],"name":"kick","src_path":"/repo/src/main.rs","edition":"2024","doc":true,"doctest":false,"test":true},"profile":{"opt_level":"0","debuginfo":2,"debug_assertions":true,"overflow_checks":true,"test":false},"features":[],"filenames":["/repo/target/debug/kick"],"executable":"/repo/target/debug/kick","fresh":false}"#;

        let msg = decode_message(line).unwrap();
        let Message::CompilerArtifact(artifact) = msg else {
            panic!("expected compiler-artifact, got {msg:?}");
        };

        assert_eq!(
            artifact.package_id.as_deref(),
            Some("path+file:///repo#kick@0.3.1")
        );
        assert_eq!(artifact.manifest_path.as_deref(), Some("/repo/Cargo.toml"));
        assert_eq!(artifact.target.name, "kick");
        assert_eq!(artifact.target.kind, ["bin"]);
        assert_eq!(artifact.filenames, ["/repo/target/debug/kick"]);
        assert_eq!(
            artifact.executable.as_deref(),
            Some("/repo/target/debug/kick")
        );
        assert!(!artifact.fresh);
    }

    #[test]
    fn decodes_compiler_message() {
        let line = r#"{"reason":"compiler-message","package_id":"path+file:///repo#kick@0.3.1","manifest_path":"/repo/Cargo.toml","target":{"kind":["bin"],"name":"kick"},"message":{"rendered":"warning: unused variable\n","level":"warning","message":"unused variable","children":[],"spans":[]}}"#;

        let msg = decode_message(line).unwrap();
        let Message::CompilerMessage(cm) = msg else {
            panic!("expected compiler-message, got {msg:?}");
        };

        assert_eq!(cm.target.name, "kick");
        assert_eq!(
            cm.message.rendered.as_deref(),
            Some("warning: unused variable\n")
        );
        assert_eq!(cm.message.level.as_deref(), Some("warning"));
    }

    #[test]
    fn decodes_build_script_and_finished_and_unknown() {
        let script = r#"{"reason":"build-script-executed","package_id":"registry+https://github.com/rust-lang/crates.io-index#ring@0.17.0","linked_libs":[]}"#;
        let Message::BuildScriptExecuted(bs) = decode_message(script).unwrap() else {
            panic!("expected build-script-executed");
        };
        assert_eq!(
            short_pkg_name(bs.package_id.as_deref().unwrap()),
            Some("ring")
        );

        let finished = r#"{"reason":"build-finished","success":true}"#;
        let Message::BuildFinished(bf) = decode_message(finished).unwrap() else {
            panic!("expected build-finished");
        };
        assert!(bf.success);

        let unknown = r#"{"reason":"future-cargo-event","extra":123}"#;
        assert_eq!(decode_message(unknown).unwrap(), Message::Other);
    }

    #[test]
    fn decodes_cargo_metadata() {
        let json = br#"{"packages":[],"workspace_members":[],"target_directory":"/repo/target","version":1,"workspace_root":"/repo"}"#;
        let metadata = decode_metadata(json).unwrap();
        assert_eq!(metadata.target_directory, "/repo/target");
    }

    #[test]
    fn message_format_is_not_an_argument_of_the_program() {
        let prepare = |args: &[&str]| {
            let mut cmd = Command::new("cargo");
            cmd.args(args.iter().copied());
            let (prepared, json_mode) = prepare_command(&cmd, false);
            assert!(json_mode);

            prepared
                .args
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };

        assert_eq!(
            prepare(&["run", "x"]),
            ["run", "--message-format=json", "x"]
        );
        assert_eq!(
            prepare(&["run", "--", "x"]),
            ["run", "--message-format=json", "--", "x"]
        );
        assert_eq!(
            prepare(&["+nightly", "--color", "never", "r", "-q", "x", "-y"]),
            [
                "+nightly",
                "--color",
                "never",
                "r",
                "--message-format=json",
                "-q",
                "x",
                "-y",
            ]
        );
        assert_eq!(prepare(&["build"]), ["build", "--message-format=json"]);
    }

    #[test]
    fn prepares_cargo_test_with_separator() {
        let mut cmd = Command::new("cargo");
        cmd.args(["test", "--lib", "--", "--nocapture"]);

        let (prepared, json_mode) = prepare_command(&cmd, true);
        assert!(json_mode);
        let args: Vec<_> = prepared
            .args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "test",
                "--message-format=json-diagnostic-rendered-ansi",
                "--lib",
                "--",
                "--nocapture",
            ]
        );
    }

    #[test]
    fn respects_existing_message_format() {
        let mut cmd = Command::new("cargo");
        cmd.args(["build", "--message-format", "json-render-diagnostics"]);

        let (prepared, json_mode) = prepare_command(&cmd, true);
        assert!(json_mode);
        assert_eq!(prepared.args.len(), 3);

        let mut cmd = Command::new("cargo");
        cmd.args(["build", "--message-format=short"]);

        let (prepared, json_mode) = prepare_command(&cmd, false);
        assert!(!json_mode);
        assert_eq!(prepared.args.len(), 2);
    }

    #[test]
    fn detects_rustup_run_cargo() {
        let mut cmd = Command::new("rustup");
        cmd.args(["run", "1.80.0", "--", "cargo", "build", "--all-features"]);

        assert!(is_cargo_command(&cmd));
        let (prepared, json_mode) = prepare_command(&cmd, false);
        assert!(json_mode);
        let args: Vec<_> = prepared
            .args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "run",
                "1.80.0",
                "--",
                "cargo",
                "build",
                "--message-format=json",
                "--all-features",
            ]
        );
    }

    #[test]
    fn skips_message_format_for_unsupported_subcommands() {
        let mut cmd = Command::new("cargo");
        cmd.args(["publish", "--dry-run"]);

        assert!(is_cargo_command(&cmd));
        let (prepared, json_mode) = prepare_command(&cmd, true);
        assert!(!json_mode);
        assert_eq!(prepared.args.len(), 2);

        let mut cmd = Command::new("cargo");
        cmd.args(["upgrade", "--workspace"]);
        assert!(is_cargo_command(&cmd));
        let (prepared, json_mode) = prepare_command(&cmd, true);
        assert!(!json_mode);
        assert_eq!(prepared.args.len(), 2);
    }

    #[test]
    fn parses_cargo_status_lines_and_strips_ansi() {
        let line = "\x1b[1;32m   Compiling\x1b[0m kick v0.3.1 (/repo)\n";
        let plain = strip_ansi(line);
        assert_eq!(
            parse_cargo_status(plain.trim()).as_deref(),
            Some("compiling kick v0.3.1 (/repo)")
        );

        let err = "\x1b[1;31merror\x1b[0m: could not compile `kick`";
        let plain = strip_ansi(err);
        assert_eq!(parse_cargo_status(plain.trim()), None);

        let osc8_st = "\x1b[1;32m    Finished\x1b[0m \x1b]8;;https://doc.rust-lang.org/cargo/reference/profiles.html#default-profiles\x1b\\`release` profile [optimized]\x1b]8;;\x1b\\ target(s) in 15.35s";
        let plain = strip_ansi(osc8_st);
        assert_eq!(
            parse_cargo_status(plain.trim()).as_deref(),
            Some("finished `release` profile [optimized] target(s) in 15.35s")
        );

        let osc8_bel = "link: \x1b]8;;https://example.com\x07click\x1b]8;;\x07!";
        assert_eq!(strip_ansi(osc8_bel), "link: click!");
    }

    #[test]
    fn formats_step_with_diagnostics_counts() {
        assert_eq!(format_step(None, "compiling kick", 0, 0), "compiling kick");
        assert_eq!(
            format_step(Some("Rust 1.80.0"), "compiling kick", 1, 0),
            "Rust 1.80.0 · compiling kick (1 warning)"
        );
        assert_eq!(
            format_step(None, "built kick (bin)", 2, 1),
            "built kick (bin) (2 warnings, 1 error)"
        );
    }

    #[test]
    fn reads_messages_and_captures_stderr_lines() {
        let stdout = "{\"reason\":\"build-finished\",\"success\":true}\n";
        let stderr = "   Compiling demo v0.1.0\nwarning: test\n";

        let mut seen = Vec::new();
        let mut on_line = |line: &str| {
            seen.push(line.to_owned());
        };

        let messages = read_output(
            stdout.as_bytes(),
            stderr.as_bytes(),
            true,
            RunOptions {
                quiet: true,
                on_stderr_line: Some(&mut on_line),
                ..Default::default()
            },
            &Printed::new(&Recorder::new(), CommandLog::default(), true),
        )
        .unwrap();

        assert_eq!(
            messages,
            [Message::BuildFinished(BuildFinished { success: true })]
        );
        assert_eq!(seen, ["   Compiling demo v0.1.0\n", "warning: test\n"]);
    }

    #[test]
    fn reads_stdout_which_is_not_utf8() {
        let stdout = b"printed \xff\n{\"reason\":\"build-finished\",\"success\":true}\n\xfe";

        let read = |json_mode| {
            let printed = Printed::new(&Recorder::new(), CommandLog::default(), false);
            let opts = RunOptions::default();
            let messages = read_output(&stdout[..], &b""[..], json_mode, opts, &printed).unwrap();
            (messages, printed.held.into_inner().unwrap())
        };

        let (messages, held) = read(true);
        assert_eq!(
            messages,
            [Message::BuildFinished(BuildFinished { success: true })]
        );
        assert_eq!(held, b"printed \xff\n\xfe\n");

        let (messages, held) = read(false);
        assert!(messages.is_empty());
        assert_eq!(held, [&stdout[..], b"\n"].concat());
    }

    #[cfg(unix)]
    #[test]
    fn diagnostics_follow_the_step_which_failed() {
        use std::io;
        use std::os::unix::process::ExitStatusExt;

        use fanfare::testing::Outcome;

        let run = |code: i32, quiet, outcome, result: &str, output: &str| {
            let warning = r#"{"reason":"compiler-message","message":{"rendered":"warning: unused\n\n","level":"warning"}}"#;

            let ((), shown) = fanfare::testing::record(|scope| {
                let step = scope.step("build");
                step.result("ran");

                let printed = Printed::new(&step, CommandLog::default(), quiet);
                let opts = RunOptions {
                    quiet,
                    ..Default::default()
                };

                read_output(warning.as_bytes(), io::empty(), true, opts, &printed).unwrap();
                printed.finish(ExitStatus::from_raw(code << 8));

                if code == 0 { step.ok() } else { step.fail() }
            });

            let task = shown.group("build").task("build");
            assert_eq!(task.outcome(), outcome, "{shown}");
            assert_eq!(task.result(), Some(result), "{shown}");
            assert_eq!(task.output(), output.as_bytes(), "{shown}");
        };

        run(0, false, Outcome::Ok, "ran", "warning: unused");
        run(
            101,
            false,
            Outcome::Failed,
            "exit code 101",
            "warning: unused",
        );
        run(101, true, Outcome::Failed, "ran", "");
    }

    #[test]
    fn secrets_are_hidden_in_what_is_shown_but_not_in_messages() {
        let warning = r#"{"reason":"compiler-message","message":{"rendered":"warning: hunter2\n","level":"warning"}}"#;
        let stdout = format!("{warning}\nprinted hunter2\n");
        let stderr = "error: got hunter2\n   Compiling hunter2 v0.1.0\n";

        for verbose in [0, 1] {
            let ((), shown) = terminal::capture(verbose, |scope| {
                let mut secrets = Secrets::default();
                secrets.insert("hunter2");
                terminal::add_secrets(&secrets);

                let step = scope.step("build");
                let log = CommandLog::start_by_level(&step, 1, None, || String::from("cargo"));
                let printed = Printed::new(&step, log, false);
                let mut lines = String::new();
                let mut on_line = |line: &str| lines.push_str(line);

                let opts = RunOptions {
                    on_stderr_line: Some(&mut on_line),
                    ..Default::default()
                };

                let messages =
                    read_output(stdout.as_bytes(), stderr.as_bytes(), true, opts, &printed)
                        .unwrap();

                let [Message::CompilerMessage(message)] = &messages[..] else {
                    panic!("{messages:?}");
                };

                let rendered = message.message.rendered.as_deref();
                assert_eq!(rendered, Some("warning: hunter2\n"));
                assert_eq!(lines, stderr);

                printed.show(b"shown hunter2\n");
                printed.finish(ExitStatus::default());
                step.fail();
            });

            let shown = shown.to_string();
            assert!(!shown.contains("hunter2"), "{shown}");

            for line in ["warning: ***", "printed ***", "error: got ***", "shown ***"] {
                assert!(shown.contains(line), "{shown}");
            }
        }
    }

    fn write_temp_crate(dir: &Path, main_rs: &str, build_rs: Option<&str>) {
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"fail-demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        std::fs::write(dir.join("src/main.rs"), main_rs).unwrap();

        if let Some(build_rs) = build_rs {
            std::fs::write(dir.join("build.rs"), build_rs).unwrap();
        }
    }

    #[test]
    fn failing_cargo_build_captures_error_diagnostics_and_stderr() {
        let dir = tempfile::tempdir().unwrap();
        write_temp_crate(
            dir.path(),
            "fn main() {\n    let x: i32 = \"not an integer\";\n    println!(\"{x}\");\n}\n",
            None,
        );

        let mut cmd = Command::new("cargo");
        cmd.current_dir(dir.path());
        cmd.env("CARGO_BUILD_JOBS", "4");
        cmd.args(["build"]);

        let mut stderr_lines = Vec::new();
        let mut on_line = |line: &str| {
            stderr_lines.push(line.to_owned());
        };

        let out = run_with(
            &Recorder::new(),
            &mut cmd,
            RunOptions {
                quiet: true,
                on_stderr_line: Some(&mut on_line),
                ..Default::default()
            },
        )
        .unwrap();

        assert!(!out.status.success(), "expected failing cargo build");

        let error_msgs: Vec<&CompilerMessage> = out
            .messages
            .iter()
            .filter_map(|m| match m {
                Message::CompilerMessage(cm) if cm.message.level.as_deref() == Some("error") => {
                    Some(cm)
                }
                _ => None,
            })
            .collect();

        assert!(
            !error_msgs.is_empty(),
            "expected at least one error compiler-message, got: {:?}",
            out.messages
        );

        let rendered_all: String = error_msgs
            .iter()
            .filter_map(|cm| cm.message.rendered.as_deref())
            .collect();
        let plain_rendered = strip_ansi(&rendered_all);
        assert!(
            plain_rendered.contains("E0308") && plain_rendered.contains("mismatched types"),
            "expected rendered E0308 diagnostic, got:\n{plain_rendered}"
        );

        assert!(
            out.messages
                .iter()
                .any(|m| matches!(m, Message::BuildFinished(BuildFinished { success: false }))),
            "expected BuildFinished {{ success: false }}, got: {:?}",
            out.messages
        );

        let stderr_joined = strip_ansi(&stderr_lines.join(""));
        assert!(
            stderr_joined.contains("could not compile `fail-demo`"),
            "expected cargo failure summary on stderr, got:\n{stderr_joined}"
        );
        assert!(
            !stderr_joined.contains("\"reason\":"),
            "raw cargo JSON should not leak onto stderr:\n{stderr_joined}"
        );
    }

    #[test]
    fn failing_cargo_build_supports_plain_and_ansi_json_formats() {
        let dir = tempfile::tempdir().unwrap();
        write_temp_crate(
            dir.path(),
            "fn main() {\n    let x: i32 = \"bad\";\n    let _ = x;\n}\n",
            None,
        );

        // Plain JSON format (no ANSI escapes in rendered diagnostics).
        let mut plain_cmd = Command::new("cargo");
        plain_cmd.current_dir(dir.path());
        plain_cmd.env("CARGO_BUILD_JOBS", "4");
        plain_cmd.args(["build", "--message-format=json"]);

        let plain_out = run_with(
            &Recorder::new(),
            &mut plain_cmd,
            RunOptions {
                quiet: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!plain_out.status.success());

        let plain_rendered: String = plain_out
            .messages
            .iter()
            .filter_map(|m| match m {
                Message::CompilerMessage(cm) => cm.message.rendered.as_deref(),
                _ => None,
            })
            .collect();
        assert!(
            plain_rendered.contains("mismatched types"),
            "missing plain diagnostic:\n{plain_rendered}"
        );
        assert!(
            !plain_rendered.contains("\x1b["),
            "plain json format should not emit ANSI escapes:\n{plain_rendered}"
        );

        // Colored JSON format (ANSI escapes preserved in rendered diagnostics).
        let mut ansi_cmd = Command::new("cargo");
        ansi_cmd.current_dir(dir.path());
        ansi_cmd.env("CARGO_BUILD_JOBS", "4");
        ansi_cmd.args(["build", "--message-format=json-diagnostic-rendered-ansi"]);

        let ansi_out = run_with(
            &Recorder::new(),
            &mut ansi_cmd,
            RunOptions {
                quiet: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!ansi_out.status.success());

        let ansi_rendered: String = ansi_out
            .messages
            .iter()
            .filter_map(|m| match m {
                Message::CompilerMessage(cm) => cm.message.rendered.as_deref(),
                _ => None,
            })
            .collect();
        assert!(
            ansi_rendered.contains("\x1b["),
            "ansi json format should preserve ANSI escapes:\n{ansi_rendered}"
        );
        assert!(
            strip_ansi(&ansi_rendered).contains("mismatched types"),
            "missing ansi diagnostic text:\n{ansi_rendered}"
        );
    }

    #[test]
    fn failing_build_script_surfaces_stderr_and_non_zero_status() {
        let dir = tempfile::tempdir().unwrap();
        write_temp_crate(
            dir.path(),
            "fn main() {}\n",
            Some(
                "fn main() {\n    eprintln!(\"boom from build script\");\n    std::process::exit(1);\n}\n",
            ),
        );

        let mut cmd = Command::new("cargo");
        cmd.current_dir(dir.path());
        cmd.env("CARGO_BUILD_JOBS", "4");
        cmd.args(["build"]);

        let mut stderr_lines = Vec::new();
        let mut on_line = |line: &str| {
            stderr_lines.push(line.to_owned());
        };

        let out = run_with(
            &Recorder::new(),
            &mut cmd,
            RunOptions {
                quiet: true,
                on_stderr_line: Some(&mut on_line),
                ..Default::default()
            },
        )
        .unwrap();

        assert!(!out.status.success(), "expected failing build script");

        let stderr_joined = strip_ansi(&stderr_lines.join(""));
        assert!(
            stderr_joined.contains("boom from build script"),
            "expected build script stderr to be captured, got:\n{stderr_joined}"
        );
    }
}
