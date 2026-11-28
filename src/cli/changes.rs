use anyhow::{Context, Result, anyhow, bail};

use crate::changes::ChangesFile;
use crate::ctxt::Ctxt;
use crate::tilde::Tilde;

pub(crate) fn entry(cx: &Ctxt<'_>, changes: &ChangesFile) -> Result<()> {
    let Some(staged) = changes.load()? else {
        return Ok(());
    };

    for expected in staged.expected {
        cx.overlay.expect(expected);
    }

    for change in staged.changes {
        let what = change.change.to_string();
        cx.stage(change)
            .with_context(|| anyhow!("Staging: {what}"))?;
    }

    // NB: Every file the changes write was recorded when they were staged, a
    // file which was not means that they are being written somewhere else
    // than where they were computed, such as into the main checkout of a git
    // worktree they were staged in by an older version of kick.
    let unexpected = cx.overlay.unexpected();

    if staged.verified && !unexpected.is_empty() {
        let files = unexpected
            .iter()
            .map(|p| p.tilde().to_string())
            .collect::<Vec<_>>()
            .join(", ");

        bail!(
            "{}: Changes were not staged against {files}, run `kick check` again",
            changes.path.tilde()
        );
    }

    Ok(())
}
