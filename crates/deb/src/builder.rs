use std::collections::BTreeSet;
use std::fmt;
use std::io::{Cursor, Write};
use std::time::SystemTime;

use anyhow::{Context, Result, anyhow};
use relative_path::{RelativePath, RelativePathBuf};

use super::Architecture;

/// Default mode for regular files (`-rw-r--r--`).
const DEFAULT_FILE_MODE: u32 = 0o100644;

/// Default mode for directories (`drwxr-xr-x`).
const DEFAULT_DIR_MODE: u32 = 0o755;

/// Builder of a debian archive.
pub struct Builder {
    control: ControlBuilder,
    data: DataBuilder,
}

impl Builder {
    /// Construct a new debian archive builder.
    pub fn new<N>(name: N, architecture: Architecture) -> Self
    where
        N: fmt::Display,
    {
        Self {
            control: ControlBuilder::new(name.to_string(), architecture),
            data: DataBuilder::new(),
        }
    }

    /// Set the description of the package.
    pub fn description<D>(&mut self, description: D) -> &mut Self
    where
        D: fmt::Display,
    {
        self.control.description = Some(description.to_string());
        self
    }

    /// Set the version of the package.
    pub fn version<V>(&mut self, version: V) -> &mut Self
    where
        V: fmt::Display,
    {
        self.control.version = Some(version.to_string());
        self
    }

    /// Add a file and return its associated builder.
    pub fn insert_file<P>(&mut self, path: P) -> &mut FileBuilder
    where
        P: AsRef<RelativePath>,
    {
        self.data.files.push(FileBuilder::new(path));
        self.data.files.last_mut().unwrap()
    }

    /// Insert a dependency and return its associated builder.
    pub fn insert_depends<N>(&mut self, name: N) -> &mut DependsBuilder
    where
        N: fmt::Display,
    {
        self.control.depends.push(DependsBuilder::new(name));
        self.control.depends.last_mut().unwrap()
    }

    /// Write the debian archive to the given writer.
    pub fn write_to<O>(self, out: O) -> Result<()>
    where
        O: Write,
    {
        let contents = b"2.0\n";

        let header = ar::Header::new(b"debian-binary".to_vec(), contents.len() as u64);

        let mut builder = ar::Builder::new(out);
        builder
            .append(&header, Cursor::new(&contents))
            .context("Appending debian-binary")?;

        let control = self
            .control
            .build(&self.data.files)
            .context("Building control")?;
        let header = ar::Header::new(b"control.tar.xz".to_vec(), control.len() as u64);
        builder
            .append(&header, Cursor::new(&control))
            .context("Appending control")?;

        let data = self.data.build().context("Building data")?;
        let header = ar::Header::new(b"data.tar.xz".to_vec(), data.len() as u64);
        builder
            .append(&header, Cursor::new(&data))
            .context("Appending data")?;

        Ok(())
    }
}

struct ControlBuilder {
    name: String,
    architecture: Architecture,
    version: Option<String>,
    description: Option<String>,
    depends: Vec<DependsBuilder>,
}

impl ControlBuilder {
    fn new<N>(name: N, architecture: Architecture) -> Self
    where
        N: fmt::Display,
    {
        Self {
            name: name.to_string(),
            architecture,
            version: None,
            description: None,
            depends: Vec::new(),
        }
    }

    fn control(&self, files: &[FileBuilder]) -> Result<Vec<u8>> {
        let mut o = Vec::new();

        writeln!(o, "Package: {}", self.name)?;
        writeln!(o, "Architecture: {}", self.architecture)?;

        if let Some(version) = &self.version {
            writeln!(o, "Version: {version}")?;
        }

        if let Some(description) = &self.description {
            writeln!(o, "Description: {description}")?;
        } else {
            writeln!(o, "Description: ")?;
        }

        let installed_size = files.iter().map(|f| f.contents.len()).sum::<usize>();
        writeln!(o, "Installed-Size: {installed_size}")?;

        match &self.depends[..] {
            [] => {}
            [depend] => writeln!(o, "Depends: {depend}")?,
            depends => {
                writeln!(o, "Depends:")?;

                let mut it = depends.iter().peekable();

                while let Some(depend) = it.next() {
                    write!(o, " {depend}")?;

                    if it.peek().is_some() {
                        writeln!(o, ",")?;
                    } else {
                        writeln!(o)?;
                    }
                }
            }
        }

        Ok(o)
    }

    fn md5sums(&self, files: &[FileBuilder]) -> Result<Vec<u8>> {
        let mut o = Vec::new();

        for file in files {
            let checksum = md5::compute(&file.contents);
            writeln!(o, "{checksum:x} {}", file.path)?;
        }

        Ok(o)
    }

    fn conffiles(&self) -> Result<Vec<u8>> {
        Ok(Vec::new())
    }

    fn shlibs(&self) -> Result<Vec<u8>> {
        Ok(Vec::new())
    }

    fn append_control_file(
        builder: &mut tar::Builder<liblzma::write::XzEncoder<Vec<u8>>>,
        path: &str,
        bytes: &[u8],
    ) -> Result<()> {
        let mut header = tar::Header::new_gnu();
        header.set_path(path)?;
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        header.set_mtime(0);
        header.set_uid(0);
        header.set_gid(0);
        header.set_cksum();
        builder.append(&header, Cursor::new(bytes))?;
        Ok(())
    }

    fn build(self, files: &[FileBuilder]) -> Result<Vec<u8>> {
        let compression = liblzma::write::XzEncoder::new(Vec::new(), 9);
        let mut builder = tar::Builder::new(compression);

        let control = self.control(files)?;
        Self::append_control_file(&mut builder, "control", &control)?;

        let md5sums = self.md5sums(files)?;
        Self::append_control_file(&mut builder, "md5sums", &md5sums)?;

        let conffiles = self.conffiles()?;
        Self::append_control_file(&mut builder, "conffiles", &conffiles)?;

        let shlibs = self.shlibs()?;
        Self::append_control_file(&mut builder, "shlibs", &shlibs)?;

        Ok(builder.into_inner()?.finish()?)
    }
}

struct DataBuilder {
    files: Vec<FileBuilder>,
}

impl DataBuilder {
    fn new() -> Self {
        Self { files: Vec::new() }
    }

    fn build(self) -> Result<Vec<u8>> {
        let compression = liblzma::write::XzEncoder::new(Vec::new(), 9);
        let mut builder = tar::Builder::new(compression);

        let mut dirs = BTreeSet::new();

        for file in &self.files {
            let mut parent = file.path.parent();

            while let Some(dir) = parent {
                if dir.as_str().is_empty() {
                    break;
                }

                dirs.insert(dir.to_owned());
                parent = dir.parent();
            }
        }

        for dir in &dirs {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Directory);
            header
                .set_path(dir.as_str())
                .with_context(|| anyhow!("Setting directory path {dir}"))?;

            header.set_size(0);
            header.set_mode(DEFAULT_DIR_MODE);
            header.set_mtime(0);
            header.set_uid(0);
            header.set_gid(0);
            header.set_cksum();
            builder.append(&header, Cursor::new(&[]))?;
        }

        for file in &self.files {
            let mut header = tar::Header::new_gnu();
            header
                .set_path(file.path.as_str())
                .with_context(|| anyhow!("Setting path {}", file.path))?;

            header.set_size(file.contents.len() as u64);
            header.set_mode(file.mode);
            header.set_mtime(file.mtime);
            header.set_uid(file.uid);
            header.set_gid(file.gid);
            header.set_cksum();
            builder.append(&header, Cursor::new(&file.contents))?;
        }

        Ok(builder.into_inner()?.finish()?)
    }
}

/// Builder for a single file entry in a debian archive.
pub struct FileBuilder {
    path: RelativePathBuf,
    mode: u32,
    mtime: u64,
    contents: Vec<u8>,
    uid: u64,
    gid: u64,
}

impl FileBuilder {
    fn new<P>(path: P) -> Self
    where
        P: AsRef<RelativePath>,
    {
        Self {
            path: path.as_ref().to_owned(),
            mode: DEFAULT_FILE_MODE,
            mtime: 0,
            contents: Vec::new(),
            uid: 0,
            gid: 0,
        }
    }

    /// Set the mode of the file.
    pub fn mode(&mut self, mode: u32) -> &mut Self {
        self.mode = mode;
        self
    }

    /// Set the modification time of the file.
    pub fn mtime(&mut self, time: SystemTime) -> Result<&mut Self> {
        let mtime = time
            .duration_since(SystemTime::UNIX_EPOCH)
            .context("Converting system time")?
            .as_secs();
        self.mtime = mtime;
        Ok(self)
    }

    /// Set the contents of the file.
    pub fn contents(&mut self, contents: Vec<u8>) -> &mut Self {
        self.contents = contents;
        self
    }

    /// Read the file contents (and default mtime) from a path on disk.
    pub fn from_path(&mut self, path: impl AsRef<std::path::Path>) -> Result<&mut Self> {
        let path = path.as_ref();
        let metadata = std::fs::metadata(path).context("Reading file metadata")?;
        if self.mtime == 0
            && let Ok(modified) = metadata.modified()
        {
            self.mtime(modified)?;
        }
        self.contents = std::fs::read(path).context("Reading file contents")?;
        Ok(self)
    }
}

/// The builder of a dependency.
pub struct DependsBuilder {
    name: String,
    version: Option<String>,
}

impl DependsBuilder {
    /// Create a new dependency builder.
    fn new<N>(name: N) -> Self
    where
        N: fmt::Display,
    {
        Self {
            name: name.to_string(),
            version: None,
        }
    }

    /// Set the version of the dependency.
    pub fn version<V>(&mut self, version: V) -> &mut Self
    where
        V: fmt::Display,
    {
        self.version = Some(version.to_string());
        self
    }
}

impl fmt::Display for DependsBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.name)?;

        if let Some(version) = &self.version {
            write!(f, " ({version})")?;
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::{Cursor, Read};
    use std::time::{Duration, SystemTime};

    use relative_path::RelativePath;

    use super::{Architecture, Builder};

    fn read_tar_xz(bytes: &[u8]) -> BTreeMap<String, (u32, u64, Vec<u8>)> {
        let decoder = liblzma::read::XzDecoder::new(Cursor::new(bytes));
        let mut archive = tar::Archive::new(decoder);
        let mut entries = BTreeMap::new();

        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            let path = entry.path().unwrap().to_string_lossy().into_owned();
            let mode = entry.header().mode().unwrap();
            let mtime = entry.header().mtime().unwrap();
            let mut contents = Vec::new();
            entry.read_to_end(&mut contents).unwrap();
            entries.insert(path, (mode, mtime, contents));
        }

        entries
    }

    #[test]
    fn builds_valid_deb_archive() {
        let mut builder = Builder::new("hello", Architecture::Amd64);
        builder.version("1.2.3-1").description("A test package");

        builder
            .insert_file(RelativePath::new("usr/bin/hello"))
            .contents(b"#!/bin/sh\necho hi\n".to_vec())
            .mode(0o100755)
            .mtime(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000))
            .unwrap();

        builder
            .insert_file(RelativePath::new("etc/hello.conf"))
            .contents(b"enabled=true\n".to_vec())
            .mode(0o100640);

        builder.insert_depends("libc6").version(">= 2.34");
        builder.insert_depends("ca-certificates");

        let mut out = Vec::new();
        builder.write_to(&mut out).unwrap();

        let mut ar_archive = ar::Archive::new(Cursor::new(&out));
        let mut members = Vec::new();

        while let Some(entry) = ar_archive.next_entry() {
            let mut entry = entry.unwrap();
            let id = String::from_utf8(entry.header().identifier().to_vec()).unwrap();
            let mut data = Vec::new();
            entry.read_to_end(&mut data).unwrap();
            members.push((id, data));
        }

        assert_eq!(members.len(), 3);
        assert_eq!(members[0].0, "debian-binary");
        assert_eq!(members[0].1, b"2.0\n");
        assert_eq!(members[1].0, "control.tar.xz");
        assert_eq!(members[2].0, "data.tar.xz");

        let control_entries = read_tar_xz(&members[1].1);
        assert!(control_entries.contains_key("control"));
        assert!(control_entries.contains_key("md5sums"));
        assert!(control_entries.contains_key("conffiles"));
        assert!(control_entries.contains_key("shlibs"));

        let control = String::from_utf8(control_entries["control"].2.clone()).unwrap();
        assert!(control.contains("Package: hello\n"));
        assert!(control.contains("Architecture: amd64\n"));
        assert!(control.contains("Version: 1.2.3-1\n"));
        assert!(control.contains("Description: A test package\n"));
        assert!(control.contains("Installed-Size: 31\n"));
        assert!(control.contains("Depends:\n libc6 (>= 2.34),\n ca-certificates\n"));

        let md5sums = String::from_utf8(control_entries["md5sums"].2.clone()).unwrap();
        assert!(md5sums.contains("usr/bin/hello\n"));
        assert!(md5sums.contains("etc/hello.conf\n"));

        let data_entries = read_tar_xz(&members[2].1);
        assert_eq!(data_entries.len(), 5);
        assert_eq!(data_entries["etc"].0, 0o755);
        assert_eq!(data_entries["usr"].0, 0o755);
        assert_eq!(data_entries["usr/bin"].0, 0o755);
        assert_eq!(data_entries["usr/bin/hello"].0, 0o100755);
        assert_eq!(data_entries["usr/bin/hello"].1, 1_700_000_000);
        assert_eq!(data_entries["usr/bin/hello"].2, b"#!/bin/sh\necho hi\n");
        assert_eq!(data_entries["etc/hello.conf"].0, 0o100640);
        assert_eq!(data_entries["etc/hello.conf"].2, b"enabled=true\n");

        if std::process::Command::new("dpkg-deb")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            let dir = std::env::temp_dir().join(format!("kick-deb-test-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let deb_path = dir.join("hello.deb");
            std::fs::write(&deb_path, &out).unwrap();

            let info = std::process::Command::new("dpkg-deb")
                .args(["-I"])
                .arg(&deb_path)
                .output()
                .unwrap();
            assert!(
                info.status.success(),
                "dpkg-deb -I failed: {}",
                String::from_utf8_lossy(&info.stderr)
            );
            let info_out = String::from_utf8_lossy(&info.stdout);
            assert!(info_out.contains("Package: hello"), "info_out={info_out}");
            assert!(info_out.contains("Version: 1.2.3-1"), "info_out={info_out}");
            assert!(
                info_out.contains("Architecture: amd64"),
                "info_out={info_out}"
            );

            let contents = std::process::Command::new("dpkg-deb")
                .args(["-c"])
                .arg(&deb_path)
                .output()
                .unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            assert!(
                contents.status.success(),
                "dpkg-deb -c failed: {}",
                String::from_utf8_lossy(&contents.stderr)
            );
            let contents_out = String::from_utf8_lossy(&contents.stdout);
            assert!(
                contents_out
                    .lines()
                    .any(|l| l.starts_with("drwxr-xr-x") && l.ends_with(" usr/bin")),
                "expected 0755 directory usr/bin in dpkg-deb -c:\n{contents_out}"
            );
            assert!(
                contents_out
                    .lines()
                    .any(|l| l.starts_with("drwxr-xr-x") && l.ends_with(" etc")),
                "expected 0755 directory etc in dpkg-deb -c:\n{contents_out}"
            );
            assert!(
                contents_out
                    .lines()
                    .any(|l| l.starts_with("-rwxr-xr-x") && l.ends_with("usr/bin/hello")),
                "expected 0755 executable in dpkg-deb -c:\n{contents_out}"
            );
            assert!(
                contents_out
                    .lines()
                    .any(|l| l.starts_with("-rw-r-----") && l.ends_with("etc/hello.conf")),
                "expected 0640 config in dpkg-deb -c:\n{contents_out}"
            );
        }
    }

    #[test]
    fn from_path_reads_contents_and_single_depend_formatting() {
        let dir = std::env::temp_dir().join(format!("kick-deb-from-path-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("run.sh");
        std::fs::write(&src, b"#!/bin/sh\necho ok\n").unwrap();

        let mut builder = Builder::new("single-dep", Architecture::Amd64);
        builder.version("0.2.0");
        builder
            .insert_file(RelativePath::new("usr/bin/run.sh"))
            .from_path(&src)
            .unwrap()
            .mode(0o100755);
        builder.insert_depends("bash").version(">= 5.0");

        let mut out = Vec::new();
        builder.write_to(&mut out).unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        let mut ar_archive = ar::Archive::new(Cursor::new(&out));
        let mut control_tar = Vec::new();
        let mut data_tar = Vec::new();
        while let Some(entry) = ar_archive.next_entry() {
            let mut entry = entry.unwrap();
            let id = String::from_utf8(entry.header().identifier().to_vec()).unwrap();
            if id == "control.tar.xz" {
                entry.read_to_end(&mut control_tar).unwrap();
            } else if id == "data.tar.xz" {
                entry.read_to_end(&mut data_tar).unwrap();
            }
        }

        let control_entries = read_tar_xz(&control_tar);
        let control = String::from_utf8(control_entries["control"].2.clone()).unwrap();
        assert!(control.contains("Depends: bash (>= 5.0)\n"), "{control}");

        let data_entries = read_tar_xz(&data_tar);
        assert_eq!(data_entries["usr/bin/run.sh"].0, 0o100755);
        assert!(data_entries["usr/bin/run.sh"].1 > 0);
        assert_eq!(data_entries["usr/bin/run.sh"].2, b"#!/bin/sh\necho ok\n");
    }
}
