//! The `kick variables` command, which prints the effective templating
//! variables of each repo.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};

use clap::Parser;

use crate::cli::WithRepos;
use crate::ctxt::Ctxt;
use crate::error::{Context, Message, Result};
use crate::model::Repo;
use crate::tui;

#[derive(Default, Debug, Parser)]
pub(crate) struct Opts {}

pub(crate) fn entry(with_repos: &mut WithRepos<'_>, _: &Opts) -> Result<()> {
    let first = AtomicBool::new(true);

    with_repos.run("variables", "variables", |cx, repo| {
        tui::set_step("rendering variables");
        let variables = variables(cx, repo)?;
        let document = toml::to_string(&variables).context(Message::SerializingToml)?;

        let mut out = String::new();

        if !first.swap(false, Ordering::AcqRel) {
            out.push('\n');
        }

        let _ = writeln!(out, "# {}", cx.display(repo.path()));
        out.push_str(&document);
        tui::write_output(out.as_bytes(), &[]);
        Ok(())
    })
}

/// The variables templates are rendered with, which for a repo without a
/// Cargo package are only those configured.
pub(crate) fn variables(cx: &Ctxt<'_>, repo: &Repo) -> Result<toml::Table> {
    let Some(crates) = repo.try_workspace(cx)? else {
        return Ok(cx.config.variables(repo));
    };

    let package = crates.primary_package()?.ensure_package()?;
    let params = cx.repo_params(crates, package, repo)?;
    toml::Table::try_from(&params).context(Message::SerializingToml)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use crate::config;
    use crate::ctxt::Paths;
    use crate::model::{Repo, RepoSource};
    use crate::templates::Templating;

    #[test]
    fn effective_variables_merge_layers() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("repos/a")).unwrap();

        fs::write(
            root.join("Kick.toml"),
            "[variables]\nbase = 1\nshared = \"base\"\n\
             [repo.\"repos/a\"]\nurl = \"https://example.com/a\"\nbranch = \"develop\"\n\
             [repo.\"repos/a\".variables]\nshared = \"repo\"\n",
        )
        .unwrap();

        fs::write(
            root.join("repos/a/Kick.toml"),
            "[variables]\nlocal = true\n",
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

        let loaded = config::load_all(paths, &templating, &defaults);
        assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);

        let repo = Repo::new(
            [RepoSource::Git],
            "repos/a".into(),
            url::Url::parse("https://example.com/a").unwrap(),
        );

        let variables = loaded.config.variables(&repo);
        assert_eq!(variables["base"].as_integer(), Some(1));
        assert_eq!(variables["shared"].as_str(), Some("repo"));
        assert_eq!(variables["local"].as_bool(), Some(true));
        assert_eq!(variables["branch"].as_str(), Some("develop"));
        assert_eq!(variables["ci_name"].as_str(), Some("CI"));
    }
}
