use std::collections::HashMap;
use std::fmt;
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use relative_path::{RelativePath, RelativePathBuf};
use reqwest::{Method, StatusCode, header};
use tokio::sync::mpsc::Sender;
use url::Url;

use crate::error::{Context, Error, Message, Result};
use crate::file::File;

/// The content type to ask for, which crates.io needs to answer with a page.
static ACCEPT: header::HeaderValue = header::HeaderValue::from_static("text/html");

/// Url testing errors.
pub(crate) struct UrlError {
    /// The URL tested.
    pub(crate) url: Url,
    /// What is wrong with it.
    pub(crate) cause: Cause,
    /// The places which use it.
    pub(crate) tests: Vec<Test>,
}

/// Why a URL is bad.
pub(crate) enum Cause {
    /// The server answered with a status which isn't a success.
    Status(StatusCode),
    /// There was no answer.
    Request(reqwest::Error),
}

impl fmt::Display for Cause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Cause::Status(status) => status.fmt(f),
            // The errors around the innermost one only repeat the URL and that
            // the request failed.
            Cause::Request(error) => {
                let mut error: &dyn std::error::Error = error;

                while let Some(source) = error.source() {
                    error = source;
                }

                fmt::Display::fmt(error, f)
            }
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Test {
    pub(crate) file: Arc<File>,
    pub(crate) range: Range<usize>,
    pub(crate) path: RelativePathBuf,
    pub(crate) line_offset: usize,
    pub(crate) error: Option<Arc<Error>>,
}

/// Urls to test.
#[derive(Default)]
pub(crate) struct Urls {
    /// Test cases.
    tests: Vec<Test>,
    /// Urls to test, mapped to their corresponding test case.
    urls: HashMap<Url, Vec<usize>>,
    /// Bad urls.
    bad_urls: HashMap<String, Vec<usize>>,
}

impl Urls {
    /// Merge another [`Urls`] collection into this one.
    pub(crate) fn extend(&mut self, other: Self) {
        let offset = self.tests.len();
        self.tests.extend(other.tests);

        for (url, indices) in other.urls {
            self.urls
                .entry(url)
                .or_default()
                .extend(indices.into_iter().map(|i| i.saturating_add(offset)));
        }

        for (url, indices) in other.bad_urls {
            self.bad_urls
                .entry(url)
                .or_default()
                .extend(indices.into_iter().map(|i| i.saturating_add(offset)));
        }
    }

    /// The number of urls to check.
    pub(crate) fn check_urls(&self) -> usize {
        self.urls.len()
    }

    /// Bad URLs.
    pub(crate) fn bad_urls(&self) -> impl Iterator<Item = (&'_ str, &'_ Test)> {
        self.bad_urls.iter().flat_map(|(key, values)| {
            values
                .iter()
                .flat_map(|i| self.tests.get(*i).map(|v| (key.as_str(), v)))
        })
    }

    /// Add a URL to test.
    pub(crate) fn insert(
        &mut self,
        url: Url,
        file: Arc<File>,
        range: Range<usize>,
        path: &RelativePath,
        line_offset: usize,
    ) {
        let index = self.tests.len();

        self.tests.push(Test {
            file,
            range,
            path: path.to_owned(),
            line_offset,
            error: None,
        });

        self.urls.entry(url).or_default().push(index);
    }

    /// Add a URL to test.
    pub(crate) fn insert_bad_url(
        &mut self,
        url: String,
        error: Error,
        file: Arc<File>,
        range: Range<usize>,
        path: &RelativePath,
        line_offset: usize,
    ) {
        let index = self.tests.len();
        self.tests.push(Test {
            file,
            range,
            path: path.to_owned(),
            line_offset,
            error: Some(Arc::new(error)),
        });
        self.bad_urls.entry(url).or_default().push(index);
    }

    /// Test URLs, up to `limit` at a time, sending what is wrong with each if
    /// anything is.
    pub(crate) async fn check_urls_task(
        &self,
        client: &reqwest::Client,
        limit: usize,
        tx: Sender<Option<UrlError>>,
    ) -> Result<()> {
        let mut it = self.urls.iter();
        let mut futures = unicycle::FuturesUnordered::new();

        for (url, indexes) in (&mut it).take(limit) {
            futures.push(self.make_task(client, url, indexes));
        }

        while let Some(result) = futures.next().await {
            tx.send(result)
                .await
                .map_err(|_| Error::from(Message::UrlCheckChannelClosed))?;

            if let Some((url, indexes)) = it.next() {
                futures.push(self.make_task(client, url, indexes));
            }
        }

        Ok(())
    }

    async fn make_task(
        &self,
        client: &reqwest::Client,
        url: &Url,
        indexes: &[usize],
    ) -> Option<UrlError> {
        let cause = match status(client, url).await {
            Ok(status) if status.is_success() => return None,
            Ok(status) => Cause::Status(status),
            Err(error) => Cause::Request(error),
        };

        let tests = indexes
            .iter()
            .filter_map(|i| self.tests.get(*i).cloned())
            .collect();

        Some(UrlError {
            url: url.clone(),
            cause,
            tests,
        })
    }
}

/// A client to check URLs with, which gives up on each after `timeout`.
pub(crate) fn client(timeout: Duration) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(crate::USER_AGENT.clone())
        .timeout(timeout)
        .build()
        .context(Message::BuildingHttpClient)
}

/// The status of `url`, asked for with `GET` if the server doesn't support
/// `HEAD`.
async fn status(client: &reqwest::Client, url: &Url) -> reqwest::Result<StatusCode> {
    let request = async |method| {
        let response = client
            .request(method, url.clone())
            .header(header::ACCEPT, ACCEPT.clone())
            .send()
            .await?;

        Ok(response.status())
    };

    match request(Method::HEAD).await? {
        StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED => request(Method::GET).await,
        status => Ok(status),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::thread;
    use std::time::Duration;

    use relative_path::RelativePath;

    use super::*;

    /// Serve requests in the background, with the status which `respond` gives
    /// for a line such as `HEAD /path`, or never answering if it gives none.
    pub(crate) fn serve(respond: fn(&str) -> Option<u16>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());

        thread::spawn(move || {
            let mut unanswered = Vec::new();

            for stream in listener.incoming() {
                let mut stream = BufReader::new(stream.unwrap());
                let mut request = String::new();
                stream.read_line(&mut request).unwrap();

                loop {
                    let mut header = String::new();
                    stream.read_line(&mut header).unwrap();

                    if header.trim().is_empty() {
                        break;
                    }
                }

                let request = request.trim_end().trim_end_matches(" HTTP/1.1");

                let Some(status) = respond(request) else {
                    unanswered.push(stream);
                    continue;
                };

                write!(
                    stream.get_mut(),
                    "HTTP/1.1 {status} Status\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                )
                .unwrap();
            }
        });

        url
    }

    /// The URL of a local address which refuses connections.
    pub(crate) fn refused() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", listener.local_addr().unwrap())
    }

    /// Check the given urls, returning what is wrong with each.
    async fn check(urls: &[String], timeout: Duration) -> Vec<String> {
        let mut checked = Urls::default();
        let file = Arc::new(File::new());

        for url in urls {
            let path = RelativePath::new("src/lib.rs");
            checked.insert(url.parse().unwrap(), file.clone(), 0..0, path, 1);
        }

        let client = client(timeout).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(urls.len());
        checked.check_urls_task(&client, 2, tx).await.unwrap();

        let mut output = Vec::new();
        let mut count = 0;

        while let Some(result) = rx.recv().await {
            count += 1;

            if let Some(error) = result {
                assert_eq!(error.tests.len(), 1);
                output.push(format!("{} {}", error.url, error.cause));
            }
        }

        assert_eq!(count, urls.len());
        output.sort();
        output
    }

    const LONG: Duration = Duration::from_secs(60);

    #[tokio::test]
    async fn unreachable_url_does_not_stop_the_others() {
        let up = serve(|request| Some(if request == "HEAD /ok" { 200 } else { 404 }));
        let down = refused();

        let urls = [
            format!("{down}/a"),
            format!("{down}/b"),
            format!("{down}/c"),
            format!("{up}/ok"),
            format!("{up}/missing"),
        ];

        let bad = check(&urls, LONG).await;
        assert_eq!(bad.len(), 4, "{bad:?}");
        assert!(bad.contains(&format!("{up}/missing 404 Not Found")));

        for name in ["a", "b", "c"] {
            let url = format!("{down}/{name} ");
            assert!(bad.iter().any(|b| b.starts_with(&url)), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn get_is_used_where_head_is_not_supported() {
        let url = serve(|request| {
            Some(match request {
                "HEAD /not-allowed" | "HEAD /both" => 405,
                "HEAD /not-implemented" => 501,
                "GET /not-allowed" | "GET /not-implemented" => 200,
                _ => 404,
            })
        });

        let urls = ["not-allowed", "not-implemented", "both"].map(|name| format!("{url}/{name}"));

        assert_eq!(
            check(&urls, LONG).await,
            [format!("{url}/both 404 Not Found")]
        );
    }

    #[tokio::test]
    async fn silent_server_times_out() {
        let url = serve(|_| None);

        assert_eq!(
            check(&[format!("{url}/")], Duration::from_millis(200)).await,
            [format!("{url}/ operation timed out")]
        );
    }
}
