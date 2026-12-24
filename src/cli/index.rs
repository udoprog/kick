//! A client for cargo registry indexes, either sparse indexes over HTTP or
//! local directories with the same layout.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::rc::Rc;

use crate::error::{Context, Error, Message, Result};
use futures_util::StreamExt;
use reqwest::{StatusCode, Url};
use semver::Version;
use terrarium::Filesystem;
use tokio::sync::OnceCell;

/// The crates.io sparse index.
pub(crate) const CRATES_IO: &str = "sparse+https://index.crates.io/";

/// How many crates are looked up at the same time.
const CONCURRENCY: usize = 16;

/// A version published on an index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Release {
    pub(crate) version: Version,
    pub(crate) yanked: bool,
}

/// The path of a crate's file in an index, relative to its root.
fn index_path(name: &str) -> String {
    let name = name.to_ascii_lowercase();

    match name.len() {
        1 => format!("1/{name}"),
        2 => format!("2/{name}"),
        3 => {
            let a = name.get(..1).unwrap_or_default();
            format!("3/{a}/{name}")
        }
        _ => {
            let a = name.get(..2).unwrap_or_default();
            let b = name.get(2..4).unwrap_or_default();
            format!("{a}/{b}/{name}")
        }
    }
}

/// Parse the JSON lines of an index file.
fn parse_releases(input: &str) -> std::result::Result<Vec<Release>, serde_json::Error> {
    #[derive(serde::Deserialize)]
    struct Line {
        vers: String,
        #[serde(default)]
        yanked: bool,
    }

    let mut releases = Vec::new();

    for line in input.lines() {
        let line = line.trim();

        if line.is_empty() {
            continue;
        }

        let line: Line = serde_json::from_str(line)?;

        let Ok(version) = Version::parse(&line.vers) else {
            tracing::warn!("Ignoring unparseable version `{}` on index", line.vers);
            continue;
        };

        releases.push(Release {
            version,
            yanked: line.yanked,
        });
    }

    Ok(releases)
}

enum Source {
    Sparse { client: reqwest::Client, base: Url },
    Local { fs: Filesystem, root: PathBuf },
}

#[derive(Default)]
struct Cached {
    releases: OnceCell<Option<Rc<[Release]>>>,
    /// Whether it was warned that the crate is missing.
    warned: Cell<bool>,
}

/// A registry index, looking up each crate at most once.
pub(crate) struct Index {
    source: Source,
    cache: RefCell<HashMap<String, Rc<Cached>>>,
    /// Whether to warn about crates missing from the index.
    warn_missing: bool,
}

impl Index {
    pub(crate) fn open(fs: &Filesystem, index: &str) -> Result<Self> {
        let source = if let Some(url) = index.strip_prefix("sparse+") {
            let mut base = Url::parse(url).with_context(|| Message::InvalidIndex {
                index: index.to_owned(),
            })?;

            if !base.path().ends_with('/') {
                base.set_path(&format!("{}/", base.path()));
            }

            let client = reqwest::Client::builder()
                .user_agent(crate::USER_AGENT.clone())
                .build()
                .context(Message::BuildingHttpClient)?;

            Source::Sparse { client, base }
        } else if index.starts_with("file://") {
            let url = Url::parse(index).with_context(|| Message::InvalidIndex {
                index: index.to_owned(),
            })?;

            let path = url.to_file_path().map_err(|()| {
                Error::from(Message::IndexNotLocalPath {
                    index: index.to_owned(),
                })
            })?;

            Source::Local {
                fs: fs.clone(),
                root: path,
            }
        } else if index.contains("://") {
            return Err(Message::UnsupportedIndex {
                index: index.to_owned(),
            }
            .into());
        } else {
            Source::Local {
                fs: fs.clone(),
                root: PathBuf::from(index),
            }
        };

        Ok(Self {
            source,
            cache: RefCell::new(HashMap::new()),
            warn_missing: true,
        })
    }

    /// Do not warn when a crate is missing from the index, since that is
    /// expected for crates which have never been published.
    pub(crate) fn without_missing_warning(mut self) -> Self {
        self.warn_missing = false;
        self
    }

    /// Test if `version` of crate `name` is on the index, yanked or not.
    pub(crate) async fn is_published(&self, name: &str, version: &Version) -> Result<bool> {
        let Some(releases) = self.releases(name).await? else {
            return Ok(false);
        };

        Ok(releases.iter().any(|r| r.version == *version))
    }

    /// The crates looked up so far, sorted by name, and whether each was
    /// found.
    #[cfg(test)]
    pub(crate) fn cached_for_test(&self) -> Vec<(String, bool)> {
        let mut cached = self
            .cache
            .borrow()
            .iter()
            .map(|(name, c)| (name.clone(), matches!(c.releases.get(), Some(Some(..)))))
            .collect::<Vec<_>>();
        cached.sort();
        cached
    }

    /// The releases of a crate, or `None` with a warning if the index does
    /// not have it.
    pub(crate) async fn releases(&self, name: &str) -> Result<Option<Rc<[Release]>>> {
        let cached = self.lookup(name).await?;
        let releases = cached.releases.get().cloned().flatten();

        if releases.is_none() && self.warn_missing && !cached.warned.replace(true) {
            tracing::warn!("Crate `{name}` was not found on the index");
        }

        Ok(releases)
    }

    /// Look up several crates at the same time, so that [`Index::releases`] has
    /// them. This doesn't warn, which leaves the order of warnings to it.
    pub(crate) async fn prefetch<'a>(
        &self,
        names: impl IntoIterator<Item = &'a str>,
    ) -> Result<()> {
        let mut lookups = futures_util::stream::iter(names)
            .map(|name| self.lookup(name))
            .buffered(CONCURRENCY);

        while let Some(result) = lookups.next().await {
            result?;
        }

        Ok(())
    }

    async fn lookup(&self, name: &str) -> Result<Rc<Cached>> {
        let cached = self
            .cache
            .borrow_mut()
            .entry(name.to_ascii_lowercase())
            .or_default()
            .clone();

        cached
            .releases
            .get_or_try_init(async || Ok::<_, Error>(self.fetch(name).await?.map(Rc::from)))
            .await?;

        Ok(cached)
    }

    async fn fetch(&self, name: &str) -> Result<Option<Vec<Release>>> {
        let path = index_path(name);

        let input =
            match &self.source {
                Source::Sparse { client, base } => {
                    let url = base.join(&path).with_context(|| Message::InvalidUrl {
                        url: format!("{base}{path}"),
                    })?;

                    let response = client.get(url.clone()).send().await.with_context(|| {
                        Message::FetchingUrl {
                            url: url.to_string(),
                        }
                    })?;

                    if matches!(
                        response.status(),
                        StatusCode::NOT_FOUND
                            | StatusCode::GONE
                            | StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS
                    ) {
                        return Ok(None);
                    }

                    let response =
                        response
                            .error_for_status()
                            .with_context(|| Message::FetchingUrl {
                                url: url.to_string(),
                            })?;

                    response
                        .text()
                        .await
                        .with_context(|| Message::FetchingUrl {
                            url: url.to_string(),
                        })?
                }
                Source::Local { fs, root } => {
                    let path = root.join(&path);

                    match fs.read_to_string(&path) {
                        Ok(input) => input,
                        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                        Err(e) => {
                            return Err(e).with_context(|| Message::ReadingFile(path));
                        }
                    }
                }
            };

        let releases = parse_releases(&input).with_context(|| Message::ParsingIndexEntry {
            name: name.to_owned(),
        })?;
        Ok(Some(releases))
    }
}

/// Write the index entry of crate `name` with the given versions and whether
/// each is yanked.
#[cfg(test)]
pub(crate) fn write_for_test(
    fs: &Filesystem,
    root: &std::path::Path,
    name: &str,
    versions: &[(&str, bool)],
) {
    let path = root.join(index_path(name));
    fs.create_dir_all(path.parent().unwrap()).unwrap();

    let lines = versions
        .iter()
        .map(|(vers, yanked)| {
            format!("{{\"name\":\"{name}\",\"vers\":\"{vers}\",\"deps\":[],\"yanked\":{yanked}}}\n")
        })
        .collect::<String>();

    fs.write(path, lines).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::memory;

    #[test]
    fn index_paths() {
        assert_eq!(index_path("a"), "1/a");
        assert_eq!(index_path("xz"), "2/xz");
        assert_eq!(index_path("syn"), "3/s/syn");
        assert_eq!(index_path("serde"), "se/rd/serde");
        assert_eq!(index_path("Inflector"), "in/fl/inflector");
        assert_eq!(index_path("tokio-util"), "to/ki/tokio-util");
    }

    fn releases(input: &[(&str, bool)]) -> Vec<Release> {
        input
            .iter()
            .map(|&(version, yanked)| Release {
                version: Version::parse(version).unwrap(),
                yanked,
            })
            .collect()
    }

    #[test]
    fn parse_index_lines() {
        let input = concat!(
            "{\"name\":\"a\",\"vers\":\"0.1.0\",\"deps\":[],\"cksum\":\"x\",\"features\":{},\"yanked\":false}\n",
            "\n",
            "{\"name\":\"a\",\"vers\":\"0.2.0\",\"yanked\":true,\"v\":2}\n",
            "{\"name\":\"a\",\"vers\":\"not-a-version\",\"yanked\":false}\n",
        );

        assert_eq!(
            parse_releases(input).unwrap(),
            releases(&[("0.1.0", false), ("0.2.0", true)])
        );
        assert!(parse_releases("{").is_err());
    }

    #[test]
    fn index_sources() {
        let (fs, _) = memory();

        assert!(matches!(
            Index::open(&fs, CRATES_IO).unwrap().source,
            Source::Sparse { ref base, .. } if base.as_str() == "https://index.crates.io/"
        ));
        assert!(matches!(
            Index::open(&fs, "sparse+http://localhost/index").unwrap().source,
            Source::Sparse { ref base, .. } if base.as_str() == "http://localhost/index/"
        ));
        assert!(matches!(
            Index::open(&fs, "file:///srv/index").unwrap().source,
            Source::Local { ref root, .. } if root == std::path::Path::new("/srv/index")
        ));
        assert!(matches!(
            Index::open(&fs, "some/index").unwrap().source,
            Source::Local { ref root, .. } if root == std::path::Path::new("some/index")
        ));
        assert!(Index::open(&fs, "https://index.crates.io/").is_err());
    }

    #[tokio::test]
    async fn prefetch_is_concurrent_up_to_a_limit() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::thread;
        use std::time::Duration;

        const EXTRA: usize = 4;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("sparse+http://{}/", listener.local_addr().unwrap());

        let handle = thread::spawn(move || {
            let answer = |stream: std::net::TcpStream| {
                let mut stream = BufReader::new(stream);
                let mut line = String::new();

                while stream.read_line(&mut line).unwrap() > 2 {
                    line.clear();
                }

                stream
                    .get_mut()
                    .write_all(
                        b"HTTP/1.1 404 Status\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                    )
                    .unwrap();
            };

            // Nothing is answered until as many as allowed are waiting.
            let waiting = (0..CONCURRENCY)
                .map(|_| listener.accept().unwrap().0)
                .collect::<Vec<_>>();

            thread::sleep(Duration::from_millis(100));
            listener.set_nonblocking(true).unwrap();
            let above_limit = listener.accept().is_ok();
            listener.set_nonblocking(false).unwrap();

            waiting.into_iter().for_each(answer);

            for _ in 0..EXTRA {
                answer(listener.accept().unwrap().0);
            }

            above_limit
        });

        let (fs, _) = memory();
        let index = Index::open(&fs, &url).unwrap();
        let names = (0..CONCURRENCY + EXTRA)
            .map(|n| format!("crate-{n}"))
            .collect::<Vec<_>>();

        let prefetch = index.prefetch(names.iter().map(String::as_str));
        tokio::time::timeout(Duration::from_secs(60), prefetch)
            .await
            .expect("crates are looked up one at a time")
            .unwrap();

        assert!(!handle.join().unwrap());
        assert_eq!(index.cached_for_test().len(), names.len());

        // Answered without the server, which is gone.
        assert!(index.releases("crate-0").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn published_versions() {
        let (fs, dir) = memory();
        write_for_test(&fs, &dir, "foo", &[("0.1.0", false), ("0.2.0", true)]);

        let index = Index::open(&fs, dir.to_str().unwrap())
            .unwrap()
            .without_missing_warning();
        let v = |v: &str| Version::parse(v).unwrap();

        assert!(index.is_published("foo", &v("0.1.0")).await.unwrap());
        assert!(index.is_published("foo", &v("0.2.0")).await.unwrap());
        assert!(!index.is_published("foo", &v("0.3.0")).await.unwrap());
        assert!(!index.is_published("bar", &v("0.1.0")).await.unwrap());
    }
}
