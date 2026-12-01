use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Cursor, Write};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use flate2::Compression as GzCompression;
use flate2::write::GzEncoder;
use relative_path::{RelativePath, RelativePathBuf};
use sha2::{Digest as _, Sha256};

use crate::constants::*;
use crate::cpio;
use crate::error::Error;
use crate::header::{Header, IndexData, IndexEntry, Lead, encode_hex};
use crate::types::{
    DEFAULT_FILE_MODE, Dependency, arch_to_isa, is_regular_mode, normalize_path,
    reject_control_chars, validate_name, validate_version,
};

/// Supported payload compression formats.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum Compression {
    /// Uncompressed CPIO payload.
    None,
    /// Gzip-compressed CPIO payload (level 9).
    #[default]
    Gzip,
}

enum ContentSource {
    Path(PathBuf),
    Raw(Vec<u8>),
}

impl ContentSource {
    fn size(&self) -> io::Result<u64> {
        match self {
            Self::Path(path) => fs::metadata(path).map(|m| m.len()),
            Self::Raw(bytes) => Ok(bytes.len() as u64),
        }
    }

    fn open(&self) -> io::Result<Box<dyn BufRead + '_>> {
        match self {
            Self::Path(path) => Ok(Box::new(BufReader::new(File::open(path)?))),
            Self::Raw(bytes) => Ok(Box::new(Cursor::new(bytes.as_slice()))),
        }
    }
}

/// Builder for a single file entry in an RPM archive.
pub struct FileBuilder {
    path: RelativePathBuf,
    source: ContentSource,
    mode: u16,
    use_default_permissions: bool,
    mtime: Option<u32>,
}

impl FileBuilder {
    fn new<P>(path: P) -> Self
    where
        P: AsRef<RelativePath>,
    {
        Self {
            path: path.as_ref().to_owned(),
            source: ContentSource::Raw(Vec::new()),
            mode: DEFAULT_FILE_MODE,
            use_default_permissions: true,
            mtime: None,
        }
    }

    /// Set the contents of the file from an in-memory buffer.
    pub fn contents(&mut self, contents: Vec<u8>) -> &mut Self {
        self.source = ContentSource::Raw(contents);
        self
    }

    /// Read the file contents (and default mtime/permissions) from a path on disk.
    pub fn from_path(&mut self, path: impl AsRef<Path>) -> Result<&mut Self, Error> {
        let path = path.as_ref();
        let metadata = fs::metadata(path)?;

        #[cfg(unix)]
        if self.use_default_permissions {
            use std::os::unix::fs::PermissionsExt as _;
            self.mode = metadata.permissions().mode() as u16;
            self.use_default_permissions = false;
        }

        if self.mtime.is_none() {
            self.mtime = Some(system_time_to_u32(metadata.modified()?)?);
        }

        self.source = ContentSource::Path(path.to_path_buf());
        Ok(self)
    }

    /// Set the mode of the file (type + permission bits).
    pub fn mode(&mut self, mode: u32) -> &mut Self {
        self.mode = mode as u16;
        self.use_default_permissions = false;
        self
    }

    /// Set the modification time of the file.
    pub fn mtime(&mut self, time: SystemTime) -> Result<&mut Self, Error> {
        self.mtime = Some(system_time_to_u32(time)?);
        Ok(self)
    }
}

/// Builder for a package `Requires` dependency.
pub struct DependsBuilder {
    name: String,
    flags: DependencyFlags,
    version: String,
}

impl DependsBuilder {
    fn new(name: String) -> Self {
        Self {
            name,
            flags: DependencyFlags::ANY,
            version: String::new(),
        }
    }

    /// Require `name = version`.
    pub fn eq<V>(&mut self, version: V) -> &mut Self
    where
        V: fmt::Display,
    {
        self.flags = DependencyFlags::EQUAL;
        self.version = version.to_string();
        self
    }

    /// Require `name < version`.
    pub fn lt<V>(&mut self, version: V) -> &mut Self
    where
        V: fmt::Display,
    {
        self.flags = DependencyFlags::LESS;
        self.version = version.to_string();
        self
    }

    /// Require `name <= version`.
    pub fn le<V>(&mut self, version: V) -> &mut Self
    where
        V: fmt::Display,
    {
        self.flags = DependencyFlags::LE;
        self.version = version.to_string();
        self
    }

    /// Require `name > version`.
    pub fn gt<V>(&mut self, version: V) -> &mut Self
    where
        V: fmt::Display,
    {
        self.flags = DependencyFlags::GREATER;
        self.version = version.to_string();
        self
    }

    /// Require `name >= version`.
    pub fn ge<V>(&mut self, version: V) -> &mut Self
    where
        V: fmt::Display,
    {
        self.flags = DependencyFlags::GE;
        self.version = version.to_string();
        self
    }

    fn into_dependency(self) -> Dependency {
        Dependency {
            name: self.name,
            flags: self.flags,
            version: self.version,
        }
    }
}

struct ResolvedFile {
    source: ContentSource,
    mode: u16,
    modified_at: u32,
    base_name: String,
    dir: String,
}

enum Compressor {
    None(Vec<u8>),
    Gzip(Box<GzEncoder<Vec<u8>>>),
}

impl Compressor {
    fn new(kind: Compression) -> Self {
        match kind {
            Compression::None => Self::None(Vec::new()),
            Compression::Gzip => {
                Self::Gzip(Box::new(GzEncoder::new(Vec::new(), GzCompression::best())))
            }
        }
    }

    fn finish(self) -> io::Result<Vec<u8>> {
        match self {
            Self::None(buf) => Ok(buf),
            Self::Gzip(enc) => enc.finish(),
        }
    }
}

impl Write for Compressor {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::None(v) => v.write(buf),
            Self::Gzip(enc) => enc.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::None(v) => v.flush(),
            Self::Gzip(enc) => enc.flush(),
        }
    }
}

struct Sha256Writer<W> {
    inner: W,
    hasher: Sha256,
}

impl<W> Sha256Writer<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
        }
    }

    fn into_hex(self) -> String {
        encode_hex(&self.hasher.finalize())
    }
}

impl<W: Write> Write for Sha256Writer<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.hasher.update(buf);
        self.inner.write_all(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn system_time_to_u32(time: SystemTime) -> Result<u32, Error> {
    let secs = time
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(|_| Error::TimestampOutOfRange)?
        .as_secs();
    u32::try_from(secs).map_err(|_| Error::TimestampOutOfRange)
}

fn now_u32() -> u32 {
    system_time_to_u32(SystemTime::now()).unwrap_or(0)
}

/// Builder of a binary RPM v4 archive.
pub struct Builder {
    name: String,
    arch: String,
    version: String,
    release: String,
    license: String,
    description: String,
    compression: Compression,
    source_date: Option<u32>,
    reserved_space: Option<u32>,
    files: Vec<FileBuilder>,
    depends: Vec<DependsBuilder>,
}

impl Builder {
    /// Construct a new RPM archive builder.
    pub fn new<N, A>(name: N, arch: A) -> Self
    where
        N: fmt::Display,
        A: fmt::Display,
    {
        Self {
            name: name.to_string(),
            arch: arch.to_string(),
            version: "0.0.0".to_owned(),
            release: "1".to_owned(),
            license: String::new(),
            description: String::new(),
            compression: Compression::Gzip,
            source_date: None,
            reserved_space: Some(DEFAULT_RESERVED_SPACE),
            files: Vec::new(),
            depends: Vec::new(),
        }
    }

    /// Set the version of the package.
    pub fn version<V>(&mut self, version: V) -> &mut Self
    where
        V: fmt::Display,
    {
        self.version = version.to_string();
        self
    }

    /// Set the release string of the package (defaults to `"1"`).
    pub fn release<R>(&mut self, release: R) -> &mut Self
    where
        R: fmt::Display,
    {
        self.release = release.to_string();
        self
    }

    /// Set the license of the package.
    pub fn license<L>(&mut self, license: L) -> &mut Self
    where
        L: fmt::Display,
    {
        self.license = license.to_string();
        self
    }

    /// Set the description (and summary) of the package.
    pub fn description<D>(&mut self, description: D) -> &mut Self
    where
        D: fmt::Display,
    {
        self.description = description.to_string();
        self
    }

    /// Set the payload compression format (defaults to [`Compression::Gzip`]).
    pub fn compression(&mut self, compression: Compression) -> &mut Self {
        self.compression = compression;
        self
    }

    /// Set a fixed UNIX timestamp (seconds) for deterministic builds.
    pub fn source_date(&mut self, timestamp: u32) -> &mut Self {
        self.source_date = Some(timestamp);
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

    /// Insert a `Requires` dependency and return its associated builder.
    pub fn insert_depends<N>(&mut self, name: N) -> &mut DependsBuilder
    where
        N: fmt::Display,
    {
        self.depends.push(DependsBuilder::new(name.to_string()));
        self.depends.last_mut().unwrap()
    }

    /// Build and write the RPM archive to the given writer.
    pub fn write_to<O>(self, mut out: O) -> Result<(), Error>
    where
        O: Write,
    {
        validate_name(&self.name)?;
        validate_version("version", &self.version)?;
        validate_version("release", &self.release)?;
        reject_control_chars("license", &self.license)?;
        reject_control_chars("arch", &self.arch)?;
        reject_control_chars("description", &self.description)?;

        let mut requires: Vec<Dependency> = self
            .depends
            .into_iter()
            .map(DependsBuilder::into_dependency)
            .collect();
        for dep in &requires {
            reject_control_chars("dependency name", &dep.name)?;
            reject_control_chars("dependency version", &dep.version)?;
        }

        let default_mtime = self.source_date.unwrap_or_else(now_u32);
        let mut files: BTreeMap<String, ResolvedFile> = BTreeMap::new();
        let mut directories: BTreeSet<String> = BTreeSet::new();

        for file in self.files {
            if !is_regular_mode(file.mode) {
                return Err(Error::InvalidFileMode { mode: file.mode });
            }

            let raw = file.path.as_str();
            let dest = if raw.starts_with('/') || raw.starts_with("./") {
                raw.to_owned()
            } else {
                format!("/{raw}")
            };

            if dest == "/" || dest == "./" {
                return Err(Error::InvalidDestinationPath {
                    path: dest,
                    reason: "cannot package the root directory itself",
                });
            }
            if Path::new(&dest)
                .components()
                .any(|c| matches!(c, Component::ParentDir))
            {
                return Err(Error::InvalidDestinationPath {
                    path: dest,
                    reason: "path contains a `..` component",
                });
            }

            let normalized = normalize_path(&dest);
            reject_control_chars("file path", &normalized)?;

            let pb = PathBuf::from(&normalized);
            let parent = pb.parent().ok_or_else(|| Error::InvalidDestinationPath {
                path: normalized.clone(),
                reason: "no parent directory found",
            })?;

            let root_child = matches!(parent.to_str(), Some("/" | "."));
            let (cpio_path, dir) = if normalized.starts_with('.') {
                let dir = if root_child {
                    "/".to_owned()
                } else {
                    format!("/{}/", parent.strip_prefix(".").unwrap().to_string_lossy())
                };
                (normalized.clone(), dir)
            } else {
                let dir = if root_child {
                    "/".to_owned()
                } else {
                    format!("{}/", parent.to_string_lossy())
                };
                (format!(".{normalized}"), dir)
            };

            if files.contains_key(&cpio_path) {
                return Err(Error::InvalidDestinationPath {
                    path: normalized,
                    reason: "duplicate file entry",
                });
            }

            let base_name = pb
                .file_name()
                .ok_or(Error::InvalidDestinationPath {
                    path: normalized,
                    reason: "missing file name",
                })?
                .to_string_lossy()
                .into_owned();

            directories.insert(dir.clone());
            files.insert(
                cpio_path,
                ResolvedFile {
                    source: file.source,
                    mode: file.mode,
                    modified_at: file.mtime.unwrap_or(default_mtime),
                    base_name,
                    dir,
                },
            );
        }

        let lead = Lead::new(&self.name);
        let mut compressor = Compressor::new(self.compression);
        let mut archive = Sha256Writer::new(&mut compressor);

        let files_len = files.len();
        let mut file_sizes = Vec::with_capacity(files_len);
        let mut file_modes = Vec::with_capacity(files_len);
        let mut file_rdevs = Vec::with_capacity(files_len);
        let mut file_mtimes = Vec::with_capacity(files_len);
        let mut file_hashes = Vec::with_capacity(files_len);
        let mut file_linktos = Vec::with_capacity(files_len);
        let mut file_flags = Vec::with_capacity(files_len);
        let mut file_usernames = Vec::with_capacity(files_len);
        let mut file_groupnames = Vec::with_capacity(files_len);
        let mut file_devices = Vec::with_capacity(files_len);
        let mut file_inodes = Vec::with_capacity(files_len);
        let mut file_langs = Vec::with_capacity(files_len);
        let mut file_verify_flags = Vec::with_capacity(files_len);
        let mut dir_indexes = Vec::with_capacity(files_len);
        let mut base_names = Vec::with_capacity(files_len);

        let mut combined_file_sizes: u64 = 0;
        for entry in files.values() {
            combined_file_sizes = combined_file_sizes.saturating_add(entry.source.size()?);
        }
        let uses_large_files = combined_file_sizes > u64::from(u32::MAX);

        for (idx, (cpio_path, entry)) in files.iter().enumerate() {
            let file_size = entry.source.size()?;
            let ino = (idx + 1) as u32;
            let mtime = match self.source_date {
                Some(d) if d < entry.modified_at => d,
                _ => entry.modified_at,
            };

            let dir_idx = directories
                .iter()
                .position(|d| d == &entry.dir)
                .expect("directory was inserted with file entry") as u32;

            file_sizes.push(file_size);
            file_modes.push(entry.mode);
            file_rdevs.push(0u16);
            file_mtimes.push(mtime);
            file_linktos.push(String::new());
            file_flags.push(0u32);
            file_usernames.push("root".to_owned());
            file_groupnames.push("root".to_owned());
            file_devices.push(1u32);
            file_inodes.push(ino);
            file_langs.push(String::new());
            file_verify_flags.push(FILE_VERIFY_ALL_FLAGS);
            dir_indexes.push(dir_idx);
            base_names.push(entry.base_name.clone());

            let mut file_hasher = Sha256Writer::new(io::sink());
            io::copy(&mut entry.source.open()?, &mut file_hasher)?;
            file_hashes.push(file_hasher.into_hex());

            let mut writer = if !uses_large_files {
                cpio::EntryBuilder::new(cpio_path)
                    .mode(u32::from(entry.mode))
                    .ino(ino)
                    .mtime(mtime)
                    .write_cpio(&mut archive, file_size as u32)
            } else {
                cpio::write_stripped_cpio(&mut archive, idx as u32, file_size)
            };
            if file_size > 0 {
                io::copy(&mut entry.source.open()?, &mut writer)?;
            }
            writer.finish()?;
        }

        cpio::write_trailer(&mut archive)?;

        let raw_archive_sha256 = archive.into_hex();
        let payload = compressor.finish()?;
        let payload_sha256 = encode_hex(&Sha256::digest(&payload));

        let evr = format!("{}-{}", self.version, self.release);
        let mut provides = vec![Dependency::eq(self.name.clone(), &evr)];
        if let Some(isa) = arch_to_isa(&self.arch) {
            provides.push(Dependency::eq(format!("{}({isa})", self.name), &evr));
        }
        sort_deps(&mut provides);

        requires.push(Dependency::rpmlib("CompressedFileNames", "3.0.4-1"));
        requires.push(Dependency::rpmlib("FileDigests", "4.6.0-1"));
        requires.push(Dependency::rpmlib("PayloadFilesHavePrefix", "4.0-1"));
        if uses_large_files && !files.is_empty() {
            requires.push(Dependency::rpmlib("LargeFiles", "4.12.0-1"));
        }
        sort_deps(&mut requires);

        let now = now_u32();
        let build_time = match self.source_date {
            Some(t) if t < now => t,
            _ => now,
        };

        let mut records = vec![
            IndexEntry::new(RPMTAG_SOURCERPM, IndexData::StringTag("(none)".to_owned())),
            IndexEntry::new(
                RPMTAG_HEADERI18NTABLE,
                IndexData::StringArray(vec!["C".to_owned()]),
            ),
            IndexEntry::new(RPMTAG_NAME, IndexData::StringTag(self.name)),
            IndexEntry::new(
                RPMTAG_RPMVERSION,
                IndexData::StringTag(format!("kick-rpm {}", env!("CARGO_PKG_VERSION"))),
            ),
            IndexEntry::new(RPMTAG_VERSION, IndexData::StringTag(self.version)),
            IndexEntry::new(RPMTAG_RELEASE, IndexData::StringTag(self.release)),
            IndexEntry::new(
                RPMTAG_DESCRIPTION,
                IndexData::I18NString(vec![self.description.clone()]),
            ),
            IndexEntry::new(
                RPMTAG_SUMMARY,
                IndexData::I18NString(vec![self.description]),
            ),
            if uses_large_files {
                IndexEntry::new(RPMTAG_LONGSIZE, IndexData::Int64(vec![combined_file_sizes]))
            } else {
                IndexEntry::new(
                    RPMTAG_SIZE,
                    IndexData::Int32(vec![combined_file_sizes as u32]),
                )
            },
            IndexEntry::new(RPMTAG_LICENSE, IndexData::StringTag(self.license)),
            IndexEntry::new(RPMTAG_OS, IndexData::StringTag("linux".to_owned())),
            IndexEntry::new(
                RPMTAG_GROUP,
                IndexData::I18NString(vec!["Unspecified".to_owned()]),
            ),
            IndexEntry::new(RPMTAG_ARCH, IndexData::StringTag(self.arch)),
            IndexEntry::new(RPMTAG_ENCODING, IndexData::StringTag("utf-8".to_owned())),
            IndexEntry::new(
                RPMTAG_PAYLOADFORMAT,
                IndexData::StringTag("cpio".to_owned()),
            ),
            IndexEntry::new(RPMTAG_BUILDTIME, IndexData::Int32(vec![build_time])),
        ];

        if !files.is_empty() {
            let size_entry = if uses_large_files {
                IndexEntry::new(RPMTAG_LONGFILESIZES, IndexData::Int64(file_sizes))
            } else {
                IndexEntry::new(
                    RPMTAG_FILESIZES,
                    IndexData::Int32(file_sizes.into_iter().map(|s| s as u32).collect()),
                )
            };
            records.extend([
                size_entry,
                IndexEntry::new(RPMTAG_FILEMODES, IndexData::Int16(file_modes)),
                IndexEntry::new(RPMTAG_FILERDEVS, IndexData::Int16(file_rdevs)),
                IndexEntry::new(RPMTAG_FILEMTIMES, IndexData::Int32(file_mtimes)),
                IndexEntry::new(RPMTAG_FILEDIGESTS, IndexData::StringArray(file_hashes)),
                IndexEntry::new(RPMTAG_FILELINKTOS, IndexData::StringArray(file_linktos)),
                IndexEntry::new(RPMTAG_FILEFLAGS, IndexData::Int32(file_flags)),
                IndexEntry::new(RPMTAG_FILEUSERNAME, IndexData::StringArray(file_usernames)),
                IndexEntry::new(
                    RPMTAG_FILEGROUPNAME,
                    IndexData::StringArray(file_groupnames),
                ),
                IndexEntry::new(RPMTAG_FILEDEVICES, IndexData::Int32(file_devices)),
                IndexEntry::new(RPMTAG_FILEINODES, IndexData::Int32(file_inodes)),
                IndexEntry::new(RPMTAG_DIRINDEXES, IndexData::Int32(dir_indexes)),
                IndexEntry::new(RPMTAG_FILELANGS, IndexData::StringArray(file_langs)),
                IndexEntry::new(RPMTAG_FILEVERIFYFLAGS, IndexData::Int32(file_verify_flags)),
                IndexEntry::new(RPMTAG_BASENAMES, IndexData::StringArray(base_names)),
                IndexEntry::new(
                    RPMTAG_DIRNAMES,
                    IndexData::StringArray(directories.into_iter().collect()),
                ),
            ]);
        }

        records.push(IndexEntry::new(
            RPMTAG_FILEDIGESTALGO,
            IndexData::Int32(vec![DIGEST_ALGO_SHA256]),
        ));

        let (provide_names, provide_versions, provide_flags) = split_deps(provides);
        records.extend([
            IndexEntry::new(RPMTAG_PROVIDENAME, IndexData::StringArray(provide_names)),
            IndexEntry::new(
                RPMTAG_PROVIDEVERSION,
                IndexData::StringArray(provide_versions),
            ),
            IndexEntry::new(RPMTAG_PROVIDEFLAGS, IndexData::Int32(provide_flags)),
        ]);

        let (require_names, require_versions, require_flags) = split_deps(requires);
        records.extend([
            IndexEntry::new(RPMTAG_REQUIRENAME, IndexData::StringArray(require_names)),
            IndexEntry::new(
                RPMTAG_REQUIREVERSION,
                IndexData::StringArray(require_versions),
            ),
            IndexEntry::new(RPMTAG_REQUIREFLAGS, IndexData::Int32(require_flags)),
        ]);

        records.extend([
            IndexEntry::new(
                RPMTAG_PAYLOADSHA256,
                IndexData::StringArray(vec![payload_sha256]),
            ),
            IndexEntry::new(
                RPMTAG_PAYLOADSHA256ALT,
                IndexData::StringArray(vec![raw_archive_sha256]),
            ),
            IndexEntry::new(
                RPMTAG_PAYLOADSHA256ALGO,
                IndexData::Int32(vec![DIGEST_ALGO_SHA256]),
            ),
        ]);

        match self.compression {
            Compression::None => {
                records.push(IndexEntry::new(
                    RPMTAG_PAYLOADFLAGS,
                    IndexData::StringTag(String::new()),
                ));
            }
            Compression::Gzip => {
                records.push(IndexEntry::new(
                    RPMTAG_PAYLOADCOMPRESSOR,
                    IndexData::StringTag("gzip".to_owned()),
                ));
                records.push(IndexEntry::new(
                    RPMTAG_PAYLOADFLAGS,
                    IndexData::StringTag("9".to_owned()),
                ));
            }
        }

        let header = Header::from_entries(records, RPMTAG_HEADERIMMUTABLE);

        let mut header_bytes = Vec::new();
        header.write(&mut header_bytes)?;

        let signature =
            Header::build_v4_signature(&header_bytes, payload.len(), self.reserved_space);

        lead.write(&mut out)?;
        signature.write_signature(&mut out)?;
        out.write_all(&header_bytes)?;
        out.write_all(&payload)?;
        Ok(())
    }
}

fn sort_deps(deps: &mut [Dependency]) {
    deps.sort_by(|a, b| {
        a.name
            .cmp(&b.name)
            .then_with(|| a.version.cmp(&b.version))
            .then_with(|| a.flags.bits().cmp(&b.flags.bits()))
    });
}

fn split_deps(deps: Vec<Dependency>) -> (Vec<String>, Vec<String>, Vec<u32>) {
    let mut names = Vec::with_capacity(deps.len());
    let mut versions = Vec::with_capacity(deps.len());
    let mut flags = Vec::with_capacity(deps.len());
    for dep in deps {
        names.push(dep.name);
        versions.push(dep.version);
        flags.push(dep.flags.bits());
    }
    (names, versions, flags)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::Read as _;
    use std::process::Command;

    use flate2::read::GzDecoder;
    use relative_path::RelativePath;
    use sha1::Sha1;
    use sha2::Sha256;

    use super::*;

    struct ParsedHeader {
        entries: BTreeMap<u32, (u32, i32, u32)>,
        store: Vec<u8>,
        raw: Vec<u8>,
    }

    impl ParsedHeader {
        fn parse(bytes: &[u8]) -> (Self, &[u8]) {
            assert_eq!(&bytes[0..3], &HEADER_MAGIC);
            assert_eq!(bytes[3], 1);
            let num_entries = u32::from_be_bytes(bytes[8..12].try_into().unwrap());
            let data_size = u32::from_be_bytes(bytes[12..16].try_into().unwrap()) as usize;

            let mut entries = BTreeMap::new();
            let mut pos = 16;
            for _ in 0..num_entries {
                let tag = u32::from_be_bytes(bytes[pos..pos + 4].try_into().unwrap());
                let ty = u32::from_be_bytes(bytes[pos + 4..pos + 8].try_into().unwrap());
                let offset = i32::from_be_bytes(bytes[pos + 8..pos + 12].try_into().unwrap());
                let count = u32::from_be_bytes(bytes[pos + 12..pos + 16].try_into().unwrap());
                entries.insert(tag, (ty, offset, count));
                pos += 16;
            }

            let store = bytes[pos..pos + data_size].to_vec();
            let total = pos + data_size;
            let raw = bytes[..total].to_vec();
            (
                Self {
                    entries,
                    store,
                    raw,
                },
                &bytes[total..],
            )
        }

        fn string(&self, tag: u32) -> &str {
            let &(ty, offset, _) = self.entries.get(&tag).expect("missing tag");
            assert!(ty == 6 || ty == 8 || ty == 9);
            let start = offset as usize;
            let nul = self.store[start..].iter().position(|&b| b == 0).unwrap();
            std::str::from_utf8(&self.store[start..start + nul]).unwrap()
        }

        fn string_array(&self, tag: u32) -> Vec<&str> {
            let &(ty, offset, count) = self.entries.get(&tag).expect("missing tag");
            assert!(ty == 8 || ty == 9);
            let mut pos = offset as usize;
            let mut out = Vec::with_capacity(count as usize);
            for _ in 0..count {
                let nul = self.store[pos..].iter().position(|&b| b == 0).unwrap();
                out.push(std::str::from_utf8(&self.store[pos..pos + nul]).unwrap());
                pos += nul + 1;
            }
            out
        }

        fn u16_array(&self, tag: u32) -> Vec<u16> {
            let &(ty, offset, count) = self.entries.get(&tag).expect("missing tag");
            assert_eq!(ty, 3);
            let start = offset as usize;
            (0..count as usize)
                .map(|i| {
                    u16::from_be_bytes(
                        self.store[start + i * 2..start + i * 2 + 2]
                            .try_into()
                            .unwrap(),
                    )
                })
                .collect()
        }

        fn u32_array(&self, tag: u32) -> Vec<u32> {
            let &(ty, offset, count) = self.entries.get(&tag).expect("missing tag");
            assert_eq!(ty, 4);
            let start = offset as usize;
            (0..count as usize)
                .map(|i| {
                    u32::from_be_bytes(
                        self.store[start + i * 4..start + i * 4 + 4]
                            .try_into()
                            .unwrap(),
                    )
                })
                .collect()
        }
    }

    fn parse_cpio_entries(mut data: &[u8]) -> Vec<(String, u32, Vec<u8>)> {
        let mut out = Vec::new();
        loop {
            assert_eq!(&data[..6], b"070701");
            let mode =
                u32::from_str_radix(std::str::from_utf8(&data[14..22]).unwrap(), 16).unwrap();
            let file_size = u32::from_str_radix(std::str::from_utf8(&data[54..62]).unwrap(), 16)
                .unwrap() as usize;
            let name_size = u32::from_str_radix(std::str::from_utf8(&data[94..102]).unwrap(), 16)
                .unwrap() as usize;
            let name = std::str::from_utf8(&data[110..110 + name_size - 1])
                .unwrap()
                .to_owned();
            let header_end = (110 + name_size).next_multiple_of(4);
            let body = data[header_end..header_end + file_size].to_vec();
            let entry_end = (header_end + file_size).next_multiple_of(4);
            data = &data[entry_end..];
            if name == "TRAILER!!!" {
                break;
            }
            out.push((name, mode, body));
        }
        out
    }

    #[test]
    fn builds_valid_rpm_v4_with_files_and_dependencies() {
        let mut builder = Builder::new("hello-tool", "x86_64");
        builder
            .version("1.2.3")
            .license("MIT OR Apache-2.0")
            .description("A greeting tool")
            .compression(Compression::Gzip)
            .source_date(1_700_000_000);

        builder
            .insert_file(RelativePath::new("usr/bin/hello"))
            .contents(b"#!/bin/sh\necho hello\n".to_vec())
            .mode(0o100755);
        builder
            .insert_file(RelativePath::new("etc/hello/config.toml"))
            .contents(b"key=value\n".to_vec())
            .mode(0o100644);

        builder.insert_depends("libc.so.6()(64bit)");
        builder.insert_depends("exact-pkg").eq("1.0");
        builder.insert_depends("gt-pkg").gt("2.0");
        builder.insert_depends("ge-pkg").ge("2.1");
        builder.insert_depends("lt-pkg").lt("3.0");
        builder.insert_depends("le-pkg").le("3.1");

        let mut bytes = Vec::new();
        builder.write_to(&mut bytes).unwrap();

        // Lead (96 bytes)
        assert_eq!(&bytes[0..4], &RPM_MAGIC);
        assert_eq!(bytes[4], 3);
        assert_eq!(bytes[5], 0);
        assert_eq!(&bytes[10..20], b"hello-tool");

        // Signature header (8-byte aligned)
        let (sig, rest) = ParsedHeader::parse(&bytes[96..]);
        let pad = (8 - (sig.store.len() % 8)) % 8;
        let (hdr, payload) = ParsedHeader::parse(&rest[pad..]);

        // Verify signature header digests and size
        assert_eq!(
            sig.string(RPMSIGTAG_SHA1),
            encode_hex(&Sha1::digest(&hdr.raw))
        );
        assert_eq!(
            sig.string(RPMSIGTAG_SHA256),
            encode_hex(&Sha256::digest(&hdr.raw))
        );
        assert_eq!(
            sig.u32_array(RPMSIGTAG_SIZE),
            vec![(hdr.raw.len() + payload.len()) as u32]
        );

        // Verify main header metadata
        assert_eq!(hdr.string(RPMTAG_NAME), "hello-tool");
        assert_eq!(hdr.string(RPMTAG_VERSION), "1.2.3");
        assert_eq!(hdr.string(RPMTAG_RELEASE), "1");
        assert_eq!(hdr.string(RPMTAG_LICENSE), "MIT OR Apache-2.0");
        assert_eq!(hdr.string(RPMTAG_ARCH), "x86_64");
        assert_eq!(hdr.string(RPMTAG_SUMMARY), "A greeting tool");
        assert_eq!(hdr.string(RPMTAG_PAYLOADFORMAT), "cpio");
        assert_eq!(hdr.string(RPMTAG_PAYLOADCOMPRESSOR), "gzip");
        assert_eq!(hdr.string(RPMTAG_PAYLOADFLAGS), "9");
        assert_eq!(hdr.u32_array(RPMTAG_BUILDTIME), vec![1_700_000_000]);

        // Verify files in sorted order
        assert_eq!(
            hdr.string_array(RPMTAG_DIRNAMES),
            vec!["/etc/hello/", "/usr/bin/"]
        );
        assert_eq!(
            hdr.string_array(RPMTAG_BASENAMES),
            vec!["config.toml", "hello"]
        );
        assert_eq!(hdr.u32_array(RPMTAG_DIRINDEXES), vec![0, 1]);
        assert_eq!(hdr.u16_array(RPMTAG_FILEMODES), vec![0o100644, 0o100755]);
        assert_eq!(hdr.u32_array(RPMTAG_FILESIZES), vec![10, 21]);
        assert_eq!(
            hdr.string_array(RPMTAG_FILEDIGESTS),
            vec![
                encode_hex(&Sha256::digest(b"key=value\n")),
                encode_hex(&Sha256::digest(b"#!/bin/sh\necho hello\n")),
            ]
        );

        // Verify provides include package and ISA
        let provides = hdr.string_array(RPMTAG_PROVIDENAME);
        assert!(provides.contains(&"hello-tool"));
        assert!(provides.contains(&"hello-tool(x86-64)"));

        // Verify requires include all 6 constraints + rpmlib features
        let req_names = hdr.string_array(RPMTAG_REQUIRENAME);
        let req_versions = hdr.string_array(RPMTAG_REQUIREVERSION);
        let req_flags = hdr.u32_array(RPMTAG_REQUIREFLAGS);
        let reqs: BTreeMap<&str, (&str, u32)> = req_names
            .into_iter()
            .zip(req_versions)
            .zip(req_flags)
            .map(|((n, v), f)| (n, (v, f)))
            .collect();
        assert_eq!(
            reqs["libc.so.6()(64bit)"],
            ("", DependencyFlags::ANY.bits())
        );
        assert_eq!(reqs["exact-pkg"], ("1.0", DependencyFlags::EQUAL.bits()));
        assert_eq!(reqs["gt-pkg"], ("2.0", DependencyFlags::GREATER.bits()));
        assert_eq!(reqs["ge-pkg"], ("2.1", DependencyFlags::GE.bits()));
        assert_eq!(reqs["lt-pkg"], ("3.0", DependencyFlags::LESS.bits()));
        assert_eq!(reqs["le-pkg"], ("3.1", DependencyFlags::LE.bits()));
        assert!(reqs.contains_key("rpmlib(CompressedFileNames)"));
        assert!(reqs.contains_key("rpmlib(FileDigests)"));
        assert!(reqs.contains_key("rpmlib(PayloadFilesHavePrefix)"));

        // Verify payload digest and decompressed CPIO contents
        assert_eq!(
            hdr.string(RPMTAG_PAYLOADSHA256),
            encode_hex(&Sha256::digest(payload))
        );
        let mut cpio_bytes = Vec::new();
        GzDecoder::new(payload)
            .read_to_end(&mut cpio_bytes)
            .unwrap();
        assert_eq!(
            hdr.string(RPMTAG_PAYLOADSHA256ALT),
            encode_hex(&Sha256::digest(&cpio_bytes))
        );

        let entries = parse_cpio_entries(&cpio_bytes);
        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries[0],
            (
                "./etc/hello/config.toml".to_owned(),
                0o100644,
                b"key=value\n".to_vec()
            )
        );
        assert_eq!(
            entries[1],
            (
                "./usr/bin/hello".to_owned(),
                0o100755,
                b"#!/bin/sh\necho hello\n".to_vec()
            )
        );

        if Command::new("rpm")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            let tmp = tempfile::NamedTempFile::new().unwrap();
            fs::write(tmp.path(), &bytes).unwrap();

            let kv = Command::new("rpm")
                .args(["-Kv", "--nosignature"])
                .arg(tmp.path())
                .output()
                .unwrap();
            let kv_out = String::from_utf8_lossy(&kv.stdout);
            let kv_err = String::from_utf8_lossy(&kv.stderr);
            assert!(
                kv.status.success(),
                "rpm -Kv --nosignature failed:\nstdout: {kv_out}\nstderr: {kv_err}"
            );
            assert!(
                kv_out.contains("Header SHA256 digest: OK"),
                "kv_out={kv_out}"
            );
            assert!(
                kv_out.contains("Payload SHA256 digest: OK"),
                "kv_out={kv_out}"
            );

            let ql = Command::new("rpm")
                .args(["-qp", "--qf", "[%{FILEMODES:perms} %{FILENAMES}\n]"])
                .arg(tmp.path())
                .output()
                .unwrap();
            assert!(ql.status.success());
            assert_eq!(
                String::from_utf8_lossy(&ql.stdout),
                "-rw-r--r-- /etc/hello/config.toml\n-rwxr-xr-x /usr/bin/hello\n"
            );

            let qr = Command::new("rpm")
                .args(["-qRp"])
                .arg(tmp.path())
                .output()
                .unwrap();
            assert!(qr.status.success());
            let reqs_out = String::from_utf8_lossy(&qr.stdout);
            assert!(
                reqs_out.contains("exact-pkg = 1.0\n"),
                "reqs_out={reqs_out}"
            );
            assert!(reqs_out.contains("ge-pkg >= 2.1\n"), "reqs_out={reqs_out}");
            assert!(reqs_out.contains("gt-pkg > 2.0\n"), "reqs_out={reqs_out}");
            assert!(reqs_out.contains("le-pkg <= 3.1\n"), "reqs_out={reqs_out}");
            assert!(reqs_out.contains("lt-pkg < 3.0\n"), "reqs_out={reqs_out}");
            assert!(
                reqs_out.contains("libc.so.6()(64bit)\n"),
                "reqs_out={reqs_out}"
            );
        }
    }

    #[test]
    fn from_path_inherits_unix_permissions_and_supports_release() {
        let dir = tempfile::tempdir().unwrap();
        let exe_src = dir.path().join("tool");
        let cfg_src = dir.path().join("sample.conf");
        fs::write(&exe_src, b"#!/bin/sh\necho ok\n").unwrap();
        fs::write(&cfg_src, b"disk content").unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&exe_src, fs::Permissions::from_mode(0o755)).unwrap();
            fs::set_permissions(&cfg_src, fs::Permissions::from_mode(0o640)).unwrap();
        }

        let mut builder = Builder::new("disk-pkg", "noarch");
        builder
            .version("0.1.0")
            .release("2")
            .license("MIT")
            .description("from disk")
            .compression(Compression::None);
        builder
            .insert_file(RelativePath::new("usr/bin/tool"))
            .from_path(&exe_src)
            .unwrap();
        builder
            .insert_file(RelativePath::new("etc/sample.conf"))
            .from_path(&cfg_src)
            .unwrap();

        let mut bytes = Vec::new();
        builder.write_to(&mut bytes).unwrap();
        assert_eq!(&bytes[0..4], &RPM_MAGIC);

        let (sig, rest) = ParsedHeader::parse(&bytes[96..]);
        let pad = (8 - (sig.store.len() % 8)) % 8;
        let (hdr, _payload) = ParsedHeader::parse(&rest[pad..]);
        assert_eq!(hdr.string(RPMTAG_RELEASE), "2");

        #[cfg(unix)]
        assert_eq!(hdr.u16_array(RPMTAG_FILEMODES), vec![0o100640, 0o100755]);
    }

    #[test]
    fn validates_metadata_and_paths() {
        let mut bad_name = Builder::new("-bad", "x86_64");
        bad_name.version("1.0");
        assert!(matches!(
            bad_name.write_to(Vec::new()),
            Err(Error::InvalidMetadata { field: "name", .. })
        ));

        let mut bad_ver = Builder::new("good", "x86_64");
        bad_ver.version("1.0-beta");
        assert!(matches!(
            bad_ver.write_to(Vec::new()),
            Err(Error::InvalidMetadata {
                field: "version",
                ..
            })
        ));

        let mut bad_ctrl = Builder::new("good", "x86_64");
        bad_ctrl.version("1.0").license("MIT\x07");
        assert!(matches!(
            bad_ctrl.write_to(Vec::new()),
            Err(Error::InvalidControlChar {
                field: "license",
                ..
            })
        ));

        let mut bad_parent = Builder::new("good", "x86_64");
        bad_parent.version("1.0");
        bad_parent
            .insert_file(RelativePath::new("usr/../etc/a"))
            .contents(b"a".to_vec());
        assert!(matches!(
            bad_parent.write_to(Vec::new()),
            Err(Error::InvalidDestinationPath { .. })
        ));

        let mut dup = Builder::new("good", "x86_64");
        dup.version("1.0");
        dup.insert_file(RelativePath::new("usr//bin/a/"))
            .contents(b"a".to_vec());
        dup.insert_file(RelativePath::new("usr/bin/a"))
            .contents(b"b".to_vec());
        assert!(matches!(
            dup.write_to(Vec::new()),
            Err(Error::InvalidDestinationPath { .. })
        ));
    }
}
