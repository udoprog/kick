//! Checks the crate names given to a command against the selected repos.

use std::collections::BTreeSet;

use crate::cli::with_repos::repo_label;
use crate::ctxt::Ctxt;
use crate::error::{Context, Error, Message, Result};
use crate::model::Repo;

/// Fail unless every one of the given names is a crate in one of the repos.
///
/// The `released` crates also have to be published, or share a version group
/// with one which is unless `no_group` is set. Otherwise naming them has no
/// effect.
pub(super) fn check<'a>(
    cx: &Ctxt<'_>,
    released: impl IntoIterator<Item = &'a str>,
    others: impl IntoIterator<Item = &'a str>,
    no_group: bool,
) -> Result<()> {
    let mut unpublished = released.into_iter().collect::<BTreeSet<_>>();
    let mut unknown = unpublished.clone();
    unknown.extend(others);

    if unknown.is_empty() {
        return Ok(());
    }

    // A repo which can't be read might have the crates which are missing.
    let mut unread = None;

    for repo in cx.repos() {
        let found = find(cx, repo, no_group, &mut unknown, &mut unpublished)
            .with_context(|| Message::RelativePath(repo_label(cx, repo.path())));

        if let Err(error) = found {
            unread.get_or_insert(error);
        }
    }

    let message = if !unknown.is_empty() {
        Message::UnknownCrates {
            names: join(&unknown),
        }
    } else if !unpublished.is_empty() {
        Message::UnpublishedCrates {
            names: join(&unpublished),
        }
    } else {
        return Ok(());
    };

    match unread {
        Some(error) => Err(error).context(message),
        None => Err(Error::new(message)),
    }
}

/// Remove the crates of `repo` from `unknown`, and those which can be released
/// from `unpublished`.
fn find(
    cx: &Ctxt<'_>,
    repo: &Repo,
    no_group: bool,
    unknown: &mut BTreeSet<&str>,
    unpublished: &mut BTreeSet<&str>,
) -> Result<()> {
    let Some(workspace) = repo.try_workspace(cx)? else {
        return Ok(());
    };

    let mut published = BTreeSet::new();

    for manifest in workspace.manifests() {
        let Some(package) = manifest.as_package() else {
            continue;
        };

        let name = package.name()?;
        unknown.remove(name);

        if package.is_publish(workspace) {
            unpublished.remove(name);
            published.insert(name);
        }
    }

    if no_group {
        return Ok(());
    }

    for group in cx.config.version_groups(repo) {
        if group.crates.iter().any(|c| published.contains(c.as_str())) {
            for name in &group.crates {
                unpublished.remove(name.as_str());
            }
        }
    }

    Ok(())
}

fn join(names: &BTreeSet<&str>) -> String {
    names
        .iter()
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>()
        .join(", ")
}
