mod progress;

use std::num::NonZeroU32;
use std::str;
use std::sync::atomic::AtomicBool;

use bstr::{BStr, BString};
use gix::protocol::handshake::Ref;
use gix::remote::fetch::refmap::Source;
use gix::{ObjectId, Repository};

use crate::error::{Context, Message, Result};

pub(crate) use self::progress::{Fetch, fetch};

/// Sync the local repo by fetching the specified refspecs, reporting to
/// `progress`.
pub(crate) fn sync(
    repo: &Repository,
    url: &str,
    refspecs: &[BString],
    open: bool,
    progress: &mut Fetch,
) -> Result<Vec<(BString, ObjectId)>> {
    let mut remote = repo
        .find_fetch_remote(Some(BStr::new(url)))
        .context(Message::GixFindFetchRemote)?;

    if open {
        remote = remote.with_fetch_tags(gix::remote::fetch::Tags::None);
    }

    remote = remote
        .with_refspecs(refspecs, gix::remote::Direction::Fetch)
        .with_context(|| Message::GixConfigureRefspecs {
            url: url.to_owned(),
        })?;

    let options = gix::remote::ref_map::Options::default();

    let shallow = NonZeroU32::new(1)
        .map(gix::remote::fetch::Shallow::DepthAtRemote)
        .unwrap_or(gix::remote::fetch::Shallow::NoChange);

    let should_interrupt = AtomicBool::new(false);

    let connect = remote
        .connect(gix::remote::Direction::Fetch)
        .with_context(|| Message::GixConnect {
            url: url.to_owned(),
        })?;

    let outcome = connect
        .prepare_fetch(&mut *progress, options)
        .with_context(|| Message::GixPrepareFetch {
            url: url.to_owned(),
        })?
        .with_shallow(shallow)
        .receive(&mut *progress, &should_interrupt)
        .with_context(|| Message::GixFetch {
            url: url.to_owned(),
        })?;

    let mut output = Vec::new();

    for mapping in outcome.ref_map.mappings {
        let Source::Ref(r) = mapping.remote else {
            continue;
        };

        match r {
            Ref::Direct {
                full_ref_name,
                object,
            } => {
                output.push((full_ref_name, object));
            }
            Ref::Peeled {
                full_ref_name,
                object,
                ..
            } => {
                output.push((full_ref_name, object));
            }
            other => {
                tracing::warn!("Unexpected ref: {:?}", other);
            }
        }
    }

    Ok(output)
}

/// List the names of the tags and branches of the remote at `url`, without
/// fetching any objects.
///
/// `repo` is only used to configure the connection and is never written to.
pub(crate) fn ls_refs(repo: &Repository, url: &str) -> Result<Vec<BString>> {
    let refspecs = [
        BString::from("+refs/heads/*:refs/remotes/origin/*"),
        BString::from("+refs/tags/*:refs/tags/*"),
    ];

    let remote = repo
        .remote_at(BStr::new(url))
        .context(Message::GixMakeRemote)?
        .with_fetch_tags(gix::remote::fetch::Tags::None)
        .with_refspecs(refspecs, gix::remote::Direction::Fetch)
        .with_context(|| Message::GixConfigureRefspecs {
            url: url.to_owned(),
        })?;

    let connect = remote
        .connect(gix::remote::Direction::Fetch)
        .with_context(|| Message::GixConnect {
            url: url.to_owned(),
        })?;

    let (ref_map, _) = connect
        .ref_map(
            gix::progress::Discard,
            gix::remote::ref_map::Options::default(),
        )
        .with_context(|| Message::GixRefMap {
            url: url.to_owned(),
        })?;

    let mut output = Vec::new();

    for r in &ref_map.remote_refs {
        let (name, _, _) = r.unpack();

        if name.starts_with(b"refs/heads/") || name.starts_with(b"refs/tags/") {
            output.push(name.to_owned());
        }
    }

    Ok(output)
}
