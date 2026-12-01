//! MSI `_StringPool` and `_StringData` serialization (adapted from `rust-msi`).

use std::collections::HashMap;

/// UTF-8 Windows code page (`CP_UTF8`).
pub(crate) const CODEPAGE_UTF8: u32 = 65001;

const LONG_STRING_REFS_BIT: u32 = 0x8000_0000;

/// A 1-based reference into the MSI string pool.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct StringRef(u32);

impl StringRef {
    pub(crate) fn write(out: &mut Vec<u8>, sref: Option<Self>, long_refs: bool) {
        let num = sref.map_or(0, |s| s.0);
        if long_refs {
            out.extend_from_slice(&(num as u16).to_le_bytes());
            out.push(((num >> 16) & 0xff) as u8);
        } else {
            out.extend_from_slice(&(num as u16).to_le_bytes());
        }
    }
}

/// Deduplicating MSI string pool.
pub(crate) struct StringPool {
    strings: Vec<(String, u16)>,
    index: HashMap<String, u32>,
}

impl StringPool {
    pub(crate) fn new() -> Self {
        Self {
            strings: Vec::new(),
            index: HashMap::new(),
        }
    }

    pub(crate) fn long_string_refs(&self) -> bool {
        self.strings.len() > u16::MAX as usize
    }

    /// Intern a string, incrementing its refcount, and return its 1-based `StringRef`.
    pub(crate) fn intern(&mut self, value: impl Into<String>) -> StringRef {
        let value = value.into();
        if let Some(&id) = self.index.get(&value) {
            let entry = &mut self.strings[(id - 1) as usize];
            entry.1 = entry.1.saturating_add(1);
            return StringRef(id);
        }

        let id = (self.strings.len() + 1) as u32;
        self.index.insert(value.clone(), id);
        self.strings.push((value, 1));
        StringRef(id)
    }

    /// Serialize into `(_StringPool bytes, _StringData bytes)`.
    pub(crate) fn encode(&self) -> (Vec<u8>, Vec<u8>) {
        let mut pool = Vec::new();
        let mut data = Vec::new();

        let header = if self.long_string_refs() {
            CODEPAGE_UTF8 | LONG_STRING_REFS_BIT
        } else {
            CODEPAGE_UTF8
        };
        pool.extend_from_slice(&header.to_le_bytes());

        for (s, refcount) in &self.strings {
            let bytes = s.as_bytes();
            let len = bytes.len();
            if len > u16::MAX as usize {
                pool.extend_from_slice(&0u16.to_le_bytes());
                pool.extend_from_slice(&refcount.to_le_bytes());
                pool.extend_from_slice(&(len as u32).to_le_bytes());
            } else {
                pool.extend_from_slice(&(len as u16).to_le_bytes());
                pool.extend_from_slice(&refcount.to_le_bytes());
            }
            data.extend_from_slice(bytes);
        }

        (pool, data)
    }
}
