use std::collections::BTreeMap;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures_core::Stream;
use reqwest::header::HeaderMap;
use reqwest::{Method, Response, StatusCode, header};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt};
use url::Url;

use crate::env::SecretString;
use crate::error::{Context, Error, Message, Result};

const UPLOADS_URL: &str = "https://uploads.github.com";
const API_URL: &str = "https://api.github.com";
/// The number of jobs to request per page of a run's jobs, which is the most
/// GitHub gives.
const JOBS_PER_PAGE: usize = 100;
/// How often the progress of an upload is reported.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
static ACCEPT: header::HeaderValue = header::HeaderValue::from_static("application/json");
static OCTET_STREAM: header::HeaderValue =
    header::HeaderValue::from_static("application/octet-stream");

async fn ensure(res: Response) -> Result<Response> {
    if !res.status().is_success() {
        let status = res.status();
        let body = res.text().await.context(Message::GithubReadResponse)?;
        return Err(Error::from(Message::GithubApiError { status, body }));
    }

    Ok(res)
}

fn url_path(base: &Url, segments: &[&str]) -> Result<Url> {
    let mut url = base.clone();
    url.path_segments_mut()
        .ok()
        .context(Message::GithubUrlPath)?
        .extend(segments);
    Ok(url)
}

async fn read_text(res: Response) -> Result<String> {
    res.text().await.context(Message::GithubReadResponse)
}

async fn decode_json<T: DeserializeOwned>(res: Response) -> Result<T> {
    res.json().await.context(Message::GithubDecodeResponse)
}

pub(crate) enum Auth {
    Bearer(SecretString),
    Basic(SecretString),
    None,
}

/// A github client.
pub(crate) struct Client {
    uploads_url: Url,
    url: Url,
    auth: Auth,
    client: reqwest::Client,
}

impl Client {
    pub(crate) fn new(auth: Auth) -> Result<Self> {
        let uploads_url = Url::parse(UPLOADS_URL).with_context(|| Message::GithubInvalidUrl {
            url: UPLOADS_URL.to_owned(),
        })?;
        let url = Url::parse(API_URL).with_context(|| Message::GithubInvalidUrl {
            url: API_URL.to_owned(),
        })?;

        let mut headers = HeaderMap::new();
        headers.insert(
            "X-GitHub-Api-Version",
            header::HeaderValue::from_static("2022-11-28"),
        );

        let client = reqwest::Client::builder()
            .user_agent(&crate::USER_AGENT)
            .default_headers(headers)
            .build()
            .context(Message::GithubBuildClient)?;

        Ok(Self {
            uploads_url,
            url,
            auth,
            client,
        })
    }

    /// A client which makes every request of the API to `url`.
    #[cfg(test)]
    pub(crate) fn with_url(url: &str) -> Result<Self> {
        let url = Url::parse(url).with_context(|| Message::GithubInvalidUrl {
            url: url.to_owned(),
        })?;

        Ok(Self {
            uploads_url: url.clone(),
            url,
            ..Self::new(Auth::None)?
        })
    }

    async fn send(&self, builder: reqwest::RequestBuilder) -> Result<Response> {
        let req = builder.build().context(Message::GithubRequest)?;
        self.client
            .execute(req)
            .await
            .context(Message::GithubRequest)
    }

    /// Get the latest release in a repo.
    pub(crate) async fn latest_release(&self, owner: &str, repo: &str) -> Result<Option<Release>> {
        let url = url_path(&self.url, &["repos", owner, repo, "releases", "latest"])?;

        let Some(release) = self.get(&url).await? else {
            return Ok(None);
        };

        Ok(Some(release))
    }

    /// Enable a workflow.
    pub(crate) async fn workflows_enable(
        &self,
        owner: &str,
        repo: &str,
        id: u64,
    ) -> Result<(StatusCode, String)> {
        let id = id.to_string();
        let url = url_path(
            &self.url,
            &["repos", owner, repo, "actions", "workflows", &id, "enable"],
        )?;

        let res = self.send(self.request(Method::PUT, url)?).await?;
        Ok((res.status(), read_text(res).await?))
    }

    /// Get a repository.
    ///
    /// Returns `None` if the repository doesn't exist.
    pub(crate) async fn repository(&self, owner: &str, repo: &str) -> Result<Option<Repository>> {
        let url = url_path(&self.url, &["repos", owner, repo])?;
        self.get(&url).await
    }

    /// Dispatch a `workflow_dispatch` event for a workflow, identified by its
    /// id or its file name.
    pub(crate) async fn workflow_dispatch(
        &self,
        owner: &str,
        repo: &str,
        workflow: &str,
        r#ref: &str,
        inputs: &BTreeMap<String, String>,
    ) -> Result<()> {
        #[derive(Debug, Serialize)]
        struct Request<'a> {
            r#ref: &'a str,
            inputs: &'a BTreeMap<String, String>,
        }

        let url = url_path(
            &self.url,
            &[
                "repos",
                owner,
                repo,
                "actions",
                "workflows",
                workflow,
                "dispatches",
            ],
        )?;

        let body = Request { r#ref, inputs };
        let res = self
            .send(self.request(Method::POST, url)?.json(&body))
            .await?;
        ensure(res).await?;
        Ok(())
    }

    /// Disable a workflow.
    pub(crate) async fn workflows_disable(
        &self,
        owner: &str,
        repo: &str,
        id: u64,
    ) -> Result<(StatusCode, String)> {
        let id = id.to_string();
        let url = url_path(
            &self.url,
            &["repos", owner, repo, "actions", "workflows", &id, "disable"],
        )?;

        let res = self.send(self.request(Method::PUT, url)?).await?;
        Ok((res.status(), read_text(res).await?))
    }

    /// List available workflows.
    pub(crate) async fn workflows_list(
        &self,
        owner: &str,
        repo: &str,
    ) -> Result<Option<Workflows>> {
        let url = url_path(&self.url, &["repos", owner, repo, "actions", "workflows"])?;

        let res = self.send(self.request(Method::GET, url)?).await?;

        if res.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }

        let res = ensure(res).await?;
        Ok(Some(decode_json(res).await?))
    }

    /// Get the runs for the given workflow, identified by its file name such
    /// as `ci.yml`, or by its numeric id.
    ///
    /// Returns `None` if the workflow doesn't exist.
    pub(crate) async fn workflow_runs(
        &self,
        owner: &str,
        repo: &str,
        workflow: &str,
        exclude_pull_requests: bool,
        per_page: Option<usize>,
    ) -> Result<Option<PagedWorkflowRuns>> {
        let mut url = url_path(
            &self.url,
            &[
                "repos",
                owner,
                repo,
                "actions",
                "workflows",
                workflow,
                "runs",
            ],
        )?;

        {
            let mut query = url.query_pairs_mut();
            query.append_pair("exclude_pull_requests", &exclude_pull_requests.to_string());

            if let Some(per_page) = per_page {
                query.append_pair("per_page", &per_page.to_string());
            }
        }

        let Some(initial) = self.get(&url).await? else {
            return Ok(None);
        };

        Ok(Some(PagedWorkflowRuns::new(url, initial)))
    }

    /// Get every job of a workflow run.
    pub(crate) async fn jobs(&self, run: &WorkflowRun) -> Result<Vec<Job>> {
        let mut output = Vec::new();

        let Some(jobs_url) = &run.jobs_url else {
            return Ok(output);
        };

        for page in 1..=u32::MAX {
            let mut url = jobs_url.clone();
            url.query_pairs_mut()
                .append_pair("per_page", &JOBS_PER_PAGE.to_string())
                .append_pair("page", &page.to_string());

            let Some(Jobs { jobs }) = self.get(&url).await? else {
                break;
            };

            let is_last = jobs.len() < JOBS_PER_PAGE;
            output.extend(jobs);

            if is_last {
                break;
            }
        }

        Ok(output)
    }

    /// Download the plain text log of a workflow job.
    ///
    /// The API answers with a redirect to the log, which is followed.
    ///
    /// Returns `None` if the job or its log doesn't exist.
    pub(crate) async fn job_logs(
        &self,
        owner: &str,
        repo: &str,
        job_id: u64,
    ) -> Result<Option<String>> {
        let job_id = job_id.to_string();
        let url = url_path(
            &self.url,
            &["repos", owner, repo, "actions", "jobs", &job_id, "logs"],
        )?;

        let res = self.send(self.request(Method::GET, url)?).await?;

        if matches!(res.status(), StatusCode::NOT_FOUND | StatusCode::GONE) {
            return Ok(None);
        }

        let res = ensure(res).await?;
        Ok(Some(read_text(res).await?))
    }

    /// Fetch all releases related to a repository.
    pub(crate) async fn releases(&self, owner: &str, repo: &str) -> Result<Option<Paged<Release>>> {
        let url = url_path(&self.url, &["repos", owner, repo, "releases"])?;

        let Some(initial) = self.get(&url).await? else {
            return Ok(None);
        };

        Ok(Some(Paged::new(url, initial)))
    }

    /// Get an existing git reference.
    pub(crate) async fn git_ref_get(
        &self,
        owner: &str,
        repo: &str,
        r#ref: &str,
    ) -> Result<Option<Reference>> {
        let url = url_path(&self.url, &["repos", owner, repo, "git", "refs", r#ref])?;

        let res = self.send(self.request(Method::GET, url)?).await?;

        if res.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }

        let res = ensure(res).await?;
        Ok(Some(decode_json(res).await?))
    }

    /// Get the annotated tag with the given sha, which is that of the tag
    /// rather than of what it points to.
    pub(crate) async fn git_tag_get(
        &self,
        owner: &str,
        repo: &str,
        sha: &str,
    ) -> Result<Option<Reference>> {
        let url = url_path(&self.url, &["repos", owner, repo, "git", "tags", sha])?;
        self.get(&url).await
    }

    /// Update a git reference.
    pub(crate) async fn git_ref_update(
        &self,
        owner: &str,
        repo: &str,
        r#ref: &str,
        sha: &str,
        force: bool,
    ) -> Result<Reference> {
        #[derive(Debug, Serialize)]
        struct Request<'a> {
            sha: &'a str,
            force: bool,
        }

        let url = url_path(&self.url, &["repos", owner, repo, "git", "refs", r#ref])?;
        let body = Request { sha, force };

        let res = self
            .send(self.request(Method::PATCH, url)?.json(&body))
            .await?;

        let res = ensure(res).await?;
        decode_json(res).await
    }

    /// Create a git reference.
    pub(crate) async fn git_ref_create(
        &self,
        owner: &str,
        repo: &str,
        r#ref: &str,
        sha: &str,
    ) -> Result<Reference> {
        #[derive(Debug, Serialize)]
        struct Request<'a> {
            sha: &'a str,
            r#ref: &'a str,
        }

        let url = url_path(&self.url, &["repos", owner, repo, "git", "refs"])?;
        let body = Request { sha, r#ref };

        let res = self
            .send(self.request(Method::POST, url)?.json(&body))
            .await?;

        let res = ensure(res).await?;
        decode_json(res).await
    }

    #[allow(unused)]
    pub(crate) async fn delete_release(&self, owner: &str, repo: &str, id: u64) -> Result<()> {
        let id = id.to_string();
        let url = url_path(&self.url, &["repos", owner, repo, "releases", &id])?;

        let res = self.send(self.request(Method::DELETE, url)?).await?;
        let _ = ensure(res).await?;
        Ok(())
    }

    /// Create a GitHub release for a tag which already exists.
    ///
    /// This leaves out `target_commitish`, since GitHub refuses one whose
    /// workflows differ from the default branch unless the token may modify
    /// workflows, which `GITHUB_TOKEN` can't.
    pub(crate) async fn create_release(
        &self,
        owner: &str,
        repo: &str,
        tag_name: &str,
        name: &str,
        body: Option<&str>,
        prerelease: bool,
        draft: bool,
    ) -> Result<Release> {
        #[derive(Serialize)]
        struct Request<'a> {
            tag_name: &'a str,
            name: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            body: Option<&'a str>,
            draft: bool,
            prerelease: bool,
            generate_release_notes: bool,
        }

        let url = url_path(&self.url, &["repos", owner, repo, "releases"])?;

        let request = Request {
            tag_name,
            name,
            body,
            prerelease,
            draft,
            generate_release_notes: false,
        };

        let res = self
            .send(self.request(Method::POST, url)?.json(&request))
            .await?;

        let res = ensure(res).await?;
        decode_json(res).await
    }

    /// Update a GitHub release, without `target_commitish` as for
    /// [`Client::create_release`].
    pub(crate) async fn update_release(
        &self,
        owner: &str,
        repo: &str,
        id: u64,
        tag_name: &str,
        name: &str,
        body: Option<&str>,
        prerelease: bool,
        draft: bool,
    ) -> Result<Release> {
        #[derive(Serialize)]
        struct Request<'a> {
            tag_name: &'a str,
            name: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            body: Option<&'a str>,
            draft: bool,
            prerelease: bool,
            generate_release_notes: bool,
        }

        let id = id.to_string();
        let url = url_path(&self.url, &["repos", owner, repo, "releases", &id])?;

        let request = Request {
            tag_name,
            name,
            body,
            prerelease,
            draft,
            generate_release_notes: false,
        };

        let res = self
            .send(self.request(Method::PATCH, url)?.json(&request))
            .await?;

        let res = ensure(res).await?;
        decode_json(res).await
    }

    /// Upload a release asset, reporting the number of bytes sent to `progress`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn upload_release_asset<I>(
        &self,
        owner: &str,
        repo: &str,
        release_id: u64,
        name: &str,
        input: I,
        len: u64,
        progress: impl FnMut(u64),
    ) -> Result<Asset>
    where
        I: 'static + AsyncRead + Send + Sync,
    {
        let release_id = release_id.to_string();
        let mut url = url_path(
            &self.uploads_url,
            &["repos", owner, repo, "releases", &release_id, "assets"],
        )?;

        url.query_pairs_mut().append_pair("name", name);

        let sent = Arc::new(AtomicU64::new(0));
        let body = reqwest::Body::wrap_stream(stream_body(input, sent.clone()));

        let req = self
            .request(Method::POST, url)?
            .header(header::CONTENT_TYPE, &OCTET_STREAM)
            .header(header::CONTENT_LENGTH, len)
            .body(body)
            .build()
            .context(Message::GithubRequest)?;

        let res = report_while(&sent, progress, self.client.execute(req))
            .await
            .context(Message::GithubRequest)?;

        let res = ensure(res).await?;
        decode_json(res).await
    }

    /// Delete a release asset.
    pub(crate) async fn delete_release_asset(
        &self,
        owner: &str,
        repo: &str,
        id: u64,
    ) -> Result<()> {
        let id = id.to_string();
        let url = url_path(
            &self.url,
            &["repos", owner, repo, "releases", "assets", &id],
        )?;

        let res = self.send(self.request(Method::DELETE, url)?).await?;
        let _ = ensure(res).await?;
        Ok(())
    }

    /// Fetch the first page of results.
    pub(crate) async fn get<T>(&self, url: &Url) -> Result<Option<T>>
    where
        T: DeserializeOwned,
    {
        let res = self.send(self.request(Method::GET, url.clone())?).await?;

        if res.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }

        let res = ensure(res).await?;
        Ok(Some(decode_json(res).await?))
    }

    /// Download a public url, such as a release asset, without credentials.
    ///
    /// The number of bytes received, and how many there are in total if that is
    /// known, is reported to `progress`.
    pub(crate) async fn download(
        &self,
        url: &str,
        mut progress: impl FnMut(u64, Option<u64>),
    ) -> Result<Vec<u8>> {
        let mut res = self
            .client
            .get(url)
            .send()
            .await
            .with_context(|| Message::GithubDownload {
                url: url.to_owned(),
            })?
            .error_for_status()
            .with_context(|| Message::GithubDownload {
                url: url.to_owned(),
            })?;
        let total = res.content_length();

        let mut out = Vec::new();
        progress(0, total);

        while let Some(chunk) = res.chunk().await.with_context(|| Message::GithubDownload {
            url: url.to_owned(),
        })? {
            out.extend_from_slice(&chunk);
            progress(out.len() as u64, total);
        }

        Ok(out)
    }

    /// Fetch the next page of results.
    pub(crate) async fn next_page<T>(&self, paged: &mut T) -> Result<Option<Vec<T::Item>>>
    where
        T: ?Sized + Paginate,
    {
        if let Some(page) = paged.cached_page() {
            return Ok(Some(T::to_items(page)));
        }

        let mut url = paged.url().clone();
        let page = paged.next_page();
        url.query_pairs_mut().append_pair("page", &page.to_string());

        let res = self.send(self.request(Method::GET, url)?).await?;

        let res = ensure(res).await?;
        let page = T::to_items(decode_json(res).await?);

        if page.is_empty() {
            return Ok(None);
        }

        Ok(Some(page))
    }

    fn request(&self, method: Method, url: Url) -> Result<reqwest::RequestBuilder> {
        let mut builder = self
            .client
            .request(method, url)
            .header(header::ACCEPT, &ACCEPT);

        match &self.auth {
            Auth::Bearer(token) => {
                builder = builder.bearer_auth(token.as_secret());
            }
            Auth::Basic(auth) => {
                let mut value =
                    header::HeaderValue::try_from(format!("Basic {}", auth.as_secret()))
                        .context(Message::GithubInvalidAuthHeader)?;
                value.set_sensitive(true);
                builder = builder.header(header::AUTHORIZATION, value);
            }
            Auth::None => {}
        }

        Ok(builder)
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[allow(unused)]
pub(crate) struct Workflows {
    total_count: usize,
    pub(crate) workflows: Vec<Workflow>,
}

#[derive(Debug, Serialize, Deserialize)]
#[allow(unused)]
pub(crate) struct Workflow {
    pub(crate) id: u64,
    node_id: String,
    pub(crate) name: String,
    path: String,
    state: String,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    url: String,
    html_url: String,
    badge_url: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Asset {
    pub(crate) name: String,
    pub(crate) id: u64,
    #[serde(default)]
    pub(crate) browser_download_url: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Release {
    pub(crate) id: u64,
    pub(crate) tag_name: String,
    pub(crate) draft: bool,
    pub(crate) prerelease: bool,
    #[serde(default)]
    pub(crate) body: Option<String>,
    #[serde(default)]
    pub(crate) assets: Vec<Asset>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Repository {
    pub(crate) default_branch: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Object {
    pub(crate) sha: String,
    /// What it is, such as `commit`, or `tag` for an annotated tag.
    #[serde(default, rename = "type")]
    pub(crate) kind: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Reference {
    pub(crate) object: Object,
}

#[derive(Debug, Deserialize)]
pub(crate) struct WorkflowRuns {
    workflow_runs: Vec<WorkflowRun>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct WorkflowRun {
    pub(crate) status: String,
    #[serde(default)]
    pub(crate) conclusion: Option<String>,
    pub(crate) head_branch: String,
    pub(crate) head_sha: String,
    pub(crate) updated_at: DateTime<Utc>,
    #[serde(default)]
    pub(crate) jobs_url: Option<Url>,
    #[serde(default)]
    pub(crate) html_url: Option<Url>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Job {
    pub(crate) id: u64,
    pub(crate) name: String,
    pub(crate) status: String,
    #[serde(default)]
    pub(crate) conclusion: Option<String>,
    pub(crate) started_at: Option<DateTime<Utc>>,
    pub(crate) completed_at: Option<DateTime<Utc>>,
    pub(crate) html_url: Url,
}

#[derive(Debug, Deserialize)]
struct Jobs {
    jobs: Vec<Job>,
}

pub(crate) trait Paginate {
    /// The container of the item being paged.
    type Container: DeserializeOwned;

    /// The item being paged.
    type Item;

    /// Get the URL for the next page to request.
    fn url(&self) -> &Url;

    /// Get the initial page of responses.
    fn cached_page(&mut self) -> Option<Self::Container>;

    /// Advance the page count.
    fn next_page(&mut self) -> usize;

    /// Coerce the container into its interior items.
    fn to_items(container: Self::Container) -> Vec<Self::Item>;
}

pub(crate) struct PagedWorkflowRuns {
    url: Url,
    page: usize,
    first_page: Option<WorkflowRuns>,
}

impl PagedWorkflowRuns {
    fn new(url: Url, first_page: Option<WorkflowRuns>) -> Self {
        Self {
            url,
            page: 0,
            first_page,
        }
    }
}

impl Paginate for PagedWorkflowRuns {
    type Container = WorkflowRuns;
    type Item = WorkflowRun;

    #[inline]
    fn url(&self) -> &Url {
        &self.url
    }

    #[inline]
    fn cached_page(&mut self) -> Option<Self::Container> {
        self.first_page.take()
    }

    #[inline]
    fn next_page(&mut self) -> usize {
        let page = self.page.saturating_add(1);
        self.page = page;
        page
    }

    #[inline]
    fn to_items(container: Self::Container) -> Vec<Self::Item> {
        container.workflow_runs
    }
}

#[derive(Deserialize)]
pub(crate) struct Paged<T> {
    url: Url,
    page: usize,
    initial: Option<Vec<T>>,
    _marker: PhantomData<T>,
}

impl<T> Paged<T> {
    fn new(url: Url, initial: Vec<T>) -> Self {
        Self {
            url,
            page: 1,
            initial: Some(initial),
            _marker: PhantomData,
        }
    }
}

impl<T> Paginate for Paged<T>
where
    T: DeserializeOwned,
{
    type Container = Vec<T>;
    type Item = T;

    #[inline]
    fn url(&self) -> &Url {
        &self.url
    }

    #[inline]
    fn cached_page(&mut self) -> Option<Self::Container> {
        self.initial.take()
    }

    #[inline]
    fn next_page(&mut self) -> usize {
        let page = self.page.saturating_add(1);
        self.page = page;
        page
    }

    #[inline]
    fn to_items(container: Self::Container) -> Vec<Self::Item> {
        container
    }
}

/// Report `done` to `progress` now and then until `future` completes.
///
/// A request body is read by a task of the client rather than by `future`, so
/// what it does can't be reported from there.
async fn report_while<F>(done: &AtomicU64, mut progress: impl FnMut(u64), future: F) -> F::Output
where
    F: Future,
{
    let mut future = pin!(future);
    let mut interval = tokio::time::interval(PROGRESS_INTERVAL);

    loop {
        tokio::select! {
            output = &mut future => {
                progress(done.load(Ordering::Relaxed));
                return output;
            }
            _ = interval.tick() => progress(done.load(Ordering::Relaxed)),
        }
    }
}

/// Helper method to construct a stream out of a body, which adds what has been
/// read from it to `sent`.
fn stream_body<I>(input: I, sent: Arc<AtomicU64>) -> impl Stream<Item = std::io::Result<Bytes>>
where
    I: 'static + AsyncRead + Send + Sync,
{
    async_stream::try_stream! {
        let mut input = pin!(input);
        let mut buf = [0u8; 8192];

        loop {
            let n = input.read(&mut buf).await?;

            if n == 0 {
                break;
            }

            yield Bytes::copy_from_slice(buf.get(..n).unwrap_or_default());
            sent.fetch_add(n as u64, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicU64;

    use futures_util::StreamExt;

    use super::{report_while, stream_body};

    #[tokio::test]
    async fn upload_reports_what_is_sent() {
        let input = vec![7u8; 20_000];
        let sent = Arc::new(AtomicU64::new(0));
        let mut reported = Vec::new();

        let read = report_while(&sent, |n| reported.push(n), async {
            let mut body = std::pin::pin!(stream_body(
                std::io::Cursor::new(input.clone()),
                sent.clone()
            ));
            let mut read = Vec::new();

            while let Some(chunk) = body.next().await {
                read.extend_from_slice(&chunk.unwrap());
            }

            read
        })
        .await;

        assert_eq!(read, input);
        assert_eq!(reported.last(), Some(&20_000));
        assert!(reported.is_sorted(), "{reported:?}");
    }
}
