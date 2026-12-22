use std::cell::RefCell;
use std::env;
use std::iter::Peekable;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};

use crate::error::{Context, Error, Message, Result};
use fanfare::Scope;
use pulldown_cmark::{Event, HeadingLevel, LinkType, Options, Parser, Tag, TagEnd};
use relative_path::RelativePath;
use reqwest::Url;
use semver::VersionReq;
use serde::Serialize;

use crate::cargo::{self, DEPENDENCIES, Manifest};
use crate::changes::{Change, Warning};
use crate::cli::deps::{self, LockedPackage};
use crate::config::ConfigBadge;
use crate::ctxt::Ctxt;
use crate::file::{File, Lines};
use crate::model::{Repo, RepoParams};
use crate::process::Command;
use crate::urls::Urls;
use crate::workspace::Crates;

mod cfg;
mod items;
mod links;
mod registry;

/// Name of README to generate.
pub(crate) const README_MD: &str = "README.md";

/// Marker that is put into the generated header to indicate when it ends.
const HEADER_MARKER: &str = "<!--- header -->";

struct Readme<'a, 'outer> {
    scope: &'a Scope,
    repo: &'a Repo,
    readme_path: &'a RelativePath,
    entry: &'a RelativePath,
    params: &'a RepoParams<'a>,
    urls: &'outer mut Urls,
    crates: &'a Crates,
    manifest: &'a Manifest,
    docs: links::DocsRs<'a>,
    do_readme: bool,
    do_lib: bool,
    primary: bool,
}

/// Perform readme change.
pub(crate) fn build(
    scope: &Scope,
    cx: &Ctxt<'_>,
    manifest_dir: &RelativePath,
    repo: &Repo,
    crates: &Crates,
    manifest: &Manifest,
    params: &RepoParams<'_>,
    urls: &mut Urls,
    do_readme: bool,
    do_lib: bool,
    primary: bool,
) -> Result<()> {
    let readme_path = manifest_dir.join(README_MD);

    let entry = 'entry: {
        for entry in manifest.entries() {
            if cx.to_path(&entry).is_file() {
                break 'entry entry;
            }
        }

        return Err(Message::ReadmeMissingEntrypoint {
            dir: cx.display(manifest_dir).to_string(),
        }
        .into());
    };

    let package = manifest.as_package();
    let lib_name = manifest
        .lib()
        .and_then(|lib| lib.get("name"))
        .and_then(|name| name.as_str());

    let crate_ident = if manifest.lib().is_some() || entry.file_name() == Some("lib.rs") {
        lib_name
            .or_else(|| package.and_then(|p| p.name().ok()))
            .map(|name| name.replace('-', "_"))
    } else {
        None
    };

    let docs = links::DocsRs {
        package: package.and_then(|p| p.name().ok()),
        crate_ident,
        entry: &entry,
        deps: dependency_crates(cx, crates, manifest)?,
        features: Some(Rc::new(manifest.docs_rs_features())),
        std: rust_src(scope).cloned(),
        edition: package.and_then(|p| {
            if p.inherits_edition() {
                crates
                    .workspaces()
                    .find_map(|(_, w)| w.package_edition())
                    .map(str::to_owned)
            } else {
                p.edition().map(str::to_owned)
            }
        }),
    };

    let mut readme = Readme {
        scope,
        repo,
        readme_path: &readme_path,
        entry: &entry,
        params,
        urls,
        crates,
        manifest,
        docs,
        do_readme,
        do_lib,
        primary,
    };

    validate(cx, &mut readme).with_context(|| Message::ReadmeChange {
        path: readme_path.to_string(),
    })?;
    Ok(())
}

/// The `library` directory of the `rust-src` component of the active
/// toolchain, holding the sources of `std`, `core` and `alloc`, if it is
/// installed.
fn rust_src(scope: &Scope) -> Option<&'static PathBuf> {
    toolchain(scope).library.as_ref()
}

/// What is known of the active toolchain.
struct Toolchain {
    /// The sysroot which `rustc` reported.
    sysroot: Option<PathBuf>,
    /// The `library` directory of its `rust-src` component, if installed.
    library: Option<PathBuf>,
}

/// The active toolchain. Found once, by asking `rustc` for its sysroot.
fn toolchain(scope: &Scope) -> &'static Toolchain {
    static TOOLCHAIN: OnceLock<Toolchain> = OnceLock::new();

    TOOLCHAIN.get_or_init(|| {
        let sysroot = sysroot(scope);

        let library = sysroot.as_ref().and_then(|sysroot| {
            let library = sysroot.join("lib/rustlib/src/rust/library");

            ["std", "core", "alloc"]
                .iter()
                .all(|name| library.join(name).join("src/lib.rs").is_file())
                .then_some(library)
        });

        Toolchain { sysroot, library }
    })
}

/// The sysroot of the active toolchain, as `rustc --print sysroot` reports it.
fn sysroot(scope: &Scope) -> Option<PathBuf> {
    let rustc = env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());

    let output = Command::new(rustc)
        .args(["--print", "sysroot"])
        .lookup()
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output(scope)
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let sysroot = String::from_utf8(output.stdout).ok()?;
    Some(PathBuf::from(sysroot.trim()))
}

/// How to install the `rust-src` component for the toolchain at `sysroot`.
/// A rustup toolchain lives in a directory named after it under
/// `toolchains`, which names it to `rustup`.
fn rust_src_hint(sysroot: Option<&Path>) -> String {
    let toolchain = sysroot.and_then(|sysroot| {
        let parent = sysroot.parent()?;

        if parent.file_name()? != "toolchains" {
            return None;
        }

        sysroot.file_name()?.to_str()
    });

    let command = match toolchain {
        Some(name) => format!("rustup component add rust-src --toolchain {name}"),
        None => "rustup component add rust-src".to_owned(),
    };

    format!(
        "the `rust-src` component of the toolchain is not installed, so links into `std`, `core` and `alloc` beyond the prelude and common types cannot be resolved; install it with `{command}`"
    )
}

/// The crate name of the library of a package.
fn lib_ident(manifest: &Manifest) -> Option<String> {
    let name = manifest
        .lib()
        .and_then(|lib| lib.get("name"))
        .and_then(|name| name.as_str());

    let name = match name {
        Some(name) => name,
        None => manifest.as_package()?.name().ok()?,
    };

    Some(name.replace('-', "_"))
}

/// The dependencies of a package whose sources are available: workspace
/// members, `path` dependencies, and registry dependencies unpacked in the
/// cargo registry cache. The dependencies of dependencies are read by
/// [`CtxtSources`] when a re-export leads into them.
fn dependency_crates(
    cx: &Ctxt<'_>,
    crates: &Crates,
    manifest: &Manifest,
) -> Result<Vec<links::Dep>> {
    let mut sets = Vec::new();
    sets.extend(manifest.dependencies(crates));
    sets.extend(
        manifest
            .target_dependencies(crates, DEPENDENCIES)
            .into_iter()
            .map(|(_, deps)| deps),
    );

    let mut deps = Vec::<links::Dep>::new();
    let mut lock = None;

    for set in sets {
        for dep in set.iter() {
            let package = dep.package()?;
            let package = *package;

            let opened;

            let member = match dep.local_path() {
                Some(path) => {
                    let path = manifest.dir().join_normalized(path).join("Cargo.toml");

                    match crates.manifests().find(|m| m.path() == path) {
                        Some(member) => Some(member),
                        None => {
                            opened = cargo::open(cx, &path)?;

                            if opened.is_none() {
                                continue;
                            }

                            opened.as_ref()
                        }
                    }
                }
                None => crates.packages().find(|m| {
                    m.as_package()
                        .and_then(|p| p.name().ok())
                        .is_some_and(|name| name == package)
                }),
            };

            let (crate_name, root, entry, path) = match member {
                Some(member) => {
                    let Some(crate_name) = lib_ident(member) else {
                        continue;
                    };

                    let Some(entry) = member.entries().into_iter().find(|entry| {
                        (entry.file_name() == Some("lib.rs") || member.lib().is_some())
                            && cx.to_path(entry).is_file()
                    }) else {
                        continue;
                    };

                    (crate_name, None, entry, Some(member.path().to_owned()))
                }
                None => {
                    let lock = match &mut lock {
                        Some(lock) => lock,
                        None => lock.insert(read_lock(cx, manifest)?),
                    };

                    let Some(source) = registry_source(lock, package, dep.version()?)? else {
                        continue;
                    };

                    (source.crate_name, Some(source.root), source.entry, None)
                }
            };

            // A renamed dependency is known by the key it is declared under.
            let ident = if dep.key() != package {
                dep.key().replace('-', "_")
            } else {
                crate_name.clone()
            };

            if deps.iter().any(|d| d.ident == ident) {
                continue;
            }

            deps.push(links::Dep {
                ident,
                package: package.to_owned(),
                crate_name,
                root,
                entry,
                manifest: path,
            });
        }
    }

    Ok(deps)
}

/// The registry packages of the `Cargo.lock` of the workspace a manifest
/// belongs to, found in its directory or the closest parent with one.
fn read_lock(cx: &Ctxt<'_>, manifest: &Manifest) -> Result<Vec<LockedPackage>> {
    let mut dir = Some(manifest.dir());

    while let Some(current) = dir {
        let path = cx.to_path(current.join("Cargo.lock"));

        if path.is_file() {
            return Ok(deps::read_lock(&path)?.unwrap_or_default());
        }

        dir = current.parent();
    }

    Ok(Vec::new())
}

/// Find the sources of the registry package `name` in the cargo registry
/// cache, preferring the version locked in `lock`.
fn registry_source(
    lock: &[LockedPackage],
    name: &str,
    requirement: Option<&str>,
) -> Result<Option<registry::Source>> {
    let Some(home) = registry::cargo_home() else {
        return Ok(None);
    };

    let requirement = requirement.and_then(|r| VersionReq::parse(r).ok());

    let locked = lock
        .iter()
        .filter(|p| p.name == name)
        .map(|p| &p.version)
        .collect::<Vec<_>>();

    registry::find(&home, name, requirement.as_ref(), &locked)
}

#[derive(Default)]
struct MarkdownChecks {
    line_offset: usize,
    toplevel_headings: Vec<(Arc<File>, Range<usize>)>,
    missing_preceeding_br: Vec<(Arc<File>, Range<usize>)>,
}

/// Render badges, leaving out the ones whose condition does not hold.
fn render_badges<'a>(
    badges: impl Iterator<Item = &'a ConfigBadge>,
    params: &RepoParams<'_>,
) -> Result<Vec<BadgeParams>> {
    let mut out = Vec::new();

    for badge in badges {
        if !badge.applies(params)? {
            continue;
        }

        out.push(BadgeParams {
            markdown: badge.markdown(params)?,
            html: badge.html(params)?,
        });
    }

    Ok(out)
}

/// Validate the current model.
fn validate(cx: &Ctxt<'_>, rm: &mut Readme<'_, '_>) -> Result<()> {
    if !cx.is_file(&cx.to_path(rm.readme_path)) {
        cx.warning(Warning::MissingReadme {
            path: rm.readme_path.to_owned(),
        });
    }

    if !cx.is_file(&cx.to_path(rm.entry)) {
        return Ok(());
    }

    let lib_badges = render_badges(cx.config.lib_badges(rm.repo.path()), rm.params)?;

    let wordmark = match cx.config.wordmark(rm.repo) {
        Some(wordmark) if rm.primary => Some(WordmarkParams {
            markdown: wordmark.markdown(rm.params)?,
            html: wordmark.html(rm.params)?,
        }),
        _ => None,
    };

    let (file, lib_rs, comments) = process_lib_rs(cx, rm, wordmark.as_ref(), &lib_badges)?;

    if rm.do_lib && *file != *lib_rs {
        cx.change(Change::UpdateLib {
            path: rm.entry.to_owned(),
            lib: lib_rs,
        })?;
    }

    let checks = markdown_checks(rm, &file)?;

    for (file, range) in checks.toplevel_headings {
        cx.warning(Warning::ToplevelHeadings {
            path: rm.entry.to_owned(),
            file,
            range,
            line_offset: checks.line_offset,
        });
    }

    for (file, range) in checks.missing_preceeding_br {
        cx.warning(Warning::MissingPreceedingBr {
            path: rm.entry.to_owned(),
            file,
            range,
            line_offset: checks.line_offset,
        });
    }

    let readme_badges = render_badges(cx.config.readme_badges(rm.repo.path()), rm.params)?;

    let comments = rewrite_links(cx, rm, &comments)?;

    let readme_from_lib_rs =
        readme_from_lib_rs(cx, rm, &comments, wordmark.as_ref(), &readme_badges)?;

    let path = cx.to_path(rm.readme_path);

    let readme = match cx.read_path_to_string(&path)? {
        Some(string) => File::from_string(string),
        None => File::new(),
    };

    if rm.do_readme && readme != readme_from_lib_rs {
        cx.change(Change::UpdateReadme {
            path: rm.readme_path.to_owned(),
            readme: Arc::new(readme_from_lib_rs),
        })?;
    }

    Ok(())
}

/// Test if line is a badge comment.
fn is_badge_comment(c: &str) -> bool {
    let c = c.trim();

    if c == "<div align=\"center\">" || c == "</div>" {
        return true;
    }

    if c.starts_with("[<img ") && c.ends_with(')') {
        return true;
    }

    if c.starts_with("[![") && c.ends_with(')') {
        return true;
    }

    if c.starts_with("<a href") && c.ends_with("</a>") {
        return true;
    }

    false
}

/// Test if line is a standalone image, such as a wordmark.
fn is_image_comment(c: &str) -> bool {
    let c = c.trim();
    c.starts_with("<img ") && c.ends_with('>')
}

/// Test if the line is part of the generated header.
fn is_header_comment(c: &str, wordmark: bool) -> bool {
    is_badge_comment(c) || (wordmark && is_image_comment(c))
}

/// Skip over the generated header, including blank lines which separate parts
/// of it such as the wordmark and the badges.
fn skip_header(lines: &mut Peekable<Lines<'_>>, wordmark: bool) {
    loop {
        let mut ahead = lines.clone();

        while ahead
            .peek()
            .and_then(|line| line.as_rust_comment())
            .is_some_and(|line| line.trim().is_empty())
        {
            ahead.next();
        }

        let Some(line) = ahead.peek().and_then(|line| line.as_rust_comment()) else {
            break;
        };

        if !is_header_comment(line, wordmark) {
            break;
        }

        ahead.next();
        *lines = ahead;
    }
}

/// Replace the generated header at the start of `source_lines` with the
/// wordmark and badges, separated from the body by a blank line.
fn write_header(
    lib_rs: &mut File,
    source_lines: &mut Peekable<Lines<'_>>,
    wordmark: Option<&WordmarkParams>,
    badges: &[BadgeParams],
) {
    skip_header(source_lines, wordmark.is_some());

    let has_badges = badges.iter().any(|b| b.markdown.is_some());

    if let Some(wordmark) = wordmark {
        lib_rs.line(format_args!("//! {}", wordmark.markdown));

        if has_badges {
            lib_rs.line("//!");
        }
    }

    for badge in badges {
        if let Some(markdown) = &badge.markdown {
            lib_rs.line(format_args!("//! {markdown}"));
        }
    }

    let has_header = wordmark.is_some() || has_badges;

    let body_follows = source_lines
        .peek()
        .and_then(|line| line.as_rust_comment())
        .is_some_and(|line| !line.trim().is_empty());

    if has_header && body_follows {
        lib_rs.line("//!");
    }
}

#[derive(Serialize)]
struct WordmarkParams {
    html: String,
    markdown: String,
}

#[derive(Serialize)]
struct BadgeParams {
    html: Option<String>,
    markdown: Option<String>,
}

#[derive(Serialize)]
struct TemplateParams<'a> {
    wordmark: Option<&'a WordmarkParams>,
    badges: &'a [BadgeParams],
    body: Option<&'a str>,
    header_marker: Option<&'a str>,
    #[serde(flatten)]
    params: &'a RepoParams<'a>,
}

#[derive(Serialize)]
struct ReadmeParams<'a> {
    body: Option<&'a str>,
    /// Never set, but templates can refer to it like the ones for `lib`.
    header_marker: Option<&'a str>,
    wordmark: Option<&'a WordmarkParams>,
    badges: &'a [BadgeParams],
    #[serde(flatten)]
    params: &'a RepoParams<'a>,
}

/// The documentation of the crate which goes into the README.
struct Comments {
    file: File,
    /// The line of the entrypoint which each line of `file` comes from.
    lines: Vec<usize>,
}

impl Comments {
    fn new() -> Self {
        Self {
            file: File::new(),
            lines: Vec::new(),
        }
    }

    fn push(&mut self, index: usize, line: &str) {
        self.file.line(line);
        self.lines.push(index);
    }
}

/// Process the lib rs.
fn process_lib_rs(
    cx: &Ctxt<'_>,
    rm: &Readme<'_, '_>,
    wordmark: Option<&WordmarkParams>,
    badges: &[BadgeParams],
) -> Result<(Arc<File>, Arc<File>, Comments)> {
    let path = cx.to_path(rm.entry);

    let source = cx
        .read_path_to_string(&path)?
        .with_context(|| Message::MissingFile(path))?;

    let source = File::from_string(source);

    let (lib_rs, comments) = if let Some(lib) = cx.config.lib(rm.repo) {
        let template = LibTemplate {
            render: |body: Option<&str>, header_marker: Option<&str>| {
                lib.render(&TemplateParams {
                    wordmark,
                    badges,
                    params: rm.params,
                    header_marker,
                    body,
                })
            },
            wordmark: wordmark.is_some(),
            badges: badges.iter().any(|b| b.markdown.is_some()),
        };

        template_lib_rs(&source, &template)?
    } else {
        default_lib_rs(&source, wordmark, badges)
    };

    Ok((
        Arc::new(source),
        Arc::new(File::from_string(lib_rs)),
        comments,
    ))
}

/// The crate documentation in the `//!` comments ahead of the first item.
#[derive(Default)]
struct Docs<'a> {
    /// The byte range of the leading comment, the first run of `//!` lines.
    range: Range<usize>,
    /// The index and text of each line in the leading comment.
    leading: Vec<(usize, &'a str)>,
    /// The ones which follow it, such as after an attribute.
    trailing: Vec<(usize, &'a str)>,
}

/// Find the crate documentation. This stops at the first line of code, so that
/// a `//!` line inside of a string literal is never taken for documentation.
fn find_docs(source: &File) -> Docs<'_> {
    let mut docs = Docs::default();
    let mut block_comment = false;
    let mut attribute = AttributeScan::default();
    let mut end = 0usize;

    let lines = source.as_str().split_inclusive('\n').zip(source.lines());

    for (index, (raw, line)) in lines.enumerate() {
        let start = end;
        end = end.saturating_add(raw.len());

        if block_comment {
            block_comment = !raw.contains("*/");
            continue;
        }

        if attribute.is_open() {
            attribute.line(raw);
            continue;
        }

        if let Some(text) = line.as_rust_comment() {
            if docs.leading.is_empty() {
                docs.range = start..end;
                docs.leading.push((index, text));
            } else if docs.range.end == start {
                docs.range.end = end;
                docs.leading.push((index, text));
            } else {
                docs.trailing.push((index, text));
            }

            continue;
        }

        let line = raw.trim();

        if line.starts_with("#![") {
            attribute.line(line);
        } else if line.starts_with("/*") {
            block_comment = !line.contains("*/");
        } else if !line.is_empty() && !line.starts_with("//") {
            break;
        }
    }

    docs
}

/// Finds the end of an attribute which can span several lines.
#[derive(Default)]
struct AttributeScan {
    depth: usize,
    string: bool,
}

impl AttributeScan {
    fn is_open(&self) -> bool {
        self.string || self.depth > 0
    }

    fn line(&mut self, line: &str) {
        let mut chars = line.chars();

        while let Some(c) = chars.next() {
            match c {
                '\\' if self.string => {
                    chars.next();
                }
                '"' => self.string = !self.string,
                '[' if !self.string => self.depth = self.depth.saturating_add(1),
                ']' if !self.string => self.depth = self.depth.saturating_sub(1),
                _ => {}
            }
        }
    }
}

/// Replace the leading comment of `source`, keeping everything around it.
fn replace_docs(source: &File, range: &Range<usize>, comment: &str) -> String {
    let source = source.as_str();
    let before = source.get(..range.start).unwrap_or_default();
    let after = source.get(range.end..).unwrap_or_default();

    let mut out = String::with_capacity(source.len().saturating_add(comment.len()));
    out.push_str(before);
    out.push_str(comment);

    if after.is_empty() {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push_str(newline(source));
        }
    } else {
        out.push_str(after);
    }

    out
}

/// The line ending which is used in `source`.
fn newline(source: &str) -> &'static str {
    match source.split_inclusive('\n').next() {
        Some(line) if line.ends_with("\r\n") => "\r\n",
        _ => "\n",
    }
}

/// Update the generated header of an entrypoint without a template.
fn default_lib_rs(
    source: &File,
    wordmark: Option<&WordmarkParams>,
    badges: &[BadgeParams],
) -> (String, Comments) {
    let docs = find_docs(source);

    let leading = source.as_str().get(docs.range.clone()).unwrap_or_default();
    let leading_file = File::from_string(leading.to_owned());
    let mut lines = leading_file.lines().peekable();

    let mut header = File::new();
    write_header(&mut header, &mut lines, wordmark, badges);
    let skipped = docs.leading.len().saturating_sub(lines.count());

    let mut comment = String::new();

    for line in header.lines() {
        comment.push_str(line.as_ref());
        comment.push_str(newline(source.as_str()));
    }

    comment.extend(leading.split_inclusive('\n').skip(skipped));

    let mut comments = Comments::new();

    for &(index, line) in docs.leading.iter().skip(skipped).chain(&docs.trailing) {
        comments.push(index, line.trim_end());
    }

    (replace_docs(source, &docs.range, &comment), comments)
}

/// Render the leading comment of an entrypoint with a template.
fn template_lib_rs<R>(source: &File, template: &LibTemplate<R>) -> Result<(String, Comments)>
where
    R: Fn(Option<&str>, Option<&str>) -> Result<String>,
{
    let docs = find_docs(source);

    let text = docs
        .leading
        .iter()
        .map(|&(_, line)| line)
        .collect::<Vec<_>>()
        .join("\n");

    let body = template.body(&text)?;
    let rendered = template.comment(&body)?;

    let mut comment = String::new();

    for line in rendered.lines() {
        comment.push_str("//!");

        if !line.is_empty() {
            comment.push(' ');
            comment.push_str(line);
        }

        comment.push_str(newline(source.as_str()));
    }

    let mut comments = Comments::new();

    let lines = docs.leading.iter().skip(body.line);

    for (&(index, _), line) in lines.zip(body.text.lines()) {
        comments.push(index, line);
    }

    for &(index, line) in &docs.trailing {
        comments.push(index, line);
    }

    Ok((replace_docs(source, &docs.range, &comment), comments))
}

/// Stands in for the body to find out what a template puts around it. These
/// are private use characters, which filters leave alone.
const BODY_PLACEHOLDER: &str = "\u{e000}\u{e001}\u{e000}";

/// The template of the leading comment.
struct LibTemplate<R> {
    /// Render the template with the given body and header marker.
    render: R,
    /// If there is a wordmark in the header.
    wordmark: bool,
    /// If there are badges in the header.
    badges: bool,
}

/// The part of a leading comment which is not generated.
struct Body<'a> {
    text: &'a str,
    /// The line of the leading comment it starts on.
    line: usize,
    /// If the header it was found after ends with a marker.
    marker: bool,
}

/// What a template puts around the body.
struct Layout {
    header: String,
    footer: String,
    /// If the template leaves out the body.
    omits_body: bool,
}

impl<R> LibTemplate<R>
where
    R: Fn(Option<&str>, Option<&str>) -> Result<String>,
{
    /// Render the template without surrounding blank lines, and with the
    /// header marker on a line of its own since markdown is not recognized on
    /// the line where an html comment ends.
    fn render(&self, body: Option<&str>, marker: bool) -> Result<String> {
        let marker = marker.then_some(HEADER_MARKER);
        let rendered = (self.render)(body, marker)?.replace("\r\n", "\n");
        let rendered = trim_blank_lines(&rendered);

        if let Some(marker) = marker
            && let Some((before, after)) = rendered.split_once(marker)
            && (before.is_empty() || before.ends_with('\n'))
            && !after.is_empty()
            && !after.starts_with('\n')
        {
            return Ok(format!("{before}{marker}\n{after}"));
        }

        Ok(rendered.to_owned())
    }

    fn layout(&self, marker: bool) -> Result<Layout> {
        let rendered = self.render(Some(BODY_PLACEHOLDER), marker)?;

        Ok(match rendered.split_once(BODY_PLACEHOLDER) {
            Some((header, footer)) => Layout {
                header: header.to_owned(),
                footer: footer.to_owned(),
                omits_body: false,
            },
            None => Layout {
                header: if rendered.is_empty() {
                    rendered
                } else {
                    format!("{rendered}\n\n")
                },
                footer: String::new(),
                omits_body: true,
            },
        })
    }

    /// Render the comment with the given body, which is kept even if the
    /// template leaves it out.
    fn comment(&self, body: &Body<'_>) -> Result<String> {
        if body.text.trim().is_empty() {
            return self.render(None, body.marker);
        }

        let layout = self.layout(true)?;

        if layout.omits_body {
            return Ok(format!("{}{}", layout.header, body.text));
        }

        self.render(Some(body.text), true)
    }

    /// Find the body of an existing comment, by removing what is known to be
    /// generated.
    fn body<'a>(&self, text: &'a str) -> Result<Body<'a>> {
        for marker in [false, true] {
            let empty = self.render(None, marker)?;

            if strip_header(text.trim_end(), &empty) == Some("") {
                let marker = marker && empty.contains(HEADER_MARKER);

                return Ok(Body {
                    text: "",
                    line: 0,
                    marker,
                });
            }
        }

        let marked = self.layout(true)?;

        let (rest, footer, marker) = if let Some(rest) = after_marker(text) {
            let separator = marked
                .header
                .split_once(HEADER_MARKER)
                .map(|(_, after)| after.strip_prefix('\n').unwrap_or(after))
                .unwrap_or_default();

            let rest = strip_header(rest, separator).unwrap_or(rest);
            (rest, marked.footer, true)
        } else if let Some(rest) = strip_header(text, &marked.header) {
            (rest, marked.footer, false)
        } else {
            let plain = self.layout(false)?;
            let empty = self.render(None, false)?;

            let rest = if let Some(rest) = strip_header(text, &plain.header) {
                rest
            } else if let Some(rest) = strip_header(text, &format!("{empty}\n"))
                && !empty.is_empty()
            {
                skip_blank_lines(rest)
            } else {
                self.skip_badges(text)
            };

            (rest, plain.footer, false)
        };

        // Blank lines around the whole comment are not kept when rendering.
        let rest = if rest.len() == text.len() {
            skip_blank_lines(rest)
        } else {
            rest
        };

        let start = text.len().saturating_sub(rest.len());

        let line = text.get(..start).unwrap_or_default().matches('\n').count();

        let rest = rest.trim_end();
        let text = rest.strip_suffix(&footer).unwrap_or(rest);

        Ok(Body { text, line, marker })
    }

    /// Skip over badges and a wordmark, if there are ones to replace them.
    fn skip_badges<'a>(&self, text: &'a str) -> &'a str {
        if !self.wordmark && !self.badges {
            return text;
        }

        let mut rest = text;

        loop {
            let ahead = skip_blank_lines(rest);
            let (line, after) = ahead.split_once('\n').unwrap_or((ahead, ""));

            if !is_header_comment(line, self.wordmark) {
                break;
            }

            rest = after;
        }

        if rest.len() == text.len() {
            return text;
        }

        skip_blank_lines(rest)
    }
}

/// The text after a header marker which comes before any heading.
fn after_marker(text: &str) -> Option<&str> {
    let mut rest = text;

    loop {
        if let Some(after) = rest.strip_prefix(HEADER_MARKER) {
            return Some(after.strip_prefix('\n').unwrap_or(after));
        }

        if rest.starts_with('#') {
            return None;
        }

        (_, rest) = rest.split_once('\n')?;
    }
}

/// Strip a rendered header from the start of `text`, disregarding whitespace
/// at the end of lines since editors remove it.
fn strip_header<'a>(text: &'a str, header: &str) -> Option<&'a str> {
    let mut rest = text;
    let mut lines = header.split('\n').peekable();

    while let Some(expected) = lines.next() {
        if lines.peek().is_none() {
            return rest.strip_prefix(expected);
        }

        let (line, after) = rest.split_once('\n')?;

        if line.trim_end() != expected.trim_end() {
            return None;
        }

        rest = after;
    }

    Some(rest)
}

fn skip_blank_lines(text: &str) -> &str {
    let mut rest = text;

    while let Some((line, after)) = rest.split_once('\n') {
        if !line.trim().is_empty() {
            break;
        }

        rest = after;
    }

    rest
}

/// Trim blank lines around `text`, but not the indentation of the first line
/// which has meaning in markdown.
fn trim_blank_lines(text: &str) -> &str {
    skip_blank_lines(text.trim_end())
}

/// Test if the specified file has toplevel headings.
fn markdown_checks(readme: &mut Readme<'_, '_>, file: &Arc<File>) -> Result<MarkdownChecks> {
    let mut comment = File::new();

    let mut initial = true;
    let mut checks = MarkdownChecks::default();

    for (offset, line) in file.lines().enumerate() {
        if initial {
            checks.line_offset = offset + 1;
        }

        if let Some(line) = line.as_rust_comment() {
            comment.line(line);
            initial = false;
        }
    }

    let file = Arc::new(comment.clone());

    let opts = Options::empty();

    let parser = Parser::new_ext(comment.as_str(), opts);
    let mut preceeding_newline = false;
    let mut block = 0u32;

    for (event, range) in parser.into_offset_iter() {
        match event {
            Event::Html(html) if html.trim() == "<br>" => {
                preceeding_newline = true;
                continue;
            }
            Event::Start(tag) => match tag {
                Tag::HtmlBlock => {
                    block += 1;
                }
                Tag::Heading { level, .. } => {
                    if !preceeding_newline {
                        checks
                            .missing_preceeding_br
                            .push((file.clone(), range.clone()));
                    }

                    if matches!(level, HeadingLevel::H1) {
                        checks.toplevel_headings.push((file.clone(), range.clone()));
                    }
                }
                Tag::Link {
                    link_type: LinkType::Autolink,
                    dest_url,
                    ..
                } => {
                    visit_url(readme, dest_url.as_ref(), &file, &range, &checks)?;
                }
                Tag::Link {
                    link_type: LinkType::Inline,
                    dest_url,
                    ..
                } => {
                    visit_url(readme, dest_url.as_ref(), &file, &range, &checks)?;
                }
                Tag::Link {
                    link_type: LinkType::Shortcut,
                    dest_url,
                    ..
                } => {
                    visit_url(readme, dest_url.as_ref(), &file, &range, &checks)?;
                }
                _ => {}
            },
            Event::End(TagEnd::HtmlBlock) => {
                block = block.saturating_sub(1);

                if preceeding_newline {
                    continue;
                }
            }
            _ => {}
        }

        preceeding_newline = false;
    }

    Ok(checks)
}

/// Insert an URL.
fn visit_url(
    readme: &mut Readme<'_, '_>,
    url: &str,
    file: &Arc<File>,
    range: &Range<usize>,
    checks: &MarkdownChecks,
) -> Result<()> {
    // Links to anchors do nothing, and intra-doc links are rewritten when the
    // README is generated.
    if url.starts_with('#') || links::is_item_link(url) {
        return Ok(());
    }

    let error = match str::parse::<Url>(url) {
        Ok(url) if matches!(url.scheme(), "http" | "https") => {
            readme.urls.insert(
                url,
                file.clone(),
                range.clone(),
                readme.entry,
                checks.line_offset,
            );

            return Ok(());
        }
        Ok(url) => Error::from(Message::UnsupportedUrlScheme {
            url: url.to_string(),
        }),
        Err(e) => Err::<(), _>(e)
            .with_context(|| Message::InvalidUrl {
                url: url.to_owned(),
            })
            .unwrap_err(),
    };

    readme.urls.insert_bad_url(
        url.to_owned(),
        error,
        file.clone(),
        range.clone(),
        readme.entry,
        checks.line_offset,
    );

    Ok(())
}

struct CtxtSources<'a, 'cx> {
    cx: &'a Ctxt<'cx>,
    crates: &'a Crates,
    /// The manifest of the documented package, whose `Cargo.lock` decides the
    /// versions of registry packages.
    manifest: &'a Manifest,
    lock: RefCell<Option<Vec<LockedPackage>>>,
}

impl CtxtSources<'_, '_> {
    /// The dependencies of a registry package unpacked in `root`.
    fn registry_dependencies(&self, root: &Path) -> Result<Vec<links::Dep>> {
        let requirements = registry::dependencies(root)?;

        if requirements.is_empty() {
            return Ok(Vec::new());
        }

        let mut lock = self.lock.borrow_mut();

        let lock = match &mut *lock {
            Some(lock) => lock,
            None => lock.insert(read_lock(self.cx, self.manifest)?),
        };

        let mut deps = Vec::new();

        for requirement in requirements {
            let Some(source) =
                registry_source(lock, &requirement.package, requirement.version.as_deref())?
            else {
                continue;
            };

            let ident = if requirement.key != requirement.package {
                requirement.key.replace('-', "_")
            } else {
                source.crate_name.clone()
            };

            deps.push(links::Dep {
                ident,
                package: requirement.package,
                crate_name: source.crate_name,
                root: Some(source.root),
                entry: source.entry,
                manifest: None,
            });
        }

        Ok(deps)
    }
}

impl links::Sources for CtxtSources<'_, '_> {
    fn read(&self, root: Option<&Path>, path: &RelativePath) -> Result<Option<String>> {
        match root {
            Some(root) => self.cx.read_path_to_string(&path.to_path(root)),
            None => self.cx.read_path_to_string(&self.cx.to_path(path)),
        }
    }

    fn dependencies(&self, dep: &links::Dep) -> Result<Vec<links::Dep>> {
        if let Some(root) = &dep.root {
            return self.registry_dependencies(root);
        }

        let Some(path) = &dep.manifest else {
            return Ok(Vec::new());
        };

        let opened;

        let member = match self.crates.manifests().find(|m| m.path() == path) {
            Some(member) => member,
            None => {
                opened = cargo::open(self.cx, path)?;

                let Some(opened) = &opened else {
                    return Ok(Vec::new());
                };

                opened
            }
        };

        dependency_crates(self.cx, self.crates, member)
    }
}

/// Rewrite intra-doc links in the crate documentation to docs.rs.
fn rewrite_links(cx: &Ctxt<'_>, rm: &Readme<'_, '_>, comments: &Comments) -> Result<File> {
    let sources = CtxtSources {
        cx,
        crates: rm.crates,
        manifest: rm.manifest,
        lock: RefCell::new(None),
    };

    let errors = match links::rewrite(comments.file.as_str(), &rm.docs, &sources) {
        Ok(rewritten) => return Ok(File::from_string(rewritten)),
        Err(errors) => errors,
    };

    let mut details = String::new();
    let rust_src = errors.iter().any(|error| error.rust_src);

    for error in errors {
        let (position, _) = comments.file.line_column(error.offset)?;

        let line = comments
            .lines
            .get(position.line)
            .map_or(0, |index| index.saturating_add(1));

        details.push_str(&format!(
            "\n  {}:{line}: `{}`: {}",
            rm.entry, error.link, error.reason
        ));
    }

    // Said once rather than for each link it would have resolved.
    let rust_src_hint = rust_src.then(|| rust_src_hint(toolchain(rm.scope).sysroot.as_deref()));

    Err(Message::ReadmeLinksRewriteFailed {
        details,
        rust_src_hint,
    }
    .into())
}

/// Generate a readme.
fn readme_from_lib_rs(
    cx: &Ctxt<'_>,
    rm: &mut Readme<'_, '_>,
    comments: &File,
    wordmark: Option<&WordmarkParams>,
    badges: &[BadgeParams],
) -> Result<File> {
    let mut body = File::new();

    let mut in_code_block = None::<(bool, String)>;

    for line in comments.lines() {
        match &in_code_block {
            Some((_, ticks)) if line.as_ref() == ticks => {
                in_code_block = None;
            }
            // Skip over rust comments.
            Some((true, _)) if line.as_ref().trim_start().starts_with("# ") => {
                continue;
            }
            // Detect a code block and store the ticks that it uses.
            None if (line.as_ref().starts_with("```") || line.as_ref().starts_with("~~~")) => {
                let (specs, ticks) = filter_code_block(line.as_ref());
                let is_rust = specs.iter().any(|item| item == "rust");
                let parts = specs.join(",");
                body.line(format_args!("{ticks}{parts}"));
                in_code_block = Some((is_rust, ticks));
                continue;
            }
            _ => {}
        }

        body.line(line);
    }

    let mut readme = if let Some(readme) = cx.config.readme(rm.repo) {
        let output = readme.render(&ReadmeParams {
            body: body.as_non_empty_str(),
            header_marker: None,
            wordmark,
            badges,
            params: rm.params,
        })?;

        let mut readme = File::new();

        for line in output.trim().lines() {
            readme.line(line);
        }

        readme
    } else {
        default_readme(rm.params.name(), &body, wordmark, badges)
    };

    readme.ensure_trailing_newline();
    Ok(readme)
}

/// Render the default README layout (without a custom template).
fn default_readme(
    name: &str,
    body: &File,
    wordmark: Option<&WordmarkParams>,
    badges: &[BadgeParams],
) -> File {
    let mut readme = File::new();
    readme.line(format!("# {name}"));

    if let Some(wordmark) = wordmark {
        readme.line("");
        readme.line(&wordmark.markdown);
    }

    if badges.iter().any(|b| b.markdown.is_some()) {
        readme.line("");

        for badge in badges {
            if let Some(markdown) = &badge.markdown {
                readme.line(format_args!("{markdown}"));
            }
        }
    }

    if body
        .lines()
        .next()
        .is_some_and(|line| !line.as_ref().trim().is_empty())
    {
        readme.line("");
    }

    for line in body.lines() {
        readme.line(line);
    }

    readme
}

/// Filter code block fragments.
fn filter_code_block(comment: &str) -> (Vec<String>, String) {
    let index = comment
        .find(|c| !(c == '`' || c == '~'))
        .unwrap_or(comment.len());

    let ticks = comment.get(..index).unwrap_or_default();
    let parts = comment.get(index..).unwrap_or_default();

    let mut out = Vec::new();

    for part in parts.split(',') {
        let part = part.trim();

        match part {
            "" | "no_run" | "should_panic" | "compile_fail" | "ignore" | "edition2018"
            | "edition2021" | "no_miri" => continue,
            _ => {}
        }

        out.push(part.to_owned());
    }

    if out.is_empty() {
        out.push(String::from("rust"));
    }

    (out, ticks.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rest(source: &str, wordmark: bool) -> String {
        let file = File::from_string(source.to_owned());
        let mut lines = file.lines().peekable();
        skip_header(&mut lines, wordmark);
        lines.map(|l| format!("{l}\n")).collect()
    }

    const BADGE: &str = "//! [<img alt=\"a\" src=\"b\" height=\"20\">](c)";
    const WORDMARK: &str = "//! <img alt=\"w\" src=\"w.svg\" height=\"64\">";

    #[test]
    fn skips_badges() {
        let source = format!("{BADGE}\n{BADGE}\n//!\n//! Body.\n");
        assert_eq!(rest(&source, false), "//!\n//! Body.\n");
    }

    #[test]
    fn keeps_image_without_wordmark() {
        let source = format!("{BADGE}\n{WORDMARK}\n//!\n//! Body.\n");
        assert_eq!(
            rest(&source, false),
            format!("{WORDMARK}\n//!\n//! Body.\n")
        );
    }

    #[test]
    fn skips_wordmark_and_duplicated_badges() {
        let source = format!("{BADGE}\n{WORDMARK}\n//!\n{BADGE}\n//!\n//! Body.\n");
        assert_eq!(rest(&source, true), "//!\n//! Body.\n");
    }

    fn header(source: &str, wordmark: bool) -> String {
        let file = File::from_string(source.to_owned());
        let mut lines = file.lines().peekable();
        let mut out = File::new();

        let wordmark = wordmark.then(|| WordmarkParams {
            html: String::new(),
            markdown: WORDMARK.trim_start_matches("//! ").to_owned(),
        });

        let badges = [BadgeParams {
            html: None,
            markdown: Some(BADGE.trim_start_matches("//! ").to_owned()),
        }];

        write_header(&mut out, &mut lines, wordmark.as_ref(), &badges);

        for line in lines {
            out.line(line.as_ref());
        }

        out.ensure_trailing_newline();
        out.as_str().to_owned()
    }

    #[test]
    fn header_separates_body_without_existing_badges() {
        assert_eq!(
            header("//! Body.\n", false),
            format!("{BADGE}\n//!\n//! Body.\n")
        );
    }

    #[test]
    fn header_keeps_single_separator() {
        assert_eq!(
            header(&format!("{BADGE}\n//!\n//! Body.\n"), false),
            format!("{BADGE}\n//!\n//! Body.\n")
        );
    }

    #[test]
    fn header_separates_wordmark_and_badges_from_body() {
        assert_eq!(
            header("//! Body.\n", true),
            format!("{WORDMARK}\n//!\n{BADGE}\n//!\n//! Body.\n")
        );
    }

    #[test]
    fn header_no_separator_before_code() {
        assert_eq!(
            header("use std::fs;\n", false),
            format!("{BADGE}\nuse std::fs;\n")
        );
    }

    /// The template of the example in the manual, cut down.
    const TEMPLATE: &str = "\
<br>
{{description}}
{% if body %}

<br>

{{header_marker -}}
{{body}}
{% endif %}
";

    const NO_MARKER: &str = "{{description}}\n{% if body %}\n\n<br>\n\n{{body}}\n{% endif %}\n";

    const DOCS: &str = "\
//! My carefully written documentation.
//!
//! More of it, with an example:
//!
//! ```
//! let a = 1;
//! ```
";

    #[derive(Serialize)]
    struct TestParams<'a> {
        description: &'a str,
        body: Option<&'a str>,
        header_marker: Option<&'a str>,
    }

    fn template(source: &str, template: &str, description: &str) -> (String, String) {
        template_with(source, template, description, false)
    }

    fn template_with(
        source: &str,
        template: &str,
        description: &str,
        badges: bool,
    ) -> (String, String) {
        let template = crate::templates::Templating::new()
            .unwrap()
            .compile(crate::manifest::ManifestVersion::LATEST, template)
            .unwrap();

        let template = LibTemplate {
            render: |body: Option<&str>, header_marker: Option<&str>| {
                template.render(&TestParams {
                    description,
                    body,
                    header_marker,
                })
            },
            wordmark: false,
            badges,
        };

        let run = |source: &str| {
            let source = File::from_string(source.to_owned());
            let (lib_rs, comments) = template_lib_rs(&source, &template).unwrap();

            let lines = source.lines().collect::<Vec<_>>();
            assert_eq!(comments.file.lines().count(), comments.lines.len());

            for (line, &index) in comments.file.lines().zip(&comments.lines) {
                let source = lines[index].as_rust_comment().unwrap();
                assert!(source.ends_with(line.as_ref()), "{source:?}: {line}");
            }

            (lib_rs, comments.file.as_str().to_owned())
        };

        let first = run(source);
        assert_eq!(run(&first.0), first, "a second run changes the output");
        first
    }

    fn without_template(source: &str) -> (String, String) {
        let run = |source: &str| {
            let source = File::from_string(source.to_owned());
            let (lib_rs, comments) = default_lib_rs(&source, None, &[]);
            (lib_rs, comments.file.as_str().to_owned())
        };

        let first = run(source);
        assert_eq!(run(&first.0), first, "a second run changes the output");
        first
    }

    fn doc_text(source: &str) -> String {
        let file = File::from_string(source.to_owned());
        let lines = file.lines().flat_map(|line| line.as_rust_comment());
        lines.collect::<File>().as_str().to_owned()
    }

    #[test]
    fn template_keeps_docs_without_heading_or_marker() {
        let source = format!("{DOCS}\npub fn f() {{}}\n");

        let (lib_rs, body) = template(&source, TEMPLATE, "Desc.");
        assert_eq!(
            lib_rs,
            format!(
                "//! <br>\n//! Desc.\n//!\n//! <br>\n//!\n//! {HEADER_MARKER}\n{DOCS}\npub fn f() {{}}\n"
            )
        );
        assert_eq!(body, doc_text(DOCS));

        let (lib_rs, body) = template(&source, NO_MARKER, "Desc.");
        assert_eq!(
            lib_rs,
            format!("//! Desc.\n//!\n//! <br>\n//!\n{DOCS}\npub fn f() {{}}\n")
        );
        assert_eq!(body, doc_text(DOCS));
    }

    #[test]
    fn template_keeps_prose_before_heading() {
        let docs = "//! Prose.\n//!\n//! # Heading\n//!\n//! More.\n";

        for source in [TEMPLATE, NO_MARKER] {
            let (lib_rs, body) = template(docs, source, "Desc.");
            assert!(lib_rs.ends_with(docs), "{lib_rs}");
            assert_eq!(body, doc_text(docs));
        }
    }

    #[test]
    fn template_replaces_outdated_header_with_marker() {
        let (old, _) = template(DOCS, TEMPLATE, "Old.");
        let (new, body) = template(&old, TEMPLATE, "New.");
        assert_eq!(new, old.replace("Old.", "New."));
        assert_eq!(body, doc_text(DOCS));

        // Blank lines after the marker belong to the template.
        let spaced = "{{description}}\n{{header_marker}}\n\n{{body}}\n";
        let (old, _) = template(DOCS, spaced, "Old.");
        let (new, _) = template(&old, spaced, "New.");
        assert_eq!(new, old.replace("Old.", "New."));
    }

    #[test]
    fn template_keeps_text_which_might_be_an_outdated_header() {
        let (old, _) = template("//! Body.\n", NO_MARKER, "Old.");
        let (new, _) = template(&old, NO_MARKER, "New.");
        assert_eq!(new, format!("//! New.\n//!\n//! <br>\n//!\n{old}"));
    }

    #[test]
    fn template_recognizes_header_without_body() {
        let (lib_rs, body) = template("pub fn f() {}\n", TEMPLATE, "Desc.");
        assert_eq!(lib_rs, "//! <br>\n//! Desc.\npub fn f() {}\n");
        assert_eq!(body, "");

        let source = "//! <br>\n//! Desc.\n//!\n//! Added.\n";
        let (lib_rs, body) = template(source, NO_MARKER, "<br>\nDesc.");
        assert_eq!(
            lib_rs,
            "//! <br>\n//! Desc.\n//!\n//! <br>\n//!\n//! Added.\n"
        );
        assert_eq!(body, "Added.");
    }

    #[test]
    fn template_keeps_footer_and_omitted_body() {
        let footer = "{{description}}\n\n{{body}}\n\nFooter.\n";
        let (lib_rs, body) = template("//! Body.\n", footer, "Desc.");
        assert_eq!(lib_rs, "//! Desc.\n//!\n//! Body.\n//!\n//! Footer.\n");
        assert_eq!(body, "Body.");

        let (lib_rs, body) = template("//! Body.\n", "{{description}}\n", "Desc.");
        assert_eq!(lib_rs, "//! Desc.\n//!\n//! Body.\n");
        assert_eq!(body, "Body.");
    }

    #[test]
    fn template_skips_badges_which_are_replaced() {
        let source = format!("{BADGE}\n//!\n//! Body.\n");
        let (lib_rs, body) = template_with(&source, NO_MARKER, "Desc.", true);
        assert_eq!(lib_rs, "//! Desc.\n//!\n//! <br>\n//!\n//! Body.\n");
        assert_eq!(body, "Body.");

        let (lib_rs, _) = template(&source, NO_MARKER, "Desc.");
        assert!(lib_rs.ends_with(&source), "{lib_rs}");
    }

    const CODE: &str = "\n\
pub const A: &str = \"keep trailing   \nspace\";  \r\n\
pub const B: &str = \"\n//! not documentation\n//! # Heading\n\";\n\n\t";

    #[test]
    fn code_is_copied_as_it_is() {
        let source = format!("{DOCS}{CODE}");

        assert_eq!(without_template(&source), (source.clone(), doc_text(DOCS)));
        assert_eq!(without_template(CODE), (CODE.to_owned(), String::new()));

        for text in [TEMPLATE, NO_MARKER] {
            let (lib_rs, body) = template(&source, text, "Desc.");
            assert!(lib_rs.ends_with(&source), "{lib_rs}");
            assert_eq!(body, doc_text(DOCS));

            let (lib_rs, body) = template(CODE, text, "Desc.");
            assert!(lib_rs.ends_with(&format!("//! Desc.\n{CODE}")), "{lib_rs}");
            assert_eq!(body, "");
        }
    }

    #[test]
    fn keeps_crlf_line_endings() {
        let source = "//! Body.\r\n//! More.\r\n\r\npub fn f() {}\r\n";
        assert_eq!(without_template(source).0, source);

        let (lib_rs, body) = template(source, NO_MARKER, "Desc.");
        assert_eq!(
            lib_rs,
            format!("//! Desc.\r\n//!\r\n//! <br>\r\n//!\r\n{source}")
        );
        assert_eq!(body, "Body.\nMore.");
    }

    #[test]
    fn finds_docs_after_license_and_attributes() {
        let before = "// License.\n/* More\n   of it. */\n\n#![cfg_attr(\n    docsrs,\n    doc = \"]\",\n    feature(doc_cfg)\n)]\n";
        let after = "\n#![no_std]\n//! Last.\nfn f() {}\n";
        let source = format!("{before}//! First.\n{after}");

        let expected = (source.clone(), "First.\nLast.".to_owned());
        assert_eq!(without_template(&source), expected);

        let (lib_rs, body) = template(&source, NO_MARKER, "Desc.");
        assert_eq!(
            lib_rs,
            format!("{before}//! Desc.\n//!\n//! <br>\n//!\n//! First.\n{after}")
        );
        assert_eq!(body, "First.\nLast.");
    }

    #[test]
    fn default_readme_separates_heading_from_body_without_badges() {
        let mut body = File::new();
        body.line("Say hello to the world.");
        let mut readme = default_readme("hello", &body, None, &[]);
        readme.ensure_trailing_newline();
        assert_eq!(readme.as_str(), "# hello\n\nSay hello to the world.\n");

        let wordmark = WordmarkParams {
            html: String::new(),
            markdown: WORDMARK.trim_start_matches("//! ").to_owned(),
        };
        let mut readme = default_readme("hello", &body, Some(&wordmark), &[]);
        readme.ensure_trailing_newline();
        assert_eq!(
            readme.as_str(),
            format!(
                "# hello\n\n{}\n\nSay hello to the world.\n",
                wordmark.markdown
            )
        );

        let badges = [BadgeParams {
            html: None,
            markdown: Some(BADGE.trim_start_matches("//! ").to_owned()),
        }];
        let mut readme = default_readme("hello", &body, None, &badges);
        readme.ensure_trailing_newline();
        assert_eq!(
            readme.as_str(),
            format!(
                "# hello\n\n{}\n\nSay hello to the world.\n",
                badges[0].markdown.as_deref().unwrap()
            )
        );

        let empty = File::new();
        let mut readme = default_readme("hello", &empty, None, &[]);
        readme.ensure_trailing_newline();
        assert_eq!(readme.as_str(), "# hello\n");
    }

    struct MapSources(&'static [(&'static str, &'static str)]);

    impl links::Sources for MapSources {
        fn read(&self, root: Option<&Path>, path: &RelativePath) -> Result<Option<String>> {
            let path = match root {
                Some(root) => path.to_logical_path(root).display().to_string(),
                None => path.as_str().to_owned(),
            };

            Ok(self
                .0
                .iter()
                .find(|(p, _)| *p == path)
                .map(|(_, s)| (*s).to_owned()))
        }

        fn dependencies(&self, _: &links::Dep) -> Result<Vec<links::Dep>> {
            Ok(Vec::new())
        }
    }

    const LIB_RS: &str = "\
pub struct Foo;
pub enum Color { Red }
pub trait Run {
    type Output;
    const LIMIT: usize = 1;
    fn run(&self) -> Self::Output;
    fn provided(&self) {}
    fn Output() {}
}
pub union Bits { a: u32 }
pub const fn make() {}
pub const LIMIT: u32 = 1;
pub static mut STATE: u32 = 0;
pub type Alias = u32;
pub mod a;
pub mod inline {}
pub fn twice() {}
pub mod twice {}

impl Foo {
    pub fn method(&self) {}
}

#[macro_export]
macro_rules! root {}
";

    const A_RS: &str = "\
pub mod b;
pub struct Bar { pub field: u32 }
";

    const B_RS: &str = "\
pub fn deep() {}
";

    const NESTED_RS: &str = "\
#[macro_export]
/// Docs.
macro_rules! nested {}
";

    const SOURCES: MapSources = MapSources(&[
        ("my-crate/src/lib.rs", LIB_RS),
        ("my-crate/src/a.rs", A_RS),
        ("my-crate/src/a/b/mod.rs", B_RS),
        ("my-crate/src/a/b/nested.rs", NESTED_RS),
    ]);

    const B_WITH_NESTED: MapSources = MapSources(&[
        ("my-crate/src/lib.rs", LIB_RS),
        ("my-crate/src/a.rs", A_RS),
        ("my-crate/src/a/b/mod.rs", "mod nested;\n"),
        ("my-crate/src/a/b/nested.rs", NESTED_RS),
    ]);

    const BASE: &str = "https://docs.rs/my-crate/latest/my_crate/";

    fn docs(lib: bool) -> links::DocsRs<'static> {
        links::DocsRs {
            package: Some("my-crate"),
            crate_ident: lib.then(|| "my_crate".to_owned()),
            entry: RelativePath::new("my-crate/src/lib.rs"),
            deps: Vec::new(),
            features: None,
            std: None,
            edition: None,
        }
    }

    fn rewrite_with(sources: &MapSources, input: &str) -> String {
        match links::rewrite(input, &docs(true), sources) {
            Ok(output) => output,
            Err(errors) => panic!("{input}: {errors:?}"),
        }
    }

    fn rewrite(input: &str) -> String {
        rewrite_with(&SOURCES, input)
    }

    fn rewrite_err(input: &str) -> Vec<String> {
        match links::rewrite(input, &docs(true), &SOURCES) {
            Ok(output) => panic!("{input}: expected error, got {output}"),
            Err(errors) => errors.into_iter().map(|e| e.reason).collect(),
        }
    }

    #[test]
    fn rewrites_item_kinds() {
        for (input, page) in [
            ("[Foo]", "struct.Foo.html"),
            ("[`Foo`]", "struct.Foo.html"),
            ("[`crate::Foo`]", "struct.Foo.html"),
            ("[`self::Foo`]", "struct.Foo.html"),
            ("[`Color`]", "enum.Color.html"),
            ("[`Run`]", "trait.Run.html"),
            ("[`Bits`]", "union.Bits.html"),
            ("[`make`]", "fn.make.html"),
            ("[`make()`]", "fn.make.html"),
            ("[`LIMIT`]", "constant.LIMIT.html"),
            ("[`STATE`]", "static.STATE.html"),
            ("[`Alias`]", "type.Alias.html"),
            ("[`a`]", "a/index.html"),
            ("[`crate`]", "index.html"),
            ("[`root!`]", "macro.root.html"),
            ("[`macro@root`]", "macro.root.html"),
            ("[`struct@Foo`]", "struct.Foo.html"),
            ("[`fn@twice`]", "fn.twice.html"),
            ("[`mod@twice`]", "twice/index.html"),
            ("[`twice()`]", "fn.twice.html"),
        ] {
            let text = input.trim_start_matches('[').trim_end_matches(']');
            assert_eq!(
                rewrite(&format!("See {input}.\n")),
                format!("See {input}.\n\n[{text}]: {BASE}{page}\n"),
                "{input}"
            );
        }
    }

    #[test]
    fn rewrites_std_items() {
        const STD: &str = "https://doc.rust-lang.org/";

        for (input, page) in [
            ("String", "std/string/struct.String.html"),
            ("Vec", "std/vec/struct.Vec.html"),
            ("Vec<T>", "std/vec/struct.Vec.html"),
            ("Option", "std/option/enum.Option.html"),
            ("Some", "std/option/enum.Option.html#variant.Some"),
            ("Err", "std/result/enum.Result.html#variant.Err"),
            ("Iterator", "std/iter/trait.Iterator.html"),
            ("trait@Clone", "std/clone/trait.Clone.html"),
            ("drop()", "std/mem/fn.drop.html"),
            ("u8", "std/primitive.u8.html"),
            ("bool", "std/primitive.bool.html"),
            ("&str", "std/primitive.str.html"),
            ("&mut str", "std/primitive.str.html"),
            ("prim@str", "std/primitive.str.html"),
            ("primitive@u16", "std/primitive.u16.html"),
            ("prim@slice", "std/primitive.slice.html"),
            ("type@u32", "std/primitive.u32.html"),
            ("str#method.len", "std/primitive.str.html#method.len"),
            ("String#examples", "std/string/struct.String.html#examples"),
            (
                "std::collections::HashMap",
                "std/collections/struct.HashMap.html",
            ),
            ("std::string::String", "std/string/struct.String.html"),
            ("alloc::vec::Vec", "alloc/vec/struct.Vec.html"),
            ("core::option::Option", "core/option/enum.Option.html"),
            (
                "core::option::Option::None",
                "core/option/enum.Option.html#variant.None",
            ),
            ("core::fmt::Display", "core/fmt/trait.Display.html"),
            ("std::u8", "std/primitive.u8.html"),
            ("str::len", "std/primitive.str.html#method.len"),
            ("str::len()", "std/primitive.str.html#method.len"),
            (
                "u32::checked_add",
                "std/primitive.u32.html#method.checked_add",
            ),
            ("u32::MAX", "std/primitive.u32.html#associatedconstant.MAX"),
            ("std::num::NonZeroU32", "std/num/type.NonZeroU32.html"),
            (
                "std::sync::atomic::AtomicUsize",
                "std/sync/atomic/struct.AtomicUsize.html",
            ),
        ] {
            assert_eq!(
                rewrite(&format!("[`{input}`]\n")),
                format!("[`{input}`]\n\n[`{input}`]: {STD}{page}\n"),
                "{input}"
            );
        }

        // Items of the crate shadow those of the standard library.
        const SHADOW: MapSources = MapSources(&[(
            "my-crate/src/lib.rs",
            "pub struct String;\npub fn u8() {}\n",
        )]);

        assert_eq!(
            rewrite_with(&SHADOW, "[`String`] [`u8`] [`prim@u8`]\n"),
            format!(
                "[`String`] [`u8`] [`prim@u8`]\n\n[`String`]: {BASE}struct.String.html\n[`u8`]: {BASE}fn.u8.html\n[`prim@u8`]: {STD}std/primitive.u8.html\n"
            )
        );

        // Links to the standard library do not need a library target.
        assert_eq!(
            links::rewrite("[`Vec`]\n", &docs(false), &SOURCES).ok(),
            Some(format!(
                "[`Vec`]\n\n[`Vec`]: {STD}std/vec/struct.Vec.html\n"
            ))
        );
    }

    const SYSROOT: MapSources = MapSources(&[
        (
            "my-crate/src/lib.rs",
            "use std::collections::HashMap;\nuse std::task::{Context, Poll};\n",
        ),
        (
            "sysroot/core/src/lib.rs",
            "\
pub mod ptr {
    pub struct NonNull<T>(T);
    impl<T> NonNull<T> { pub const fn dangling() -> Self {} }
}
pub mod alloc;
pub mod task { mod poll; pub use self::poll::Poll; pub struct Context; }
pub mod pin {}
",
        ),
        (
            "sysroot/core/src/alloc/mod.rs",
            "mod global;\npub use self::global::{GlobalAlloc, Layout};\n",
        ),
        (
            "sysroot/core/src/alloc/global.rs",
            "\
pub const unsafe trait GlobalAlloc {
    unsafe fn alloc(&self);
    unsafe fn realloc(&self) {}
}
const impl Default for Layout {}
pub struct Layout;
",
        ),
        (
            "sysroot/core/src/task/poll.rs",
            "pub enum Poll<T> { Ready(T), Pending }\n",
        ),
        (
            "sysroot/alloc/src/lib.rs",
            "pub mod alloc { pub use core::alloc::*; }\npub mod sync { pub struct Arc<T>(T); }\n",
        ),
        (
            "sysroot/std/src/lib.rs",
            "\
extern crate alloc as alloc_crate;
pub use core::ptr;
pub use core::pin;
pub mod task { pub use core::task::*; }
pub mod alloc { pub use alloc_crate::alloc::*; }
pub mod sync { pub use alloc_crate::sync::Arc; }
pub mod collections;
",
        ),
        (
            "sysroot/std/src/collections/mod.rs",
            "\
mod hash;
pub mod hash_map { pub use super::hash::map::*; }
#[doc(inline)]
pub use self::hash_map::HashMap;
",
        ),
        (
            "sysroot/std/src/collections/hash/mod.rs",
            "pub(crate) mod map;\n",
        ),
        (
            "sysroot/std/src/collections/hash/map.rs",
            "pub struct HashMap<K, V>;\nimpl<K, V> HashMap<K, V> { pub fn entry(&mut self) {} }\n",
        ),
    ]);

    fn std_docs(std: Option<&str>) -> links::DocsRs<'static> {
        links::DocsRs {
            std: std.map(PathBuf::from),
            ..docs(true)
        }
    }

    #[test]
    fn rewrites_std_items_from_sources() {
        const STD: &str = "https://doc.rust-lang.org/";

        let docs = std_docs(Some("sysroot"));

        for (input, page) in [
            (
                "std::alloc::GlobalAlloc::realloc",
                "std/alloc/trait.GlobalAlloc.html#method.realloc",
            ),
            (
                "std::alloc::GlobalAlloc::alloc",
                "std/alloc/trait.GlobalAlloc.html#tymethod.alloc",
            ),
            (
                "std::alloc::GlobalAlloc",
                "std/alloc/trait.GlobalAlloc.html",
            ),
            (
                "core::alloc::GlobalAlloc",
                "core/alloc/trait.GlobalAlloc.html",
            ),
            ("alloc::alloc::Layout", "alloc/alloc/struct.Layout.html"),
            ("std::pin", "std/pin/index.html"),
            (
                "std::task::Poll::Ready",
                "std/task/enum.Poll.html#variant.Ready",
            ),
            ("std::sync::Arc", "std/sync/struct.Arc.html"),
            ("alloc::sync::Arc", "alloc/sync/struct.Arc.html"),
            ("core::ptr::NonNull", "core/ptr/struct.NonNull.html"),
            (
                "std::ptr::NonNull::dangling",
                "std/ptr/struct.NonNull.html#method.dangling",
            ),
            // `#[doc(inline)]` documents a re-export where it is.
            (
                "std::collections::HashMap::entry",
                "std/collections/struct.HashMap.html#method.entry",
            ),
            (
                "std::collections::hash_map::HashMap",
                "std/collections/hash_map/struct.HashMap.html",
            ),
            // Private imports in the crate root.
            ("HashMap", "std/collections/struct.HashMap.html"),
            ("Context", "std/task/struct.Context.html"),
            ("Poll::Ready", "std/task/enum.Poll.html#variant.Ready"),
            // What the sources do not have comes from the static table.
            ("Vec", "std/vec/struct.Vec.html"),
            (
                "std::collections::BTreeMap",
                "std/collections/struct.BTreeMap.html",
            ),
        ] {
            assert_eq!(
                links::rewrite(&format!("[`{input}`]\n"), &docs, &SYSROOT),
                Ok(format!("[`{input}`]\n\n[`{input}`]: {STD}{page}\n")),
                "{input}"
            );
        }

        // Without the sources only the static table is there.
        let docs = std_docs(None);

        assert_eq!(
            links::rewrite("[`std::collections::HashMap`]\n", &docs, &SYSROOT),
            Ok(format!(
                "[`std::collections::HashMap`]\n\n[`std::collections::HashMap`]: {STD}std/collections/struct.HashMap.html\n"
            ))
        );

        for input in ["std::alloc::GlobalAlloc", "Poll::Ready"] {
            assert!(
                links::rewrite(&format!("[`{input}`]\n"), &docs, &SYSROOT).is_err(),
                "{input}"
            );
        }
    }

    /// A standard library whose preludes are `pub use` re-exports, as in its
    /// sources.
    const PRELUDE_SYSROOT: MapSources = MapSources(&[
        ("my-crate/src/lib.rs", "pub struct String;\n"),
        ("no-std/src/lib.rs", "#![no_std]\n//! Docs.\n"),
        (
            "no-std-alloc/src/lib.rs",
            "#![cfg_attr(not(test), no_std)]\nextern crate alloc;\n",
        ),
        (
            "sysroot/core/src/lib.rs",
            "\
pub mod option {
    pub enum Option<T> { Some(T), None }
    impl<T> Option<T> { pub fn map(self) {} }
}
pub mod mem { pub const fn size_of<T>() -> usize {} }
pub mod convert { pub trait Fresh2021 {} }
pub mod fmt {
    pub trait Debug { fn fmt(&self); }
    pub(crate) mod macros {
        #[rustc_builtin_macro]
        pub macro Debug($item:item) { /* compiler built-in */ }
    }
    #[doc(inline)]
    pub use macros::Debug;
}
pub mod clone {
    pub trait Clone {}
    #[rustc_builtin_macro]
    pub macro Clone($item:item) { /* compiler built-in */ }
}
pub mod prelude;
#[macro_use]
mod macros {
    #[macro_export]
    macro_rules! assert_eq { () => {} }
}
",
        ),
        (
            "sysroot/core/src/prelude/mod.rs",
            "\
pub mod v1;
#[stable(feature = \"prelude_2021\", since = \"1.55.0\")]
pub mod rust_2021 {
    #[doc(no_inline)]
    pub use super::v1::*;
    #[doc(no_inline)]
    pub use crate::convert::Fresh2021;
}
",
        ),
        (
            "sysroot/core/src/prelude/v1.rs",
            "\
#[stable(feature = \"core_prelude\", since = \"1.4.0\")]
#[doc(no_inline)]
pub use crate::option::Option::{self, None, Some};
#[doc(no_inline)]
pub use crate::mem::size_of;
#[doc(no_inline)]
pub use crate::clone::Clone;
#[doc(no_inline)]
pub use crate::fmt::macros::Debug;
",
        ),
        (
            "sysroot/alloc/src/lib.rs",
            "pub mod vec { pub struct Vec<T>(T); impl<T> Vec<T> { pub fn push(&mut self) {} } }\n",
        ),
        (
            "sysroot/std/src/lib.rs",
            "\
extern crate alloc as alloc_crate;
pub use core::option;
pub use core::mem;
pub use core::convert;
pub use core::fmt;
pub use core::clone;
pub use alloc_crate::vec;
pub mod prelude;
pub use core::assert_eq;
#[macro_use]
mod macros {
    #[macro_export]
    macro_rules! println { () => {} }
}
",
        ),
        (
            "sysroot/std/src/prelude/mod.rs",
            "\
pub mod v1;
pub mod rust_2015 {
    #[doc(no_inline)]
    pub use super::v1::*;
}
pub mod rust_2021 {
    #[doc(no_inline)]
    pub use super::v1::*;
    #[doc(no_inline)]
    pub use core::prelude::rust_2021::*;
}
",
        ),
        (
            "sysroot/std/src/prelude/v1.rs",
            "\
#[stable(feature = \"rust1\", since = \"1.0.0\")]
#[doc(no_inline)]
pub use crate::option::Option::{self, None, Some};
#[doc(no_inline)]
pub use crate::mem::size_of;
#[doc(no_inline)]
pub use crate::vec::Vec;
#[doc(no_inline)]
pub use core::prelude::v1::{Clone, Debug};
",
        ),
    ]);

    #[test]
    fn rewrites_names_through_the_std_prelude() {
        const STD: &str = "https://doc.rust-lang.org/";

        let docs = |entry: &'static str, edition: Option<&str>| links::DocsRs {
            entry: RelativePath::new(entry),
            edition: edition.map(str::to_owned),
            ..std_docs(Some("sysroot"))
        };

        let rewrite = |docs: &links::DocsRs<'_>, input: &str| {
            links::rewrite(&format!("[`{input}`]\n"), docs, &PRELUDE_SYSROOT)
                .map(|output| {
                    output
                        .strip_prefix(&format!("[`{input}`]\n\n[`{input}`]: "))
                        .and_then(|url| url.strip_suffix('\n'))
                        .map(|url| url.strip_prefix(STD).unwrap_or(url).to_owned())
                        .unwrap_or(output)
                })
                .map_err(|_| ())
        };

        let edition_2021 = docs("my-crate/src/lib.rs", Some("2021"));

        for (input, page) in [
            ("Option", "std/option/enum.Option.html"),
            ("Option::map", "std/option/enum.Option.html#method.map"),
            ("Some", "std/option/enum.Option.html#variant.Some"),
            ("Vec", "std/vec/struct.Vec.html"),
            ("Vec::push", "std/vec/struct.Vec.html#method.push"),
            // Not in the static table.
            ("size_of", "std/mem/fn.size_of.html"),
            ("fn@size_of", "std/mem/fn.size_of.html"),
            ("Fresh2021", "std/convert/trait.Fresh2021.html"),
            ("println!", "std/macro.println.html"),
            ("assert_eq!", "std/macro.assert_eq.html"),
            // The prelude has the derive macro `Debug` without its trait,
            // and `Clone` as both, but links are to the trait.
            ("Debug", "std/fmt/trait.Debug.html"),
            ("trait@Debug", "std/fmt/trait.Debug.html"),
            ("Debug::fmt", "std/fmt/trait.Debug.html#tymethod.fmt"),
            ("Clone", "std/clone/trait.Clone.html"),
            ("derive@Debug", "std/fmt/derive.Debug.html"),
            ("macro@Debug", "std/fmt/derive.Debug.html"),
            ("derive@Clone", "std/clone/derive.Clone.html"),
            // Items of the crate shadow the prelude.
            (
                "String",
                "https://docs.rs/my-crate/latest/my_crate/struct.String.html",
            ),
            // Primitives still come from the static table.
            ("str::len", "std/primitive.str.html#method.len"),
            ("u8", "std/primitive.u8.html"),
        ] {
            assert_eq!(
                rewrite(&edition_2021, input).as_deref(),
                Ok(page),
                "{input}"
            );
        }

        assert!(rewrite(&edition_2021, "struct@size_of").is_err());

        // The 2015 edition, which is the default, has no `Fresh2021`.
        for edition in [None, Some("2015")] {
            let docs = docs("my-crate/src/lib.rs", edition);
            assert!(rewrite(&docs, "Fresh2021").is_err(), "{edition:?}");
            assert_eq!(
                rewrite(&docs, "size_of").as_deref(),
                Ok("std/mem/fn.size_of.html")
            );
        }

        // An edition without its own prelude module falls back to `v1`.
        let docs_2024 = docs("my-crate/src/lib.rs", Some("2024"));
        assert_eq!(
            rewrite(&docs_2024, "size_of").as_deref(),
            Ok("std/mem/fn.size_of.html")
        );

        // A `#![no_std]` crate names items through the prelude of `core`.
        let no_std = docs("no-std/src/lib.rs", Some("2021"));

        for (input, page) in [
            ("Option", "core/option/enum.Option.html"),
            ("Some", "core/option/enum.Option.html#variant.Some"),
            ("size_of", "core/mem/fn.size_of.html"),
            ("Fresh2021", "core/convert/trait.Fresh2021.html"),
            ("assert_eq!", "core/macro.assert_eq.html"),
            ("str::len", "core/primitive.str.html#method.len"),
            ("Clone", "core/clone/trait.Clone.html"),
            ("Debug", "core/fmt/trait.Debug.html"),
            ("derive@Debug", "core/fmt/derive.Debug.html"),
        ] {
            assert_eq!(rewrite(&no_std, input).as_deref(), Ok(page), "{input}");
        }

        assert!(rewrite(&edition_2021, "Debug!").is_err());

        for input in ["Vec", "String", "println!"] {
            assert!(rewrite(&no_std, input).is_err(), "{input}");
        }

        // And reaches `alloc` if it declares `extern crate alloc`.
        let no_std_alloc = docs("no-std-alloc/src/lib.rs", Some("2021"));

        for (input, page) in [
            ("Option", "core/option/enum.Option.html"),
            ("Vec", "alloc/vec/struct.Vec.html"),
            ("String", "alloc/string/struct.String.html"),
        ] {
            assert_eq!(
                rewrite(&no_std_alloc, input).as_deref(),
                Ok(page),
                "{input}"
            );
        }

        // Without the sources, a `#![no_std]` crate still links into `core`.
        let no_std = links::DocsRs {
            std: None,
            ..docs("no-std/src/lib.rs", Some("2021"))
        };

        assert_eq!(
            rewrite(&no_std, "Option").as_deref(),
            Ok("core/option/enum.Option.html")
        );

        // As do the traits and derive macros of the prelude, from the table.
        for (docs, krate) in [
            (&no_std, "core"),
            (
                &links::DocsRs {
                    std: None,
                    ..docs("my-crate/src/lib.rs", Some("2021"))
                },
                "std",
            ),
        ] {
            for (input, page) in [
                ("Debug", "fmt/trait.Debug.html"),
                ("Hash", "hash/trait.Hash.html"),
                ("Clone", "clone/trait.Clone.html"),
                ("trait@Debug", "fmt/trait.Debug.html"),
                ("derive@Debug", "fmt/derive.Debug.html"),
                ("macro@Hash", "hash/derive.Hash.html"),
                ("derive@PartialOrd", "cmp/derive.PartialOrd.html"),
            ] {
                assert_eq!(
                    rewrite(docs, input),
                    Ok(format!("{krate}/{page}")),
                    "{input}"
                );
            }
        }
    }

    /// Links which the sources of the standard library could have resolved
    /// say so when the `rust-src` component is missing.
    #[test]
    fn flags_links_needing_rust_src() {
        let flags =
            |docs: &links::DocsRs<'_>, input: &str| match links::rewrite(input, docs, &SYSROOT) {
                Ok(output) => panic!("{input}: expected error, got {output}"),
                Err(errors) => errors.iter().map(|e| e.rust_src).collect::<Vec<_>>(),
            };

        let docs = std_docs(None);

        for input in [
            "[`std::alloc::GlobalAlloc`]\n",
            "[`core::ptr::NonNull`]\n",
            "[`alloc::alloc::Layout`]\n",
            "[`::std::alloc::GlobalAlloc`]\n",
            // Followed through a private import from `std`.
            "[`Poll::Ready`]\n",
            "[x]\n\n[x]: std::alloc::GlobalAlloc\n",
        ] {
            assert_eq!(flags(&docs, input), [true], "{input}");
        }

        for input in ["[`Missing`]\n", "[`Missing::std`]\n", "[`u8::Missing!`]\n"] {
            assert_eq!(flags(&docs, input), [false], "{input}");
        }

        // With the sources, what still fails is not for want of them.
        let docs = std_docs(Some("sysroot"));
        assert_eq!(flags(&docs, "[`std::collections::Nope`]\n"), [false]);
    }

    #[test]
    fn rust_src_hint_names_the_toolchain() {
        let hint = rust_src_hint(Some(Path::new(
            "/home/me/.rustup/toolchains/nightly-x86_64-unknown-linux-gnu",
        )));
        assert!(
            hint.ends_with(
                "install it with `rustup component add rust-src --toolchain nightly-x86_64-unknown-linux-gnu`"
            ),
            "{hint}"
        );

        for sysroot in [None, Some(Path::new("/usr"))] {
            let hint = rust_src_hint(sysroot);
            assert!(
                hint.ends_with("install it with `rustup component add rust-src`"),
                "{hint}"
            );
        }
    }

    /// Links into the `rust-src` component of the toolchain, if it is
    /// installed.
    #[test]
    fn rewrites_std_items_from_rust_src() {
        struct Fs;

        impl links::Sources for Fs {
            fn read(&self, root: Option<&Path>, path: &RelativePath) -> Result<Option<String>> {
                if root.is_none() {
                    return Ok(Some("use std::task::{Context, Poll};\n".to_owned()));
                }

                let path = path.to_path(root.unwrap_or(Path::new("")));

                match std::fs::read_to_string(&path) {
                    Ok(source) => Ok(Some(source)),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                    Err(e) => Err(e).with_context(|| Message::ReadingFile(path)),
                }
            }

            fn dependencies(&self, _: &links::Dep) -> Result<Vec<links::Dep>> {
                Ok(Vec::new())
            }
        }

        let Some(library) = rust_src(&fanfare::testing::Recorder::new()) else {
            return;
        };

        let docs = links::DocsRs {
            std: Some(library.clone()),
            edition: Some("2021".to_owned()),
            ..docs(true)
        };

        const STD: &str = "https://doc.rust-lang.org/";

        let mut failures = Vec::new();

        for (input, page) in [
            (
                "std::alloc::GlobalAlloc::realloc",
                "std/alloc/trait.GlobalAlloc.html#method.realloc",
            ),
            (
                "std::alloc::GlobalAlloc",
                "std/alloc/trait.GlobalAlloc.html",
            ),
            (
                "std::collections::HashMap::entry",
                "std/collections/struct.HashMap.html#method.entry",
            ),
            ("std::sync::Arc", "std/sync/struct.Arc.html"),
            ("std::sync::Mutex", "std/sync/struct.Mutex.html"),
            ("core::ptr::NonNull", "core/ptr/struct.NonNull.html"),
            ("std::pin", "std/pin/index.html"),
            (
                "std::task::Poll::Ready",
                "std/task/enum.Poll.html#variant.Ready",
            ),
            ("Poll::Ready", "std/task/enum.Poll.html#variant.Ready"),
            (
                "std::iter::Iterator::map",
                "std/iter/trait.Iterator.html#method.map",
            ),
            ("std::vec!", "std/macro.vec.html"),
            (
                "std::collections::HashMap::insert",
                "std/collections/struct.HashMap.html#method.insert",
            ),
            ("std::io::Read", "std/io/trait.Read.html"),
            (
                "std::io::Read::read_to_string",
                "std/io/trait.Read.html#method.read_to_string",
            ),
            ("std::io::Write", "std/io/trait.Write.html"),
            ("std::io::Error", "std/io/struct.Error.html"),
            ("std::io::Result", "std/io/type.Result.html"),
            ("core::fmt::Display", "core/fmt/trait.Display.html"),
            ("std::fmt::Display", "std/fmt/trait.Display.html"),
            ("std::fmt::Debug", "std/fmt/trait.Debug.html"),
            ("std::fmt::Formatter", "std/fmt/struct.Formatter.html"),
            ("alloc::vec::Vec", "alloc/vec/struct.Vec.html"),
            ("std::vec::Vec", "std/vec/struct.Vec.html"),
            ("std::vec::Vec::push", "std/vec/struct.Vec.html#method.push"),
            ("alloc::string::String", "alloc/string/struct.String.html"),
            ("std::rc::Rc", "std/rc/struct.Rc.html"),
            ("std::cell::RefCell", "std/cell/struct.RefCell.html"),
            ("std::path::Path", "std/path/struct.Path.html"),
            ("std::path::PathBuf", "std/path/struct.PathBuf.html"),
            ("core::ops::Deref", "core/ops/trait.Deref.html"),
            ("std::ops::Deref", "std/ops/trait.Deref.html"),
            ("std::ops::Add", "std/ops/trait.Add.html"),
            ("std::fs::File", "std/fs/struct.File.html"),
            ("std::fs::read_to_string", "std/fs/fn.read_to_string.html"),
            ("std::thread::spawn", "std/thread/fn.spawn.html"),
            ("std::time::Duration", "std/time/struct.Duration.html"),
            ("std::time::Instant", "std/time/struct.Instant.html"),
            ("std::net::TcpStream", "std/net/struct.TcpStream.html"),
            ("std::env::var", "std/env/fn.var.html"),
            ("std::process::Command", "std/process/struct.Command.html"),
            ("std::error::Error", "std/error/trait.Error.html"),
            ("std::any::Any", "std/any/trait.Any.html"),
            ("std::borrow::Cow", "std/borrow/enum.Cow.html"),
            (
                "std::marker::PhantomData",
                "std/marker/struct.PhantomData.html",
            ),
            ("std::marker::Send", "std/marker/trait.Send.html"),
            ("std::mem::replace", "std/mem/fn.replace.html"),
            ("std::num::NonZeroU32", "std/num/type.NonZeroU32.html"),
            ("std::hash::Hash", "std/hash/trait.Hash.html"),
            ("std::cmp::Ordering", "std/cmp/enum.Ordering.html"),
            ("std::sync::mpsc::channel", "std/sync/mpsc/fn.channel.html"),
            (
                "std::sync::atomic::AtomicUsize",
                "std/sync/atomic/struct.AtomicUsize.html",
            ),
            ("std::ffi::OsStr", "std/ffi/struct.OsStr.html"),
            ("std::ffi::CString", "std/ffi/struct.CString.html"),
            ("std::future::Future", "std/future/trait.Future.html"),
            ("std::str::FromStr", "std/str/trait.FromStr.html"),
            ("std::string::ToString", "std/string/trait.ToString.html"),
            ("std::convert::From", "std/convert/trait.From.html"),
            ("std::iter::once", "std/iter/fn.once.html"),
            ("std::println!", "std/macro.println.html"),
            ("std::format!", "std/macro.format.html"),
            ("std::assert_eq!", "std/macro.assert_eq.html"),
            ("core::panic!", "core/macro.panic.html"),
            ("std::write!", "std/macro.write.html"),
            ("alloc::vec!", "alloc/macro.vec.html"),
            ("std::u32", "std/primitive.u32.html"),
            ("str::len", "std/primitive.str.html#method.len"),
            (
                "u32::checked_add",
                "std/primitive.u32.html#method.checked_add",
            ),
            ("prim@str", "std/primitive.str.html"),
            ("bool", "std/primitive.bool.html"),
            // Through the prelude of the 2021 edition.
            ("Option", "std/option/enum.Option.html"),
            ("Option::map", "std/option/enum.Option.html#method.map"),
            ("Some", "std/option/enum.Option.html#variant.Some"),
            ("Result", "std/result/enum.Result.html"),
            ("Err", "std/result/enum.Result.html#variant.Err"),
            ("Vec", "std/vec/struct.Vec.html"),
            ("Vec::push", "std/vec/struct.Vec.html#method.push"),
            ("String", "std/string/struct.String.html"),
            ("Box::new", "std/boxed/struct.Box.html#method.new"),
            ("ToString", "std/string/trait.ToString.html"),
            ("ToOwned", "std/borrow/trait.ToOwned.html"),
            ("Iterator", "std/iter/trait.Iterator.html"),
            ("Iterator::map", "std/iter/trait.Iterator.html#method.map"),
            (
                "Iterator::next",
                "std/iter/trait.Iterator.html#tymethod.next",
            ),
            ("Clone", "std/clone/trait.Clone.html"),
            ("Default", "std/default/trait.Default.html"),
            ("PartialEq", "std/cmp/trait.PartialEq.html"),
            ("Send", "std/marker/trait.Send.html"),
            ("AsyncFn", "std/ops/trait.AsyncFn.html"),
            ("drop", "std/mem/fn.drop.html"),
            ("size_of", "std/mem/fn.size_of.html"),
            ("TryFrom", "std/convert/trait.TryFrom.html"),
            ("FromIterator", "std/iter/trait.FromIterator.html"),
            ("println!", "std/macro.println.html"),
            ("vec!", "std/macro.vec.html"),
            ("format!", "std/macro.format.html"),
            ("dbg!", "std/macro.dbg.html"),
            ("assert_eq!", "std/macro.assert_eq.html"),
            ("matches!", "std/macro.matches.html"),
            ("write!", "std/macro.write.html"),
            ("panic!", "std/macro.panic.html"),
            ("Copy", "std/marker/trait.Copy.html"),
            // Traits the prelude re-exports beside their derive macros.
            ("Debug", "std/fmt/trait.Debug.html"),
            ("Hash", "std/hash/trait.Hash.html"),
            ("Eq", "std/cmp/trait.Eq.html"),
            ("Ord", "std/cmp/trait.Ord.html"),
            ("PartialOrd", "std/cmp/trait.PartialOrd.html"),
            ("trait@Debug", "std/fmt/trait.Debug.html"),
            ("trait@Clone", "std/clone/trait.Clone.html"),
            ("derive@Debug", "std/fmt/derive.Debug.html"),
            ("macro@Hash", "std/hash/derive.Hash.html"),
            ("derive@Clone", "std/clone/derive.Clone.html"),
            ("derive@Copy", "std/marker/derive.Copy.html"),
            ("derive@PartialEq", "std/cmp/derive.PartialEq.html"),
            ("Debug::fmt", "std/fmt/trait.Debug.html#tymethod.fmt"),
        ] {
            let expected = Ok(format!("[`{input}`]\n\n[`{input}`]: {STD}{page}\n"));
            let actual = links::rewrite(&format!("[`{input}`]\n"), &docs, &Fs);

            if actual != expected {
                failures.push(format!("{input}: {actual:?}"));
            }
        }

        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn rewrites_members_and_modules() {
        for (input, page) in [
            ("a::Bar", "a/struct.Bar.html"),
            ("crate::a::b::deep", "a/b/fn.deep.html"),
            ("a::b", "a/b/index.html"),
            ("Foo::method", "struct.Foo.html#method.method"),
            ("Foo::other()", "struct.Foo.html#method.other"),
            ("Color::Red", "enum.Color.html#variant.Red"),
            ("field@a::Bar::field", "a/struct.Bar.html#structfield.field"),
            ("const@Foo::MAX", "struct.Foo.html#associatedconstant.MAX"),
            ("Run::run", "trait.Run.html#tymethod.run"),
            ("Run::run()", "trait.Run.html#tymethod.run"),
            ("method@Run::run", "trait.Run.html#tymethod.run"),
            ("Run::provided", "trait.Run.html#method.provided"),
            ("fn@Run::provided", "trait.Run.html#method.provided"),
            ("Run::LIMIT", "trait.Run.html#associatedconstant.LIMIT"),
            (
                "const@Run::LIMIT",
                "trait.Run.html#associatedconstant.LIMIT",
            ),
            ("type@Run::Output", "trait.Run.html#associatedtype.Output"),
            ("Run::Output()", "trait.Run.html#method.Output"),
        ] {
            assert_eq!(
                rewrite(&format!("[`{input}`]\n")),
                format!("[`{input}`]\n\n[`{input}`]: {BASE}{page}\n"),
                "{input}"
            );
        }
    }

    #[test]
    fn rewrites_link_forms() {
        // A title keeps the link inline.
        assert_eq!(
            rewrite("[text](Foo) and [text](<crate::Foo> \"title\")\n"),
            format!(
                "[text][Foo] and [text]({BASE}struct.Foo.html \"title\")\n\n[Foo]: {BASE}struct.Foo.html\n"
            )
        );

        assert_eq!(
            rewrite("[text](<crate::Foo>)\n"),
            format!("[text][crate::Foo]\n\n[crate::Foo]: {BASE}struct.Foo.html\n")
        );

        assert_eq!(
            rewrite("[text][Foo] and [`Color`][]\n"),
            format!(
                "[text][Foo] and [`Color`][]\n\n[Foo]: {BASE}struct.Foo.html\n[`Color`]: {BASE}enum.Color.html\n"
            )
        );

        assert_eq!(
            rewrite("[text][foo] and [foo]\n\n[foo]: crate::Foo\n[url]: https://example.com\n"),
            format!(
                "[text][foo] and [foo]\n\n[foo]: {BASE}struct.Foo.html\n[url]: https://example.com\n"
            )
        );

        assert_eq!(
            rewrite_with(&B_WITH_NESTED, "[`nested!`]\n"),
            format!("[`nested!`]\n\n[`nested!`]: {BASE}macro.nested.html\n")
        );
    }

    #[test]
    fn merges_lifted_links_into_definitions() {
        // Into an existing block, sorted among its definitions.
        assert_eq!(
            rewrite(
                "[`Foo`] and [`a`] and [zed]\n\n[`b`]: https://example.com/b\n[zed]: https://example.com/z\n"
            ),
            format!(
                "[`Foo`] and [`a`] and [zed]\n\n[`a`]: {BASE}a/index.html\n[`b`]: https://example.com/b\n[`Foo`]: {BASE}struct.Foo.html\n[zed]: https://example.com/z\n"
            )
        );

        // An existing definition rewritten in place stays where it is.
        assert_eq!(
            rewrite("[`Foo`] and [x]\n\n[x]: crate::a\n"),
            format!("[`Foo`] and [x]\n\n[`Foo`]: {BASE}struct.Foo.html\n[x]: {BASE}a/index.html\n")
        );

        // Text which is not a definition block gets a new block.
        assert_eq!(
            rewrite("[`Foo`]\n\nSee \\[x]: here\n"),
            format!("[`Foo`]\n\nSee \\[x]: here\n\n[`Foo`]: {BASE}struct.Foo.html\n")
        );
    }

    #[test]
    fn deduplicates_lifted_links() {
        assert_eq!(
            rewrite("[Foo], [text][Foo], [Foo][], [text](Foo) and [`a`] [Foo]\n\n"),
            format!(
                "[Foo], [text][Foo], [Foo][], [text][Foo] and [`a`] [Foo]\n\n[Foo]: {BASE}struct.Foo.html\n[`a`]: {BASE}a/index.html\n"
            )
        );
    }

    const CLASHING: MapSources = MapSources(&[(
        "my-crate/src/lib.rs",
        "pub struct Foo;\npub fn foo() {}\npub fn bar() {}\n",
    )]);

    #[test]
    fn keeps_clashing_links_inline() {
        // Clashes with an existing definition.
        assert_eq!(
            rewrite("[text](Foo)\n\n[foo]: https://example.com\n"),
            format!("[text]({BASE}struct.Foo.html)\n\n[foo]: https://example.com\n")
        );

        // Clashes with a label which points somewhere else.
        assert_eq!(
            rewrite_with(&CLASHING, "[Foo] and [text](foo) and [foo]\n"),
            format!(
                "[Foo] and [text]({BASE}fn.foo.html) and [foo]({BASE}fn.foo.html)\n\n[Foo]: {BASE}struct.Foo.html\n"
            )
        );
    }

    #[test]
    fn leaves_other_text_alone() {
        let input = "[some words] [1] [#anchor](#anchor) [web](https://example.com)\n\n- [x] done\n- [ ] todo\n\n```rust\n// [`Foo`]\n// [a]: a\n// [A]: a\n```\n";
        assert_eq!(rewrite(input), input);
    }

    #[test]
    fn rejects_undefined_shortcut_links() {
        for input in ["[Missing]", "[missing]", "[Missing][]", "[text][Missing]"] {
            let errors = rewrite_err(&format!("{input}\n"));
            assert_eq!(errors.len(), 1, "{input}: {errors:?}");
            assert!(
                errors[0].contains("no matching public item `Missing`")
                    || errors[0].contains("no matching public item `missing`"),
                "{input}: {errors:?}"
            );
        }
    }

    #[test]
    fn rewrites_module_definitions() {
        for dest in ["a", "crate::a", "mod@a", "self::a"] {
            assert_eq!(
                rewrite(&format!("See [`a`].\n\n[`a`]: {dest}\n")),
                format!("See [`a`].\n\n[`a`]: {BASE}a/index.html\n"),
                "{dest}"
            );
        }
    }

    #[test]
    fn rewrites_modules_with_items_from_macros() {
        const SOURCES: MapSources = MapSources(&[
            (
                "my-crate/src/lib.rs",
                "#[macro_use]\nmod macros;\npub mod code;\npub use self::code::Code;\n",
            ),
            (
                "my-crate/src/macros.rs",
                "macro_rules! define_code { ($name:ident) => { pub struct $name; } }\n",
            ),
            ("my-crate/src/code.rs", "define_code!(Code);\n"),
        ]);

        assert_eq!(
            rewrite_with(&SOURCES, "See [`code`](code) and [module](crate::code).\n"),
            format!(
                "See [`code`][code] and [module][crate::code].\n\n[code]: {BASE}code/index.html\n[crate::code]: {BASE}code/index.html\n"
            )
        );
    }

    #[test]
    fn rejects_duplicate_definitions() {
        for (input, label) in [
            ("[`a`] [`A`]\n\n[`a`]: a\n[`A`]: crate::a::Bar\n", "`A`"),
            (
                "[x]\n\n[x]: https://a.example\n[X]: https://b.example\n",
                "X",
            ),
            ("[`a`]\n\n[`a`]: a\n\n> [`a`]: crate::a::Bar\n", "`a`"),
            ("[`a`]\n\n[`a`]: a\n\n- [`a`]: crate::a::Bar\n", "`a`"),
        ] {
            let errors = match links::rewrite(input, &docs(true), &SOURCES) {
                Ok(output) => panic!("{input}: expected error, got {output}"),
                Err(errors) => errors,
            };

            assert_eq!(errors.len(), 1, "{input}: {errors:?}");
            assert!(
                errors[0]
                    .reason
                    .contains(&format!("the label [{label}] is already defined")),
                "{input}: {errors:?}"
            );
            assert_eq!(
                input.get(..errors[0].offset).map(|s| s.lines().count()),
                Some(input.lines().count().saturating_sub(1)),
                "{input}: {errors:?}"
            );
        }
    }

    #[test]
    fn list_items_with_label_and_colon_are_not_definitions() {
        // Under CommonMark `[a]: text more` is not a definition, since the
        // destination `text` is followed by something which is not a title.
        for input in [
            "* [`a`]: each channel is stored in its own heap allocation. So `[1, 2,\n  3, 4]` and `[5, 6, 7, 8]`. This may be more performant when resizing\n  freqently. Generally prefer one of the other buffer types for better CPU\n  cache locality.\n* [Interleaved]: samples of each channel are interleaved in one heap\n  allocation. So `[1, 5, 2, 6, 3, 7, 4, 8]`.\n* [Sequential]: each channel is stored one after the other in one heap\n  allocation. So `[1, 2, 3, 4, 5, 6, 7, 8]`.\n\n[`a`]: a\n[Interleaved]: crate::Foo\n[Sequential]: crate::a::Bar\n",
            "- [`a`]: some text\n\n- [`a`]: other text\n\n[`a`]: a\n",
            "> [`a`]: some text\n\n[`a`]: a\n",
            "[`a`]: a\n\n* [`a`]: some text\n",
        ] {
            let output = match links::rewrite(input, &docs(true), &SOURCES) {
                Ok(output) => output,
                Err(errors) => panic!("{input}: {errors:?}"),
            };

            assert!(
                output.contains(&format!("[`a`]: {BASE}a/index.html")),
                "{input}: {output}"
            );
        }
    }

    #[test]
    fn rejects_unresolvable_links() {
        for (input, reason) in [
            ("[`Missing`]", "no matching public item `Missing`"),
            ("[text](Missing)", "no matching public item `Missing`"),
            ("[`std::fmt::Nope`]", "no public module or type `std`"),
            ("[`Missing<T>`]", "no matching public item `Missing`"),
            ("[`twice`]", "ambiguous"),
            ("[`inline::Item`]", "no matching public item `Item`"),
            (
                "[`Run::missing`]",
                "no matching member `missing` declared in trait `Run`",
            ),
            (
                "[`const@Run::run`]",
                "no matching member `run` declared in trait `Run`",
            ),
            ("[`type@Run::provided`]", "no matching member `provided`"),
            ("[`Run::Output`]", "`Output` is ambiguous"),
            ("[`field@Run::run`]", "unsupported member disambiguator"),
            ("[`Foo::missing`]", "cannot tell what kind of member"),
            ("[`super::Foo`]", "relative paths"),
            (
                "[`nested!`]",
                "no `#[macro_export]` or procedural macro named `nested`",
            ),
            ("[`Vec::new`]", "no public module or type `Vec`"),
            ("[`HashMap`]", "no matching public item `HashMap`"),
            (
                "[`core::string::String`]",
                "no public module or type `core`",
            ),
            (
                "[`std::collections::Nope`]",
                "no public module or type `std`",
            ),
            ("[`slice`]", "no matching public item `slice`"),
            ("[`struct@u8`]", "no matching public item `u8`"),
            ("[`fn@String`]", "no matching public item `String`"),
            ("[`String()`]", "no matching public item `String`"),
            (
                "[`Some!`]",
                "no `#[macro_export]` or procedural macro named `Some`",
            ),
            ("[guide](config.md)", "relative links"),
            ("[guide]\n\n[guide]: ./config.md", "relative links"),
            ("[text](crate::Foo-bar)", "looks like an item path"),
            (
                "[text]\n\n[text]: crate::a::Bar-baz",
                "looks like an item path",
            ),
        ] {
            let errors = rewrite_err(&format!("{input}\n"));
            assert_eq!(errors.len(), 1, "{input}: {errors:?}");
            assert!(errors[0].contains(reason), "{input}: {errors:?}");
        }
    }

    #[test]
    fn rejects_links_without_lib_target() {
        let errors =
            links::rewrite("[`Foo`] [Foo] [unknown]\n", &docs(false), &SOURCES).unwrap_err();
        assert_eq!(errors.len(), 3, "{errors:?}");
        assert!(
            errors
                .iter()
                .all(|e| e.reason.contains("no library target"))
        );
    }

    const STRUCTURED_LIB_RS: &str = r#"
pub mod outer {
    pub mod inner {
        pub struct Deep;

        #[macro_export]
        macro_rules! inline_macro { () => {} }
    }

    mod private {
        pub struct Hidden;
    }

    pub use self::private::Hidden as Shown;
}

#[path = "elsewhere/custom.rs"]
pub mod custom;

pub use crate::outer::inner::Deep as Renamed;
pub use self::outer::Shown;
pub use std::fmt::Debug;
pub use outer::inner::*;
pub use grouped::{Alpha, nested::{Beta, Gamma as Delta}, self as regrouped};
pub use self::grouped::{Epsilon as Zeta};
pub use crate::grouped::nested::{Gamma};
pub use undeclared::Missing;

mod grouped {
    pub struct Alpha;
    pub struct Epsilon;
    impl Alpha { pub fn run(&self) {} }

    pub mod nested {
        pub struct Beta;
        pub struct Gamma;
    }
}

pub struct Foo { pub field: u32, private: u32, pub both: u32 }
pub struct Other;
pub enum Kind { Lower, r#Upper(u32) }

impl Foo {
    pub fn method(&self) {}
    pub fn both(&self) {}
    pub const LIMIT: u32 = 1;
    fn private_method(&self) {}
}

impl Iterator for Other {
    type Item = u32;
    fn next(&mut self) -> Option<u32> { None }
}

impl Other {
    /// A string with `pub fn method() {}` in it is not a method.
    pub const TEXT: &str = "pub fn method() {}";
}
"#;

    const STRUCTURED: MapSources = MapSources(&[
        ("my-crate/src/lib.rs", STRUCTURED_LIB_RS),
        (
            "my-crate/src/elsewhere/custom.rs",
            "pub fn custom() {}\npub mod nested;\n",
        ),
        ("my-crate/src/elsewhere/nested.rs", "pub struct Nested;\n"),
    ]);

    #[test]
    fn rewrites_structured_items() {
        for (input, page) in [
            ("outer::inner::Deep", "outer/inner/struct.Deep.html"),
            ("outer::Shown", "outer/struct.Shown.html"),
            ("Shown", "outer/struct.Shown.html"),
            ("Renamed", "outer/inner/struct.Deep.html"),
            ("custom::custom", "custom/fn.custom.html"),
            ("custom::nested::Nested", "custom/nested/struct.Nested.html"),
            ("inline_macro!", "macro.inline_macro.html"),
            ("Foo::field", "struct.Foo.html#structfield.field"),
            ("Foo::LIMIT", "struct.Foo.html#associatedconstant.LIMIT"),
            ("Foo::method", "struct.Foo.html#method.method"),
            ("Other::next", "struct.Other.html#method.next"),
            ("Other::Item", "struct.Other.html#associatedtype.Item"),
            ("Kind::Lower", "enum.Kind.html#variant.Lower"),
            ("Kind::Upper", "enum.Kind.html#variant.Upper"),
            ("Alpha", "struct.Alpha.html"),
            ("crate::Alpha::run", "struct.Alpha.html#method.run"),
            ("Beta", "struct.Beta.html"),
            ("Delta", "struct.Delta.html"),
            ("Gamma", "struct.Gamma.html"),
            ("Zeta", "struct.Zeta.html"),
            ("Deep", "outer/inner/struct.Deep.html"),
        ] {
            assert_eq!(
                rewrite_with(&STRUCTURED, &format!("[`{input}`]\n")),
                format!("[`{input}`]\n\n[`{input}`]: {BASE}{page}\n"),
                "{input}"
            );
        }
    }

    #[test]
    fn rejects_unresolvable_structured_links() {
        for (input, reason) in [
            ("[`Other::method`]", "cannot tell what kind of member"),
            ("[`Foo::private`]", "cannot tell what kind of member"),
            ("[`Foo::private_method`]", "cannot tell what kind of member"),
            ("[`Foo::both`]", "`both` is ambiguous"),
            ("[`Hidden`]", "no matching public item `Hidden`"),
            (
                "[`outer::private::Hidden`]",
                "no public module or type `private`",
            ),
            ("[`Display`]", "no matching public item `Display`"),
            ("[`Missing`]", "no matching public item `Missing`"),
            ("[`Epsilon`]", "no matching public item `Epsilon`"),
        ] {
            let errors = match links::rewrite(&format!("{input}\n"), &docs(true), &STRUCTURED) {
                Ok(output) => panic!("{input}: expected error, got {output}"),
                Err(errors) => errors.into_iter().map(|e| e.reason).collect::<Vec<_>>(),
            };

            assert_eq!(errors.len(), 1, "{input}: {errors:?}");
            assert!(errors[0].contains(reason), "{input}: {errors:?}");
        }
    }

    const GLOBS_LIB_RS: &str = r#"
mod sync;
#[doc(inline)]
#[cfg(all(feature = "trace", feature = "parking_lot"))]
pub use self::sync::*;
#[cfg(all(not(feature = "trace"), feature = "parking_lot"))]
pub use parking_lot::{Mutex, RwLock};

mod platform;
pub use crate::platform::processes;
pub use platform::Process;

mod args;
pub use self::args::{Args, Value, args};

mod flavor;
pub use self::flavor::{Flavor, FlavorDefault, Storage};

cfg_futures! {
    /// Sentinel type for streams.
    pub type Streams<T> = Unordered<T, Streams>;
}

mod float;

cfg_float! {
    pub use crate::float::{to_key, OrderedFloat};
}

pub fn shadowed() {}
pub mod shadow;
pub use self::shadow::*;

pub use self::missing::*;
pub use std::collections::*;
"#;

    const GLOBS_PLATFORM_RS: &str = r#"
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use self::windows::*;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use self::linux::*;
"#;

    const GLOBS_PROCESSES: &str = "pub mod processes { pub fn list() {} }
pub struct Process;
";

    const GLOBS: MapSources = MapSources(&[
        ("my-crate/src/lib.rs", GLOBS_LIB_RS),
        (
            "my-crate/src/sync.rs",
            "pub struct RwLock;
pub struct Mutex;
pub(crate) struct Internal;
struct Private;
",
        ),
        ("my-crate/src/platform/mod.rs", GLOBS_PLATFORM_RS),
        ("my-crate/src/platform/linux.rs", GLOBS_PROCESSES),
        ("my-crate/src/platform/windows.rs", GLOBS_PROCESSES),
        (
            "my-crate/src/args.rs",
            "pub struct Args;
pub enum Value {}
#[macro_export]
macro_rules! args { () => {} }
",
        ),
        (
            "my-crate/src/flavor.rs",
            "pub trait Flavor {}
pub trait Storage {}
flavor! {
    /// The default flavor.
    pub struct FlavorDefault {
        type Index = u32;
    }
}
",
        ),
        (
            "my-crate/src/float.rs",
            "pub struct OrderedFloat;
pub fn to_key() {}
",
        ),
        (
            "my-crate/src/shadow.rs",
            "pub fn shadowed() {}
pub struct Shadow;
",
        ),
    ]);

    #[test]
    fn rewrites_glob_and_macro_items() {
        for (input, page) in [
            // A glob of a private module, next to a cfg'd external re-export.
            ("RwLock", "struct.RwLock.html"),
            ("Mutex", "struct.Mutex.html"),
            // Through a re-export of an item imported by cfg'd globs.
            ("processes", "processes/index.html"),
            ("crate::processes::list", "processes/fn.list.html"),
            ("Process", "struct.Process.html"),
            // A module with a re-exported macro of the same name.
            ("Args", "struct.Args.html"),
            ("crate::Args", "struct.Args.html"),
            ("Value", "enum.Value.html"),
            ("args!", "macro.args.html"),
            // Items inside item-position macro invocations.
            ("FlavorDefault", "struct.FlavorDefault.html"),
            ("Streams", "type.Streams.html"),
            ("OrderedFloat", "struct.OrderedFloat.html"),
            ("to_key", "fn.to_key.html"),
            // A declared item shadows a glob import of the same name.
            ("shadowed", "fn.shadowed.html"),
            ("Shadow", "shadow/struct.Shadow.html"),
        ] {
            assert_eq!(
                rewrite_with(&GLOBS, &format!("[`{input}`]\n")),
                format!("[`{input}`]\n\n[`{input}`]: {BASE}{page}\n"),
                "{input}"
            );
        }

        for (input, reason) in [
            ("[`Internal`]", "no matching public item `Internal`"),
            ("[`Private`]", "no matching public item `Private`"),
            ("[`HashMap`]", "no matching public item `HashMap`"),
        ] {
            let errors = match links::rewrite(&format!("{input}\n"), &docs(true), &GLOBS) {
                Ok(output) => panic!("{input}: expected error, got {output}"),
                Err(errors) => errors.into_iter().map(|e| e.reason).collect::<Vec<_>>(),
            };

            assert_eq!(errors.len(), 1, "{input}: {errors:?}");
            assert!(errors[0].contains(reason), "{input}: {errors:?}");
        }
    }

    const CYCLES: MapSources = MapSources(&[
        (
            "my-crate/src/lib.rs",
            "mod a;\nmod b;\npub use self::a::*;\npub use self::b::*;\n",
        ),
        (
            "my-crate/src/a.rs",
            "pub use crate::b::*;\npub use crate::*;\npub struct A;\n",
        ),
        (
            "my-crate/src/b.rs",
            "pub use crate::a::*;\npub use crate::*;\npub struct B;\n",
        ),
    ]);

    #[test]
    fn stops_at_glob_cycles() {
        assert_eq!(
            rewrite_with(&CYCLES, "[`A`] [`B`]\n"),
            format!("[`A`] [`B`]\n\n[`A`]: {BASE}struct.A.html\n[`B`]: {BASE}struct.B.html\n")
        );

        let errors = links::rewrite("[`C`]\n", &docs(true), &CYCLES).unwrap_err();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].reason.contains("no matching public item `C`"),
            "{errors:?}"
        );
    }

    const CFG_LIB_RS: &str = r#"
#[cfg(all(feature = "trace", feature = "parking_lot"))]
mod sync;
#[doc(inline)]
#[cfg(all(feature = "trace", feature = "parking_lot"))]
pub use self::sync::*;

#[cfg(all(not(feature = "trace"), feature = "parking_lot"))]
pub use parking_lot::{Mutex, RwLock};

#[cfg(any(feature = "a", feature = "trace"))]
pub struct AnyOf;
#[cfg(all(feature = "a", feature = "trace"))]
pub struct AllOf;
#[cfg(not(feature = "trace"))]
pub struct NotTrace;
#[cfg(target_os = "windows")]
pub struct Windows;
#[cfg(not(unix))]
pub struct NotUnix;
#[cfg(test)]
pub struct Test;

#[cfg(feature = "trace")]
pub mod traced {
    pub fn on() {}
}
#[cfg(not(feature = "trace"))]
pub mod traced {
    pub fn off() {}
}

#[cfg(unix)]
pub use parking_lot::Condvar;
#[cfg(windows)]
pub struct Condvar;
"#;

    const CFG: MapSources = MapSources(&[
        ("my-crate/src/lib.rs", CFG_LIB_RS),
        (
            "my-crate/src/sync.rs",
            "pub struct RwLock<T>(T);\npub struct Mutex<T>(T);\n",
        ),
        (
            "/registry/parking_lot/src/lib.rs",
            "pub type RwLock<T> = Inner<T>;\npub type Mutex<T> = Inner<T>;\npub type Condvar = Inner<()>;\n",
        ),
    ]);

    fn cfg_docs(features: &[&str]) -> links::DocsRs<'static> {
        links::DocsRs {
            deps: vec![links::Dep {
                ident: "parking_lot".to_owned(),
                package: "parking_lot".to_owned(),
                crate_name: "parking_lot".to_owned(),
                root: Some("/registry/parking_lot".into()),
                entry: "src/lib.rs".into(),
                manifest: None,
            }],
            features: Some(Rc::new(features.iter().map(|f| (*f).to_owned()).collect())),
            ..docs(true)
        }
    }

    #[test]
    fn evaluates_cfg_with_docs_rs_features() {
        let all = &["trace", "parking_lot"][..];
        let default = &["parking_lot"][..];

        for (features, input, url) in [
            // The crate's own items, which docs.rs documents.
            (all, "RwLock", Some("struct.RwLock.html")),
            (all, "Mutex", Some("struct.Mutex.html")),
            // The re-export of a dependency is all there is without `trace`.
            (default, "RwLock", Some("type.RwLock.html")),
            (default, "Mutex", Some("type.Mutex.html")),
            (&[], "RwLock", None),
            (all, "AnyOf", Some("struct.AnyOf.html")),
            (&["a"], "AnyOf", Some("struct.AnyOf.html")),
            (default, "AnyOf", None),
            (all, "AllOf", None),
            (&["a", "trace"], "AllOf", Some("struct.AllOf.html")),
            (all, "NotTrace", None),
            (default, "NotTrace", Some("struct.NotTrace.html")),
            // Other predicates are left visible, except `test`.
            (all, "Windows", Some("struct.Windows.html")),
            (all, "NotUnix", Some("struct.NotUnix.html")),
            (all, "Test", None),
            // Of modules declared twice under exclusive predicates, the one
            // enabled is followed.
            (all, "traced::on", Some("traced/fn.on.html")),
            (all, "traced::off", None),
            (default, "traced::off", Some("traced/fn.off.html")),
            // An item of the crate is preferred over a re-export of another
            // crate when both remain.
            (all, "Condvar", Some("struct.Condvar.html")),
        ] {
            let docs = cfg_docs(features);

            match (links::rewrite(&format!("[`{input}`]\n"), &docs, &CFG), url) {
                (Ok(output), Some(page)) => assert_eq!(
                    output,
                    format!("[`{input}`]\n\n[`{input}`]: {BASE}{page}\n"),
                    "{input} with {features:?}"
                ),
                (Err(errors), None) => {
                    assert_eq!(errors.len(), 1, "{input} with {features:?}: {errors:?}");
                    assert!(
                        errors[0].reason.contains("no matching public item")
                            || errors[0].reason.contains("no public module or type"),
                        "{input} with {features:?}: {errors:?}"
                    );
                }
                (result, url) => {
                    panic!("{input} with {features:?}: expected {url:?}, got {result:?}")
                }
            }
        }
    }

    #[test]
    fn rewrites_disambiguators() {
        for (input, page) in [
            ("struct@Foo", "struct.Foo.html"),
            ("enum@Color", "enum.Color.html"),
            ("trait@Run", "trait.Run.html"),
            ("union@Bits", "union.Bits.html"),
            ("mod@a", "a/index.html"),
            ("module@a::b", "a/b/index.html"),
            ("const@LIMIT", "constant.LIMIT.html"),
            ("constant@LIMIT", "constant.LIMIT.html"),
            ("fn@make", "fn.make.html"),
            ("function@make", "fn.make.html"),
            ("method@Foo::method", "struct.Foo.html#method.method"),
            ("tyalias@Alias", "type.Alias.html"),
            ("static@STATE", "static.STATE.html"),
            ("type@Foo", "struct.Foo.html"),
            ("type@Alias", "type.Alias.html"),
            ("type@twice", "twice/index.html"),
            ("value@twice", "fn.twice.html"),
            ("value@LIMIT", "constant.LIMIT.html"),
            ("macro@root", "macro.root.html"),
            ("field@a::Bar::field", "a/struct.Bar.html#structfield.field"),
            ("variant@Color::Red", "enum.Color.html#variant.Red"),
        ] {
            assert_eq!(
                rewrite(&format!("[`{input}`]\n")),
                format!("[`{input}`]\n\n[`{input}`]: {BASE}{page}\n"),
                "{input}"
            );
        }
    }

    const SPLIT_IMPLS: MapSources = MapSources(&[
        (
            "my-crate/src/lib.rs",
            "mod driver;\npub use self::driver::Driver;\n",
        ),
        (
            "my-crate/src/driver.rs",
            "pub struct Driver { pub field: u32 }
mod capture;
mod inline {
    mod deeper;
    impl super::Driver { pub fn inline(&self) {} }
}
#[path = \"elsewhere.rs\"]
mod renamed;
",
        ),
        (
            "my-crate/src/driver/capture.rs",
            "use super::Driver;
impl Driver {
    pub async fn snapshot(&self, name: &str) {}
    fn private(&self) {}
    pub const LIMIT: usize = 1;
}
impl Default for Driver { fn default() -> Self { todo!() } }
mod nested;
",
        ),
        (
            "my-crate/src/driver/capture/nested.rs",
            "impl crate::Driver { pub fn nested(&self) {} pub fn both(&self) {} }\n",
        ),
        (
            "my-crate/src/driver/inline/deeper.rs",
            "impl crate::driver::Driver { pub fn deeper(&self) {} }\n",
        ),
        (
            "my-crate/src/elsewhere.rs",
            "impl crate::Driver { pub fn renamed(&self) {} }\n",
        ),
        (
            "my-crate/src/sibling.rs",
            "impl crate::Driver { pub fn sibling(&self) {} }\n",
        ),
    ]);

    #[test]
    fn rewrites_members_from_impls_in_child_modules() {
        for (input, page) in [
            ("Driver::snapshot", "struct.Driver.html#method.snapshot"),
            (
                "Driver::LIMIT",
                "struct.Driver.html#associatedconstant.LIMIT",
            ),
            ("Driver::default", "struct.Driver.html#method.default"),
            ("Driver::nested", "struct.Driver.html#method.nested"),
            ("Driver::inline", "struct.Driver.html#method.inline"),
            ("Driver::deeper", "struct.Driver.html#method.deeper"),
            ("Driver::renamed", "struct.Driver.html#method.renamed"),
            ("Driver::field", "struct.Driver.html#structfield.field"),
        ] {
            assert_eq!(
                rewrite_with(&SPLIT_IMPLS, &format!("[`{input}`]\n")),
                format!("[`{input}`]\n\n[`{input}`]: {BASE}{page}\n"),
                "{input}"
            );
        }

        for (input, reason) in [
            ("[`Driver::private`]", "cannot tell what kind of member"),
            ("[`Driver::sibling`]", "cannot tell what kind of member"),
        ] {
            let errors = match links::rewrite(&format!("{input}\n"), &docs(true), &SPLIT_IMPLS) {
                Ok(output) => panic!("{input}: expected error, got {output}"),
                Err(errors) => errors.into_iter().map(|e| e.reason).collect::<Vec<_>>(),
            };

            assert_eq!(errors.len(), 1, "{input}: {errors:?}");
            assert!(errors[0].contains(reason), "{input}: {errors:?}");
        }
    }

    /// Inherent impls in sibling modules of the module a type is defined
    /// in, as evalite has them.
    const SIBLING_IMPLS: MapSources = MapSources(&[
        (
            "my-crate/src/lib.rs",
            "mod types;
mod literal;
mod structure;
mod complete;
mod rewrite;
mod other;
mod shadow;
mod unknown;
mod inline {
    impl crate::Structure { pub fn inline(&self) {} }
}
pub use self::types::Type;
pub use self::structure::Structure;
",
        ),
        ("my-crate/src/types.rs", "pub struct Type;\n"),
        (
            "my-crate/src/literal.rs",
            "use crate::types::Type;
impl Type { pub fn parse(s: &str) -> Self { todo!() } fn private(&self) {} }
",
        ),
        ("my-crate/src/structure.rs", "pub struct Structure;\n"),
        (
            "my-crate/src/complete.rs",
            "use super::*;
impl Structure { pub fn complete(&self) {} pub fn apply(&self) {} }
",
        ),
        (
            "my-crate/src/rewrite.rs",
            "impl super::structure::Structure { pub fn rewrite(&self) {} }\n",
        ),
        (
            "my-crate/src/other.rs",
            "pub struct Type;
impl Type { pub fn other(&self) {} }
",
        ),
        (
            "my-crate/src/shadow.rs",
            "use super::*;
use crate::other::Type;
impl Type { pub fn shadowed(&self) {} }
",
        ),
        (
            "my-crate/src/unknown.rs",
            "impl Type { pub fn unknown(&self) {} }\n",
        ),
    ]);

    #[test]
    fn rewrites_members_from_impls_in_sibling_modules() {
        for (input, page) in [
            ("Type::parse", "struct.Type.html#method.parse"),
            (
                "Structure::complete",
                "struct.Structure.html#method.complete",
            ),
            ("Structure::apply", "struct.Structure.html#method.apply"),
            ("Structure::rewrite", "struct.Structure.html#method.rewrite"),
            ("Structure::inline", "struct.Structure.html#method.inline"),
        ] {
            assert_eq!(
                rewrite_with(&SIBLING_IMPLS, &format!("[`{input}`]\n")),
                format!("[`{input}`]\n\n[`{input}`]: {BASE}{page}\n"),
                "{input}"
            );
        }

        // Impls of another type of the same name, or whose type cannot be
        // told to be this one, are not looked into.
        for input in [
            "[`Type::private`]",
            "[`Type::other`]",
            "[`Type::shadowed`]",
            "[`Type::unknown`]",
        ] {
            let errors = match links::rewrite(&format!("{input}\n"), &docs(true), &SIBLING_IMPLS) {
                Ok(output) => panic!("{input}: expected error, got {output}"),
                Err(errors) => errors.into_iter().map(|e| e.reason).collect::<Vec<_>>(),
            };

            assert_eq!(errors.len(), 1, "{input}: {errors:?}");
            assert!(
                errors[0].contains("cannot tell what kind of member"),
                "{input}: {errors:?}"
            );
        }
    }

    /// A type of the same name in a sibling module has the member, the
    /// re-exported type does not.
    const SAME_NAME_IMPLS: MapSources = MapSources(&[
        (
            "my-crate/src/lib.rs",
            "mod types;\nmod other;\npub use self::types::Type;\n",
        ),
        ("my-crate/src/types.rs", "pub struct Type;\n"),
        (
            "my-crate/src/other.rs",
            "pub struct Type;\nimpl Type { pub fn parse(s: &str) -> Self { todo!() } }\n",
        ),
    ]);

    #[test]
    fn ignores_members_of_same_named_types_in_sibling_modules() {
        let errors = match links::rewrite("[`Type::parse`]\n", &docs(true), &SAME_NAME_IMPLS) {
            Ok(output) => panic!("expected error, got {output}"),
            Err(errors) => errors.into_iter().map(|e| e.reason).collect::<Vec<_>>(),
        };

        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].contains("cannot tell what kind of member"),
            "{errors:?}"
        );
    }

    const COMPONENTS: MapSources = MapSources(&[(
        "my-crate/src/lib.rs",
        r#"
#[function_component]
pub fn Styles() -> Html { html! {} }

#[yew::function_component]
pub fn Qualified() -> Html { html! {} }

#[::yew::function_component(Named)]
pub fn named(props: &Props) -> Html { html! {} }

/// Docs.
#[function_component(r#Raw)]
#[allow(non_snake_case)]
pub fn raw() -> Html { html! {} }

#[function_component_like]
pub fn Other() {}

#[function_component]
fn Private() -> Html { html! {} }
"#,
    )]);

    #[test]
    fn rewrites_function_components_as_structs() {
        for (input, page) in [
            ("Styles", "struct.Styles.html"),
            ("struct@Styles", "struct.Styles.html"),
            ("Qualified", "struct.Qualified.html"),
            ("Named", "struct.Named.html"),
            ("Raw", "struct.Raw.html"),
            ("Other", "fn.Other.html"),
        ] {
            assert_eq!(
                rewrite_with(&COMPONENTS, &format!("[`{input}`]\n")),
                format!("[`{input}`]\n\n[`{input}`]: {BASE}{page}\n"),
                "{input}"
            );
        }

        for (input, reason) in [
            ("[`Styles()`]", "no matching public item `Styles`"),
            ("[`fn@Styles`]", "no matching public item `Styles`"),
            ("[`named`]", "no matching public item `named`"),
            ("[`Private`]", "no matching public item `Private`"),
        ] {
            let errors = match links::rewrite(&format!("{input}\n"), &docs(true), &COMPONENTS) {
                Ok(output) => panic!("{input}: expected error, got {output}"),
                Err(errors) => errors.into_iter().map(|e| e.reason).collect::<Vec<_>>(),
            };

            assert_eq!(errors.len(), 1, "{input}: {errors:?}");
            assert!(errors[0].contains(reason), "{input}: {errors:?}");
        }
    }

    const PROC_MACROS: MapSources = MapSources(&[(
        "my-crate/src/lib.rs",
        r#"
pub struct Connection;

impl Connection {
    pub fn open() {}
}

#[proc_macro_derive(Row, attributes(sql))]
pub fn derive_row(input: TokenStream) -> TokenStream { input }

#[proc_macro_attribute]
pub fn test(args: TokenStream, input: TokenStream) -> TokenStream { input }

#[proc_macro]
pub fn quote(input: TokenStream) -> TokenStream { input }

#[proc_macro_derive(Key)]
pub fn derive_key(input: TokenStream) -> TokenStream { input }

/// Not something a proc-macro crate can export, but it clashes.
pub trait Key {}

#[proc_macro_derive(Hidden)]
fn derive_hidden(input: TokenStream) -> TokenStream { input }

#[macro_export]
macro_rules! test { () => {} }
"#,
    )]);

    #[test]
    fn rewrites_proc_macros() {
        for (input, page) in [
            ("Row", "derive.Row.html"),
            ("derive@Row", "derive.Row.html"),
            ("macro@Row", "derive.Row.html"),
            ("attr@test", "attr.test.html"),
            ("quote!", "macro.quote.html"),
            ("macro@quote", "macro.quote.html"),
            ("crate::quote!", "macro.quote.html"),
            ("derive@Key", "derive.Key.html"),
            ("trait@Key", "trait.Key.html"),
            ("type@Key", "trait.Key.html"),
            ("Key", "trait.Key.html"),
            ("test!", "macro.test.html"),
        ] {
            assert_eq!(
                rewrite_with(&PROC_MACROS, &format!("[`{input}`]\n")),
                format!("[`{input}`]\n\n[`{input}`]: {BASE}{page}\n"),
                "{input}"
            );
        }

        for (input, reason) in [
            ("[`macro@test`]", "`test` is ambiguous"),
            ("[`derive@Hidden`]", "no matching public item `Hidden`"),
            ("[`derive@quote`]", "no matching public item `quote`"),
            ("[`attr@Row`]", "no matching public item `Row`"),
            (
                "[`Row!`]",
                "no `#[macro_export]` or procedural macro named `Row`",
            ),
            ("[`derive_row`]", "no matching public item `derive_row`"),
            ("[`fn@test`]", "no matching public item `test`"),
        ] {
            let errors = match links::rewrite(&format!("{input}\n"), &docs(true), &PROC_MACROS) {
                Ok(output) => panic!("{input}: expected error, got {output}"),
                Err(errors) => errors.into_iter().map(|e| e.reason).collect::<Vec<_>>(),
            };

            assert_eq!(errors.len(), 1, "{input}: {errors:?}");
            assert!(errors[0].contains(reason), "{input}: {errors:?}");
        }
    }

    const WORKSPACE: MapSources = MapSources(&[
        (
            "my-crate/src/lib.rs",
            r#"
pub use my_crate_macros::{Provider, test as test_attr};
pub use ::my_crate_macros::quote;
#[doc(inline)]
pub use my_crate_macros::Key;
pub use my_crate_macros::sub;
pub use my_crate_macros::rules;
pub use renamed::Thing;
pub use my_crate_macros::Missing;
pub use registry::Foreign;

pub trait Key {}

pub mod nested {
    pub use my_crate_macros::Provider as Nested;
}

pub mod globbed {
    pub use my_crate_macros::*;
}
"#,
        ),
        (
            "my-crate-macros/src/lib.rs",
            r#"
mod inner;
pub mod sub;
pub use crate::inner::Thing;

#[proc_macro_derive(Provider, attributes(dependency))]
pub fn derive_provider(input: TokenStream) -> TokenStream { input }

#[proc_macro_attribute]
pub fn test(args: TokenStream, input: TokenStream) -> TokenStream { input }

#[proc_macro]
pub fn quote(input: TokenStream) -> TokenStream { input }

#[proc_macro_derive(Key)]
pub fn derive_key(input: TokenStream) -> TokenStream { input }

#[macro_export]
macro_rules! rules { () => {} }
"#,
        ),
        (
            "my-crate-macros/src/sub.rs",
            "pub struct Deep;\nimpl Deep { pub fn go(&self) {} }\n",
        ),
        ("my-crate-macros/src/inner.rs", "pub struct Thing;\n"),
        ("renamed/src/lib.rs", "pub struct Thing;\n"),
    ]);

    fn workspace_docs() -> links::DocsRs<'static> {
        links::DocsRs {
            deps: vec![
                links::Dep {
                    ident: "my_crate_macros".to_owned(),
                    package: "my-crate-macros".to_owned(),
                    crate_name: "my_crate_macros".to_owned(),
                    root: None,
                    entry: "my-crate-macros/src/lib.rs".into(),
                    manifest: None,
                },
                links::Dep {
                    ident: "renamed".to_owned(),
                    package: "renamed-package".to_owned(),
                    crate_name: "renamed_package".to_owned(),
                    root: None,
                    entry: "renamed/src/lib.rs".into(),
                    manifest: None,
                },
            ],
            ..docs(true)
        }
    }

    #[test]
    fn rewrites_reexports_from_dependencies() {
        for (input, page) in [
            ("Provider", "derive.Provider.html"),
            ("derive@Provider", "derive.Provider.html"),
            ("crate::Provider", "derive.Provider.html"),
            ("attr@test_attr", "attr.test_attr.html"),
            ("test_attr", "attr.test_attr.html"),
            ("quote!", "macro.quote.html"),
            ("crate::quote!", "macro.quote.html"),
            ("macro@quote#imports", "macro.quote.html#imports"),
            ("derive@Key", "derive.Key.html"),
            ("trait@Key", "trait.Key.html"),
            ("Key", "trait.Key.html"),
            ("sub", "sub/index.html"),
            ("sub::Deep", "sub/struct.Deep.html"),
            ("sub::Deep::go", "sub/struct.Deep.html#method.go"),
            ("rules!", "macro.rules.html"),
            ("Thing", "struct.Thing.html"),
            ("nested::Nested", "nested/derive.Nested.html"),
            ("globbed::Provider", "globbed/derive.Provider.html"),
            ("globbed::sub::Deep", "globbed/sub/struct.Deep.html"),
        ] {
            let output =
                match links::rewrite(&format!("[`{input}`]\n"), &workspace_docs(), &WORKSPACE) {
                    Ok(output) => output,
                    Err(errors) => panic!("{input}: {errors:?}"),
                };

            assert_eq!(
                output,
                format!("[`{input}`]\n\n[`{input}`]: {BASE}{page}\n"),
                "{input}"
            );
        }

        for (input, reason) in [
            ("[`Missing`]", "no matching public item `Missing`"),
            ("[`Foreign`]", "no matching public item `Foreign`"),
            (
                "[`derive_provider`]",
                "no matching public item `derive_provider`",
            ),
        ] {
            let errors = match links::rewrite(&format!("{input}\n"), &workspace_docs(), &WORKSPACE)
            {
                Ok(output) => panic!("{input}: expected error, got {output}"),
                Err(errors) => errors.into_iter().map(|e| e.reason).collect::<Vec<_>>(),
            };

            assert_eq!(errors.len(), 1, "{input}: {errors:?}");
            assert!(errors[0].contains(reason), "{input}: {errors:?}");
        }

        // Without the dependency, the re-export is not followed.
        let errors = links::rewrite("[`Provider`]\n", &docs(true), &WORKSPACE).unwrap_err();
        assert!(
            errors[0]
                .reason
                .contains("no matching public item `Provider`")
        );
    }

    const REGISTRY: MapSources = MapSources(&[
        (
            "my-crate/src/lib.rs",
            r#"
use serde::Serialize;
use json::{json, Value as JsonValue};
use crate::private::Local;
pub use serde::Deserialize;
#[doc(no_inline)]
pub use serde::de::Error;
pub use json::Value;
mod private { pub struct Local; }
"#,
        ),
        (
            "/registry/serde-1.0.0/src/lib.rs",
            r#"
pub mod de;
mod private;
mod spawn;
pub use crate::private::Hidden;
pub use spawn::spawn;
pub use serde_derive::Derived;
pub trait Serialize { fn serialize(&self); }
pub trait Deserialize {}
#[macro_export]
macro_rules! forward { () => {} }
"#,
        ),
        (
            "/registry/serde-1.0.0/src/de.rs",
            "pub trait Error {}\npub struct Deserializer;\nimpl Deserializer { pub fn new() {} }\n",
        ),
        (
            "/registry/serde-1.0.0/src/private.rs",
            "pub struct Hidden;\n",
        ),
        ("/registry/serde-1.0.0/src/spawn.rs", "pub fn spawn() {}\n"),
        (
            "/registry/serde_json-1.0.0/src/lib.rs",
            "pub enum Value { Null }\n#[macro_export]\nmacro_rules! json { () => {} }\n",
        ),
    ]);

    fn registry_docs() -> links::DocsRs<'static> {
        links::DocsRs {
            deps: vec![
                links::Dep {
                    ident: "serde".to_owned(),
                    package: "serde".to_owned(),
                    crate_name: "serde".to_owned(),
                    root: Some("/registry/serde-1.0.0".into()),
                    entry: "src/lib.rs".into(),
                    manifest: None,
                },
                links::Dep {
                    ident: "json".to_owned(),
                    package: "serde_json".to_owned(),
                    crate_name: "serde_json".to_owned(),
                    root: Some("/registry/serde_json-1.0.0".into()),
                    entry: "src/lib.rs".into(),
                    manifest: None,
                },
            ],
            ..docs(true)
        }
    }

    #[test]
    fn rewrites_links_to_dependencies() {
        const SERDE: &str = "https://docs.rs/serde/latest/serde/";
        const JSON: &str = "https://docs.rs/serde_json/latest/serde_json/";

        for (input, url) in [
            ("serde::Serialize", format!("{SERDE}trait.Serialize.html")),
            (
                "serde::Serialize::serialize",
                format!("{SERDE}trait.Serialize.html#tymethod.serialize"),
            ),
            ("Serialize", format!("{SERDE}trait.Serialize.html")),
            ("trait@Serialize", format!("{SERDE}trait.Serialize.html")),
            ("serde", format!("{SERDE}index.html")),
            ("serde#derive", format!("{SERDE}index.html#derive")),
            ("serde::de", format!("{SERDE}de/index.html")),
            (
                "serde::de::Deserializer::new",
                format!("{SERDE}de/struct.Deserializer.html#method.new"),
            ),
            ("serde::Hidden", format!("{SERDE}struct.Hidden.html")),
            ("serde::forward!", format!("{SERDE}macro.forward.html")),
            ("serde::spawn", format!("{SERDE}fn.spawn.html")),
            ("Deserialize", format!("{BASE}trait.Deserialize.html")),
            ("Error", format!("{SERDE}de/trait.Error.html")),
            ("Value", format!("{BASE}enum.Value.html")),
            ("JsonValue", format!("{JSON}enum.Value.html")),
            (
                "JsonValue::Null",
                format!("{JSON}enum.Value.html#variant.Null"),
            ),
            ("json::Value", format!("{JSON}enum.Value.html")),
            ("json::json!", format!("{JSON}macro.json.html")),
            ("json!", format!("{JSON}macro.json.html")),
            (
                "Option",
                "https://doc.rust-lang.org/std/option/enum.Option.html".to_owned(),
            ),
        ] {
            let output =
                match links::rewrite(&format!("[`{input}`]\n"), &registry_docs(), &REGISTRY) {
                    Ok(output) => output,
                    Err(errors) => panic!("{input}: {errors:?}"),
                };

            assert_eq!(
                output,
                format!("[`{input}`]\n\n[`{input}`]: {url}\n"),
                "{input}"
            );
        }

        for (input, reason) in [
            ("[`serde::Missing`]", "no matching public item `Missing`"),
            ("[`serde::Derived`]", "no matching public item `Derived`"),
            (
                "[`serde_json::Value`]",
                "no public module or type `serde_json`",
            ),
            (
                "[`serde_derive::Derived`]",
                "no public module or type `serde_derive`",
            ),
            ("[`Local`]", "no matching public item `Local`"),
            (
                "[`serde::de::forward!`]",
                "exported macros live at the crate root",
            ),
            ("[`missing::forward!`]", "no dependency `missing`"),
        ] {
            let errors = match links::rewrite(&format!("{input}\n"), &registry_docs(), &REGISTRY) {
                Ok(output) => panic!("{input}: expected error, got {output}"),
                Err(errors) => errors.into_iter().map(|e| e.reason).collect::<Vec<_>>(),
            };

            assert_eq!(errors.len(), 1, "{input}: {errors:?}");
            assert!(errors[0].contains(reason), "{input}: {errors:?}");
        }
    }

    /// Sources whose registry packages under `/registry` depend on others.
    struct DepSources {
        files: MapSources,
        /// The dependencies of each package, by the name it uses for them.
        deps: &'static [(&'static str, &'static [(&'static str, &'static str)])],
    }

    impl links::Sources for DepSources {
        fn read(&self, root: Option<&Path>, path: &RelativePath) -> Result<Option<String>> {
            self.files.read(root, path)
        }

        fn dependencies(&self, dep: &links::Dep) -> Result<Vec<links::Dep>> {
            let Some((_, deps)) = self.deps.iter().find(|(p, _)| *p == dep.package) else {
                return Ok(Vec::new());
            };

            Ok(deps
                .iter()
                .map(|(ident, package)| links::Dep {
                    ident: (*ident).to_owned(),
                    package: (*package).to_owned(),
                    crate_name: package.replace('-', "_"),
                    root: Some(format!("/registry/{package}").into()),
                    entry: "src/lib.rs".into(),
                    manifest: None,
                })
                .collect())
        }
    }

    const FACADE: DepSources = DepSources {
        files: MapSources(&[
            (
                "my-crate/src/lib.rs",
                "pub use facade::Serialize as Reexported;\n",
            ),
            (
                "/registry/facade/src/lib.rs",
                r#"
#[macro_use]
mod root;
crate_root!();
pub use facade_derive::{Serialize, Deserialize, main};
pub use facade_core::*;
#[doc(no_inline)]
pub use facade_core::Error;
pub use renamed_core::Other;
"#,
            ),
            (
                "/registry/facade/src/root.rs",
                r#"
macro_rules! crate_root {
    () => {
        pub use facade_core::{de, forward, Serialize};
    };
}
"#,
            ),
            (
                "/registry/facade-core/src/lib.rs",
                r#"
pub trait Serialize { fn serialize(&self); }
pub trait Deserialize {}
pub trait Error {}
pub struct Other;
pub mod de { pub trait DeserializeOwned {} }
pub use deeper::Deep;
#[macro_export]
macro_rules! forward { () => {} }
"#,
            ),
            (
                "/registry/facade-derive/src/lib.rs",
                r#"
#[proc_macro_derive(Serialize)]
pub fn derive_serialize(input: TokenStream) -> TokenStream { input }
#[proc_macro_derive(Deserialize)]
pub fn derive_deserialize(input: TokenStream) -> TokenStream { input }
#[proc_macro_attribute]
pub fn main(args: TokenStream, input: TokenStream) -> TokenStream { input }
"#,
            ),
            ("/registry/deeper/src/lib.rs", "pub struct Deep;\n"),
        ]),
        deps: &[
            (
                "facade",
                &[
                    ("facade_core", "facade-core"),
                    ("facade_derive", "facade-derive"),
                    ("renamed_core", "facade-core"),
                ],
            ),
            ("facade-core", &[("deeper", "deeper")]),
        ],
    };

    fn facade_docs() -> links::DocsRs<'static> {
        links::DocsRs {
            deps: vec![links::Dep {
                ident: "facade".to_owned(),
                package: "facade".to_owned(),
                crate_name: "facade".to_owned(),
                root: Some("/registry/facade".into()),
                entry: "src/lib.rs".into(),
                manifest: None,
            }],
            ..docs(true)
        }
    }

    #[test]
    fn rewrites_reexports_from_dependencies_of_dependencies() {
        const URL: &str = "https://docs.rs/facade/latest/facade/";
        const CORE: &str = "https://docs.rs/facade-core/latest/facade_core/";

        for (input, url) in [
            ("facade::Serialize", format!("{URL}trait.Serialize.html")),
            (
                "trait@facade::Serialize",
                format!("{URL}trait.Serialize.html"),
            ),
            (
                "derive@facade::Serialize",
                format!("{URL}derive.Serialize.html"),
            ),
            (
                "facade::Serialize::serialize",
                format!("{URL}trait.Serialize.html#tymethod.serialize"),
            ),
            (
                "facade::Deserialize",
                format!("{URL}trait.Deserialize.html"),
            ),
            (
                "derive@facade::Deserialize",
                format!("{URL}derive.Deserialize.html"),
            ),
            ("facade::main", format!("{URL}attr.main.html")),
            ("facade::forward!", format!("{URL}macro.forward.html")),
            (
                "facade::de::DeserializeOwned",
                format!("{URL}de/trait.DeserializeOwned.html"),
            ),
            ("facade::Other", format!("{URL}struct.Other.html")),
            ("facade::Error", format!("{CORE}trait.Error.html")),
            ("Reexported", format!("{BASE}trait.Reexported.html")),
        ] {
            let output = match links::rewrite(&format!("[`{input}`]\n"), &facade_docs(), &FACADE) {
                Ok(output) => output,
                Err(errors) => panic!("{input}: {errors:?}"),
            };

            assert_eq!(
                output,
                format!("[`{input}`]\n\n[`{input}`]: {url}\n"),
                "{input}"
            );
        }

        for (input, reason) in [
            // Dependencies are followed two levels deep.
            ("[`facade::Deep`]", "no matching public item `Deep`"),
            (
                "[`facade_core::Serialize`]",
                "no public module or type `facade_core`",
            ),
        ] {
            let errors = match links::rewrite(&format!("{input}\n"), &facade_docs(), &FACADE) {
                Ok(output) => panic!("{input}: expected error, got {output}"),
                Err(errors) => errors.into_iter().map(|e| e.reason).collect::<Vec<_>>(),
            };

            assert_eq!(errors.len(), 1, "{input}: {errors:?}");
            assert!(errors[0].contains(reason), "{input}: {errors:?}");
        }
    }

    #[test]
    fn rewrites_fragments() {
        for (input, page) in [
            ("Foo#thread-safety", "struct.Foo.html#thread-safety"),
            ("struct@Foo#thread-safety", "struct.Foo.html#thread-safety"),
            ("crate::a::Bar#fields", "a/struct.Bar.html#fields"),
            (
                "crate::a#why-isnt-this-a-derive",
                "a/index.html#why-isnt-this-a-derive",
            ),
            ("mod@a::b#section", "a/b/index.html#section"),
            ("macro@crate::root#imports", "macro.root.html#imports"),
            ("root!#imports", "macro.root.html#imports"),
            ("make()#example", "fn.make.html#example"),
            ("crate#top", "index.html#top"),
            ("Foo<T>#x", "struct.Foo.html#x"),
        ] {
            assert_eq!(
                rewrite(&format!("[`{input}`]\n")),
                format!("[`{input}`]\n\n[`{input}`]: {BASE}{page}\n"),
                "{input}"
            );
        }

        assert_eq!(
            rewrite(
                "[`Connection`] and [text](Foo#thread-safety)\n\n[`Connection`]: Foo#thread-safety\n"
            ),
            format!(
                "[`Connection`] and [text][Foo#thread-safety]\n\n[`Connection`]: {BASE}struct.Foo.html#thread-safety\n[Foo#thread-safety]: {BASE}struct.Foo.html#thread-safety\n"
            )
        );

        assert_eq!(
            rewrite_with(
                &PROC_MACROS,
                "[`Row` derive]\n\n[`Row` derive]: derive@Row#attributes\n"
            ),
            format!("[`Row` derive]\n\n[`Row` derive]: {BASE}derive.Row.html#attributes\n")
        );

        for input in ["[`Foo::method#x`]", "[`Color::Red#x`]"] {
            let errors = rewrite_err(&format!("{input}\n"));
            assert_eq!(errors.len(), 1, "{input}: {errors:?}");
            assert!(
                errors[0].contains("cannot have an anchor"),
                "{input}: {errors:?}"
            );
        }

        // Not item links.
        for dest in ["Foo#", "Foo#a b", "#anchor", "config.md#section", "Foo#a#b"] {
            assert!(!links::is_item_link(dest), "{dest}");
        }
    }

    #[test]
    fn strips_generic_parameters() {
        for (input, page) in [
            ("Foo<T>", "struct.Foo.html"),
            ("Foo<'a, T: Clone>", "struct.Foo.html"),
            ("Foo<Box<dyn Fn() -> u32>>", "struct.Foo.html"),
            ("Foo::<T>::method", "struct.Foo.html#method.method"),
            ("Foo::<T>", "struct.Foo.html"),
            ("Foo<T>::method", "struct.Foo.html#method.method"),
            ("a::Bar<'_>", "a/struct.Bar.html"),
            ("struct@Foo<T>", "struct.Foo.html"),
            ("Run<T>::run()", "trait.Run.html#tymethod.run"),
        ] {
            assert_eq!(
                rewrite(&format!("[`{input}`]\n")),
                format!("[`{input}`]\n\n[`{input}`]: {BASE}{page}\n"),
                "{input}"
            );
        }

        // Brackets cannot go in a link label, but they can go in a destination.
        assert_eq!(
            rewrite("[`Foo<[u32]>`][foo-u32]\n\n[foo-u32]: Foo<[u32]>\n"),
            format!("[`Foo<[u32]>`][foo-u32]\n\n[foo-u32]: {BASE}struct.Foo.html\n")
        );

        assert_eq!(
            rewrite("[text](Foo<T>)\n"),
            format!("[text][Foo<T>]\n\n[Foo<T>]: {BASE}struct.Foo.html\n")
        );

        for dest in [
            "Foo<T",
            "Foo<T>>",
            "Foo<T>bar",
            "Foo<T><U>",
            "<T>",
            "<T>::Foo",
            "Foo->T",
        ] {
            assert!(!links::is_item_link(dest), "{dest}");
        }
    }

    #[test]
    fn stops_at_code() {
        let source = format!("{WORDMARK}\n//!\n{BADGE}\n\nuse std::fmt;\n");
        assert_eq!(rest(&source, true), "\nuse std::fmt;\n");
    }

    const ALIASES: MapSources = MapSources(&[
        (
            "my-crate/src/lib.rs",
            r#"
pub mod phrasebookcatalog01 { pub struct Local; }
pub mod outer;
mod top { pub struct Top; }

#[allow(unused_imports)]
extern crate phrasebookcatalog01 as phrasebook_catalog;
use ::phrasebookcatalog01 as catalog;
extern crate serde;
use ::json;

#[doc(inline)]
pub use core_dep as types;
pub use core_dep as linked;
pub use ::core_dep;
#[doc(inline)]
pub extern crate core_dep as inlined;
#[cfg(feature = "yew")]
#[doc(inline)]
pub use yew_dep as yew;
#[cfg(feature = "other")]
#[doc(inline)]
pub use yew_dep as other;
"#,
        ),
        (
            "my-crate/src/outer.rs",
            "mod hidden;\npub mod inner;\npub struct Visible;\n",
        ),
        ("my-crate/src/outer/hidden.rs", "pub struct Hidden;\n"),
        (
            "my-crate/src/outer/inner.rs",
            r#"
pub mod deepest;
pub use super::hidden::Hidden;
pub use super::Visible;
pub use super::super::top::Top;
pub use super::super::outer::Visible as Again;
"#,
        ),
        (
            "my-crate/src/outer/inner/deepest.rs",
            "pub use super::super::hidden::Hidden as Deep;\n",
        ),
        (
            "/registry/phrasebook-catalog/src/lib.rs",
            "pub struct Catalog;\nimpl Catalog { pub fn get(&self) {} }\n",
        ),
        (
            "/registry/serde/src/lib.rs",
            r#"
pub trait Deserializer { fn deserialize_u32(self); }
pub mod de { pub struct Error; }
#[macro_export]
macro_rules! forward { () => {} }
"#,
        ),
        (
            "/registry/serde_json/src/lib.rs",
            "pub enum Value { Null }\n",
        ),
        (
            "core-dep/src/lib.rs",
            "pub mod ids;\npub use self::ids::UserId;\npub struct Session;\n",
        ),
        ("core-dep/src/ids.rs", "pub struct UserId;\n"),
        ("yew-dep/src/lib.rs", "pub struct Component;\n"),
    ]);

    fn aliases_docs() -> links::DocsRs<'static> {
        fn dep(ident: &str, package: &str, root: Option<&str>, entry: &str) -> links::Dep {
            links::Dep {
                ident: ident.to_owned(),
                package: package.to_owned(),
                crate_name: package.replace('-', "_"),
                root: root.map(Into::into),
                entry: entry.into(),
                manifest: None,
            }
        }

        links::DocsRs {
            deps: vec![
                dep(
                    "phrasebookcatalog01",
                    "phrasebook-catalog",
                    Some("/registry/phrasebook-catalog"),
                    "src/lib.rs",
                ),
                dep("serde", "serde", Some("/registry/serde"), "src/lib.rs"),
                dep(
                    "json",
                    "serde_json",
                    Some("/registry/serde_json"),
                    "src/lib.rs",
                ),
                dep("core_dep", "core-dep", None, "core-dep/src/lib.rs"),
                dep("yew_dep", "yew-dep", None, "yew-dep/src/lib.rs"),
            ],
            features: Some(Rc::new(std::collections::HashSet::from(["yew".to_owned()]))),
            ..docs(true)
        }
    }

    fn rewrite_aliases(input: &str) -> Result<String, Vec<String>> {
        links::rewrite(&format!("[`{input}`]\n"), &aliases_docs(), &ALIASES)
            .map_err(|errors| errors.into_iter().map(|e| e.reason).collect())
    }

    fn assert_aliases(cases: &[(&str, String)]) {
        for (input, url) in cases {
            let output = match rewrite_aliases(input) {
                Ok(output) => output,
                Err(errors) => panic!("{input}: {errors:?}"),
            };

            assert_eq!(
                output,
                format!("[`{input}`]\n\n[`{input}`]: {url}\n"),
                "{input}"
            );
        }
    }

    fn assert_aliases_err(cases: &[(&str, &str)]) {
        for (input, reason) in cases {
            let errors = match rewrite_aliases(input) {
                Ok(output) => panic!("{input}: expected error, got {output}"),
                Err(errors) => errors,
            };

            assert_eq!(errors.len(), 1, "{input}: {errors:?}");
            assert!(errors[0].contains(reason), "{input}: {errors:?}");
        }
    }

    /// `extern crate dep as alias;` and `use ::dep as alias;` in the crate
    /// root name the crate for links in the crate documentation.
    #[test]
    fn rewrites_private_crate_aliases() {
        const CATALOG: &str = "https://docs.rs/phrasebook-catalog/latest/phrasebook_catalog/";
        const SERDE: &str = "https://docs.rs/serde/latest/serde/";

        assert_aliases(&[
            ("phrasebook_catalog", format!("{CATALOG}index.html")),
            (
                "phrasebook_catalog::Catalog",
                format!("{CATALOG}struct.Catalog.html"),
            ),
            (
                "phrasebook_catalog::Catalog::get",
                format!("{CATALOG}struct.Catalog.html#method.get"),
            ),
            ("catalog", format!("{CATALOG}index.html")),
            ("catalog::Catalog", format!("{CATALOG}struct.Catalog.html")),
            ("serde", format!("{SERDE}index.html")),
            ("serde::de::Error", format!("{SERDE}de/struct.Error.html")),
            (
                "json::Value",
                "https://docs.rs/serde_json/latest/serde_json/enum.Value.html".to_owned(),
            ),
            // The crate's own module shadows the dependency.
            (
                "phrasebookcatalog01::Local",
                format!("{BASE}phrasebookcatalog01/struct.Local.html"),
            ),
        ]);

        assert_aliases_err(&[(
            "phrasebook_catalog::Local",
            "no matching public item `Local`",
        )]);
    }

    /// A crate re-exported with `pub use dep as name;` is documented as a
    /// module of the crate with `#[doc(inline)]`, as rustdoc does, and is
    /// linked to otherwise.
    #[test]
    fn rewrites_reexported_crates() {
        const CORE: &str = "https://docs.rs/core-dep/latest/core_dep/";

        assert_aliases(&[
            ("crate::types", format!("{BASE}types/index.html")),
            ("types", format!("{BASE}types/index.html")),
            // Re-exported from a public module of the inlined crate, so
            // documented there.
            (
                "crate::types::UserId",
                format!("{BASE}types/ids/struct.UserId.html"),
            ),
            ("types::Session", format!("{BASE}types/struct.Session.html")),
            ("types::ids", format!("{BASE}types/ids/index.html")),
            (
                "types::ids::UserId",
                format!("{BASE}types/ids/struct.UserId.html"),
            ),
            (
                "inlined::Session",
                format!("{BASE}inlined/struct.Session.html"),
            ),
            ("linked", format!("{CORE}index.html")),
            ("linked::Session", format!("{CORE}struct.Session.html")),
            ("crate::core_dep", format!("{CORE}index.html")),
            (
                "crate::core_dep::UserId",
                format!("{CORE}ids/struct.UserId.html"),
            ),
            ("yew::Component", format!("{BASE}yew/struct.Component.html")),
        ]);

        assert_aliases_err(&[
            ("other::Component", "no public module or type `other`"),
            ("types::Missing", "no matching public item `Missing`"),
        ]);
    }

    /// A path starting with `::` names an item of a crate in the extern
    /// prelude, skipping the items of the crate.
    #[test]
    fn rewrites_global_paths() {
        const CATALOG: &str = "https://docs.rs/phrasebook-catalog/latest/phrasebook_catalog/";
        const SERDE: &str = "https://docs.rs/serde/latest/serde/";

        assert_aliases(&[
            ("::phrasebookcatalog01", format!("{CATALOG}index.html")),
            (
                "::phrasebookcatalog01::Catalog",
                format!("{CATALOG}struct.Catalog.html"),
            ),
            (
                "::serde::Deserializer::deserialize_u32",
                format!("{SERDE}trait.Deserializer.html#tymethod.deserialize_u32"),
            ),
            (
                "trait@::serde::Deserializer",
                format!("{SERDE}trait.Deserializer.html"),
            ),
            ("::serde::de", format!("{SERDE}de/index.html")),
            ("::serde::forward!", format!("{SERDE}macro.forward.html")),
            ("::serde#derive", format!("{SERDE}index.html#derive")),
            (
                "::std::string::String",
                "https://doc.rust-lang.org/std/string/struct.String.html".to_owned(),
            ),
        ]);

        // Inline links too, which are otherwise read as relative URLs.
        let output = links::rewrite("[x](::serde::Deserializer)\n", &aliases_docs(), &ALIASES)
            .unwrap_or_else(|errors| panic!("{errors:?}"));
        assert_eq!(
            output,
            format!(
                "[x][::serde::Deserializer]\n\n[::serde::Deserializer]: {SERDE}trait.Deserializer.html\n"
            )
        );

        assert_aliases_err(&[
            (
                "::phrasebookcatalog01::Local",
                "no matching public item `Local`",
            ),
            ("::phrasebook_catalog", "no dependency `phrasebook_catalog`"),
            ("::types", "no dependency `types`"),
            ("::String", "no dependency `String`"),
            ("::forward!", "no dependency `forward`"),
            ("::serde!", "must name a crate"),
            ("fn@::serde", "names a crate"),
        ]);
    }

    /// `super::` in a `pub use` of a module in a file of its own names the
    /// module it is declared in.
    #[test]
    fn rewrites_reexports_through_super() {
        assert_aliases(&[
            (
                "outer::inner::Hidden",
                format!("{BASE}outer/inner/struct.Hidden.html"),
            ),
            (
                "outer::inner::Visible",
                format!("{BASE}outer/struct.Visible.html"),
            ),
            (
                "outer::inner::Top",
                format!("{BASE}outer/inner/struct.Top.html"),
            ),
            (
                "outer::inner::Again",
                format!("{BASE}outer/struct.Visible.html"),
            ),
            (
                "outer::inner::deepest::Deep",
                format!("{BASE}outer/inner/deepest/struct.Deep.html"),
            ),
        ]);
    }
}
