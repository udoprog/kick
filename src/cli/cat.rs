//! The `kick cat` command, which prints the effective name, configuration and
//! templating variables of each repo.

use std::fmt::Write as _;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use clap::Parser;
use fanfare::List;
use terrarium::Filesystem;

use crate::cli::WithRepos;
use crate::cli::variables::variables;
use crate::config::Config;
use crate::error::Result;
use crate::manifest::Table;
use crate::model::RepoRef;

#[derive(Default, Debug, Parser)]
pub(crate) struct Opts {}

pub(crate) fn entry(with_repos: &mut WithRepos<'_>, _: &Opts) -> Result<()> {
    let first = AtomicBool::new(true);

    with_repos.run("cat", "cat", |scope, cx, repo| {
        scope.activity("rendering config");
        let variables = variables(cx, repo)?;
        let document = document(cx.fs, cx.config, cx.paths.root, repo, variables);
        let document = document.to_document()?;

        let mut out = String::new();

        if !first.swap(false, Ordering::AcqRel) {
            out.push('\n');
        }

        let _ = writeln!(out, "# {}", cx.display(repo.path()));
        out.push_str(&document);
        scope.print(List::new(out.lines()));
        Ok(())
    })
}

fn document(
    fs: &Filesystem,
    config: &Config<'_>,
    root: &Path,
    repo: &RepoRef,
    variables: Table,
) -> Table {
    let mut document = Table::new();

    if let Some(name) = config.selection_name(fs, root, repo.path()) {
        document.insert("name", name.into_owned());
    }

    document.insert("config", config.effective(repo));
    document.insert("variables", variables);
    document
}

#[cfg(test)]
mod tests {
    use crate::config;
    use crate::ctxt::Paths;
    use crate::manifest::parse_table;
    use crate::model::{Repo, RepoSource};
    use crate::templates::Templating;
    use crate::testing::memory;

    #[test]
    fn crate_settings_are_merged() {
        let (fs, dir) = memory();
        let root = fs.canonicalize(&dir).unwrap();
        fs.create_dir_all(root.join("a")).unwrap();

        fs.write(
            root.join("Kick.toml"),
            "[crate.one]\nlicense = \"MIT\"\nauthors = [\"base\"]\n\
             [repo.\"a\"]\nurl = \"https://example.com/a\"\n",
        )
        .unwrap();

        fs.write(
            root.join("a/Kick.toml"),
            "[crate.one]\nlicense = \"Zlib\"\n[crate.two]\nlicense = \"ISC\"\n",
        )
        .unwrap();

        let templating = Templating::new().unwrap();
        let defaults = config::defaults();

        let paths = Paths {
            root: &root,
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };

        let loaded = config::load_all(&fs, paths, &templating, &defaults);
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);

        let repo = crate::model::RepoRef::for_test("a", None);
        let effective = loaded.config.effective(&repo);

        let expected = parse_table(
            "[one]\nlicense = \"Zlib\"\nauthors = [\"base\"]\n[two]\nlicense = \"ISC\"\n",
        )
        .unwrap();

        assert_eq!(effective["crate"].as_table(), Some(&expected));
    }

    #[test]
    fn layers_are_merged() {
        let (fs, dir) = memory();
        let root = fs.canonicalize(&dir).unwrap();
        fs.create_dir_all(root.join("repos/a")).unwrap();

        fs.write(
            root.join("Kick.toml"),
            "license = \"MIT\"\nauthors = [\"one\"]\n\
             [variables]\nbase = 1\nshared = \"base\"\n\
             [repo.\"repos/a\"]\nurl = \"https://example.com/a\"\nalias = \"short\"\n\
             [repo.\"repos/a\".variables]\nshared = \"repo\"\n",
        )
        .unwrap();

        fs.write(
            root.join("repos/a/Kick.toml"),
            "license = \"Apache-2.0\"\nauthors = [\"two\"]\n",
        )
        .unwrap();

        let templating = Templating::new().unwrap();
        let defaults = config::defaults();

        let paths = Paths {
            root: &root,
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };

        let loaded = config::load_all(&fs, paths, &templating, &defaults);
        assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);

        let repo = Repo::new(
            [RepoSource::Git],
            "repos/a".into(),
            url::Url::parse("https://example.com/a").unwrap(),
        );

        let variables = loaded.config.variables(&repo);
        let document = super::document(&fs, &loaded.config, &root, &repo, variables);

        let expected = parse_table(
            "license = \"Apache-2.0\"\nauthors = [\"one\", \"two\"]\n\
             url = \"https://example.com/a\"\nalias = \"short\"\n\
             [variables]\nbase = 1\nshared = \"repo\"\n",
        )
        .unwrap();

        assert_eq!(document["name"].as_str(), Some("short"));
        assert_eq!(document["config"].as_table(), Some(&expected));

        let variables = document["variables"].as_table().unwrap();
        assert_eq!(variables["base"].as_integer(), Some(1));
        assert_eq!(variables["shared"].as_str(), Some("repo"));
    }
}
