//! Updating configuration files to the latest version of the format.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use musli::{Decode, Encode};
use nondestructive::toml::{self, TableMut, ValueMut};

use crate::error::{Context, Message, Result};
use crate::global;
use crate::interpolate;
use crate::templates::Templating;
use crate::tilde::Tilde;

use super::{Detected, ManifestVersion, Syntax, VERSION_KEY, convert_template, detect, parse};

/// The settings which are templates.
const TEMPLATES: &[&str] = &["documentation"];

/// The settings of a badge or wordmark which are templates.
const IMAGE_TEMPLATES: &[&str] = &["alt", "src", "href", "height"];

/// A file changed by updating a configuration file.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub(crate) struct UpdatedFile {
    pub(crate) path: PathBuf,
    pub(crate) content: String,
}

/// Update the configuration file at `path` to the latest version.
///
/// Returns the files which have to be written together, the configuration file
/// itself and the templates it refers to which change. This is empty if the
/// file is not outdated or does not exist.
pub(crate) fn update(path: &Path, home: Option<&Path>) -> Result<Vec<UpdatedFile>> {
    let Some(source) = read(path)? else {
        return Ok(Vec::new());
    };

    let mut doc = parse(&source).with_context(|| Message::ParsingFile(path.to_owned()))?;
    let version = ManifestVersion::of(&doc).with_context(|| Message::Path(path.to_owned()))?;

    if !version.is_outdated() || source.trim().is_empty() {
        return Ok(Vec::new());
    }

    let mut files = BTreeMap::new();

    if version < ManifestVersion::MINIJINJA {
        let templating = Templating::new()?;

        let mut cx = Cx {
            dir: path.parent().unwrap_or(Path::new("")),
            home,
            templating: &templating,
            templates: &mut files,
        };

        if let Some(mut root) = doc.as_mut().into_table_mut() {
            cx.settings(&mut root)
                .with_context(|| Message::UpdatingManifest(path.to_owned()))?;

            if let Some(mut repos) = table_at(&mut root, "repo") {
                for key in keys(&repos) {
                    if let Some(mut repo) = table_at(&mut repos, &key) {
                        cx.settings(&mut repo)
                            .with_context(|| Message::UpdatingManifest(path.to_owned()))?;
                    }
                }
            }
        }
    }

    let mut out = vec![UpdatedFile {
        path: path.to_owned(),
        content: with_version(&doc.to_string()),
    }];

    out.extend(
        files
            .into_iter()
            .filter_map(|(path, content)| Some((path, content?)))
            .map(|(path, content)| UpdatedFile { path, content }),
    );

    Ok(out)
}

/// Add the latest version to the top of a configuration file without one.
pub(crate) fn with_version(source: &str) -> String {
    let newline = newline(source);

    // NB: A comment or header which the file starts with would otherwise look
    // like it belongs to the version.
    let separator = match source.trim_start_matches([' ', '\t']).chars().next() {
        Some('#' | '[') => newline,
        _ => "",
    };

    format!(
        "{VERSION_KEY} = \"{}\"{newline}{separator}{source}",
        ManifestVersion::LATEST
    )
}

/// Add the latest version below `comments`, the source of a file with nothing
/// else in it.
///
/// Tables are inserted right after the last setting, so comments below the
/// version would end up in the first table added to the file.
pub(crate) fn with_version_below(comments: &str) -> String {
    let newline = newline(comments);

    format!(
        "{}{newline}{newline}{VERSION_KEY} = \"{}\"{newline}",
        comments.trim_end(),
        ManifestVersion::LATEST
    )
}

fn newline(source: &str) -> &'static str {
    if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    }
}

/// Test if any of the settings in the root of a file or in a `[repo]` section
/// are read differently depending on the version of the file.
pub(crate) fn depends_on_version(table: &toml::Table<'_>) -> bool {
    const KEYS: &[&str] = &["lib", "readme", "wordmark", "badge", "badges", "workflows"];
    let mut keys = TEMPLATES.iter().chain(KEYS);

    if keys.any(|key| table.get(key).is_some()) {
        return true;
    }

    let crates = table.get("crate").and_then(|crates| crates.as_table());

    crates.is_some_and(|crates| {
        crates
            .iter()
            .any(|(_, krate)| krate.as_table().is_some_and(|t| depends_on_version(&t)))
    })
}

/// Read a file, `None` if it does not exist.
fn read(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(source) => Ok(Some(source)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| Message::ReadingFile(path.to_owned())),
    }
}

fn keys(table: &TableMut<'_>) -> Vec<String> {
    let table = table.as_ref();
    table.iter().map(|(key, _)| key.to_owned()).collect()
}

fn table_at<'a>(table: &'a mut TableMut<'_>, key: &str) -> Option<TableMut<'a>> {
    table.get_mut(key)?.into_table_mut()
}

struct Cx<'a> {
    /// The directory of the configuration file.
    dir: &'a Path,
    home: Option<&'a Path>,
    templating: &'a Templating,
    /// The templates which have been converted, `None` if they stay the same.
    templates: &'a mut BTreeMap<PathBuf, Option<String>>,
}

impl Cx<'_> {
    /// Convert the settings in the root of the file or of a `[repo]` section.
    fn settings(&mut self, table: &mut TableMut<'_>) -> Result<()> {
        strings(table, "", TEMPLATES)?;

        for key in ["lib", "readme"] {
            self.template(table, key, Syntax::Text)?;
        }

        if let Some(mut wordmark) = table_at(table, "wordmark") {
            strings(&mut wordmark, "wordmark.", IMAGE_TEMPLATES)?;
        }

        for key in ["badge", "badges"] {
            let Some(mut badges) = table.get_mut(key).and_then(ValueMut::into_array_mut) else {
                continue;
            };

            for index in 0..badges.len() {
                if let Some(mut badge) = badges.get_mut(index).and_then(ValueMut::into_table_mut) {
                    strings(&mut badge, &format!("{key}[{index}]."), IMAGE_TEMPLATES)?;
                }
            }
        }

        if let Some(mut workflows) = table_at(table, "workflows") {
            for key in keys(&workflows) {
                if let Some(workflow) = table_at(&mut workflows, &key) {
                    self.template(&workflow, "template", Syntax::Workflow)?;
                }
            }
        }

        if let Some(mut crates) = table_at(table, "crate") {
            for key in keys(&crates) {
                if let Some(mut krate) = table_at(&mut crates, &key) {
                    self.settings(&mut krate)?;
                }
            }
        }

        Ok(())
    }

    /// Convert the template file which a setting refers to.
    fn template(&mut self, table: &TableMut<'_>, key: &str, syntax: Syntax) -> Result<()> {
        let Some(value) = table.as_ref().get(key).and_then(|v| v.as_str()) else {
            return Ok(());
        };

        // NB: A template which can't be found is warned about when the
        // configuration is loaded.
        let Ok(path) = interpolate::path(value, self.home, interpolate::env) else {
            return Ok(());
        };

        let path = global::normalize(&self.dir.join(path));

        if self.templates.contains_key(&path) {
            return Ok(());
        }

        let Some(source) = read(&path)? else {
            return Ok(());
        };

        // NB: A shared template might have been converted along with another
        // configuration file.
        let converted = match detect(self.templating, &source, syntax) {
            Detected::Handlebars => {
                let converted = convert_template(&source, syntax)
                    .with_context(|| Message::UpdatingTemplate(path.clone()))?;

                (converted != source).then_some(converted)
            }
            Detected::Minijinja | Detected::Either => None,
            Detected::Unclear => {
                tracing::warn!(
                    "Can't tell if template {} uses the syntax of version {}, leaving it as it is",
                    path.tilde(),
                    ManifestVersion::MINIJINJA
                );
                None
            }
        };

        self.templates.insert(path, converted);
        Ok(())
    }
}

/// Convert the templates which are strings in the given table.
fn strings(table: &mut TableMut<'_>, prefix: &str, keys: &[&str]) -> Result<()> {
    for key in keys {
        let Some(mut value) = table.get_mut(*key) else {
            continue;
        };

        let current = value.as_ref();

        let (Some(source), Some(kind)) = (current.as_str(), current.string_kind()) else {
            continue;
        };

        let converted =
            convert_template(source, Syntax::Text).with_context(|| Message::UpdatingSetting {
                key: format!("{prefix}{key}"),
            })?;

        if converted != source {
            value.set_string_kind(converted, kind);
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::{update, with_version};

    #[test]
    fn version_is_first() {
        for (source, expected) in [
            ("", "kick = \"1.0\"\n"),
            ("a = 1\n", "kick = \"1.0\"\na = 1\n"),
            ("\na = 1\n", "kick = \"1.0\"\n\na = 1\n"),
            (
                "# About a.\na = 1\n",
                "kick = \"1.0\"\n\n# About a.\na = 1\n",
            ),
            ("[a]\nb = 1\n", "kick = \"1.0\"\n\n[a]\nb = 1\n"),
            (
                "[[a]]\r\nb = 1\r\n",
                "kick = \"1.0\"\r\n\r\n[[a]]\r\nb = 1\r\n",
            ),
        ] {
            assert_eq!(with_version(source), expected);
        }
    }

    #[test]
    fn updates_settings_and_templates() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("Kick.toml");

        let source = r##"# Defaults.
documentation = "{{docs_rs}}/{{package.name}}" # docs

[variables]
docs_rs = "https://docs.rs" # {{#if a}}

[workflows.ci]
template = "ci.yml"

[[version]]
pattern = "{{literal a}}"

[[badges]]
id = "github"
src = 'https://example.com/{{dash_escape package.repo}}'

[repo."a"]
lib = "lib.md"
readme = "missing.md"
wordmark = { src = "{{{logo}}}", height = "64" }

[repo."b"]
lib = "./lib.md"
"##;

        fs::write(&path, source).unwrap();
        fs::write(root.join("ci.yml"), "group: ${{ github.ref }}\n").unwrap();
        fs::write(
            root.join("lib.md"),
            "{{#if body}}\n{{literal body}}\n{{/if}}\n",
        )
        .unwrap();

        let files = update(&path, None).unwrap();

        let expected = source
            .replace("# Defaults.", "kick = \"1.0\"\n\n# Defaults.")
            .replace(
                "{{dash_escape package.repo}}",
                "{{package.repo | dash_escape}}",
            )
            .replace("{{{logo}}}", "{{logo}}");

        assert_eq!(files.len(), 2);
        assert_eq!(files[0].path, path);
        assert_eq!(files[0].content, expected);
        assert_eq!(files[1].path, root.join("lib.md"));
        assert_eq!(files[1].content, "{% if body %}\n{{body}}\n{% endif %}\n");

        for file in files {
            fs::write(file.path, file.content).unwrap();
        }

        assert_eq!(update(&path, None).unwrap(), []);
    }

    #[test]
    fn updates_settings_of_crates() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("Kick.toml");

        let source = "[crate.a]\n\
            documentation = \"{{{url}}}\"\n\
            readme = \"readme.md\"\n\
            [repo.\"b\".crate.c]\n\
            wordmark = { src = \"{{{logo}}}\" }\n";

        fs::write(&path, source).unwrap();
        fs::write(root.join("readme.md"), "{{#if body}}{{body}}{{/if}}\n").unwrap();

        let files = update(&path, None).unwrap();
        assert_eq!(files.len(), 2, "{files:?}");

        let expected = source
            .replace("{{{url}}}", "{{url}}")
            .replace("{{{logo}}}", "{{logo}}");
        assert_eq!(files[0].content, with_version(&expected));
        assert!(files[1].content.contains("{% if body %}"), "{files:?}");
    }

    /// A template which is shared is only converted along with the first file.
    #[test]
    fn converts_shared_templates_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let shared = root.join("shared.md");
        let workflow = root.join("ci.yml");

        fs::write(
            &shared,
            "# {{package.name}}\n{{#if body}}\n{{body}}\n{{/if}}\n\\{{a}}\n",
        )
        .unwrap();
        fs::write(&workflow, "a: {{{{raw}}}}{{b}}{{{{/raw}}}}\n").unwrap();

        let source = "readme = \"../shared.md\"\n\
            [workflows.ci]\ntemplate = \"../ci.yml\"\n";

        for (name, count) in [("a", 3), ("b", 1)] {
            let path = root.join(name).join("Kick.toml");
            fs::create_dir(root.join(name)).unwrap();
            fs::write(&path, source).unwrap();

            let files = update(&path, None).unwrap();
            assert_eq!(files.len(), count, "{files:?}");

            for file in files {
                fs::write(file.path, file.content).unwrap();
            }

            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                format!("kick = \"1.0\"\n{source}")
            );
            assert_eq!(
                fs::read_to_string(&shared).unwrap(),
                "# {{package.name}}\n{% if body %}\n{{body}}\n{% endif %}\n{{ \"{{\" }}a}}\n"
            );
            assert_eq!(
                fs::read_to_string(&workflow).unwrap(),
                "a: {%+ raw +%}{{b}}{%+ endraw +%}\n"
            );
        }
    }

    /// `{{this.body}}` is also valid in the new syntax, but undefined there.
    #[test]
    fn converts_shared_this_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let shared = root.join("shared.md");
        fs::write(&shared, "{{this.body}}\n").unwrap();

        for (name, count) in [("a", 2), ("b", 1)] {
            let path = root.join(name).join("Kick.toml");
            fs::create_dir(root.join(name)).unwrap();
            fs::write(&path, "readme = \"../shared.md\"\n").unwrap();

            let files = update(&path, None).unwrap();
            assert_eq!(files.len(), count, "{files:?}");

            for file in files {
                fs::write(file.path, file.content).unwrap();
            }

            assert_eq!(fs::read_to_string(&shared).unwrap(), "{{body}}\n");
        }
    }

    #[test]
    fn leaves_unclear_templates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Kick.toml");
        fs::write(&path, "lib = \"lib.md\"\n").unwrap();
        fs::write(dir.path().join("lib.md"), "{% if body %}\n{{body}}\n").unwrap();

        let files = update(&path, None).unwrap();
        assert_eq!(files.len(), 1, "{files:?}");
        assert_eq!(files[0].path, path);
    }

    #[test]
    fn errors_name_the_setting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Kick.toml");
        assert_eq!(update(&path, None).unwrap(), []);

        fs::write(&path, "[[badge]]\nid = \"a\"\nsrc = \"{{> partial}}\"\n").unwrap();
        let error = update(&path, None).unwrap_err().display_chain().to_string();
        assert!(error.contains("badge[0].src"), "{error}");
        assert!(error.contains("partial"), "{error}");
    }
}
