use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::Path;

use relative_path::{RelativePath, RelativePathBuf};
use sha2::{Digest as _, Sha256};

use crate::cab::{self, CabFile};
use crate::cfb::{self, INSTALLER_CLSID, Stream};
use crate::error::Error;
use crate::streamname::{self, SUMMARY_INFO_STREAM_NAME};
use crate::stringpool::StringPool;
use crate::summary::SummaryInfo;
use crate::table::{Column, Table, Value};

/// Target Windows architecture of an MSI installer.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Architecture {
    /// 64-bit x86 (`x64`).
    X64,
    /// 32-bit x86 (`Intel`).
    X86,
    /// 64-bit ARM (`Arm64`).
    Arm64,
}

impl Architecture {
    fn template_name(self) -> &'static str {
        match self {
            Self::X64 => "x64",
            Self::X86 => "Intel",
            Self::Arm64 => "Arm64",
        }
    }

    fn program_files_folder(self) -> &'static str {
        match self {
            Self::X64 | Self::Arm64 => "ProgramFiles64Folder",
            Self::X86 => "ProgramFilesFolder",
        }
    }

    fn is_64bit(self) -> bool {
        matches!(self, Self::X64 | Self::Arm64)
    }
}

impl fmt::Display for Architecture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::X64 => f.write_str("x86_64"),
            Self::X86 => f.write_str("x86"),
            Self::Arm64 => f.write_str("aarch64"),
        }
    }
}

/// Builder for a single file entry in an MSI archive.
pub struct FileBuilder {
    path: RelativePathBuf,
    contents: Vec<u8>,
}

impl FileBuilder {
    fn new<P>(path: P) -> Self
    where
        P: AsRef<RelativePath>,
    {
        Self {
            path: path.as_ref().to_owned(),
            contents: Vec::new(),
        }
    }

    /// Set the contents of the file from an in-memory buffer.
    pub fn contents(&mut self, contents: Vec<u8>) -> &mut Self {
        self.contents = contents;
        self
    }

    /// Read the file contents from a path on disk.
    pub fn from_path(&mut self, path: impl AsRef<Path>) -> Result<&mut Self, Error> {
        self.contents = fs::read(path.as_ref())?;
        Ok(self)
    }
}

/// Builder of a Windows Installer (`.msi`) package.
pub struct Builder {
    name: String,
    arch: Architecture,
    version: String,
    manufacturer: String,
    description: String,
    upgrade_code: Option<String>,
    files: Vec<FileBuilder>,
}

impl Builder {
    /// Construct a new MSI package builder.
    pub fn new<N>(name: N, arch: Architecture) -> Self
    where
        N: fmt::Display,
    {
        let name = name.to_string();
        Self {
            manufacturer: name.clone(),
            name,
            arch,
            version: "0.0.0".to_owned(),
            description: String::new(),
            upgrade_code: None,
            files: Vec::new(),
        }
    }

    /// Set the version of the package (MSI format `major.minor.patch`).
    pub fn version<V>(&mut self, version: V) -> &mut Self
    where
        V: fmt::Display,
    {
        self.version = version.to_string();
        self
    }

    /// Set the manufacturer / author of the package.
    pub fn manufacturer<M>(&mut self, manufacturer: M) -> &mut Self
    where
        M: fmt::Display,
    {
        self.manufacturer = manufacturer.to_string();
        self
    }

    /// Set the description of the package.
    pub fn description<D>(&mut self, description: D) -> &mut Self
    where
        D: fmt::Display,
    {
        self.description = description.to_string();
        self
    }

    /// Set an explicit Windows Installer `UpgradeCode` GUID (e.g. `{XXXXXXXX-...}`).
    pub fn upgrade_code<U>(&mut self, upgrade_code: U) -> &mut Self
    where
        U: fmt::Display,
    {
        self.upgrade_code = Some(upgrade_code.to_string());
        self
    }

    /// Add a file and return its associated builder.
    pub fn insert_file<P>(&mut self, path: P) -> &mut FileBuilder
    where
        P: AsRef<RelativePath>,
    {
        self.files.push(FileBuilder::new(path));
        self.files.last_mut().unwrap()
    }

    /// Build and write the MSI package to the given writer.
    pub fn write_to<O>(self, mut out: O) -> Result<(), Error>
    where
        O: Write,
    {
        if self.name.is_empty() {
            return Err(Error::InvalidMetadata {
                field: "name",
                value: self.name,
                reason: "must not be empty",
            });
        }
        if self.version.is_empty() {
            return Err(Error::InvalidMetadata {
                field: "version",
                value: self.version,
                reason: "must not be empty",
            });
        }

        let upgrade_code = self
            .upgrade_code
            .unwrap_or_else(|| deterministic_guid(&["upgrade", &self.name]));
        let product_code = deterministic_guid(&[
            "product",
            &self.name,
            &self.version,
            self.arch.template_name(),
        ]);
        let package_code = deterministic_guid(&[
            "package",
            &self.name,
            &self.version,
            self.arch.template_name(),
        ]);

        // Validate and collect files, building directory tree under INSTALLDIR.
        let mut dir_table = Table::new(
            "Directory",
            vec![
                Column::pk_str("Directory", 72),
                Column::opt_str("Directory_Parent", 72),
                Column::str("DefaultDir", 255).localizable(),
            ],
        );

        let pf_folder = self.arch.program_files_folder();
        dir_table.add_row(vec![
            Value::from("TARGETDIR"),
            Value::Null,
            Value::from("SourceDir"),
        ]);
        dir_table.add_row(vec![
            Value::from(pf_folder),
            Value::from("TARGETDIR"),
            Value::from("."),
        ]);
        dir_table.add_row(vec![
            Value::from("INSTALLDIR"),
            Value::from(pf_folder),
            Value::from(msi_dir_name(&self.name, 0)),
        ]);

        // Map relative directory path -> MSI Directory ID.
        let mut dir_ids: BTreeMap<String, String> = BTreeMap::new();
        dir_ids.insert(String::new(), "INSTALLDIR".to_owned());

        let mut component_table = Table::new(
            "Component",
            vec![
                Column::pk_str("Component", 72),
                Column::opt_str("ComponentId", 38),
                Column::str("Directory_", 72),
                Column::i16("Attributes"),
                Column::opt_str("Condition", 255),
                Column::opt_str("KeyPath", 72),
            ],
        );

        let mut feature_table = Table::new(
            "Feature",
            vec![
                Column::pk_str("Feature", 38),
                Column::opt_str("Feature_Parent", 38),
                Column::opt_str("Title", 64).localizable(),
                Column::opt_str("Description", 255).localizable(),
                Column::opt_i16("Display"),
                Column::i16("Level"),
                Column::opt_str("Directory_", 72),
                Column::i16("Attributes"),
            ],
        );
        feature_table.add_row(vec![
            Value::from("MainFeature"),
            Value::Null,
            Value::from(self.name.clone()),
            if self.description.is_empty() {
                Value::Null
            } else {
                Value::from(self.description.clone())
            },
            Value::from(1),
            Value::from(1),
            Value::from("INSTALLDIR"),
            Value::from(0),
        ]);

        let mut feature_components_table = Table::new(
            "FeatureComponents",
            vec![
                Column::pk_str("Feature_", 38),
                Column::pk_str("Component_", 72),
            ],
        );

        let mut file_table = Table::new(
            "File",
            vec![
                Column::pk_str("File", 72),
                Column::str("Component_", 72),
                Column::str("FileName", 255).localizable(),
                Column::i32("FileSize"),
                Column::opt_str("Version", 72),
                Column::opt_str("Language", 20),
                Column::opt_i16("Attributes"),
                Column::i16("Sequence"),
            ],
        );

        let comp_attr = if self.arch.is_64bit() { 256 } else { 0 };
        let mut cab_entries: Vec<(String, Vec<u8>)> = Vec::with_capacity(self.files.len());
        let mut seen_paths: BTreeMap<String, ()> = BTreeMap::new();

        for (idx, file) in self.files.into_iter().enumerate() {
            let norm = file.path.normalize();
            let raw = norm.as_str().trim_start_matches('/');
            if raw.is_empty() || raw.starts_with("..") {
                return Err(Error::InvalidDestinationPath {
                    path: file.path.into_string(),
                    reason: "invalid relative path",
                });
            }
            if seen_paths.insert(raw.to_owned(), ()).is_some() {
                return Err(Error::InvalidDestinationPath {
                    path: raw.to_owned(),
                    reason: "duplicate file entry",
                });
            }

            let rel = RelativePath::new(raw);
            let file_name = rel
                .file_name()
                .ok_or_else(|| Error::InvalidDestinationPath {
                    path: raw.to_owned(),
                    reason: "missing file name",
                })?;

            // Ensure all parent directories exist in the Directory table.
            let mut cur_path = String::new();
            let mut parent_id = "INSTALLDIR".to_owned();
            if let Some(parent) = rel.parent() {
                for comp in parent.components() {
                    let seg = comp.as_str();
                    if seg.is_empty() || seg == "." {
                        continue;
                    }
                    if !cur_path.is_empty() {
                        cur_path.push('/');
                    }
                    cur_path.push_str(seg);
                    if let Some(existing) = dir_ids.get(&cur_path) {
                        parent_id = existing.clone();
                    } else {
                        let new_id = format!("DIR_{}", dir_ids.len());
                        dir_table.add_row(vec![
                            Value::from(new_id.clone()),
                            Value::from(parent_id.clone()),
                            Value::from(msi_dir_name(seg, dir_ids.len())),
                        ]);
                        dir_ids.insert(cur_path.clone(), new_id.clone());
                        parent_id = new_id;
                    }
                }
            }

            let seq = (idx + 1) as i32;
            let file_id = format!("FILE_{seq}");
            let comp_id = format!("COMP_{seq}");
            let comp_guid = deterministic_guid(&["component", &self.name, raw]);
            let file_size =
                i32::try_from(file.contents.len()).map_err(|_| Error::ArchiveTooLarge)?;

            component_table.add_row(vec![
                Value::from(comp_id.clone()),
                Value::from(comp_guid),
                Value::from(parent_id),
                Value::from(comp_attr),
                Value::Null,
                Value::from(file_id.clone()),
            ]);
            feature_components_table.add_row(vec![
                Value::from("MainFeature"),
                Value::from(comp_id.clone()),
            ]);
            file_table.add_row(vec![
                Value::from(file_id.clone()),
                Value::from(comp_id),
                Value::from(msi_file_name(file_name, seq as usize)),
                Value::from(file_size),
                Value::Null,
                Value::Null,
                Value::from(512), // msidbFileAttributesVital
                Value::from(seq),
            ]);

            cab_entries.push((file_id, file.contents));
        }

        let mut property_table = Table::new(
            "Property",
            vec![
                Column::pk_str("Property", 72),
                Column::str("Value", 0).localizable(),
            ],
        );
        property_table.add_row(vec![
            Value::from("Manufacturer"),
            Value::from(self.manufacturer.clone()),
        ]);
        property_table.add_row(vec![Value::from("ProductCode"), Value::from(product_code)]);
        property_table.add_row(vec![Value::from("ProductLanguage"), Value::from("1033")]);
        property_table.add_row(vec![
            Value::from("ProductName"),
            Value::from(self.name.clone()),
        ]);
        property_table.add_row(vec![
            Value::from("ProductVersion"),
            Value::from(self.version),
        ]);
        property_table.add_row(vec![Value::from("UpgradeCode"), Value::from(upgrade_code)]);

        let mut media_table = Table::new(
            "Media",
            vec![
                Column::pk_i16("DiskId"),
                Column::i16("LastSequence"),
                Column::opt_str("DiskPrompt", 64).localizable(),
                Column::opt_str("Cabinet", 255),
                Column::opt_str("VolumeLabel", 32),
                Column::opt_str("Source", 72),
            ],
        );
        if !cab_entries.is_empty() {
            media_table.add_row(vec![
                Value::from(1),
                Value::from(cab_entries.len() as i32),
                Value::Null,
                Value::from("#files.cab"),
                Value::Null,
                Value::Null,
            ]);
        }

        let mut exec_seq_table = Table::new(
            "InstallExecuteSequence",
            vec![
                Column::pk_str("Action", 72),
                Column::opt_str("Condition", 255),
                Column::opt_i16("Sequence"),
            ],
        );
        for &(action, seq) in &[
            ("CostInitialize", 800),
            ("FileCost", 900),
            ("CostFinalize", 1000),
            ("InstallValidate", 1400),
            ("InstallInitialize", 1500),
            ("ProcessComponents", 1600),
            ("UnpublishFeatures", 1800),
            ("RemoveFiles", 3500),
            ("InstallFiles", 4000),
            ("RegisterUser", 6000),
            ("RegisterProduct", 6100),
            ("PublishFeatures", 6300),
            ("PublishProduct", 6400),
            ("InstallFinalize", 6600),
        ] {
            exec_seq_table.add_row(vec![Value::from(action), Value::Null, Value::from(seq)]);
        }

        let user_tables = vec![
            property_table,
            dir_table,
            feature_table,
            component_table,
            feature_components_table,
            file_table,
            media_table,
            exec_seq_table,
        ];

        // Build `_Tables` and `_Columns` metadata tables.
        let mut tables_meta = Table::new("_Tables", vec![Column::pk_str("Name", 64)]);
        let mut columns_meta = Table::new(
            "_Columns",
            vec![
                Column::pk_str("Table", 64),
                Column::pk_i16("Number"),
                Column::str("Name", 64),
                Column::i16("Type"),
            ],
        );

        for table in &user_tables {
            tables_meta.add_row(vec![Value::from(table.name)]);
            for (i, col) in table.columns.iter().enumerate() {
                columns_meta.add_row(vec![
                    Value::from(table.name),
                    Value::from((i + 1) as i32),
                    Value::from(col.name),
                    Value::from(col.type_bits()),
                ]);
            }
        }

        let mut all_tables = Vec::with_capacity(user_tables.len() + 2);
        all_tables.push(tables_meta);
        all_tables.push(columns_meta);
        all_tables.extend(user_tables);

        // Intern all strings into the string pool first so we know `long_string_refs`.
        let mut pool = StringPool::new();
        let resolved: Vec<(&Table, Vec<Vec<_>>)> = all_tables
            .iter()
            .map(|t| (t, t.intern_rows(&mut pool)))
            .collect();
        let long_refs = pool.long_string_refs();

        let mut streams = Vec::with_capacity(all_tables.len() + 4);

        // SummaryInformation stream
        let summary = SummaryInfo::new(
            &self.name,
            &self.manufacturer,
            &self.description,
            self.arch.template_name(),
            &package_code,
        );
        streams.push(Stream {
            name: SUMMARY_INFO_STREAM_NAME.to_owned(),
            data: summary.encode(),
        });

        // `_StringPool` and `_StringData`
        let (pool_bytes, data_bytes) = pool.encode();
        streams.push(Stream {
            name: streamname::encode("_StringPool", true),
            data: pool_bytes,
        });
        streams.push(Stream {
            name: streamname::encode("_StringData", true),
            data: data_bytes,
        });

        // All table streams
        for (table, rows) in resolved {
            streams.push(Stream {
                name: streamname::encode(table.name, true),
                data: table.encode_rows(rows, long_refs),
            });
        }

        // Embedded cabinet stream `files.cab`
        if !cab_entries.is_empty() {
            let cab_files: Vec<CabFile<'_>> = cab_entries
                .iter()
                .map(|(name, data)| CabFile {
                    name: name.as_str(),
                    data: data.as_slice(),
                })
                .collect();
            let cab_bytes = cab::build(&cab_files)?;
            streams.push(Stream {
                name: streamname::encode("files.cab", false),
                data: cab_bytes,
            });
        }

        cfb::write_cfb(&mut out, INSTALLER_CLSID, streams)
    }
}

/// Produce a deterministic uppercase `{XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX}` GUID (UUID v5-like).
fn deterministic_guid(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update(b"\0");
    }
    let mut b: [u8; 16] = hasher.finalize()[..16].try_into().unwrap();
    b[6] = (b[6] & 0x0f) | 0x50; // version 5
    b[8] = (b[8] & 0x3f) | 0x80; // RFC 4122 variant
    format!(
        "{{{:02X}{:02X}{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
        b[0],
        b[1],
        b[2],
        b[3],
        b[4],
        b[5],
        b[6],
        b[7],
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15]
    )
}

/// Format an MSI `short|long` directory name.
fn msi_dir_name(name: &str, index: usize) -> String {
    if is_valid_8dot3(name) {
        name.to_owned()
    } else {
        let short = make_short_name(name, index);
        format!("{short}|{name}")
    }
}

/// Format an MSI `short|long` file name.
fn msi_file_name(name: &str, index: usize) -> String {
    if is_valid_8dot3(name) {
        name.to_owned()
    } else {
        let short = make_short_name(name, index);
        format!("{short}|{name}")
    }
}

fn is_valid_8dot3(name: &str) -> bool {
    let (stem, ext) = match name.split_once('.') {
        Some((s, e)) => (s, Some(e)),
        None => (name, None),
    };
    if stem.is_empty() || stem.len() > 8 || !stem.bytes().all(is_short_char) {
        return false;
    }
    match ext {
        None => true,
        Some(e) => !e.is_empty() && e.len() <= 3 && e.bytes().all(is_short_char),
    }
}

fn is_short_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn make_short_name(name: &str, index: usize) -> String {
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() && !e.is_empty() => (s, Some(e)),
        _ => (name, None),
    };
    let clean_stem: String = stem
        .bytes()
        .filter(|b| b.is_ascii_alphanumeric())
        .map(|b| (b as char).to_ascii_uppercase())
        .take(4)
        .collect();
    let prefix = if clean_stem.is_empty() {
        "F".to_owned()
    } else {
        clean_stem
    };
    let suffix = format!("~{}", index % 1000);
    let max_prefix = 8usize.saturating_sub(suffix.len());
    let short_stem = format!("{}{suffix}", &prefix[..prefix.len().min(max_prefix)]);
    match ext {
        Some(e) => {
            let clean_ext: String = e
                .bytes()
                .filter(|b| b.is_ascii_alphanumeric())
                .map(|b| (b as char).to_ascii_uppercase())
                .take(3)
                .collect();
            if clean_ext.is_empty() {
                short_stem
            } else {
                format!("{short_stem}.{clean_ext}")
            }
        }
        None => short_stem,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use relative_path::RelativePath;

    use super::*;

    /// Parse all root streams back out of a CFB v3 binary.
    fn parse_cfb(data: &[u8]) -> ([u8; 16], BTreeMap<String, Vec<u8>>) {
        assert_eq!(
            &data[0..8],
            &[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]
        );
        assert_eq!(u16::from_le_bytes(data[26..28].try_into().unwrap()), 3);
        let fat_sectors = u32::from_le_bytes(data[44..48].try_into().unwrap()) as usize;
        let dir_start = u32::from_le_bytes(data[48..52].try_into().unwrap());
        let mini_cutoff = u32::from_le_bytes(data[56..60].try_into().unwrap()) as usize;
        let mini_fat_start = u32::from_le_bytes(data[60..64].try_into().unwrap());
        let difat_start = u32::from_le_bytes(data[68..72].try_into().unwrap());

        let sector_slice = |sec: u32| -> &[u8] {
            let off = 512 + (sec as usize) * 512;
            &data[off..off + 512]
        };

        // Reconstruct FAT from DIFAT
        let mut fat_sec_ids = Vec::with_capacity(fat_sectors);
        for i in 0..109.min(fat_sectors) {
            let off = 76 + i * 4;
            fat_sec_ids.push(u32::from_le_bytes(data[off..off + 4].try_into().unwrap()));
        }
        let mut cur_difat = difat_start;
        while fat_sec_ids.len() < fat_sectors {
            let sec = sector_slice(cur_difat);
            for i in 0..127 {
                if fat_sec_ids.len() == fat_sectors {
                    break;
                }
                fat_sec_ids.push(u32::from_le_bytes(
                    sec[i * 4..i * 4 + 4].try_into().unwrap(),
                ));
            }
            cur_difat = u32::from_le_bytes(sec[127 * 4..128 * 4].try_into().unwrap());
        }

        let mut fat = Vec::with_capacity(fat_sectors * 128);
        for &sec_id in &fat_sec_ids {
            let sec = sector_slice(sec_id);
            for &chunk in sec.as_chunks::<4>().0 {
                fat.push(u32::from_le_bytes(chunk));
            }
        }

        let read_chain = |mut sec: u32, len: Option<usize>| -> Vec<u8> {
            let mut out = Vec::new();
            while sec != 0xFFFF_FFFE && sec != 0xFFFF_FFFF {
                out.extend_from_slice(sector_slice(sec));
                sec = fat[sec as usize];
            }
            if let Some(n) = len {
                out.truncate(n);
            }
            out
        };

        let dir_bytes = read_chain(dir_start, None);
        let root = &dir_bytes[0..128];
        let root_clsid: [u8; 16] = root[80..96].try_into().unwrap();
        let mini_stream_start = u32::from_le_bytes(root[116..120].try_into().unwrap());
        let mini_stream_size = u64::from_le_bytes(root[120..128].try_into().unwrap()) as usize;
        let mini_stream = read_chain(mini_stream_start, Some(mini_stream_size));

        let mini_fat_bytes = read_chain(mini_fat_start, None);
        let mini_fat: Vec<u32> = mini_fat_bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&c| u32::from_le_bytes(c))
            .collect();

        let mut streams = BTreeMap::new();
        for entry in dir_bytes.as_chunks::<128>().0.iter().skip(1) {
            if entry[66] != 2 {
                continue;
            }
            let name_bytes = u16::from_le_bytes(entry[64..66].try_into().unwrap()) as usize;
            let units: Vec<u16> = entry[0..name_bytes.saturating_sub(2)]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&c| u16::from_le_bytes(c))
                .collect();
            let name = String::from_utf16(&units).unwrap();
            let start = u32::from_le_bytes(entry[116..120].try_into().unwrap());
            let size = u64::from_le_bytes(entry[120..128].try_into().unwrap()) as usize;

            let contents = if size == 0 {
                Vec::new()
            } else if size < mini_cutoff {
                let mut out = Vec::new();
                let mut sec = start;
                while sec != 0xFFFF_FFFE && sec != 0xFFFF_FFFF {
                    let off = (sec as usize) * 64;
                    out.extend_from_slice(&mini_stream[off..off + 64]);
                    sec = mini_fat[sec as usize];
                }
                out.truncate(size);
                out
            } else {
                read_chain(start, Some(size))
            };
            streams.insert(name, contents);
        }

        (root_clsid, streams)
    }

    fn parse_string_pool(pool_bytes: &[u8], data_bytes: &[u8]) -> Vec<String> {
        let codepage = u32::from_le_bytes(pool_bytes[0..4].try_into().unwrap()) & 0x7fff_ffff;
        assert_eq!(codepage, 65001);
        let mut out = Vec::new();
        let mut ppos = 4;
        let mut dpos = 0;
        while ppos < pool_bytes.len() {
            let len = u16::from_le_bytes(pool_bytes[ppos..ppos + 2].try_into().unwrap()) as usize;
            let _refcount = u16::from_le_bytes(pool_bytes[ppos + 2..ppos + 4].try_into().unwrap());
            ppos += 4;
            let s = std::str::from_utf8(&data_bytes[dpos..dpos + len])
                .unwrap()
                .to_owned();
            dpos += len;
            out.push(s);
        }
        out
    }

    fn parse_cab(cab: &[u8]) -> BTreeMap<String, Vec<u8>> {
        assert_eq!(&cab[0..4], b"MSCF");
        let coff_files = u32::from_le_bytes(cab[16..20].try_into().unwrap()) as usize;
        let c_files = u16::from_le_bytes(cab[28..30].try_into().unwrap()) as usize;
        let coff_cab_start = u32::from_le_bytes(cab[36..40].try_into().unwrap()) as usize;
        let c_cfdata = u16::from_le_bytes(cab[40..42].try_into().unwrap()) as usize;

        // Reassemble folder data and verify every CFDATA checksum.
        let mut folder = Vec::new();
        let mut pos = coff_cab_start;
        for _ in 0..c_cfdata {
            let csum = u32::from_le_bytes(cab[pos..pos + 4].try_into().unwrap());
            let cb_data = u16::from_le_bytes(cab[pos + 4..pos + 6].try_into().unwrap()) as usize;
            let cb_uncomp = u16::from_le_bytes(cab[pos + 6..pos + 8].try_into().unwrap()) as usize;
            assert_eq!(cb_data, cb_uncomp);
            let chunk = &cab[pos + 8..pos + 8 + cb_data];
            let expected = cab::cab_checksum(&cab[pos + 4..pos + 8], cab::cab_checksum(chunk, 0));
            assert_eq!(csum, expected);
            folder.extend_from_slice(chunk);
            pos += 8 + cb_data;
        }

        let mut files = BTreeMap::new();
        let mut fpos = coff_files;
        for _ in 0..c_files {
            let cb_file = u32::from_le_bytes(cab[fpos..fpos + 4].try_into().unwrap()) as usize;
            let uoff = u32::from_le_bytes(cab[fpos + 4..fpos + 8].try_into().unwrap()) as usize;
            fpos += 16;
            let nul = cab[fpos..].iter().position(|&b| b == 0).unwrap();
            let name = std::str::from_utf8(&cab[fpos..fpos + nul])
                .unwrap()
                .to_owned();
            fpos += nul + 1;
            files.insert(name, folder[uoff..uoff + cb_file].to_vec());
        }
        files
    }

    #[test]
    fn builds_valid_msi_with_tables_and_embedded_cab() {
        let big_payload = vec![b'X'; 50_000]; // spans multiple CFDATA blocks and regular CFB sectors

        let mut builder = Builder::new("hello-tool", Architecture::X64);
        builder
            .version("1.2.3")
            .manufacturer("Acme Corp")
            .description("A greeting tool");
        builder
            .insert_file(RelativePath::new("bin/hello.exe"))
            .contents(big_payload.clone());
        builder
            .insert_file(RelativePath::new("etc/long-config-name.toml"))
            .contents(b"enabled = true\n".to_vec());

        let mut msi_bytes = Vec::new();
        builder.write_to(&mut msi_bytes).unwrap();

        let (clsid, streams) = parse_cfb(&msi_bytes);
        assert_eq!(clsid, INSTALLER_CLSID);

        // Verify SummaryInformation exists and starts with OLE property set BOM
        let summary = &streams[SUMMARY_INFO_STREAM_NAME];
        assert_eq!(&summary[0..2], &[0xFE, 0xFF]);

        // Decode all MSI stream names
        let decoded: BTreeMap<(String, bool), &Vec<u8>> = streams
            .iter()
            .filter(|(k, _)| k.as_str() != SUMMARY_INFO_STREAM_NAME)
            .map(|(k, v)| (streamname::decode(k), v))
            .collect();

        for required_table in [
            "_StringPool",
            "_StringData",
            "_Tables",
            "_Columns",
            "Property",
            "Directory",
            "Feature",
            "Component",
            "FeatureComponents",
            "File",
            "Media",
            "InstallExecuteSequence",
        ] {
            assert!(
                decoded.contains_key(&(required_table.to_owned(), true)),
                "missing table {required_table}"
            );
        }

        // Verify string pool contains our metadata and file names
        let strings = parse_string_pool(
            decoded[&("_StringPool".to_owned(), true)],
            decoded[&("_StringData".to_owned(), true)],
        );
        assert!(strings.contains(&"hello-tool".to_owned()));
        assert!(strings.contains(&"1.2.3".to_owned()));
        assert!(strings.contains(&"Acme Corp".to_owned()));
        assert!(strings.contains(&"ProgramFiles64Folder".to_owned()));
        assert!(strings.contains(&"#files.cab".to_owned()));
        assert!(
            strings
                .iter()
                .any(|s| s.ends_with("|long-config-name.toml"))
        );

        // Verify embedded CAB stream extracts our exact files
        let cab_bytes = decoded[&("files.cab".to_owned(), false)];
        let cab_files = parse_cab(cab_bytes);
        assert_eq!(cab_files.len(), 2);
        assert_eq!(cab_files["FILE_1"], big_payload);
        assert_eq!(cab_files["FILE_2"], b"enabled = true\n");
    }

    #[test]
    fn from_path_and_validation() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("app.exe");
        fs::write(&src, b"MZ-test").unwrap();

        let mut builder = Builder::new("app", Architecture::Arm64);
        builder
            .version("0.1.0")
            .manufacturer("Test Org")
            .upgrade_code("{11111111-2222-3333-4444-555555555555}");
        builder
            .insert_file(RelativePath::new("bin/app.exe"))
            .from_path(&src)
            .unwrap();
        builder
            .insert_file(RelativePath::new("share/app/nested/readme.txt"))
            .contents(b"nested file\n".to_vec());

        let mut out = Vec::new();
        builder.write_to(&mut out).unwrap();
        let (_, streams) = parse_cfb(&out);
        let cab_key = streamname::encode("files.cab", false);
        let cab_files = parse_cab(&streams[&cab_key]);
        assert_eq!(cab_files.len(), 2);
        assert_eq!(cab_files["FILE_1"], b"MZ-test");
        assert_eq!(cab_files["FILE_2"], b"nested file\n");

        let strings = parse_string_pool(
            &streams[&streamname::encode("_StringPool", true)],
            &streams[&streamname::encode("_StringData", true)],
        );
        assert!(strings.contains(&"{11111111-2222-3333-4444-555555555555}".to_owned()));
        assert!(strings.contains(&"Test Org".to_owned()));
        assert!(strings.contains(&"ProgramFiles64Folder".to_owned()));
        assert!(strings.contains(&"nested".to_owned()));

        let bad = Builder::new("", Architecture::X64);
        assert!(matches!(
            bad.write_to(Vec::new()),
            Err(Error::InvalidMetadata { field: "name", .. })
        ));

        let mut dup = Builder::new("dup", Architecture::X64);
        dup.insert_file(RelativePath::new("bin/a.exe"))
            .contents(b"1".to_vec());
        dup.insert_file(RelativePath::new("bin/a.exe"))
            .contents(b"2".to_vec());
        assert!(matches!(
            dup.write_to(Vec::new()),
            Err(Error::InvalidDestinationPath { .. })
        ));
    }
}
