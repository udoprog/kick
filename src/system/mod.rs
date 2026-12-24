mod dnf;
mod generic;
pub(crate) mod git;
mod node;
mod wsl;

use std::collections::BTreeSet;
use std::collections::HashSet;
use std::env;
use std::env::consts::{EXE_EXTENSION, EXE_SUFFIX};
use std::ffi::OsStr;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;

use fanfare::Scope;
use terrarium::Filesystem;

use crate::commands::Remediations;
use crate::config::Distribution;
use crate::error::{Context, Error, Message, Result};
use crate::process::Command;

pub(crate) use self::dnf::Dnf;
pub(crate) use self::generic::Generic;
pub(crate) use self::git::Git;
pub(crate) use self::node::{Node, NodeVersion};
pub(crate) use self::wsl::Wsl;
use crate::tilde::Tilde;

type ProbeFn = fn(&Scope, &Filesystem, &mut System, &Path) -> Result<()>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Name {
    Exact(&'static str),
    Prefix(&'static str),
}

const TESTS: &[(Name, ProbeFn, Allow)] = &[
    (Name::Exact("git"), git_probe, Allow::Default),
    (Name::Exact("wsl"), wsl_probe, Allow::System32),
    (Name::Exact("powershell"), powershell_probe, Allow::Default),
    (Name::Exact("pwsh"), pwsh_probe, Allow::Default),
    (Name::Exact("bash"), bash_probe, Allow::Default),
    (Name::Exact("podman"), podman_probe, Allow::Default),
    (Name::Exact("dnf"), dnf_probe, Allow::Default),
    (Name::Exact("sudo"), sudo_probe, Allow::Default),
    (Name::Exact("dpkg-query"), dpkg_query_probe, Allow::Default),
    (Name::Exact("apt"), apt_probe, Allow::Default),
    (Name::Prefix("node"), node_probe, Allow::Default),
];

#[cfg(windows)]
const MSYS_TESTS: &[(Name, ProbeFn, Allow)] =
    &[(Name::Exact("bash"), bash_msys64_probe, Allow::Default)];

/// Detect system commands.
#[derive(Default)]
pub(crate) struct System {
    visited: HashSet<(PathBuf, Name)>,
    pub(crate) git: Vec<Git>,
    pub(crate) wsl: Vec<Wsl>,
    pub(crate) powershell: Vec<Generic>,
    pub(crate) pwsh: Vec<Generic>,
    pub(crate) bash: Vec<Generic>,
    pub(crate) node: Vec<Node>,
    pub(crate) podman: Vec<Generic>,
    pub(crate) dnf: Vec<Dnf>,
    pub(crate) sudo: Vec<Generic>,
    pub(crate) dpkg_query: Vec<Generic>,
    pub(crate) apt: Vec<Generic>,
    installed_debian: Mutex<Option<BTreeSet<String>>>,
    installed_fedora: Mutex<Option<BTreeSet<String>>>,
}

impl System {
    /// Find a node version to use.
    pub(crate) fn find_node(&self, major: u64) -> Result<&Node> {
        if self.node.is_empty() {
            return Err(Error::from(Message::NodeNotFound));
        }

        let Some(node) = self.node.iter().find(|n| n.version.major >= major) else {
            let alternatives = self
                .node
                .iter()
                .map(|n| n.version.to_string())
                .collect::<Vec<_>>()
                .join(", ");

            return Err(Error::from(Message::NodeVersionNotFound {
                major,
                alternatives,
            }));
        };

        Ok(node)
    }

    /// Enumerate all tools.
    pub(crate) fn tools(&self) -> impl Iterator<Item = (&'static str, &Path, Option<String>)> + '_ {
        let a = self.git.iter().map(|c| ("git", c.path.as_path(), None));

        let b = self.wsl.iter().map(|c| ("wsl", c.path.as_path(), None));

        let c = self
            .powershell
            .iter()
            .map(|c| ("powershell", c.path.as_path(), None));

        let pwsh = self.pwsh.iter().map(|c| ("pwsh", c.path.as_path(), None));

        let d = self.bash.iter().map(|c| ("bash", c.path.as_path(), None));

        let e = self
            .podman
            .iter()
            .map(|c| ("podman", c.path.as_path(), None));

        let f = self
            .node
            .iter()
            .map(|c| ("node", c.path.as_path(), Some(c.version.to_string())));

        a.chain(b).chain(c).chain(pwsh).chain(d).chain(e).chain(f)
    }

    #[cfg(windows)]
    fn windows(&mut self, scope: &Scope, fs: &Filesystem) -> Result<()> {
        let msys = Path::new("C:\\msys64");

        if fs.is_dir(msys) {
            let mut path = msys.to_owned();
            path.push("usr");
            path.push("bin");
            self.test_paths(scope, fs, &mut path, MSYS_TESTS)?;
        }

        Ok(())
    }

    #[cfg(not(windows))]
    fn windows(&mut self, _: &Scope, _: &Filesystem) -> Result<()> {
        Ok(())
    }

    /// Visit a full path with the given symbolic name.
    fn should_visit_parent(&mut self, fs: &Filesystem, path: &Path, name: Name) -> bool {
        let Some(parent) = path.parent() else {
            return false;
        };

        let Ok(parent) = fs.canonicalize(parent) else {
            return false;
        };

        self.visited.insert((parent, name))
    }

    fn probe_path(
        &mut self,
        scope: &Scope,
        fs: &Filesystem,
        path: &Path,
        test_fn: ProbeFn,
        allow: Allow,
    ) -> Result<()> {
        let mut ignored = false;

        if cfg!(windows)
            && let Some(reason) = test_windows_ignored(fs, path, allow)
        {
            // Non-existant files will be I/O ignored, avoid
            // spamming log entries for it.
            if reason != IgnoreReason::Io {
                tracing::debug!(path = ?path.tilde(), "Ignored: {reason}");
            }

            ignored = true;
        }

        if !ignored {
            tracing::trace!(path = ?path.tilde(), "testing");

            if let Err(error) = test_fn(scope, fs, self, path) {
                tracing::trace!(path = ?path.tilde(), %error, "Failed test");
            }
        }

        Ok(())
    }

    fn test_paths(
        &mut self,
        scope: &Scope,
        fs: &Filesystem,
        path: &mut PathBuf,
        tests: &[(Name, ProbeFn, Allow)],
    ) -> Result<()> {
        let Ok(canonical) = fs.canonicalize(&*path) else {
            return Ok(());
        };

        for &(name, test_fn, allow) in tests {
            if !self.visited.insert((canonical.clone(), name)) {
                continue;
            }

            match name {
                Name::Exact(exact) => {
                    path.push(exact);
                    path.set_extension(EXE_EXTENSION);
                    self.probe_path(scope, fs, path, test_fn, allow)?;
                    path.pop();
                }
                Name::Prefix(prefix) => {
                    let iter = match fs.read_dir(&canonical) {
                        Ok(iter) => iter,
                        Err(e) => {
                            tracing::debug!(path = ?canonical.tilde(), error = ?e, "Failed to read directory");
                            continue;
                        }
                    };

                    for e in iter {
                        let e = match e {
                            Ok(e) => e,
                            Err(e) => {
                                tracing::debug!(path = ?canonical.tilde(), error = ?e, "Failed to read directory");
                                break;
                            }
                        };

                        let n = e.file_name();

                        if let Some(n) = n.to_str()
                            && n.starts_with(prefix)
                        {
                            path.push(n);
                            self.probe_path(scope, fs, path, test_fn, allow)?;
                            path.pop();
                        }
                    }
                }
            }
        }

        Ok(())
    }

    pub(crate) fn debian_ensure_packages(
        &self,
        scope: &Scope,
        what: impl fmt::Display,
        packages: impl IntoIterator<Item: AsRef<str>>,
        suggestions: &mut Remediations,
    ) -> Result<()> {
        let Some(sudo) = self.sudo.first() else {
            return Err(Error::from(Message::ToolNotAvailable { tool: "sudo" }));
        };

        let Some(dpkg_query) = self.dpkg_query.first() else {
            return Err(Error::from(Message::ToolNotAvailable {
                tool: "dpkg-query",
            }));
        };

        let Some(apt) = self.apt.first() else {
            return Err(Error::from(Message::ToolNotAvailable { tool: "apt" }));
        };

        let mut wanted = BTreeSet::new();

        for package in packages {
            wanted.insert(package.as_ref().to_owned());
        }

        let mut cache = self
            .installed_debian
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let installed = match cache.as_ref() {
            Some(installed) => installed,
            None => {
                let mut set = BTreeSet::new();
                dpkg_query_list_installed(
                    scope,
                    dpkg_query.command(),
                    DPKG_QUERY_FORMAT,
                    |package| {
                        set.insert(package.to_owned());
                    },
                )?;
                cache.insert(set)
            }
        };

        wanted.retain(|package| !installed.contains(package));

        if !wanted.is_empty() {
            let command = install_command(sudo, &apt.path, "--yes", wanted);
            suggestions.command(format_args!("Some packages in {what} are missing"), command);
        }

        Ok(())
    }

    pub(crate) fn debian_ensure_wsl_packages(
        &self,
        scope: &Scope,
        path: impl AsRef<Path>,
        dist: Distribution,
        packages: impl IntoIterator<Item: AsRef<str>>,
        suggestions: &mut Remediations,
    ) -> Result<()> {
        let path = path.as_ref();

        let Some(wsl) = self.wsl.first() else {
            return Err(Error::from(Message::ToolNotAvailable { tool: "WSL" }));
        };

        let mut wanted = BTreeSet::new();

        for package in packages {
            wanted.insert(package.as_ref().to_owned());
        }

        let mut command = wsl.shell(path, dist);
        command.args(["dpkg-query"]);

        dpkg_query_list_installed(scope, command, DPKG_QUERY_FORMAT_WSL, |package| {
            wanted.remove(package);
        })?;

        if !wanted.is_empty() {
            let packages = wanted.into_iter().collect::<Vec<_>>();
            let packages = packages.join(" ");

            let mut command = wsl.shell(path, dist);

            command.args(["bash", "-i", "-c"]).arg(format!(
                "sudo apt update && sudo apt install --yes {packages}"
            ));

            suggestions.command(format_args!("Some packages in {dist} are missing"), command);
        }

        Ok(())
    }

    pub(crate) fn fedora_ensure_packages(
        &self,
        scope: &Scope,
        what: impl fmt::Display,
        packages: impl IntoIterator<Item: AsRef<str>>,
        suggestions: &mut Remediations,
    ) -> Result<()> {
        let Some(sudo) = self.sudo.first() else {
            return Err(Error::from(Message::ToolNotAvailable { tool: "sudo" }));
        };

        let Some(dnf) = self.dnf.first() else {
            return Err(Error::from(Message::ToolNotAvailable { tool: "dnf" }));
        };

        let mut wanted = BTreeSet::new();

        for package in packages {
            wanted.insert(package.as_ref().to_owned());
        }

        let mut cache = self
            .installed_fedora
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let installed = match cache.as_ref() {
            Some(installed) => installed,
            None => {
                let set: BTreeSet<String> = dnf.list_installed(scope)?.into_iter().collect();
                cache.insert(set)
            }
        };

        wanted.retain(|package| !installed.contains(package));

        if !wanted.is_empty() {
            let command = install_command(sudo, &dnf.path, "--assumeyes", wanted);
            suggestions.command(format_args!("Some packages in {what} are missing"), command);
        }

        Ok(())
    }
}

/// Detect everything useful we can find in the environment.
pub(crate) fn detect(scope: &Scope, fs: &Filesystem) -> Result<System> {
    let mut system = System::default();

    system.windows(scope, fs)?;

    if let Some(path) = env::var_os("GIT_PATH") {
        let path = PathBuf::from(path);

        if system.should_visit_parent(fs, &path, Name::Exact("git"))
            && probe(scope, fs, &path, "--version")?
        {
            system.git.push(Git::new(path));
        }
    }

    if let Some(path) = env::var_os("PATH") {
        for mut path in env::split_paths(&path) {
            system.test_paths(scope, fs, &mut path, TESTS)?;
        }
    }

    system.visited = HashSet::new();
    Ok(system)
}

fn git_probe(scope: &Scope, fs: &Filesystem, s: &mut System, path: &Path) -> Result<()> {
    if probe(scope, fs, path, "--version")? {
        s.git.push(Git::new(path.to_owned()))
    }

    Ok(())
}

fn wsl_probe(scope: &Scope, fs: &Filesystem, s: &mut System, path: &Path) -> Result<()> {
    if probe(scope, fs, path, "--version")? {
        s.wsl.push(Wsl::new(path.to_owned()))
    }

    Ok(())
}

fn powershell_probe(scope: &Scope, fs: &Filesystem, s: &mut System, path: &Path) -> Result<()> {
    if probe(scope, fs, path, "-Help")? {
        s.powershell.push(Generic::new(path.to_owned()));
    }

    Ok(())
}

fn pwsh_probe(scope: &Scope, fs: &Filesystem, s: &mut System, path: &Path) -> Result<()> {
    if probe(scope, fs, path, "--version")? {
        s.pwsh.push(Generic::new(path.to_owned()));
    }

    Ok(())
}

fn node_probe(scope: &Scope, fs: &Filesystem, s: &mut System, path: &Path) -> Result<()> {
    if let Some(version) =
        probe_with_out(scope, fs, path, "--version")?.and_then(NodeVersion::parse)
    {
        s.node.push(Node::new(path.to_owned(), version));
    }

    Ok(())
}

fn bash_probe(scope: &Scope, fs: &Filesystem, s: &mut System, path: &Path) -> Result<()> {
    if probe(scope, fs, path, "--version")? {
        s.bash.push(Generic::new(path.to_owned()));
    }

    Ok(())
}

fn podman_probe(scope: &Scope, fs: &Filesystem, s: &mut System, path: &Path) -> Result<()> {
    if probe(scope, fs, path, "--version")? {
        s.podman.push(Generic::new(path.to_owned()));
    }

    Ok(())
}

fn dnf_probe(scope: &Scope, fs: &Filesystem, s: &mut System, path: &Path) -> Result<()> {
    if probe(scope, fs, path, "--version")? {
        s.dnf.push(Dnf::new(path.to_owned()));
    }

    Ok(())
}

fn sudo_probe(scope: &Scope, fs: &Filesystem, s: &mut System, path: &Path) -> Result<()> {
    if probe(scope, fs, path, "--version")? {
        s.sudo.push(Generic::new(path.to_owned()));
    }

    Ok(())
}

fn dpkg_query_probe(scope: &Scope, fs: &Filesystem, s: &mut System, path: &Path) -> Result<()> {
    if probe(scope, fs, path, "--version")? {
        s.dpkg_query.push(Generic::new(path.to_owned()));
    }

    Ok(())
}

fn apt_probe(scope: &Scope, fs: &Filesystem, s: &mut System, path: &Path) -> Result<()> {
    if probe(scope, fs, path, "--version")? {
        s.apt.push(Generic::new(path.to_owned()));
    }

    Ok(())
}

#[cfg_attr(not(windows), allow(unused))]
fn bash_msys64_probe(scope: &Scope, fs: &Filesystem, s: &mut System, path: &Path) -> Result<()> {
    if probe(scope, fs, path, "--version")? {
        let mut generic = Generic::new(path.to_owned());

        if let Some(path) = path.parent() {
            generic.add_path(path.to_owned());
        }

        s.bash.push(generic);
    }

    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Allow {
    Default,
    System32,
}

#[derive(PartialEq)]
enum IgnoreReason {
    Io,
    System32,
    ZeroSized,
}

impl fmt::Display for IgnoreReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            IgnoreReason::Io => write!(f, "Failed to get metadata"),
            IgnoreReason::System32 => write!(f, "System32 binary (Probably WSL)"),
            IgnoreReason::ZeroSized => write!(f, "Zero-sized Execution Alias (Probably WSL)"),
        }
    }
}

/// Test if the path should be ignored through the policy.
fn test_windows_ignored(fs: &Filesystem, path: &Path, allow: Allow) -> Option<IgnoreReason> {
    if allow != Allow::System32
        && let Some(dir) = path.parent().and_then(|p| p.file_name())
        && dir.eq_ignore_ascii_case("System32")
    {
        return Some(IgnoreReason::System32);
    }

    let Ok(m) = fs.metadata(path) else {
        return Some(IgnoreReason::Io);
    };

    // On Windows, empty files are used as App Execution Aliases.
    if m.len() == 0 {
        return Some(IgnoreReason::ZeroSized);
    }

    None
}

/// Why there is nothing to start at `path`, if there isn't.
///
/// Starting a program also tries its path with `suffix` added, which is `.exe`
/// on Windows.
fn missing(
    path: &Path,
    suffix: &str,
    look_up: impl Fn(&Path) -> io::Result<()>,
) -> Option<io::Error> {
    let error_if_missing = |path: &Path| {
        look_up(path).err().filter(|e| {
            matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            )
        })
    };

    let error = error_if_missing(path)?;

    if !suffix.is_empty() {
        let mut path = path.as_os_str().to_owned();
        path.push(suffix);
        error_if_missing(Path::new(&path))?;
    }

    Some(error)
}

/// Fail if there is no such program, so that it isn't shown as a command which
/// could not be started.
fn ensure_present(fs: &Filesystem, command: &OsStr) -> Result<()> {
    // NB: A dangling link is there, so starting it gets to say what is wrong.
    let look_up = |path: &Path| fs.symlink_metadata(path).map(drop);

    match missing(Path::new(command), EXE_SUFFIX, look_up) {
        Some(error) => Err(error).with_context(|| Message::ProbingCommand {
            command: command.to_string_lossy().into_owned(),
        }),
        None => Ok(()),
    }
}

fn probe(
    scope: &Scope,
    fs: &Filesystem,
    command: impl AsRef<OsStr>,
    arg: impl AsRef<OsStr>,
) -> Result<bool> {
    let command = command.as_ref();
    let arg = arg.as_ref();

    ensure_present(fs, command)?;

    match Command::new(command)
        .arg(arg)
        .lookup()
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status(scope)
    {
        Ok(status) => Ok(status.success()),
        Err(e) => Err(e).with_context(|| Message::ProbingCommandArg {
            command: command.to_string_lossy().into_owned(),
            arg: arg.to_string_lossy().into_owned(),
        }),
    }
}

fn probe_with_out(
    scope: &Scope,
    fs: &Filesystem,
    command: impl AsRef<OsStr>,
    arg: impl AsRef<OsStr>,
) -> Result<Option<String>> {
    let command = command.as_ref();
    let arg = arg.as_ref();

    ensure_present(fs, command)?;

    match Command::new(command)
        .arg(arg)
        .lookup()
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output(scope)
    {
        Ok(output) => {
            if !output.status.success() {
                return Ok(None);
            }

            let string = String::from_utf8(output.stdout).with_context(|| {
                Message::DecodingCommandOutput {
                    command: command.to_string_lossy().into_owned(),
                }
            })?;
            Ok(Some(string))
        }
        Err(e) => Err(e).with_context(|| Message::ProbingCommandArg {
            command: command.to_string_lossy().into_owned(),
            arg: arg.to_string_lossy().into_owned(),
        }),
    }
}

/// What `dpkg-query` prints for each package, see [`parse_dpkg_query`].
const DPKG_QUERY_FORMAT: &str = "${db:Status-Status} ${Package}\n";

/// The same through WSL, where a shell expands the arguments.
const DPKG_QUERY_FORMAT_WSL: &str = "\\${db:Status-Status} \\${Package}\n";

/// The command which has the package manager at `manager` install `packages`,
/// with `yes` being its option for not asking.
fn install_command(
    sudo: &Generic,
    manager: &Path,
    yes: &str,
    packages: impl IntoIterator<Item = String>,
) -> Command {
    let mut command = sudo.command();
    command.arg("--");
    command.arg(manager);
    command.args(["install", yes]);
    command.args(packages);
    command
}

fn dpkg_query_list_installed(
    scope: &Scope,
    mut command: Command,
    format: &str,
    visit: impl FnMut(&str),
) -> Result<()> {
    let output = command
        .lookup()
        .args(["-W", "-f", format])
        .stdout(Stdio::piped())
        .output(scope)?;

    if !output.status.success() {
        return Err(Error::from(Message::DpkgQueryFailed(output.status)));
    }

    parse_dpkg_query(&output.stdout).for_each(visit);
    Ok(())
}

/// The packages which are installed according to lines of `<status> <package>`.
fn parse_dpkg_query(output: &[u8]) -> impl Iterator<Item = &str> {
    output.split(|&b| b == b'\n').filter_map(|line| {
        match str::from_utf8(line).ok()?.split_once(' ')? {
            ("installed", package) => Some(package),
            _ => None,
        }
    })
}

#[cfg(test)]
mod tests {
    use std::env;
    use std::io;
    use std::path::Path;

    use fanfare::Scope;

    use super::{
        DPKG_QUERY_FORMAT, DPKG_QUERY_FORMAT_WSL, Generic, install_command, missing,
        parse_dpkg_query, probe, probe_with_out,
    };
    use crate::terminal;
    use crate::testing::real;

    #[test]
    fn installed_debian_packages() {
        let output = b"installed gcc\nconfig-files make\nnot-installed vim\ninstalled libssl-dev\n";

        assert_eq!(
            parse_dpkg_query(output).collect::<Vec<_>>(),
            ["gcc", "libssl-dev"]
        );
    }

    #[test]
    fn dpkg_query_formats_are_the_same_past_a_shell() {
        assert!(!DPKG_QUERY_FORMAT.contains('\\'));
        assert_eq!(DPKG_QUERY_FORMAT_WSL.replace("\\$", "$"), DPKG_QUERY_FORMAT);
    }

    #[test]
    fn each_package_is_an_argument() {
        let sudo = Generic::new("sudo".into());
        let packages = ["gcc", "pkg-config"].map(String::from);
        let command = install_command(&sudo, Path::new("apt"), "--yes", packages);

        assert_eq!(command.command.to_string_lossy(), "sudo");

        let args = command.args.iter().map(|arg| arg.to_string_lossy());
        assert_eq!(
            args.collect::<Vec<_>>(),
            ["--", "apt", "install", "--yes", "gcc", "pkg-config"]
        );
    }

    /// Probe with `--verbose` given twice, returning what is shown of the
    /// commands it runs.
    fn probed<T>(f: impl FnOnce(&Scope) -> T) -> (T, String) {
        let (result, shown) = terminal::capture(2, |scope| {
            let step = scope.step("probing");
            let result = f(&step);
            step.ok();
            result
        });

        let output = shown.group("probing").task("probing").output();
        (result, String::from_utf8_lossy(output).into_owned())
    }

    #[test]
    fn probing_a_missing_program_shows_nothing() {
        let path = env::temp_dir().join("kick-test-no-such-program");

        let (result, shown) = probed(|scope| probe(scope, &real(), &path, "--version"));
        assert!(result.is_err());
        assert_eq!(shown, "");

        let (result, shown) = probed(|scope| probe_with_out(scope, &real(), &path, "--version"));
        assert!(result.is_err());
        assert_eq!(shown, "");
    }

    #[test]
    fn probing_a_program_shows_its_exit_code() {
        let path = env::current_exe().unwrap();

        let (result, shown) = probed(|scope| probe(scope, &real(), &path, "--help"));
        assert!(result.unwrap());
        assert!(shown.ends_with("\nended with exit code 0\n"), "{shown}");

        let (result, shown) = probed(|scope| probe(scope, &real(), &path, "--no-such-option"));
        assert!(!result.unwrap());
        assert!(shown.contains("\nended with exit code "), "{shown}");
        assert!(!shown.contains("exit code 0\n"), "{shown}");

        let (result, shown) = probed(|scope| probe_with_out(scope, &real(), &path, "--help"));
        assert!(result.unwrap().is_some());
        assert!(shown.ends_with("\nended with exit code 0\n"), "{shown}");
    }

    #[test]
    fn probing_what_can_not_be_started_says_why() {
        let directory = env::temp_dir();

        let (result, shown) = probed(|scope| probe(scope, &real(), &directory, "--version"));
        assert!(result.is_err());
        assert!(shown.contains("\nended with not started: "), "{shown}");
    }

    #[test]
    fn only_what_is_not_there_is_missing() {
        let is_missing = |path: &str, suffix: &str, there: &str, otherwise: io::ErrorKind| {
            missing(Path::new(path), suffix, |path| {
                if path == Path::new(there) {
                    Ok(())
                } else {
                    Err(otherwise.into())
                }
            })
            .is_some()
        };

        let not_found = io::ErrorKind::NotFound;

        assert!(!is_missing("bin/git", "", "bin/git", not_found));
        assert!(is_missing("bin/git", "", "bin/git.exe", not_found));
        assert!(!is_missing("bin/git", ".exe", "bin/git.exe", not_found));
        assert!(!is_missing("bin/git.exe", ".exe", "bin/git.exe", not_found));
        assert!(is_missing("bin/git", ".exe", "bin/bash.exe", not_found));
        assert!(is_missing(
            "file/git",
            "",
            "file",
            io::ErrorKind::NotADirectory
        ));

        let denied = io::ErrorKind::PermissionDenied;
        assert!(!is_missing("bin/git", "", "", denied));
    }
}
