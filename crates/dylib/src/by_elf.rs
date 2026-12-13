use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};

use bstr::{BStr, ByteSlice};
use elf::ElfStream;
use elf::abi::{EM_ALPHA, SHT_GNU_HASH, SHT_HASH};
use elf::endian::AnyEndian;
use elf::file::Class;

use crate::error::{Context, Message, Result};

/// Probe RPM `Requires` entries for an ELF binary using ELF headers and `ldd -v`.
pub fn find(exe: impl AsRef<Path>) -> Result<Vec<String>> {
    let exe = exe.as_ref();
    let header = elf_header(exe)?;

    let mut requires = find_requires_by_ldd(exe, header.marker())?;

    if header.sht_gnu_hash && !header.sht_hash {
        requires.push("rtld(GNU_HASH)".to_owned());
    }

    Ok(requires)
}

// Adapted from <https://github.com/cat-in-136/cargo-generate-rpm> (MIT license,
// Copyright (c) 2020 @cat_in_136).
fn elf_header(path: &Path) -> Result<ElfHeader> {
    let f = File::open(path).with_context(|| Message::OpenFile(path.to_owned()))?;
    let stream = ElfStream::<AnyEndian, _>::open_stream(f).context(Message::OpenElfStream)?;
    let headers = stream.section_headers();

    let machine = (stream.ehdr.class, stream.ehdr.e_machine);
    let sht_hash = headers.iter().any(|s| s.sh_type == SHT_HASH);
    let sht_gnu_hash = headers.iter().any(|s| s.sh_type == SHT_GNU_HASH);

    Ok(ElfHeader {
        machine,
        sht_hash,
        sht_gnu_hash,
    })
}

#[derive(Debug)]
struct ElfHeader {
    machine: (Class, u16),
    sht_hash: bool,
    sht_gnu_hash: bool,
}

impl ElfHeader {
    fn marker(&self) -> &'static [u8] {
        match self.machine {
            // Alpha doesn't traditionally have 64bit markers.
            (Class::ELF64, EM_ALPHA) | (Class::ELF64, 0x9026) => b"",
            (Class::ELF64, _) => b"(64bit)",
            (Class::ELF32, _) => b"",
        }
    }
}

fn find_requires_by_ldd(path: &Path, marker: &[u8]) -> Result<Vec<String>> {
    let mut child = Command::new("ldd")
        .arg("-v")
        .arg(path)
        .stdout(Stdio::piped())
        .spawn()
        .context(Message::Spawning { program: "ldd" })?;

    let stdout = child
        .stdout
        .take()
        .context(Message::MissingStdout { program: "ldd" })?;
    let requires = parse_ldd_output(BufReader::new(stdout), marker)?;
    let _ = child.wait();
    Ok(requires)
}

fn parse_ldd_output(mut reader: impl BufRead, marker: &[u8]) -> Result<Vec<String>> {
    enum State {
        Initial,
        Header,
        Line(usize),
    }

    let mut line = Vec::new();
    let mut requires = Vec::new();
    let mut state = State::Initial;

    loop {
        line.clear();
        let n = reader
            .read_until(b'\n', &mut line)
            .context(Message::ReadingOutput { program: "ldd" })?;
        if n == 0 {
            break;
        }

        let prefix = line.iter().take_while(|b| b.is_ascii_whitespace()).count();
        let line = BStr::new(line.trim());

        match state {
            State::Initial => {
                if line == "Version information:" {
                    state = State::Header;
                }
                continue;
            }
            State::Header => {
                state = State::Line(prefix);
                continue;
            }
            State::Line(expected) => {
                if prefix == expected {
                    continue;
                }
            }
        }

        if line.is_empty() {
            continue;
        }

        let Some((lib, _)) = line.split_once_str(" => ") else {
            continue;
        };

        let Some((lib, version)) = lib.split_once_str(" ") else {
            continue;
        };

        if !accept_lib(lib) {
            continue;
        }

        if version == b"(GLIBC_PRIVATE)" {
            continue;
        }

        let mut req = lib.to_vec();
        req.extend_from_slice(version);
        req.extend_from_slice(marker);
        requires.push(BStr::new(&req).to_str_lossy().into_owned());
    }

    Ok(requires)
}

// Tweaked to roughly match what `/usr/lib/rpm/find-requires` emits.
fn accept_lib(lib: &[u8]) -> bool {
    if lib.starts_with(b"ld-linux-") {
        return true;
    }

    if let Some((head, _)) = lib.split_once_str("-")
        && matches!(head, b"ld" | b"ld64")
    {
        return false;
    }

    if let Some((head, _)) = lib.split_once_str(".")
        && matches!(head, b"ld" | b"ld64")
    {
        return false;
    }

    true
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use elf::abi::{EM_ALPHA, EM_X86_64};
    use elf::file::Class;

    use super::{ElfHeader, accept_lib, parse_ldd_output};

    #[test]
    fn marker_rules() {
        let x86_64 = ElfHeader {
            machine: (Class::ELF64, EM_X86_64),
            sht_hash: false,
            sht_gnu_hash: true,
        };
        assert_eq!(x86_64.marker(), b"(64bit)");

        let alpha = ElfHeader {
            machine: (Class::ELF64, EM_ALPHA),
            sht_hash: false,
            sht_gnu_hash: false,
        };
        assert_eq!(alpha.marker(), b"");

        let elf32 = ElfHeader {
            machine: (Class::ELF32, EM_X86_64),
            sht_hash: false,
            sht_gnu_hash: false,
        };
        assert_eq!(elf32.marker(), b"");
    }

    #[test]
    fn accept_lib_filters_ld() {
        assert!(accept_lib(b"libc.so.6"));
        assert!(accept_lib(b"ld-linux-x86-64.so.2"));
        assert!(!accept_lib(b"ld.so.1"));
        assert!(!accept_lib(b"ld64.so.2"));
        assert!(!accept_lib(b"ld-musl-x86_64.so.1"));
        assert!(!accept_lib(b"ld64-foo.so.1"));
    }

    #[test]
    fn parses_ldd_version_information() {
        let sample = b"\
\tlinux-vdso.so.1 (0x00007fff)
\tlibc.so.6 => /lib64/libc.so.6 (0x00007f00)

\tVersion information:
\t./hello:
\t\tlibc.so.6 (GLIBC_2.34) => /lib64/libc.so.6
\t\tlibc.so.6 (GLIBC_PRIVATE) => /lib64/libc.so.6
\t\tld-linux-x86-64.so.2 (GLIBC_2.3) => /lib64/ld-linux-x86-64.so.2
\t\tld64.so.1 (GLIBC_2.3) => /lib64/ld64.so.1
\t/lib64/libc.so.6:
\t\tlibgcc_s.so.1 (GCC_3.0) => /lib64/libgcc_s.so.1
";

        let requires = parse_ldd_output(Cursor::new(sample.as_slice()), b"(64bit)").unwrap();
        assert_eq!(
            requires,
            vec![
                "libc.so.6(GLIBC_2.34)(64bit)",
                "ld-linux-x86-64.so.2(GLIBC_2.3)(64bit)",
                "libgcc_s.so.1(GCC_3.0)(64bit)",
            ]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn probes_current_executable() {
        let exe = std::env::current_exe().unwrap();
        let requires = super::find(&exe).unwrap();
        assert!(
            !requires.is_empty(),
            "expected at least one dynamic requirement for {}",
            exe.display()
        );
    }
}
