use std::collections::HashMap;
use std::env;

use crate::error::{Context, Error, Message, Result};
use clap::Parser;
use fanfare::Scope;
use relative_path::RelativePathBuf;
use tokio::fs::File;

use crate::cli::WithRepos;
use crate::ctxt::Ctxt;
use crate::glob::Glob;
use crate::model::{Repo, RepoPath};
use crate::octokit;
use crate::release::ReleaseOpts;

#[derive(Default, Debug, Clone, Parser)]
pub(super) struct Opts {
    #[clap(flatten)]
    release: ReleaseOpts,
    /// SHA of Github commit.
    #[arg(long)]
    sha: Option<String>,
    /// Get sha from the specified environment variable.
    #[arg(long)]
    sha_from_env: Option<String>,
    /// The body of the release.
    #[arg(long)]
    body: Option<String>,
    /// Indicates if the new release is a draft.
    #[arg(long)]
    draft: bool,
    /// Pattern of release assets to upload, which can have the wildcards `*`,
    /// `**`, `?` and `[..]`.
    #[arg(long)]
    upload: Vec<RelativePathBuf>,
    /// Delete any existing releases.
    ///
    /// If this is not specified, then an existing release will instead be
    /// updated if necessary.
    #[arg(long)]
    delete: bool,
    /// Delete any existing assets before uploading new ones.
    #[arg(long)]
    delete_assets: bool,
    /// Get details from the GitHub action context.
    #[arg(long)]
    github_action: bool,
    /// Allow releasing more than one repo, by giving the phrase which is asked
    /// for without this option, like `release-3-repos`.
    #[arg(long, value_name = "WHAT")]
    allow_dangerous: Option<String>,
}

/// Fail if this would release more than one repo without being allowed to.
fn confirm(cx: &Ctxt<'_>, opts: &Opts) -> Result<()> {
    super::confirm(
        cx,
        opts.allow_dangerous.as_deref(),
        "create or update releases",
        |count| format!("release-{count}-repos"),
        |repo| {
            let mut details = vec![match opts.release.version(cx, repo) {
                Ok(version) => format!("tag {}", version.tag()),
                Err(..) => String::from("version can't be determined"),
            }];

            if opts.delete {
                details.push(String::from("deletes its existing release"));
            } else if opts.delete_assets {
                details.push(String::from("deletes its existing assets"));
            }

            details
        },
    )
}

pub(super) async fn entry(
    opts: &Opts,
    with_repos: &mut WithRepos<'_>,
    client: &octokit::Client,
) -> Result<()> {
    confirm(with_repos.cx(), opts)?;

    let sha_from_env = if opts.github_action {
        Some("GITHUB_SHA")
    } else {
        opts.sha_from_env.as_deref()
    };

    let local_env;

    let env_sha = 'done: {
        if let Some(sha) = opts.sha.as_deref() {
            break 'done Some(sha);
        };

        let Some(env) = sha_from_env else {
            break 'done None;
        };

        let Ok(s) = env::var(env) else {
            break 'done None;
        };

        local_env = s;

        tracing::info!("Using SHA from {env}={local_env}");
        Some(&local_env)
    };

    with_repos
        .run_async(
            "gh release",
            format_args!("Github API (release): {opts:?}"),
            async |scope, cx, repo| run(scope, cx, repo, opts, client, env_sha).await,
            |_| Ok(()),
        )
        .await?;

    Ok(())
}

#[tracing::instrument(skip_all)]
async fn run(
    scope: &Scope,
    cx: &Ctxt<'_>,
    repo: &Repo,
    opts: &Opts,
    client: &octokit::Client,
    env_sha: Option<&str>,
) -> Result<()> {
    let version = opts.release.version(cx, repo)?;
    // The tag keeps the crate or version group a version like `trug-0.1.4`
    // names, so the release is made for the tag being built.
    let name = version.tag();
    let prerelease = version.is_pre();

    let Some(path) = repo.repo() else {
        return Err(Message::GhNotGithubRepo.into());
    };

    // Before anything is changed, so that an invalid pattern has no effect.
    let root = cx.to_path(repo.path());

    let uploads = opts
        .upload
        .iter()
        .map(|upload| Glob::new(cx.fs, &root, upload))
        .collect::<Result<Vec<_>>>()?;

    let git_sha;

    let sha = match env_sha {
        Some(sha) => sha,
        None => {
            let git = cx.require_git()?;
            let dir = cx.to_path(repo.path());
            git_sha = git.rev_parse(scope, dir, "HEAD")?;
            tracing::debug!("Using HEAD commit from git (sha: {git_sha})");
            &git_sha
        }
    };

    tracing::debug! {
        owner = path.owner,
        name = path.name,
        name,
        sha,
        body = opts.body.as_deref(),
        prerelease,
        draft = opts.draft,
        "Creating release"
    };

    scope
        .step(format_args!("tagging {name}"))
        .run_async(async |scope| {
            let result = if cx.env.github_tag() == Some(name.as_str()) {
                "left alone since it is being built"
            } else {
                tag(client, path, &name, sha).await?
            };

            scope.result(result);
            Ok::<_, Error>(())
        })
        .await?;

    let mut release = scope
        .step("looking for an existing release")
        .run_async(|_| find_release(client, path, &name))
        .await?;

    if opts.delete
        && let Some(release) = release.take()
    {
        scope
            .step("deleting the existing release")
            .run_async(async |_| {
                client
                    .delete_release(path.owner, path.name, release.id)
                    .await
                    .with_context(|| Message::GhDeletingRelease { name: name.clone() })
            })
            .await?;
    }

    let release = if let Some(release) = release {
        let new_body = opts
            .body
            .as_deref()
            .is_some_and(|body| body != release.body.as_deref().unwrap_or_default());

        if release.draft != opts.draft || release.prerelease != prerelease || new_body {
            scope
                .step("updating the release")
                .run_async(|_| {
                    client.update_release(
                        path.owner,
                        path.name,
                        release.id,
                        &name,
                        &name,
                        opts.body.as_deref(),
                        prerelease,
                        opts.draft,
                    )
                })
                .await?
        } else {
            release
        }
    } else {
        scope
            .step("creating the release")
            .run_async(|_| {
                client.create_release(
                    path.owner,
                    path.name,
                    &name,
                    &name,
                    opts.body.as_deref(),
                    prerelease,
                    opts.draft,
                )
            })
            .await?
    };

    let mut existing = HashMap::new();

    if !opts.delete_assets {
        for asset in &release.assets {
            existing.insert(asset.name.clone(), asset.id);
        }
    } else if !release.assets.is_empty() {
        scope
            .step("deleting existing assets")
            .run_async(async |scope| {
                let total = release.assets.len();

                for (n, asset) in release.assets.iter().enumerate() {
                    scope.progress(n, total);
                    scope.activity(&asset.name);

                    client
                        .delete_release_asset(path.owner, path.name, asset.id)
                        .await
                        .with_context(|| Message::GhDeletingAsset {
                            name: asset.name.clone(),
                        })?;
                }

                scope.result(assets(total));
                Ok::<_, Error>(())
            })
            .await?;
    }

    let mut uploaded = 0usize;

    for glob in &uploads {
        for m in glob.matcher() {
            let m = m.with_context(|| Message::ListingDir(root.clone()))?;

            let Some(name) = m.file_name() else {
                tracing::warn!("Could not determine file name: {m}");
                continue;
            };

            let m = m.to_path(&root);

            #[allow(
                clippy::disallowed_methods,
                reason = "tokio reads the file while it is uploaded"
            )]
            let meta = tokio::fs::metadata(&m)
                .await
                .with_context(|| Message::ReadingMetadata(m.clone()))?;

            #[allow(
                clippy::disallowed_methods,
                reason = "tokio reads the file while it is uploaded"
            )]
            let f = File::open(&m)
                .await
                .with_context(|| Message::OpeningFile(m.clone()))?;

            if let Some(&asset_id) = existing.get(name) {
                scope
                    .step(format_args!("deleting existing {name}"))
                    .run_async(|_| client.delete_release_asset(path.owner, path.name, asset_id))
                    .await?;
            }

            let len = meta.len();

            scope
                .step(format_args!("uploading {name}"))
                .run_async(async |scope| {
                    client
                        .upload_release_asset(
                            path.owner,
                            path.name,
                            release.id,
                            name,
                            f,
                            len,
                            |sent| scope.progress_bytes(sent, len),
                        )
                        .await
                        .with_context(|| Message::GhUploadingAsset(m.clone()))?;

                    scope.result(fanfare::bytes(len));
                    Ok::<_, Error>(())
                })
                .await?;

            uploaded = uploaded.saturating_add(1);
        }
    }

    scope.result(if opts.upload.is_empty() {
        format!("released {name}")
    } else {
        format!("released {name} with {} uploaded", assets(uploaded))
    });

    Ok(())
}

/// Make the tag `name` point to `sha`, returning what was done.
async fn tag(
    client: &octokit::Client,
    path: RepoPath<'_>,
    name: &str,
    sha: &str,
) -> Result<&'static str> {
    let r#ref = format!("tags/{name}");

    let existing = client
        .git_ref_get(path.owner, path.name, &r#ref)
        .await
        .with_context(|| Message::GhGettingTag {
            git_ref: r#ref.clone(),
        })?;

    let Some(existing) = existing else {
        let r#ref = format!("refs/tags/{name}");

        client
            .git_ref_create(path.owner, path.name, &r#ref, sha)
            .await
            .with_context(|| Message::GhCreatingTag {
                git_ref: r#ref.clone(),
            })?;

        return Ok("created");
    };

    let mut object = existing.object;

    // An annotated tag is an object of its own, which has the commit or yet
    // another tag.
    while object.sha != sha && object.kind == "tag" {
        object = client
            .git_tag_get(path.owner, path.name, &object.sha)
            .await
            .and_then(|tag| tag.context(Message::GhMissingTagObject { sha: object.sha }))
            .with_context(|| Message::GhGettingTag {
                git_ref: r#ref.clone(),
            })?
            .object;
    }

    if object.sha == sha {
        return Ok("up to date");
    }

    client
        .git_ref_update(path.owner, path.name, &r#ref, sha, true)
        .await
        .with_context(|| Message::GhUpdatingTag {
            git_ref: r#ref.clone(),
        })?;

    Ok("moved")
}

/// Find the release of the tag `name`.
async fn find_release(
    client: &octokit::Client,
    path: RepoPath<'_>,
    name: &str,
) -> Result<Option<octokit::Release>> {
    let Some(mut releases) = client.releases(path.owner, path.name).await? else {
        return Ok(None);
    };

    while let Some(page) = client
        .next_page(&mut releases)
        .await
        .context(Message::GhDownloadingReleases)?
    {
        if let Some(release) = page.into_iter().find(|r| r.tag_name == name) {
            return Ok(Some(release));
        }
    }

    Ok(None)
}

fn assets(n: usize) -> String {
    let s = if n == 1 { "" } else { "s" };
    format!("{n} asset{s}")
}
