use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek};
use std::path::Path;

use bstr::ByteSlice;
use elf::ElfStream;
use elf::abi::{
    DT_NEEDED, ELFMAGIC, EM_ALPHA, SHT_DYNAMIC, SHT_GNU_HASH, SHT_GNU_VERNEED, SHT_HASH,
};
use elf::endian::AnyEndian;
use elf::file::Class;
use elf::gnu_symver::VerNeedIterator;
use elf::section::SectionHeader;

use crate::error::{Context, Message, Result};

/// The most to read of the first line of a script.
const MAX_LINE: u64 = 4096;

/// Probe RPM `Requires` entries for an executable by reading it.
///
/// For an ELF file these are the libraries and symbol versions it needs itself,
/// and for a script its interpreter. Any other file has none.
#[allow(clippy::disallowed_methods, reason = "cargo builds the executable")]
pub fn find(exe: impl AsRef<Path>) -> Result<Vec<String>> {
    let exe = exe.as_ref();
    let file = File::open(exe).with_context(|| Message::OpenFile(exe.to_owned()))?;
    find_in(BufReader::new(file))
}

fn find_in(mut reader: impl BufRead + Seek) -> Result<Vec<String>> {
    let mut magic = Vec::new();

    reader
        .by_ref()
        .take(ELFMAGIC.len() as u64)
        .read_to_end(&mut magic)
        .context(Message::ReadStart)?;
    reader.rewind().context(Message::ReadStart)?;

    if magic == ELFMAGIC {
        return Ok(read_elf(reader)?.requires());
    }

    let mut line = Vec::new();

    if magic.starts_with(b"#!") {
        reader
            .take(MAX_LINE)
            .read_until(b'\n', &mut line)
            .context(Message::ReadStart)?;
    }

    Ok(script_requires(&line))
}

/// The interpreter in the `#!` line of a script, and the program if it's run
/// through `env` with an absolute path, as `/usr/lib/rpm/find-requires` does.
fn script_requires(line: &[u8]) -> Vec<String> {
    let Some(line) = line.strip_prefix(b"#!") else {
        return Vec::new();
    };

    let mut words = line
        .split(|b| b.is_ascii_whitespace())
        .filter(|word| !word.is_empty());

    let Some(interpreter) = words.next().filter(|word| word.starts_with(b"/")) else {
        return Vec::new();
    };

    let program = words
        .next()
        .filter(|word| interpreter.ends_with(b"/bin/env") && word.starts_with(b"/"));

    [interpreter]
        .into_iter()
        .chain(program)
        .map(|path| path.to_str_lossy().into_owned())
        .collect()
}

/// What an ELF file says it needs.
#[derive(Debug)]
struct Elf {
    machine: (Class, u16),
    sht_hash: bool,
    sht_gnu_hash: bool,
    /// The libraries it links to, from `DT_NEEDED`.
    needed: Vec<Vec<u8>>,
    /// Libraries and a symbol version needed of each.
    versions: Vec<(Vec<u8>, Vec<u8>)>,
}

impl Elf {
    fn marker(&self) -> &'static [u8] {
        match self.machine {
            // Alpha doesn't traditionally have 64bit markers.
            (Class::ELF64, EM_ALPHA) | (Class::ELF64, 0x9026) => b"",
            (Class::ELF64, _) => b"(64bit)",
            (Class::ELF32, _) => b"",
        }
    }

    fn requires(&self) -> Vec<String> {
        let marker = self.marker();
        let needed = self.needed.iter().map(|lib| (lib, &b""[..]));
        let versions = self
            .versions
            .iter()
            .map(|(lib, version)| (lib, version.as_slice()));

        let mut requires = Vec::new();

        for (lib, version) in needed.chain(versions) {
            if !accept_lib(lib) || version == b"GLIBC_PRIVATE" {
                continue;
            }

            let mut req = lib.clone();

            if !version.is_empty() || !marker.is_empty() {
                req.push(b'(');
                req.extend_from_slice(version);
                req.push(b')');
                req.extend_from_slice(marker);
            }

            requires.push(req.to_str_lossy().into_owned());
        }

        if self.sht_gnu_hash && !self.sht_hash {
            requires.push("rtld(GNU_HASH)".to_owned());
        }

        requires
    }
}

fn read_elf(reader: impl Read + Seek) -> Result<Elf> {
    let mut stream =
        ElfStream::<AnyEndian, _>::open_stream(reader).context(Message::OpenElfStream)?;

    let class = stream.ehdr.class;
    let endian = stream.ehdr.endianness;
    let headers = stream.section_headers().clone();

    let mut elf = Elf {
        machine: (class, stream.ehdr.e_machine),
        sht_hash: headers.iter().any(|s| s.sh_type == SHT_HASH),
        sht_gnu_hash: headers.iter().any(|s| s.sh_type == SHT_GNU_HASH),
        needed: Vec::new(),
        versions: Vec::new(),
    };

    if let Some((_, strings)) = section_with_strings(&headers, SHT_DYNAMIC) {
        let mut offsets = Vec::new();

        if let Some(dynamic) = stream.dynamic().context(Message::ReadNeeded)? {
            for entry in dynamic.iter().filter(|entry| entry.d_tag == DT_NEEDED) {
                offsets.push(entry.d_val() as usize);
            }
        }

        let strings = stream
            .section_data_as_strtab(strings)
            .context(Message::ReadNeeded)?;

        for offset in offsets {
            let lib = strings.get_raw(offset).context(Message::ReadNeeded)?;
            elf.needed.push(lib.to_vec());
        }
    }

    if let Some((section, strings)) = section_with_strings(&headers, SHT_GNU_VERNEED) {
        let mut offsets = Vec::new();

        let (data, _) = stream
            .section_data(section)
            .context(Message::ReadVersions)?;

        for (need, versions) in
            VerNeedIterator::new(endian, class, u64::from(section.sh_info), 0, data)
        {
            for version in versions {
                offsets.push((need.vn_file as usize, version.vna_name as usize));
            }
        }

        let strings = stream
            .section_data_as_strtab(strings)
            .context(Message::ReadVersions)?;

        for (lib, version) in offsets {
            let lib = strings.get_raw(lib).context(Message::ReadVersions)?;
            let version = strings.get_raw(version).context(Message::ReadVersions)?;
            elf.versions.push((lib.to_vec(), version.to_vec()));
        }
    }

    Ok(elf)
}

/// Find the first section of the given type and the string table it uses.
fn section_with_strings(
    headers: &[SectionHeader],
    ty: u32,
) -> Option<(&SectionHeader, &SectionHeader)> {
    let section = headers.iter().find(|s| s.sh_type == ty)?;
    let strings = headers.get(section.sh_link as usize)?;
    Some((section, strings))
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

    use elf::abi::{
        EM_386, EM_AARCH64, EM_ALPHA, EM_X86_64, SHT_DYNAMIC, SHT_GNU_HASH, SHT_GNU_VERNEED,
        SHT_HASH, SHT_NULL, SHT_STRTAB,
    };
    use elf::file::Class;

    use super::{Elf, accept_lib, find_in, script_requires};

    fn elf(machine: (Class, u16)) -> Elf {
        Elf {
            machine,
            sht_hash: false,
            sht_gnu_hash: true,
            needed: vec![b"libplain.so.1".to_vec(), b"libc.so.6".to_vec()],
            versions: vec![
                (b"libc.so.6".to_vec(), b"GLIBC_2.34".to_vec()),
                (b"libc.so.6".to_vec(), b"GLIBC_PRIVATE".to_vec()),
                (b"ld-linux-x86-64.so.2".to_vec(), b"GLIBC_2.3".to_vec()),
                (b"ld64.so.1".to_vec(), b"GLIBC_2.3".to_vec()),
            ],
        }
    }

    #[test]
    fn marker_rules() {
        assert_eq!(elf((Class::ELF64, EM_X86_64)).marker(), b"(64bit)");
        assert_eq!(elf((Class::ELF64, EM_ALPHA)).marker(), b"");
        assert_eq!(elf((Class::ELF32, EM_X86_64)).marker(), b"");
    }

    #[test]
    fn elf_requires() {
        assert_eq!(
            elf((Class::ELF64, EM_X86_64)).requires(),
            [
                "libplain.so.1()(64bit)",
                "libc.so.6()(64bit)",
                "libc.so.6(GLIBC_2.34)(64bit)",
                "ld-linux-x86-64.so.2(GLIBC_2.3)(64bit)",
                "rtld(GNU_HASH)",
            ]
        );

        let mut elf = elf((Class::ELF32, EM_386));
        elf.sht_hash = true;

        assert_eq!(
            elf.requires(),
            [
                "libplain.so.1",
                "libc.so.6",
                "libc.so.6(GLIBC_2.34)",
                "ld-linux-x86-64.so.2(GLIBC_2.3)",
            ]
        );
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

    /// Build a little-endian ELF64 file out of sections, given as their type,
    /// data, linked section and info.
    fn build_elf(machine: u16, sections: &[(u32, Vec<u8>, u32, u32)]) -> Vec<u8> {
        const EHDR: usize = 64;

        let mut data = Vec::new();
        let mut headers = Vec::new();

        for (ty, content, link, info) in sections {
            let offset = (EHDR + data.len()) as u64;
            data.extend_from_slice(content);

            headers.extend(0u32.to_le_bytes());
            headers.extend(ty.to_le_bytes());
            headers.extend(0u64.to_le_bytes());
            headers.extend(0u64.to_le_bytes());
            headers.extend(offset.to_le_bytes());
            headers.extend((content.len() as u64).to_le_bytes());
            headers.extend(link.to_le_bytes());
            headers.extend(info.to_le_bytes());
            headers.extend(0u64.to_le_bytes());
            headers.extend(0u64.to_le_bytes());
        }

        let mut out = b"\x7fELF\x02\x01\x01".to_vec();
        out.resize(16, 0);
        out.extend(3u16.to_le_bytes());
        out.extend(machine.to_le_bytes());
        out.extend(1u32.to_le_bytes());
        out.extend(0u64.to_le_bytes());
        out.extend(0u64.to_le_bytes());
        out.extend(((EHDR + data.len()) as u64).to_le_bytes());
        out.extend(0u32.to_le_bytes());

        for value in [EHDR as u16, 0, 0, 64, sections.len() as u16, 0] {
            out.extend(value.to_le_bytes());
        }

        assert_eq!(out.len(), EHDR);
        out.extend(data);
        out.extend(headers);
        out
    }

    #[test]
    fn reads_elf() {
        // Offsets: 1, 15, 25 and 36.
        let strings = b"\0libplain.so.1\0libc.so.6\0GLIBC_2.17\0GLIBC_2.34\0".to_vec();

        let dynamic = [(1u64, 1u64), (1, 15), (14, 1), (0, 0)]
            .iter()
            .flat_map(|(tag, value)| [tag.to_le_bytes(), value.to_le_bytes()])
            .flatten()
            .collect();

        let mut verneed = Vec::new();
        verneed.extend(1u16.to_le_bytes());
        verneed.extend(2u16.to_le_bytes());

        for value in [15u32, 16, 0] {
            verneed.extend(value.to_le_bytes());
        }

        for (name, next) in [(25u32, 16u32), (36, 0)] {
            for value in [0, 0, name, next] {
                verneed.extend(value.to_le_bytes());
            }
        }

        let file = build_elf(
            EM_AARCH64,
            &[
                (SHT_NULL, Vec::new(), 0, 0),
                (SHT_STRTAB, strings, 0, 0),
                (SHT_DYNAMIC, dynamic, 1, 0),
                (SHT_GNU_VERNEED, verneed, 1, 1),
                (SHT_GNU_HASH, Vec::new(), 0, 0),
            ],
        );

        assert_eq!(
            find_in(Cursor::new(file)).unwrap(),
            [
                "libplain.so.1()(64bit)",
                "libc.so.6()(64bit)",
                "libc.so.6(GLIBC_2.17)(64bit)",
                "libc.so.6(GLIBC_2.34)(64bit)",
                "rtld(GNU_HASH)",
            ]
        );

        let file = build_elf(
            EM_X86_64,
            &[(SHT_NULL, Vec::new(), 0, 0), (SHT_HASH, Vec::new(), 0, 0)],
        );

        assert!(find_in(Cursor::new(file)).unwrap().is_empty());
    }

    #[test]
    fn script_interpreters() {
        for (line, expected) in [
            ("#!/bin/sh", &["/bin/sh"][..]),
            ("#! /usr/bin/perl -w", &["/usr/bin/perl"]),
            ("#!/usr/bin/env python3", &["/usr/bin/env"]),
            ("#!/usr/bin/env /opt/foo", &["/usr/bin/env", "/opt/foo"]),
            ("#!/bin/sh /opt/foo", &["/bin/sh"]),
            ("#!python3", &[]),
            ("#!", &[]),
            ("", &[]),
        ] {
            assert_eq!(script_requires(line.as_bytes()), expected, "{line}");
        }
    }

    #[test]
    fn files_which_are_not_elf() {
        for (content, expected) in [
            (&b"#!/bin/sh\necho /not/this\n"[..], &["/bin/sh"][..]),
            (b"#!/bin/sh\r\n", &["/bin/sh"]),
            (b"echo\n#!/bin/sh\n", &[]),
            (b"MZ\x90\0", &[]),
            (b"\x7fE", &[]),
            (b"", &[]),
        ] {
            assert_eq!(find_in(Cursor::new(content)).unwrap(), expected);
        }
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
