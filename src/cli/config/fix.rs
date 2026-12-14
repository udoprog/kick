//! `kick config fix`, which updates outdated configuration files.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use termcolor::StandardStream;

use crate::config;
use crate::ctxt::Paths;
use crate::error::{Context, Error, Message, Result};
use crate::global::{self, Global, Location};
use crate::manifest::{self, ManifestVersion};
use crate::templates::Templating;
use crate::tui;

use super::Cx;

pub(super) fn entry(
    cx: &Cx<'_>,
    global: &Global,
    scope: Option<Location<'_>>,
    dry_run: bool,
) -> Result<()> {
    let (files, mut failed) = match scope {
        Some(location) => (
            location.files().into_iter().map(Path::to_owned).collect(),
            0,
        ),
        None => outdated(cx, global)?,
    };

    let mut fixed = 0;

    for path in &files {
        match fix(cx, global, path, dry_run) {
            Ok(true) => fixed += 1,
            Ok(false) => {}
            Err(error) => {
                tracing::error!("{}", error.display_chain());
                failed += 1;
            }
        }
    }

    if failed > 0 {
        return Err(Error::new(Message::ManifestUpdateFailed { count: failed }));
    }

    if fixed == 0 {
        println!(
            "Every configuration file is up to date (version {})",
            ManifestVersion::LATEST
        );
    }

    Ok(())
}

/// The outdated files among the ones which are loaded from the current
/// directory, and how many of them could not be loaded.
fn outdated(cx: &Cx<'_>, global: &Global) -> Result<(BTreeSet<PathBuf>, usize)> {
    let (root, _, provides_repos) =
        crate::cli::find_root(cx.current_dir, Some(cx.home), Some(global));

    // NB: The root is relative to the current directory if it is above it. Files
    // are updated by their absolute path, so without a current directory.
    let root = global::normalize(&cx.current_dir.join(root));

    let mut global = global.clone();
    global.provides_repos = provides_repos;

    let paths = Paths {
        root: &root,
        current: None,
        config: cx.config.parent(),
        cache: None,
        redirect: None,
        home: Some(cx.home),
    };

    let templating = Templating::new()?;
    let defaults = config::defaults();
    let loaded = config::load_all_with(paths, &templating, &defaults, Some(&global));

    for error in &loaded.errors {
        tracing::error!("{}", error.display_chain());
    }

    let files = loaded
        .sources
        .iter()
        .filter(|source| source.is_outdated())
        .map(|source| global::normalize(&source.path))
        .collect();

    Ok((files, loaded.errors.len()))
}

/// Update the configuration file at `path`, returning whether it changed.
fn fix(cx: &Cx<'_>, global: &Global, path: &Path, dry_run: bool) -> Result<bool> {
    let files = manifest::fix::update(path, Some(cx.home))?;

    if files.is_empty() {
        return Ok(false);
    }

    if dry_run {
        let mut o = StandardStream::stdout(tui::color_choice());

        for file in &files {
            let source = fs::read_to_string(&file.path)
                .with_context(|| Message::ReadingFile(file.path.clone()))?;

            crate::changes::write_update(&mut o, &file.path, &source, &file.content)
                .context(Message::WritingOutput)?;
        }

        return Ok(true);
    }

    // NB: The configuration file is written last, so that it is still outdated
    // if a template can't be written.
    for file in files.iter().rev() {
        fs::write(&file.path, &file.content)
            .with_context(|| Message::WritingFile(file.path.clone()))?;
    }

    println!(
        "Updated {} to version {}",
        global::display(cx.home, path),
        ManifestVersion::LATEST
    );

    for file in &files[1..] {
        println!(
            "Converted template {}",
            global::display(cx.home, &file.path)
        );
    }

    // NB: Templates might be kept somewhere else.
    if let Some(location) = global.location_of(path) {
        let templates = files[1..]
            .iter()
            .map(|file| file.path.as_path())
            .filter(|path| path.starts_with(location.dir()))
            .collect::<Vec<_>>();

        super::commit_files(cx, path, &templates, "kick config fix")?;
    }

    Ok(true)
}
