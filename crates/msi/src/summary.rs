//! OLE `\u{5}SummaryInformation` property set writer (adapted from `rust-msi`).

use std::collections::BTreeMap;

use crate::stringpool::{CODEPAGE_WINDOWS_1252, encode_cp1252};

/// FMTID_SummaryInformation (`F29F85E0-4FF9-1068-AB91-08002B27B3D9`, mixed-endian).
const FMTID: [u8; 16] = *b"\xe0\x85\x9f\xf2\xf9\x4f\x68\x10\xab\x91\x08\x00\x2b\x27\xb3\xd9";

const PID_CODEPAGE: u32 = 1;
const PID_TITLE: u32 = 2;
const PID_SUBJECT: u32 = 3;
const PID_AUTHOR: u32 = 4;
const PID_COMMENTS: u32 = 6;
const PID_TEMPLATE: u32 = 7;
const PID_REVISION_NUMBER: u32 = 9;
const PID_PAGE_COUNT: u32 = 14;
const PID_WORD_COUNT: u32 = 15;
const PID_CREATING_APP: u32 = 18;
const PID_SECURITY: u32 = 19;

enum PropValue {
    I2(i16),
    I4(i32),
    LpStr(String),
}

impl PropValue {
    fn padded_size(&self) -> u32 {
        match self {
            Self::I2(_) | Self::I4(_) => 8,
            Self::LpStr(s) => {
                let bytes = encode_cp1252(s);
                let len = (bytes.len() + 1) as u32;
                let padded = (len + 3) & !3;
                8 + padded
            }
        }
    }

    fn write(&self, out: &mut Vec<u8>) {
        match self {
            Self::I2(v) => {
                out.extend_from_slice(&2u32.to_le_bytes()); // VT_I2
                out.extend_from_slice(&v.to_le_bytes());
                out.extend_from_slice(&0u16.to_le_bytes());
            }
            Self::I4(v) => {
                out.extend_from_slice(&3u32.to_le_bytes()); // VT_I4
                out.extend_from_slice(&v.to_le_bytes());
            }
            Self::LpStr(s) => {
                out.extend_from_slice(&30u32.to_le_bytes()); // VT_LPSTR
                let bytes = encode_cp1252(s);
                let len = (bytes.len() + 1) as u32;
                out.extend_from_slice(&len.to_le_bytes());
                out.extend_from_slice(&bytes);
                out.push(0);
                let pad = ((len + 3) & !3) - len;
                out.resize(out.len() + pad as usize, 0);
            }
        }
    }
}

pub(crate) struct SummaryInfo {
    props: BTreeMap<u32, PropValue>,
}

impl SummaryInfo {
    pub(crate) fn new(
        subject: &str,
        author: &str,
        comments: &str,
        arch_template: &str,
        package_uuid: &str,
    ) -> Self {
        let mut props = BTreeMap::new();
        props.insert(PID_CODEPAGE, PropValue::I2(CODEPAGE_WINDOWS_1252 as i16));
        props.insert(
            PID_TITLE,
            PropValue::LpStr("Installation Database".to_owned()),
        );
        props.insert(PID_SUBJECT, PropValue::LpStr(subject.to_owned()));
        props.insert(PID_AUTHOR, PropValue::LpStr(author.to_owned()));
        if !comments.is_empty() {
            props.insert(PID_COMMENTS, PropValue::LpStr(comments.to_owned()));
        }
        props.insert(
            PID_TEMPLATE,
            PropValue::LpStr(format!("{arch_template};1033")),
        );
        props.insert(
            PID_REVISION_NUMBER,
            PropValue::LpStr(package_uuid.to_owned()),
        );
        // Minimum Windows Installer version 2.00 (200)
        props.insert(PID_PAGE_COUNT, PropValue::I4(200));
        // WordCount = 2: long filenames + embedded compressed source cabinet
        props.insert(PID_WORD_COUNT, PropValue::I4(2));
        props.insert(
            PID_CREATING_APP,
            PropValue::LpStr(format!("kick-msi {}", env!("CARGO_PKG_VERSION"))),
        );
        // Read-only recommended
        props.insert(PID_SECURITY, PropValue::I4(2));
        Self { props }
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();

        // Property set header (28 bytes) + 1 section descriptor (20 bytes) = 48 bytes.
        out.extend_from_slice(&0xfffeu16.to_le_bytes()); // byte order
        out.extend_from_slice(&0u16.to_le_bytes()); // format version 0
        out.extend_from_slice(&10u16.to_le_bytes()); // OS version
        out.extend_from_slice(&2u16.to_le_bytes()); // OS = Win32
        out.extend_from_slice(&[0u8; 16]); // CLSID
        out.extend_from_slice(&1u32.to_le_bytes()); // 1 property set section
        out.extend_from_slice(&FMTID);
        out.extend_from_slice(&48u32.to_le_bytes()); // section offset

        // Section body: 8-byte header + (num_props * 8) directory + values.
        let num_props = self.props.len() as u32;
        let dir_size = 8 + num_props * 8;
        let values_size: u32 = self.props.values().map(PropValue::padded_size).sum();
        let section_size = dir_size + values_size;

        out.extend_from_slice(&section_size.to_le_bytes());
        out.extend_from_slice(&num_props.to_le_bytes());

        let mut offset = dir_size;
        for (&pid, val) in &self.props {
            out.extend_from_slice(&pid.to_le_bytes());
            out.extend_from_slice(&offset.to_le_bytes());
            offset += val.padded_size();
        }

        for val in self.props.values() {
            val.write(&mut out);
        }

        out
    }
}
