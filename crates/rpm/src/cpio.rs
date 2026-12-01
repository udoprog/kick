//! Minimal SVR4 newc (`070701`) and RPM stripped (`07070X`) CPIO archive writer.

use std::io::{self, Write};

const HEADER_LEN: usize = 110;
const STRIPPED_HEADER_LEN: usize = 14;
const MAGIC_NEWC: &[u8] = b"070701";
const MAGIC_STRIPPED: &[u8] = b"07070X";
const TRAILER_NAME: &str = "TRAILER!!!";

fn pad_to_4(len: u64) -> usize {
    let rem = (len % 4) as usize;
    if rem == 0 { 0 } else { 4 - rem }
}

/// Metadata for a single newc CPIO entry.
pub(crate) struct EntryBuilder<'a> {
    name: &'a str,
    ino: u32,
    mode: u32,
    uid: u32,
    gid: u32,
    nlink: u32,
    mtime: u32,
}

impl<'a> EntryBuilder<'a> {
    pub(crate) fn new(name: &'a str) -> Self {
        Self {
            name,
            ino: 0,
            mode: 0,
            uid: 0,
            gid: 0,
            nlink: 1,
            mtime: 0,
        }
    }

    pub(crate) fn ino(mut self, ino: u32) -> Self {
        self.ino = ino;
        self
    }

    pub(crate) fn mode(mut self, mode: u32) -> Self {
        self.mode = mode;
        self
    }

    pub(crate) fn mtime(mut self, mtime: u32) -> Self {
        self.mtime = mtime;
        self
    }

    pub(crate) fn write_cpio<W: Write>(self, inner: W, file_size: u32) -> EntryWriter<W> {
        let name_len = self.name.len() + 1;
        let pad = pad_to_4((HEADER_LEN + name_len) as u64);
        let mut header = Vec::with_capacity(HEADER_LEN + name_len + pad);

        header.extend_from_slice(MAGIC_NEWC);
        let fields = [
            self.ino,
            self.mode,
            self.uid,
            self.gid,
            self.nlink,
            self.mtime,
            file_size,
            0, // devmajor
            0, // devminor
            0, // rdevmajor
            0, // rdevminor
            name_len as u32,
            0, // check
        ];
        for field in fields {
            write!(&mut header, "{field:08x}").expect("writing to Vec cannot fail");
        }
        header.extend_from_slice(self.name.as_bytes());
        header.push(0);
        header.resize(header.len() + pad, 0);

        EntryWriter {
            inner,
            written: 0,
            file_size: u64::from(file_size),
            header_size: header.len(),
            header,
        }
    }
}

/// Write an RPM stripped CPIO entry (`07070X`), used when total package size exceeds 4 GiB.
pub(crate) fn write_stripped_cpio<W: Write>(
    inner: W,
    file_index: u32,
    file_size: u64,
) -> EntryWriter<W> {
    let pad = pad_to_4(STRIPPED_HEADER_LEN as u64);
    let mut header = Vec::with_capacity(STRIPPED_HEADER_LEN + pad);
    header.extend_from_slice(MAGIC_STRIPPED);
    write!(&mut header, "{file_index:08x}").expect("writing to Vec cannot fail");
    header.resize(header.len() + pad, 0);

    EntryWriter {
        inner,
        written: 0,
        file_size,
        header_size: header.len(),
        header,
    }
}

/// Writes the CPIO `TRAILER!!!` entry.
pub(crate) fn write_trailer<W: Write>(inner: W) -> io::Result<W> {
    EntryBuilder::new(TRAILER_NAME)
        .write_cpio(inner, 0)
        .finish()
}

/// Writer for a single CPIO entry's payload bytes, enforcing exact size and 4-byte alignment.
pub(crate) struct EntryWriter<W: Write> {
    inner: W,
    written: u64,
    file_size: u64,
    header_size: usize,
    header: Vec<u8>,
}

impl<W: Write> EntryWriter<W> {
    fn flush_header(&mut self) -> io::Result<()> {
        if !self.header.is_empty() {
            self.inner.write_all(&self.header)?;
            self.header.clear();
        }
        Ok(())
    }

    pub(crate) fn finish(mut self) -> io::Result<W> {
        self.flush_header()?;

        if self.written != self.file_size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "CPIO entry expected {} bytes, got {}",
                    self.file_size, self.written
                ),
            ));
        }

        let total = (self.header_size as u64)
            .checked_add(self.file_size)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "CPIO entry size overflow")
            })?;
        let pad = pad_to_4(total);
        if pad > 0 {
            self.inner.write_all(&[0u8; 4][..pad])?;
        }

        self.inner.flush()?;
        Ok(self.inner)
    }
}

impl<W: Write> Write for EntryWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.written + buf.len() as u64 > self.file_size {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "attempted to write past declared CPIO entry size",
            ));
        }
        self.flush_header()?;
        let n = self.inner.write(buf)?;
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}
