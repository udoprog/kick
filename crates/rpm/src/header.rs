use std::io::Write;

use sha1::{Digest as _, Sha1};
use sha2::Sha256;

use crate::constants::*;
use crate::error::Error;

/// Legacy 96-byte RPM lead section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Lead {
    magic: [u8; 4],
    major: u8,
    minor: u8,
    package_type: u16,
    arch: u16,
    name: [u8; 66],
    os: u16,
    signature_type: u16,
    reserved: [u8; 16],
}

impl Lead {
    pub(crate) fn new(name: &str) -> Self {
        let mut name_arr = [0u8; 66];
        let len = name.len().min(name_arr.len() - 1);
        name_arr[..len].copy_from_slice(&name.as_bytes()[..len]);

        Self {
            magic: RPM_MAGIC,
            major: 3,
            minor: 0,
            package_type: 0,
            arch: 0,
            name: name_arr,
            os: 1,
            signature_type: 5,
            reserved: [0u8; 16],
        }
    }

    pub(crate) fn write(&self, out: &mut impl Write) -> Result<(), Error> {
        out.write_all(&self.magic)?;
        out.write_all(&[self.major, self.minor])?;
        out.write_all(&self.package_type.to_be_bytes())?;
        out.write_all(&self.arch.to_be_bytes())?;
        out.write_all(&self.name)?;
        out.write_all(&self.os.to_be_bytes())?;
        out.write_all(&self.signature_type.to_be_bytes())?;
        out.write_all(&self.reserved)?;
        Ok(())
    }
}

/// An RPM header (used for both the signature header and the main package header).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Header {
    pub(crate) num_entries: u32,
    pub(crate) data_section_size: u32,
    pub(crate) index_entries: Vec<IndexEntry>,
    pub(crate) store: Vec<u8>,
}

impl Header {
    /// Build a header from unsorted entries, prepending the immutable region tag.
    pub(crate) fn from_entries(mut entries: Vec<IndexEntry>, region_tag: u32) -> Self {
        entries.sort_by_key(|e| e.tag);

        let mut store = Vec::new();
        for entry in &mut entries {
            let offset = store.len() as i32;
            let alignment = entry.data.append(&mut store);
            entry.offset = offset + alignment as i32;
        }

        let region = create_region_tag(region_tag, entries.len() as i32, store.len() as i32);
        region.data.append(&mut store);

        let mut all_entries = Vec::with_capacity(entries.len() + 1);
        all_entries.push(region);
        all_entries.append(&mut entries);

        Self {
            num_entries: all_entries.len() as u32,
            data_section_size: store.len() as u32,
            index_entries: all_entries,
            store,
        }
    }

    /// Build the RPM v4 signature header for a serialized main header and payload length.
    pub(crate) fn build_v4_signature(
        header_bytes: &[u8],
        payload_len: usize,
        reserved_space: Option<u32>,
    ) -> Self {
        let mut entries = Vec::new();

        let sha1_hex = encode_hex(&Sha1::digest(header_bytes));
        entries.push(IndexEntry::new(
            RPMSIGTAG_SHA1,
            IndexData::StringTag(sha1_hex),
        ));

        let sha256_hex = encode_hex(&Sha256::digest(header_bytes));
        entries.push(IndexEntry::new(
            RPMSIGTAG_SHA256,
            IndexData::StringTag(sha256_hex),
        ));

        let content_len = (header_bytes.len() + payload_len) as u64;
        if let Ok(len32) = u32::try_from(content_len) {
            entries.push(IndexEntry::new(
                RPMSIGTAG_SIZE,
                IndexData::Int32(vec![len32]),
            ));
        } else {
            entries.push(IndexEntry::new(
                RPMSIGTAG_LONGSIZE,
                IndexData::Int64(vec![content_len]),
            ));
        }

        if let Some(size) = reserved_space {
            entries.push(IndexEntry::new(
                RPMSIGTAG_RESERVEDSPACE,
                IndexData::Bin(vec![0u8; size as usize]),
            ));
        }

        Self::from_entries(entries, HEADER_SIGNATURES)
    }

    pub(crate) fn write(&self, out: &mut impl Write) -> Result<(), Error> {
        out.write_all(&HEADER_MAGIC)?;
        out.write_all(&[1u8])?; // header version 1
        out.write_all(&[0u8; 4])?; // reserved
        out.write_all(&self.num_entries.to_be_bytes())?;
        out.write_all(&self.data_section_size.to_be_bytes())?;

        for entry in &self.index_entries {
            entry.write_index(out)?;
        }

        out.write_all(&self.store)?;
        Ok(())
    }

    /// Write a signature header followed by 8-byte alignment padding.
    pub(crate) fn write_signature(&self, out: &mut impl Write) -> Result<(), Error> {
        self.write(out)?;
        let padding = ((8 - (self.data_section_size % 8)) % 8) as usize;
        if padding > 0 {
            out.write_all(&[0u8; 8][..padding])?;
        }
        Ok(())
    }
}

fn create_region_tag(tag: u32, records_count: i32, offset: i32) -> IndexEntry {
    let mut region_data = Vec::with_capacity(INDEX_ENTRY_SIZE as usize);
    let inner = IndexEntry {
        tag,
        data: IndexData::Bin(Vec::new()),
        offset: (records_count + 1) * -(INDEX_ENTRY_SIZE as i32),
        num_items: INDEX_ENTRY_SIZE,
    };
    inner
        .write_index(&mut region_data)
        .expect("writing to Vec cannot fail");

    let data = IndexData::Bin(region_data);
    let num_items = data.num_items();
    IndexEntry {
        tag,
        data,
        offset,
        num_items,
    }
}

/// A single entry in an RPM header index table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IndexEntry {
    pub(crate) tag: u32,
    pub(crate) data: IndexData,
    pub(crate) offset: i32,
    pub(crate) num_items: u32,
}

impl IndexEntry {
    pub(crate) fn new(tag: u32, data: IndexData) -> Self {
        let num_items = data.num_items();
        Self {
            tag,
            data,
            offset: 0,
            num_items,
        }
    }

    pub(crate) fn write_index(&self, out: &mut impl Write) -> Result<(), Error> {
        out.write_all(&self.tag.to_be_bytes())?;
        out.write_all(&self.data.type_as_u32().to_be_bytes())?;
        out.write_all(&self.offset.to_be_bytes())?;
        out.write_all(&self.num_items.to_be_bytes())?;
        Ok(())
    }
}

/// Typed value stored in an RPM header data store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum IndexData {
    Int16(Vec<u16>),
    Int32(Vec<u32>),
    Int64(Vec<u64>),
    StringTag(String),
    Bin(Vec<u8>),
    StringArray(Vec<String>),
    I18NString(Vec<String>),
}

impl IndexData {
    pub(crate) fn append(&self, store: &mut Vec<u8>) -> u32 {
        match self {
            IndexData::Int16(items) => {
                let align = align_store(store, 2);
                for item in items {
                    store.extend_from_slice(&item.to_be_bytes());
                }
                align
            }
            IndexData::Int32(items) => {
                let align = align_store(store, 4);
                for item in items {
                    store.extend_from_slice(&item.to_be_bytes());
                }
                align
            }
            IndexData::Int64(items) => {
                let align = align_store(store, 8);
                for item in items {
                    store.extend_from_slice(&item.to_be_bytes());
                }
                align
            }
            IndexData::StringTag(s) => {
                store.extend_from_slice(s.as_bytes());
                store.push(0);
                0
            }
            IndexData::Bin(bytes) => {
                store.extend_from_slice(bytes);
                0
            }
            IndexData::StringArray(items) | IndexData::I18NString(items) => {
                for item in items {
                    store.extend_from_slice(item.as_bytes());
                    store.push(0);
                }
                0
            }
        }
    }

    pub(crate) fn num_items(&self) -> u32 {
        match self {
            IndexData::Int16(v) => v.len() as u32,
            IndexData::Int32(v) => v.len() as u32,
            IndexData::Int64(v) => v.len() as u32,
            IndexData::StringTag(_) => 1,
            IndexData::Bin(v) => v.len() as u32,
            IndexData::StringArray(v) | IndexData::I18NString(v) => v.len() as u32,
        }
    }

    pub(crate) fn type_as_u32(&self) -> u32 {
        match self {
            IndexData::Int16(_) => 3,
            IndexData::Int32(_) => 4,
            IndexData::Int64(_) => 5,
            IndexData::StringTag(_) => 6,
            IndexData::Bin(_) => 7,
            IndexData::StringArray(_) => 8,
            IndexData::I18NString(_) => 9,
        }
    }
}

fn align_store(store: &mut Vec<u8>, boundary: usize) -> u32 {
    let rem = store.len() % boundary;
    if rem == 0 {
        return 0;
    }
    let pad = boundary - rem;
    store.resize(store.len() + pad, 0);
    pad as u32
}

pub(crate) fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}
