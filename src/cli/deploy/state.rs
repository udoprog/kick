//! Finding out what is already installed on the machine being deployed to.
//!
//! [`Install::question`] is a script which only reads, and whose answer is
//! parsed by [`Install::answer`]. What to make of it is decided in
//! [`steps`](super::steps).

use std::fmt;
use std::io::Read;
use std::ops::ControlFlow;

use crate::error::{Context, Message, Result};
use sha2::{Digest, Sha256};

use crate::shell::Shell;

use super::steps::Install;

/// What every line of an answer starts with.
const ANSWER: &str = "kick-state ";

/// The SHA-256 checksum of a file.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Checksum([u8; 32]);

impl Checksum {
    pub(super) fn of(mut contents: impl Read) -> std::io::Result<Self> {
        let mut hasher = Sha256::new();

        super::read_chunks(&mut contents, &mut |bytes| {
            hasher.update(bytes);
            ControlFlow::Continue(())
        })?;

        Ok(Self(hasher.finalize().into()))
    }

    fn parse(hex: &str) -> Option<Self> {
        if hex.len() != 64 {
            return None;
        }

        let mut digits = hex.chars().map(|c| c.to_digit(16));
        let mut out = [0; 32];

        for byte in &mut out {
            *byte = u8::try_from((digits.next()?? << 4) | digits.next()??).ok()?;
        }

        Some(Self(out))
    }
}

impl fmt::Display for Checksum {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in &self.0 {
            write!(f, "{byte:02x}")?;
        }

        Ok(())
    }
}

impl fmt::Debug for Checksum {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// What is at the path a file is installed to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Installed {
    Missing,
    File {
        checksum: Checksum,
        mode: u32,
    },
    /// Something which isn't a regular file, such as a directory.
    Other,
}

/// The state of a machine, as far as an [`Install`] is concerned with it.
#[derive(Default, Debug, PartialEq, Eq)]
pub(super) struct State {
    /// What is installed, for each of [`Install::items`].
    pub(super) files: Vec<Installed>,
    /// Whether the service is running. Only known if
    /// [`Install::starts_service`].
    pub(super) active: bool,
    /// Whether each user of the sysusers.d file exists.
    pub(super) users: Vec<bool>,
    /// Whether the last deployment left its [`Install::marker`] behind.
    pub(super) unfinished: bool,
}

impl State {
    /// The state of a machine where nothing has been installed.
    pub(super) fn nothing(install: &Install<'_>) -> Self {
        Self {
            files: vec![Installed::Missing; install.items().len()],
            active: false,
            users: vec![false; install.users().len()],
            unfinished: false,
        }
    }
}

impl Install<'_> {
    /// The script which asks for the state, or `None` if there is nothing to
    /// ask for.
    ///
    /// Items are referred to by index in the answer, since paths can contain
    /// anything.
    pub(super) fn question(&self) -> Option<String> {
        let shell = Shell::Bash;
        let items = self.items();

        if items.is_empty() && !self.starts_service() && self.users().is_empty() {
            return None;
        }

        // NB: The empty line ends anything a startup file of the shell left
        // unfinished.
        let mut script = String::from("set -eu\necho\n");

        if !items.is_empty() {
            // NB: A path counts as missing only if `test` says so both ways,
            // since failing to run it through sudo looks like a plain no.
            script.push_str(
                r#"kick_sum=sha256sum
command -v sha256sum >/dev/null 2>&1 || kick_sum='shasum -a 256'
kick_file() {
  if $2 test -f "$3"; then
    kick_mode=$($2 stat -c %a "$3" 2>/dev/null || $2 stat -f %Lp "$3")
    kick_hash=$($2 $kick_sum "$3")
    printf 'kick-state file %s %s %s\n' "$1" "$kick_mode" "${kick_hash%% *}"
  elif $2 test -e "$3"; then
    printf 'kick-state file %s other\n' "$1"
  elif $2 test ! -e "$3"; then
    printf 'kick-state file %s missing\n' "$1"
  else
    return 1
  fi
}
"#,
            );
        }

        for (index, item) in items.iter().enumerate() {
            script.push_str(&format!(
                "kick_file {index} {} {}\n",
                shell.escape_string(item.sudo.trim_end()),
                shell.escape(&item.dest)
            ));
        }

        let mut ask = |condition: String, name: &str, yes: &str, no: &str| {
            script.push_str(&format!(
                "if {condition}; then echo 'kick-state {name} {yes}'; else echo 'kick-state {name} {no}'; fi\n"
            ));
        };

        if let Some(name) = self.service().filter(|_| self.starts_service()) {
            let systemctl = self.systemctl();
            let name = shell.escape(name);
            let condition = format!("{systemctl} is-active --quiet {name}");
            ask(condition, "service", "active", "inactive");
        }

        for (index, user) in self.users().iter().enumerate() {
            let condition = format!("getent passwd {} >/dev/null 2>&1", shell.escape(user));
            ask(condition, &format!("user {index}"), "present", "missing");
        }

        if let Some((dir, name)) = self.marker() {
            let condition = format!("test -e \"{dir}/{name}\"");
            ask(condition, "unfinished", "yes", "no");
        }

        Some(script)
    }

    /// Parse the answer to [`Install::question`].
    ///
    /// Lines which aren't part of the answer are skipped, since the login
    /// shell of the user might print something as it starts. Everything which
    /// was asked for has to be answered.
    pub(super) fn answer(&self, answer: &str) -> Result<State> {
        let items = self.items();

        let mut files = vec![None; items.len()];
        let mut active = None;
        let mut users = vec![None; self.users().len()];
        let mut unfinished = None;

        for line in answer.lines() {
            let Some(rest) = line.strip_prefix(ANSWER) else {
                continue;
            };

            let parts = rest.split(' ').collect::<Vec<_>>();

            let answered = match parts[..] {
                ["file", index, ref rest @ ..] => set(&mut files, index, parse_file(rest)),
                ["service", value] => match parse_bool(value, "active", "inactive") {
                    Some(value) => active.replace(value).is_none(),
                    None => false,
                },
                ["user", index, value] => {
                    set(&mut users, index, parse_bool(value, "present", "missing"))
                }
                ["unfinished", value] => match parse_bool(value, "yes", "no") {
                    Some(value) => unfinished.replace(value).is_none(),
                    None => false,
                },
                _ => false,
            };

            if !answered {
                return Err(Message::DeployUnexpectedAnswer {
                    line: line.to_owned(),
                }
                .into());
            }
        }

        let files = items
            .iter()
            .zip(files)
            .map(|(item, file)| {
                file.with_context(|| Message::DeployNoAnswerForItem {
                    dest: item.dest.clone(),
                })
            })
            .collect::<Result<_>>()?;

        let active = match active {
            Some(active) => active,
            None if self.starts_service() => return Err(Message::DeployNoAnswerForService.into()),
            None => false,
        };

        let users = self
            .users()
            .iter()
            .zip(users)
            .map(|(name, user)| {
                user.with_context(|| Message::DeployNoAnswerForUser { name: name.clone() })
            })
            .collect::<Result<_>>()?;

        let unfinished = match unfinished {
            Some(unfinished) => unfinished,
            None if self.marker().is_some() => {
                return Err(Message::DeployNoAnswerForDeployment.into());
            }
            None => false,
        };

        Ok(State {
            files,
            active,
            users,
            unfinished,
        })
    }
}

/// Set the answer with the given index, returning `false` if there is no such
/// question, it has already been answered or the answer is invalid.
fn set<T>(answers: &mut [Option<T>], index: &str, value: Option<T>) -> bool {
    let Some(slot) = index.parse().ok().and_then(|i: usize| answers.get_mut(i)) else {
        return false;
    };

    value.is_some() && std::mem::replace(slot, value).is_none()
}

fn parse_bool(value: &str, yes: &str, no: &str) -> Option<bool> {
    if value == yes {
        Some(true)
    } else if value == no {
        Some(false)
    } else {
        None
    }
}

fn parse_file(parts: &[&str]) -> Option<Installed> {
    match *parts {
        ["missing"] => Some(Installed::Missing),
        ["other"] => Some(Installed::Other),
        [mode, checksum] => {
            // NB: GNU and BSD tools put a backslash in front of the checksum
            // of a file whose name they have to escape.
            let checksum = checksum.strip_prefix('\\').unwrap_or(checksum);

            Some(Installed::File {
                checksum: Checksum::parse(checksum)?,
                mode: u32::from_str_radix(mode, 8).ok()?,
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use crate::cli::deploy::Common;
    use crate::cli::deploy::steps::{Install, Sources, SysusersInstall};
    use crate::config::{Deploy, SystemdScope};
    use crate::packaging::Mode;

    use super::{Checksum, Installed, State};

    const EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    /// Run `f` with an installation of a binary, a file with an awkward path, a
    /// unit and a sysusers.d file.
    fn with<T>(f: impl FnOnce(&Install<'_>) -> T) -> T {
        let files = [(
            String::from("a.conf"),
            String::from("/etc/it's \"a\" $HOME `x` \\ done!\n.conf"),
            Mode::READ_WRITE,
        )];

        let users = [String::from("track"), String::from("o'brien")];

        f(&Install {
            command: "deploy",
            profile: None,
            opts: &Common::default(),
            config: &Deploy::default(),
            sudo: "sudo -n ",
            scope: SystemdScope::System,
            binary: Some("track"),
            bin_dir: "/usr/local/bin",
            files: &files,
            unit_dir: "/etc/systemd/system",
            unit: Some(("track", "track.service")),
            socket: None,
            sysusers: Some(SysusersInstall {
                dir: "/etc/sysusers.d",
                file_name: "track.conf",
                users: &users,
            }),
            sources: Sources::Staged(".kick-deploy"),
        })
    }

    #[test]
    fn question() {
        let expected = r#"set -eu
echo
kick_sum=sha256sum
command -v sha256sum >/dev/null 2>&1 || kick_sum='shasum -a 256'
kick_file() {
  if $2 test -f "$3"; then
    kick_mode=$($2 stat -c %a "$3" 2>/dev/null || $2 stat -f %Lp "$3")
    kick_hash=$($2 $kick_sum "$3")
    printf 'kick-state file %s %s %s\n' "$1" "$kick_mode" "${kick_hash%% *}"
  elif $2 test -e "$3"; then
    printf 'kick-state file %s other\n' "$1"
  elif $2 test ! -e "$3"; then
    printf 'kick-state file %s missing\n' "$1"
  else
    return 1
  fi
}
kick_file 0 'sudo -n' /usr/local/bin/track
kick_file 1 'sudo -n' '/etc/it'\''s "a" $HOME `x` \ done!
.conf'
kick_file 2 'sudo -n' /etc/systemd/system/track.service
kick_file 3 'sudo -n' /etc/sysusers.d/track.conf
if sudo -n systemctl is-active --quiet track; then echo 'kick-state service active'; else echo 'kick-state service inactive'; fi
if getent passwd track >/dev/null 2>&1; then echo 'kick-state user 0 present'; else echo 'kick-state user 0 missing'; fi
if getent passwd 'o'\''brien' >/dev/null 2>&1; then echo 'kick-state user 1 present'; else echo 'kick-state user 1 missing'; fi
if test -e "${XDG_STATE_HOME:-$HOME/.local/state}/kick/deploy/track.service-71020625c7be6c88"; then echo 'kick-state unfinished yes'; else echo 'kick-state unfinished no'; fi
"#;

        assert_eq!(with(|install| install.question()).unwrap(), expected);
    }

    /// Nothing belonging to a user unit needs sudo, and a service started by a
    /// socket isn't asked for.
    #[test]
    fn question_for_user_units() {
        let question = |socket: Option<&str>| {
            with(|install| {
                Install {
                    scope: SystemdScope::User,
                    socket,
                    sysusers: None,
                    files: &[],
                    ..*install
                }
                .question()
                .unwrap()
            })
        };

        assert!(
            question(None).ends_with(
                "\
kick_file 0 'sudo -n' /usr/local/bin/track
kick_file 1 '' /etc/systemd/system/track.service
if systemctl --user is-active --quiet track; then echo 'kick-state service active'; else echo 'kick-state service inactive'; fi
if test -e \"${XDG_STATE_HOME:-$HOME/.local/state}/kick/deploy/track.service-71020625c7be6c88\"; then echo 'kick-state unfinished yes'; else echo 'kick-state unfinished no'; fi
"
            )
        );

        assert!(question(Some("track.socket")).ends_with(
            "\
kick_file 1 '' /etc/systemd/system/track.service
kick_file 2 '' /etc/systemd/system/track.socket
if test -e \"${XDG_STATE_HOME:-$HOME/.local/state}/kick/deploy/track.service-71020625c7be6c88\"; then echo 'kick-state unfinished yes'; else echo 'kick-state unfinished no'; fi
"
        ));
    }

    #[test]
    fn nothing_to_ask_for() {
        let question = with(|install| {
            Install {
                binary: None,
                files: &[],
                unit: None,
                sysusers: None,
                ..*install
            }
            .question()
        });

        assert_eq!(question, None);
    }

    /// Anything printed by a startup file of the shell is skipped, and so is
    /// the backslash in front of the checksum of an escaped path.
    #[test]
    fn answer() {
        let answer = format!(
            "Welcome!\n\
            kick-state file 0 missing\n\
            kick-state file 1 4755 \\{EMPTY}\n\
            kick-state file 2 other\n\
            kick-state file 3 600 {EMPTY}\n\
            kick-state service active\n\
            kick-state user 0 present\n\
            kick-state user 1 missing\n\
            kick-state unfinished yes\n"
        );

        let checksum = Checksum::of(&b""[..]).unwrap();
        assert_eq!(checksum.to_string(), EMPTY);

        assert_eq!(
            with(|install| install.answer(&answer)).unwrap(),
            State {
                files: vec![
                    Installed::Missing,
                    Installed::File {
                        checksum,
                        mode: 0o4755
                    },
                    Installed::Other,
                    Installed::File {
                        checksum,
                        mode: 0o600
                    },
                ],
                active: true,
                users: vec![true, false],
                unfinished: true,
            }
        );
    }

    #[test]
    fn malformed_answers() {
        let lines = [
            "kick-state file 0 missing",
            "kick-state file 1 missing",
            "kick-state file 2 missing",
            "kick-state file 3 missing",
            "kick-state service inactive",
            "kick-state user 0 present",
            "kick-state user 1 present",
            "kick-state unfinished no",
        ];

        let error = |lines: &[&str]| {
            with(|install| install.answer(&lines.join("\n")))
                .unwrap_err()
                .to_string()
        };

        with(|install| install.answer(&lines.join("\n"))).unwrap();

        // Every answer is needed.
        for (index, expected) in [
            (0, "No answer for /usr/local/bin/track"),
            (4, "No answer for whether the service is active"),
            (6, "No answer for the user o'brien"),
            (7, "No answer for whether the last deployment finished"),
        ] {
            let mut lines = lines.to_vec();
            lines.remove(index);
            assert_eq!(error(&lines), expected);
        }

        let short = format!("kick-state file 0 644 {}", &EMPTY[1..]);
        let garbled = format!("kick-state file 0 644 x{}", &EMPTY[1..]);
        let mode = format!("kick-state file 0 rwx {EMPTY}");

        for line in [
            "kick-state file 0",
            "kick-state file 0 644",
            "kick-state file 0 644 ",
            "kick-state file 4 missing",
            "kick-state file -1 missing",
            "kick-state file 0 present",
            "kick-state service",
            "kick-state service 1",
            "kick-state user 2 present",
            "kick-state unfinished",
            "kick-state unfinished 1",
            "kick-state other",
            &short,
            &garbled,
            &mode,
        ] {
            let mut lines = lines.to_vec();
            lines[0] = line;
            assert_eq!(error(&lines), format!("Unexpected answer: {line}"));
        }

        // Nothing is answered twice.
        let mut lines = lines.to_vec();
        lines.push("kick-state file 0 missing");
        assert_eq!(
            error(&lines),
            "Unexpected answer: kick-state file 0 missing"
        );
    }
}
