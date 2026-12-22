use std::path::{Path, PathBuf};
use std::process::Stdio;

use fanfare::Scope;

use crate::process::Command;

use super::runner;

/// The target directory cargo builds into.
///
/// This asks cargo, since a workspace, `CARGO_TARGET_DIR` and the
/// `build.target-dir` setting all change it, and falls back to `target` in
/// the manifest directory.
pub(crate) fn target_dir(scope: &Scope, manifest_dir: &Path) -> PathBuf {
    let output = Command::new("cargo")
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .lookup()
        .current_dir(manifest_dir)
        .stderr(Stdio::null())
        .output(scope);

    if let Ok(output) = output
        && output.status.success()
        && let Ok(metadata) = runner::decode_metadata(&output.stdout)
    {
        return PathBuf::from(metadata.target_directory);
    }

    manifest_dir.join("target")
}
