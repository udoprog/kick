//! Minimal OPC-compliant ZIP writer with 64 KiB block-aligned Deflate for `AppxBlockMap.xml`.

use std::io::Write;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use flate2::{Compress, Compression, FlushCompress, Status};
use sha2::{Digest as _, Sha256};

use crate::error::Error;
use crate::png::crc32;

/// MSIX block map chunk size (64 KiB).
const BLOCK_SIZE: usize = 65_536;

/// UTF-8 filename flag (bit 11). Data descriptor (bit 3) is intentionally unset per OPC.
const FLAG_UTF8: u16 = 1 << 11;

const METHOD_STORED: u16 = 0;
const METHOD_DEFLATE: u16 = 8;

/// Metadata for one 64 KiB block in `AppxBlockMap.xml`.
pub(crate) struct BlockInfo {
    pub(crate) hash_b64: String,
    pub(crate) compressed_size: Option<usize>,
}

/// Metadata recorded for a file added to the MSIX ZIP archive.
pub(crate) struct EntryInfo {
    /// Windows backslash path for `AppxBlockMap.xml`.
    pub(crate) blockmap_name: String,
    pub(crate) uncompressed_size: u64,
    pub(crate) lfh_size: u32,
    pub(crate) blocks: Vec<BlockInfo>,
}

struct CentralEntry {
    name: Vec<u8>,
    method: u16,
    crc: u32,
    compressed_size: u32,
    uncompressed_size: u32,
    local_header_offset: u32,
}

pub(crate) struct ZipWriter<W> {
    out: W,
    offset: u64,
    entries: Vec<CentralEntry>,
}

impl<W: Write> ZipWriter<W> {
    pub(crate) fn new(out: W) -> Self {
        Self {
            out,
            offset: 0,
            entries: Vec::new(),
        }
    }

    /// Write a file entry using 64 KiB block-aligned raw Deflate (or `STORED` if empty)
    /// and return its `AppxBlockMap.xml` metadata.
    pub(crate) fn add_file(&mut self, zip_path: &str, data: &[u8]) -> Result<EntryInfo, Error> {
        let name_bytes = zip_path.as_bytes();
        let lfh_size = 30u32
            .checked_add(u32::try_from(name_bytes.len()).map_err(|_| Error::ArchiveTooLarge)?)
            .ok_or(Error::ArchiveTooLarge)?;

        let (method, payload, blocks) = if data.is_empty() {
            (METHOD_STORED, Vec::new(), Vec::new())
        } else {
            let (compressed, blocks) = compress_blocks(data);
            (METHOD_DEFLATE, compressed, blocks)
        };

        let crc = crc32(data);
        let compressed_size =
            u32::try_from(payload.len()).map_err(|_| Error::ArchiveTooLarge)?;
        let uncompressed_size = u32::try_from(data.len()).map_err(|_| Error::ArchiveTooLarge)?;
        let local_header_offset =
            u32::try_from(self.offset).map_err(|_| Error::ArchiveTooLarge)?;

        self.write_local_header(
            name_bytes,
            method,
            crc,
            compressed_size,
            uncompressed_size,
        )?;
        self.write_bytes(&payload)?;

        self.entries.push(CentralEntry {
            name: name_bytes.to_vec(),
            method,
            crc,
            compressed_size,
            uncompressed_size,
            local_header_offset,
        });

        Ok(EntryInfo {
            blockmap_name: zip_path.replace('/', "\\"),
            uncompressed_size: data.len() as u64,
            lfh_size,
            blocks,
        })
    }

    /// Write the ZIP Central Directory and End of Central Directory record.
    pub(crate) fn finish(mut self) -> Result<W, Error> {
        let cd_offset = u32::try_from(self.offset).map_err(|_| Error::ArchiveTooLarge)?;
        let entries = std::mem::take(&mut self.entries);
        let count = u16::try_from(entries.len()).map_err(|_| Error::ArchiveTooLarge)?;

        for entry in &entries {
            let mut hdr = Vec::with_capacity(46 + entry.name.len());
            hdr.extend_from_slice(&0x0201_4B50u32.to_le_bytes()); // signature
            hdr.extend_from_slice(&20u16.to_le_bytes()); // version made by (2.0, MS-DOS)
            hdr.extend_from_slice(&20u16.to_le_bytes()); // version needed (2.0)
            hdr.extend_from_slice(&FLAG_UTF8.to_le_bytes());
            hdr.extend_from_slice(&entry.method.to_le_bytes());
            hdr.extend_from_slice(&0u16.to_le_bytes()); // mod time
            hdr.extend_from_slice(&0x0021u16.to_le_bytes()); // mod date (1980-01-01)
            hdr.extend_from_slice(&entry.crc.to_le_bytes());
            hdr.extend_from_slice(&entry.compressed_size.to_le_bytes());
            hdr.extend_from_slice(&entry.uncompressed_size.to_le_bytes());
            hdr.extend_from_slice(&(entry.name.len() as u16).to_le_bytes());
            hdr.extend_from_slice(&0u16.to_le_bytes()); // extra len
            hdr.extend_from_slice(&0u16.to_le_bytes()); // comment len
            hdr.extend_from_slice(&0u16.to_le_bytes()); // disk number
            hdr.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
            hdr.extend_from_slice(&0u32.to_le_bytes()); // external attrs
            hdr.extend_from_slice(&entry.local_header_offset.to_le_bytes());
            hdr.extend_from_slice(&entry.name);
            self.write_bytes(&hdr)?;
        }

        let cd_size = u32::try_from(self.offset - u64::from(cd_offset))
            .map_err(|_| Error::ArchiveTooLarge)?;

        let mut eocd = Vec::with_capacity(22);
        eocd.extend_from_slice(&0x0605_4B50u32.to_le_bytes()); // EOCD signature
        eocd.extend_from_slice(&0u16.to_le_bytes()); // disk number
        eocd.extend_from_slice(&0u16.to_le_bytes()); // start disk
        eocd.extend_from_slice(&count.to_le_bytes());
        eocd.extend_from_slice(&count.to_le_bytes());
        eocd.extend_from_slice(&cd_size.to_le_bytes());
        eocd.extend_from_slice(&cd_offset.to_le_bytes());
        eocd.extend_from_slice(&0u16.to_le_bytes()); // comment len
        self.write_bytes(&eocd)?;

        Ok(self.out)
    }

    fn write_local_header(
        &mut self,
        name: &[u8],
        method: u16,
        crc: u32,
        compressed_size: u32,
        uncompressed_size: u32,
    ) -> Result<(), Error> {
        let mut hdr = Vec::with_capacity(30 + name.len());
        hdr.extend_from_slice(&0x0403_4B50u32.to_le_bytes()); // signature
        hdr.extend_from_slice(&20u16.to_le_bytes()); // version needed (2.0)
        hdr.extend_from_slice(&FLAG_UTF8.to_le_bytes());
        hdr.extend_from_slice(&method.to_le_bytes());
        hdr.extend_from_slice(&0u16.to_le_bytes()); // mod time
        hdr.extend_from_slice(&0x0021u16.to_le_bytes()); // mod date (1980-01-01)
        hdr.extend_from_slice(&crc.to_le_bytes());
        hdr.extend_from_slice(&compressed_size.to_le_bytes());
        hdr.extend_from_slice(&uncompressed_size.to_le_bytes());
        hdr.extend_from_slice(&(name.len() as u16).to_le_bytes());
        hdr.extend_from_slice(&0u16.to_le_bytes()); // extra len
        hdr.extend_from_slice(name);
        self.write_bytes(&hdr)
    }

    fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.out.write_all(bytes)?;
        self.offset = self
            .offset
            .checked_add(bytes.len() as u64)
            .ok_or(Error::ArchiveTooLarge)?;
        Ok(())
    }
}

/// Compress `data` in 64 KiB raw-Deflate blocks (`Z_FULL_FLUSH` per block so each block is
/// independently decompressible per MSIX spec, `Z_FINISH` on the last), returning the full
/// compressed byte stream and per-block SHA-256 + compressed size metadata.
fn compress_blocks(data: &[u8]) -> (Vec<u8>, Vec<BlockInfo>) {
    let mut compressor = Compress::new(Compression::default(), false);
    let mut out = Vec::new();
    let chunks: Vec<&[u8]> = data.chunks(BLOCK_SIZE).collect();
    let mut blocks = Vec::with_capacity(chunks.len());

    for (idx, chunk) in chunks.iter().enumerate() {
        let is_last = idx + 1 == chunks.len();
        let flush = if is_last {
            FlushCompress::Finish
        } else {
            FlushCompress::Full
        };

        let digest = Sha256::digest(chunk);
        let hash_b64 = BASE64.encode(digest);

        let block_start = out.len();
        let mut consumed = 0usize;
        let mut buf = [0u8; 16_384];

        loop {
            let before_in = compressor.total_in();
            let before_out = compressor.total_out();
            let status = compressor
                .compress(&chunk[consumed..], &mut buf, flush)
                .expect("in-memory deflate");
            consumed += (compressor.total_in() - before_in) as usize;
            let produced = (compressor.total_out() - before_out) as usize;
            out.extend_from_slice(&buf[..produced]);

            if is_last {
                if status == Status::StreamEnd {
                    break;
                }
            } else if consumed == chunk.len() && produced < buf.len() {
                break;
            }
        }

        let compressed_size = out.len() - block_start;
        blocks.push(BlockInfo {
            hash_b64,
            compressed_size: Some(compressed_size),
        });
    }

    (out, blocks)
}
