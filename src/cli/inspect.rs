//! The `kick inspect` command, which reports the configuration kick loaded
//! and the repos it would act on.

use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;

use crate::error::{Context, Message, Result};
use clap::Parser;
use relative_path::RelativePath;
use serde::Serialize;
use terrarium::Filesystem;

use super::{Exclusion, RepoOptions};
use crate::cli::deploy::plan::{self, Builtins, Plan, local_home};
use crate::cli::deploy::{Choice, Common, LOCAL_HOST, choose_profile, trug};
use crate::config::{
    Build, Config, ConfigCommand, ConfigSource, Deploy, DeployKind, Os, Section, SourceState,
    UnitTemplate,
};
use crate::ctxt::Paths;
use crate::global::{ConfigRepo, Global, REPOS_D, USER_D};
use crate::manifest::{ManifestVersion, Table, Value};
use crate::model::{Repo, RepoSource};
use crate::systemd::{self, Directives, UnitKind};
use crate::tilde::Tilde;
use crate::{GITHUB_TOKEN, KICK_TOML};

#[derive(Default, Debug, Parser)]
pub(crate) struct Opts {
    /// Print the report as JSON.
    #[arg(long)]
    json: bool,
    /// The profile to report the `[install]` and `[deploy]` configuration
    /// for, the same as `--to` for `kick install` and `kick deploy`.
    #[arg(long, value_name = "PROFILE")]
    to: Option<String>,
}

/// What is collected about loading configuration and selecting repos while
/// `kick inspect` runs.
#[derive(Default)]
pub(crate) struct Collected {
    /// Every configuration file which was looked for, in load order.
    pub(crate) sources: Vec<ConfigSource>,
    /// Configuration files which could not be loaded, which makes other
    /// commands refuse to run.
    pub(crate) errors: Vec<crate::error::Error>,
    /// Problems with settings, which other commands warn about and ignore.
    pub(crate) warnings: Vec<crate::error::Error>,
    /// The error which selecting repos raised, which makes other commands
    /// refuse to run.
    pub(crate) selection_error: Option<crate::error::Error>,
    /// Why each repo is excluded from the selection, in repo order.
    pub(crate) exclusions: Vec<Option<Exclusion>>,
}

/// Everything `kick inspect` reports on.
pub(crate) struct Inspect<'a> {
    pub(crate) fs: &'a Filesystem,
    pub(crate) paths: Paths<'a>,
    pub(crate) worktree: Option<(&'a RelativePath, &'a RelativePath)>,
    pub(crate) config: &'a Config<'a>,
    /// The user-global configuration, if kick could locate it.
    pub(crate) global: Option<&'a Global>,
    pub(crate) repos: &'a [Repo],
    pub(crate) from_group: bool,
    pub(crate) in_repo_path: bool,
    pub(crate) repo_opts: &'a RepoOptions,
    pub(crate) os: &'a Os,
    pub(crate) collected: Collected,
}

pub(crate) fn entry(cx: &Inspect<'_>, opts: &Opts) -> Result<ExitCode> {
    let report = build(cx, opts);

    let mut o = io::stdout().lock();

    if opts.json {
        serde_json::to_writer_pretty(&mut o, &report).context(Message::WritingOutput)?;
        writeln!(o).context(Message::WritingOutput)?;
    } else {
        write_text(&mut o, &report).context(Message::WritingOutput)?;
    }

    if report.errors.is_empty() && report.selection.error.is_none() {
        Ok(ExitCode::SUCCESS)
    } else {
        Ok(ExitCode::FAILURE)
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct Report {
    root: PathBuf,
    current: Option<String>,
    worktree: Option<WorktreeReport>,
    config: Vec<SourceReport>,
    user_config: UserConfigReport,
    errors: Vec<String>,
    warnings: Vec<String>,
    selection: SelectionReport,
    /// `config`, `global` or `git`.
    repos_from: &'static str,
    /// The path of the global configuration.
    global: Option<PathBuf>,
    repos: Vec<RepoReport>,
}

#[derive(Debug, Serialize)]
struct WorktreeReport {
    repo: String,
    path: PathBuf,
}

#[derive(Debug, Serialize)]
struct SourceReport {
    /// What the source is, `defaults`, `file` or `global`.
    kind: &'static str,
    /// The source as it is referred to elsewhere in the report.
    name: String,
    path: Option<PathBuf>,
    /// The repo the source configures, or `None` if it applies to every repo.
    applies_to: Option<String>,
    /// `built-in`, `loaded`, `missing` or `invalid`.
    state: &'static str,
    /// The version of the file, which is what its root `kick` key says. `None`
    /// if it does not have one or could not be loaded.
    version: Option<String>,
    /// Whether there is a later version the file can be updated to.
    outdated: bool,
    keys: Vec<String>,
    repo_sections: Vec<RepoSectionReport>,
    /// The projects which the `discover` entries of a global source find.
    /// Inside of a project, only the ones which are repos of it.
    discovered: Vec<DiscoveredReport>,
    errors: Vec<String>,
    warnings: Vec<String>,
    /// The configuration repo under `repos.d/` a global source belongs to,
    /// `None` for the top-level global configuration and other sources.
    config_repo: Option<ConfigRepoReport>,
}

#[derive(Debug, Serialize)]
struct ConfigRepoReport {
    /// The name of the repo, which is the name of its directory under
    /// `repos.d/`.
    name: String,
    /// Repos are loaded by ascending priority, then by name.
    priority: i64,
}

impl ConfigRepoReport {
    fn new(repo: &ConfigRepo) -> Self {
        Self {
            name: repo.name.clone(),
            priority: repo.priority,
        }
    }
}

#[derive(Debug, Serialize)]
struct RepoSectionReport {
    path: String,
    keys: Vec<String>,
    /// Whether the section is ignored, which is the case for a section of the
    /// global configuration inside of a project which matches none of its
    /// repos.
    ignored: bool,
}

#[derive(Debug, Serialize)]
struct DiscoveredReport {
    /// The `discover` entry which found the project, as written.
    entry: String,
    path: PathBuf,
    /// Whether a `[repo."<path>"]` section names the project, which then
    /// decides which configuration applies to it.
    has_section: bool,
}

#[derive(Debug, Serialize)]
struct UserConfigReport {
    dir: Option<PathBuf>,
    files: Vec<FileReport>,
    /// The layers of the global configuration in load order, from least to
    /// most specific: the top-level `Kick.toml` and `user.d/`, followed by
    /// each configuration repo under `repos.d/`.
    layers: Vec<GlobalLayerReport>,
}

#[derive(Debug, Serialize)]
struct GlobalLayerReport {
    /// The configuration repo under `repos.d/`, or `None` for the top-level
    /// global configuration.
    config_repo: Option<ConfigRepoReport>,
    /// The directory of the layer.
    dir: PathBuf,
    /// The layer's `Kick.toml` followed by the files under its `user.d/`.
    files: Vec<FileReport>,
}

#[derive(Debug, Serialize)]
struct FileReport {
    path: PathBuf,
    exists: bool,
}

#[derive(Debug, Serialize)]
struct SelectionReport {
    all: bool,
    paths: Vec<String>,
    names: Vec<String>,
    sets: Vec<String>,
    supported_os: bool,
    os: String,
    /// The repo-relative current directory which limits the selection to the
    /// repo containing it.
    current_dir: Option<String>,
    /// Why the selection fails, in which case other commands refuse to run.
    error: Option<String>,
    /// What to do about the error.
    hints: Vec<String>,
}

#[derive(Debug, Serialize)]
struct RepoReport {
    path: String,
    /// The name which selects the repo with `-n`/`--repo-name`.
    name: Option<String>,
    sources: Vec<String>,
    urls: Vec<String>,
    selected: bool,
    excluded: Option<String>,
    layers: Vec<LayerReport>,
    effective: Option<EffectiveReport>,
}

#[derive(Debug, Serialize)]
struct LayerReport {
    source: String,
    state: &'static str,
    keys: Vec<KeyReport>,
}

#[derive(Debug, Serialize)]
struct KeyReport {
    key: String,
    /// The earlier layers which also set this key, which this layer is merged
    /// over.
    merges_over: Vec<String>,
}

#[derive(Debug, Serialize)]
struct EffectiveReport {
    name: Option<String>,
    cargo_toml: Option<String>,
    branch: Option<String>,
    os: Vec<String>,
    build: BuildReport,
    install: SectionReport,
    deploy: SectionReport,
}

#[derive(Debug, Serialize)]
struct BuildReport {
    binary: Option<String>,
    /// What is installed when `binary` is not set.
    #[serde(skip)]
    default_binary: &'static str,
    package: Option<String>,
    profile: Option<String>,
    features: Vec<String>,
    pre_build: Vec<String>,
    /// The command which builds the web frontend with trug, if enabled.
    trug: Option<String>,
    commands: Vec<String>,
}

#[derive(Debug, Serialize)]
struct SectionReport {
    /// Whether any configuration source sets this section.
    configured: bool,
    profiles: Vec<String>,
    /// The profile which would be used, if any.
    profile: Option<String>,
    /// Why no profile can be picked without `--to`.
    profile_error: Option<String>,
    kind: String,
    hosts: Vec<String>,
    user: Option<String>,
    port: Option<u16>,
    sudo: Option<bool>,
    bin_dir: Option<String>,
    unit_dir: Option<String>,
    staging_dir: Option<String>,
    build: BuildReport,
    commands: Vec<String>,
    files: Vec<DeployFileReport>,
    post_install: Vec<String>,
    post_start: Vec<String>,
    systemd: Option<SystemdReport>,
}

#[derive(Debug, Serialize)]
struct DeployFileReport {
    source: String,
    /// The source resolved against the repo directory.
    resolved: PathBuf,
    dest: String,
    mode: Option<String>,
}

#[derive(Debug, Serialize)]
struct SystemdReport {
    /// The template the unit is rendered from, or `None` for the built-in one.
    template: Option<PathBuf>,
    name: Option<String>,
    enable: Option<bool>,
    scope: String,
    #[serde(flatten)]
    unit: UnitReport,
    socket: Option<SocketReport>,
    sysusers: Option<SysusersReport>,
}

#[derive(Debug, Serialize)]
struct SysusersReport {
    /// The project's own file, or `None` when the file is generated.
    file: Option<PathBuf>,
    /// Where the file is installed.
    dest: String,
    home: Option<String>,
    members: Vec<String>,
}

#[derive(Debug, Serialize)]
struct SocketReport {
    template: Option<PathBuf>,
    name: Option<String>,
    #[serde(flatten)]
    unit: UnitReport,
}

/// What a unit is rendered with.
#[derive(Debug, Serialize)]
struct UnitReport {
    /// The variables the template is rendered with, in the order they are
    /// layered.
    variables: Vec<VariableReport>,
    /// The pass-through directives.
    directives: Vec<DirectiveReport>,
    /// Configuration which doesn't end up in the unit.
    warnings: Vec<String>,
}

#[derive(Debug, Serialize)]
struct VariableReport {
    name: String,
    /// The value, or `None` when it is only known when deploying.
    value: Option<Value>,
    /// `global`, `configured` or `built-in`.
    origin: &'static str,
    /// Where a value which is only known when deploying comes from.
    note: Option<String>,
}

#[derive(Debug, Serialize)]
struct DirectiveReport {
    /// The table the directive is configured in, such as `service`.
    section: &'static str,
    directive: String,
    values: Vec<String>,
}

/// The name of the built-in defaults layer.
const DEFAULTS: &str = "built-in defaults";

fn build(cx: &Inspect<'_>, opts: &Opts) -> Report {
    let paths = cx.paths;
    let root = absolute(cx.fs, paths.root);

    let worktree = cx.worktree.map(|(repo, checkout)| WorktreeReport {
        repo: display_repo(repo),
        path: absolute(cx.fs, &checkout.to_path(paths.root)),
    });

    let mut config = Vec::new();

    config.push(SourceReport {
        kind: "defaults",
        name: DEFAULTS.to_owned(),
        path: None,
        applies_to: None,
        state: "built-in",
        version: None,
        outdated: false,
        keys: defaults_keys(cx.config.defaults),
        repo_sections: Vec::new(),
        discovered: Vec::new(),
        errors: Vec::new(),
        warnings: Vec::new(),
        config_repo: None,
    });

    let provides_repos = cx.global.is_some_and(|g| g.provides_repos);

    for source in &cx.collected.sources {
        config.push(SourceReport {
            kind: if source.global { "global" } else { "file" },
            name: source.config_path.to_string(),
            path: Some(absolute(cx.fs, &source.path)),
            applies_to: (!source.dir.as_str().is_empty()).then(|| source.dir.to_string()),
            state: state_name(source.state),
            version: (source.version != ManifestVersion::UNVERSIONED)
                .then(|| source.version.to_string()),
            outdated: source.is_outdated(),
            keys: source.keys.clone(),
            repo_sections: source
                .repos
                .iter()
                .map(|repo| RepoSectionReport {
                    // NB: Inside of a project a global section is shown as
                    // written, since it may resolve to the root.
                    path: if source.global && !provides_repos {
                        repo.key.clone()
                    } else {
                        repo.path.to_string()
                    },
                    keys: repo.keys.clone(),
                    ignored: repo.ignored,
                })
                .collect(),
            discovered: source
                .discovered
                .iter()
                .map(|d| DiscoveredReport {
                    entry: d.entry.clone(),
                    path: absolute(cx.fs, &d.dir),
                    has_section: d.has_section,
                })
                .collect(),
            errors: source.errors.clone(),
            warnings: source.warnings.clone(),
            config_repo: source.config_repo.as_ref().map(ConfigRepoReport::new),
        });
    }

    let user_config = UserConfigReport {
        dir: paths.config.map(|p| absolute(cx.fs, p)),
        files: cx
            .global
            .into_iter()
            .flat_map(|g| g.files().map(Path::to_owned))
            .chain(paths.config.into_iter().map(|p| p.join(GITHUB_TOKEN)))
            .chain((!provides_repos).then(|| paths.root.join(GITHUB_TOKEN)))
            .map(|p| FileReport {
                exists: cx.fs.is_file(&p),
                path: absolute(cx.fs, &p),
            })
            .collect(),
        layers: cx
            .global
            .map(|g| global_layers(cx.fs, g))
            .unwrap_or_default(),
    };

    let errors = cx
        .collected
        .errors
        .iter()
        .map(|e| format!("{e:#}"))
        .collect();

    let warnings = cx
        .collected
        .warnings
        .iter()
        .map(|e| format!("{e:#}"))
        .collect();

    let current_dir = (!cx.repo_opts.is_all() && cx.in_repo_path)
        .then_some(paths.current)
        .flatten()
        .map(|c| c.to_string());

    let selection = SelectionReport {
        all: cx.repo_opts.is_all(),
        paths: cx.repo_opts.repos.clone(),
        names: cx.repo_opts.names.clone(),
        sets: cx
            .repo_opts
            .set
            .iter()
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .collect(),
        supported_os: cx.repo_opts.supported_os,
        os: cx.os.to_string(),
        current_dir,
        error: cx
            .collected
            .selection_error
            .as_ref()
            .map(|e| e.display_chain().to_string()),
        hints: cx
            .collected
            .selection_error
            .as_ref()
            .map(|e| e.hints())
            .unwrap_or_default(),
    };

    let mut repos = Vec::new();

    for (index, repo) in cx.repos.iter().enumerate() {
        let exclusion = cx.collected.exclusions.get(index).cloned().flatten();
        let selected = exclusion.is_none() && cx.collected.selection_error.is_none();

        let sources = repo_sources(repo, &cx.collected.sources);
        let mut urls = repo
            .url()
            .map(|url| url.to_string())
            .into_iter()
            .collect::<Vec<_>>();

        if let Some(c) = cx.config.repos.get(repo.path()) {
            for url in &c.urls {
                let url = url.to_string();

                if !urls.contains(&url) {
                    urls.push(url);
                }
            }
        }

        let layers = layers(&config, &cx.collected.sources, repo.path());

        let effective = selected.then(|| effective(cx, opts, repo, &layers));

        repos.push(RepoReport {
            path: display_repo(repo.path()),
            name: cx
                .config
                .selection_name(cx.fs, paths.root, repo.path())
                .map(|n| n.into_owned()),
            sources,
            urls,
            selected,
            excluded: exclusion.map(|e| e.to_string()),
            layers,
            effective,
        });
    }

    Report {
        root,
        current: paths.current.map(|c| c.to_string()),
        worktree,
        config,
        user_config,
        errors,
        warnings,
        selection,
        repos_from: match (cx.from_group, provides_repos) {
            (true, true) => "global",
            (true, false) => "config",
            _ => "git",
        },
        global: cx.global.map(|g| absolute(cx.fs, &g.path)),
        repos,
    }
}

/// The layers of the global configuration, in load order.
fn global_layers(fs: &Filesystem, global: &Global) -> Vec<GlobalLayerReport> {
    let file = |p: &Path| FileReport {
        exists: fs.is_file(p),
        path: absolute(fs, p),
    };

    let top = GlobalLayerReport {
        config_repo: None,
        dir: absolute(fs, global.dir()),
        files: [global.path.as_path()]
            .into_iter()
            .chain(global.user_d.iter().map(PathBuf::as_path))
            .map(file)
            .collect(),
    };

    let repos = global.repos.iter().map(|repo| GlobalLayerReport {
        config_repo: Some(ConfigRepoReport::new(repo)),
        dir: absolute(fs, repo.path.parent().unwrap_or(&repo.path)),
        files: repo.files().map(file).collect(),
    });

    [top].into_iter().chain(repos).collect()
}

fn state_name(state: SourceState) -> &'static str {
    match state {
        SourceState::Loaded => "loaded",
        SourceState::Missing => "missing",
        SourceState::Invalid => "invalid",
    }
}

fn defaults_keys(defaults: &Table) -> Vec<String> {
    defaults
        .keys()
        .map(|key| format!("variables.{key}"))
        .collect()
}

fn repo_sources(repo: &Repo, sources: &[ConfigSource]) -> Vec<String> {
    let path = repo.path().normalize();
    let mut out = Vec::new();

    for source in repo.source_list() {
        match source {
            RepoSource::Git => out.push(String::from("the git checkout at the root")),
            RepoSource::Config(path) => out.push(format!("{KICK_TOML} [repo.\"{path}\"]")),
            RepoSource::Discovered(entry) => {
                let file = sources
                    .iter()
                    .find(|s| {
                        s.discovered
                            .iter()
                            .any(|d| d.entry == *entry && d.path.normalize() == path)
                    })
                    .map_or(KICK_TOML, |s| s.config_path.as_str());

                out.push(format!("global {file} discover = [\"{entry}\"]"));
            }
            RepoSource::Global(key) => {
                let files = sources
                    .iter()
                    .filter(|s| s.global)
                    .filter(|s| {
                        s.repos
                            .iter()
                            .any(|r| !r.ignored && r.path.normalize() == path)
                    })
                    .map(|s| format!("global {} [repo.\"{key}\"]", s.config_path))
                    .collect::<Vec<_>>();

                if files.is_empty() {
                    out.push(format!("global {KICK_TOML} [repo.\"{key}\"]"));
                } else {
                    out.extend(files);
                }
            }
        }
    }

    out.dedup();
    out
}

/// The configuration layers which apply to the repo at `path`, from least to
/// most specific.
fn layers(
    config: &[SourceReport],
    sources: &[ConfigSource],
    path: &RelativePath,
) -> Vec<LayerReport> {
    let path = path.normalize();
    let mut layers: Vec<(String, &'static str, Vec<String>)> = Vec::new();

    if let Some(defaults) = config.first() {
        layers.push((defaults.name.clone(), defaults.state, defaults.keys.clone()));
    }

    // NB: The global configuration is loaded last, but is the least specific
    // layer.
    let ordered = sources
        .iter()
        .filter(|s| s.global)
        .chain(sources.iter().filter(|s| !s.global));

    for source in ordered {
        let dir = source.dir.normalize();

        if dir.as_str().is_empty() {
            let applies = match &source.config_repo {
                None => true,
                Some(config_repo) => sources.iter().any(|s| {
                    s.config_repo
                        .as_ref()
                        .is_some_and(|r| r.name == config_repo.name)
                        && (s
                            .repos
                            .iter()
                            .any(|r| !r.ignored && r.path.normalize() == path)
                            || s.discovered
                                .iter()
                                .any(|d| !d.has_section && d.path.normalize() == path))
                }),
            };

            if applies {
                layers.push((
                    source.config_path.to_string(),
                    state_name(source.state),
                    source.keys.clone(),
                ));
            }

            for repo in source.repos.iter().filter(|r| !r.ignored) {
                if repo.path.normalize() == path {
                    layers.push((
                        format!("{} [repo.\"{}\"]", source.config_path, repo.key),
                        "loaded",
                        repo.keys.iter().filter(|k| *k != "url").cloned().collect(),
                    ));
                }
            }
        } else if dir == path {
            layers.push((
                source.config_path.to_string(),
                state_name(source.state),
                source.keys.clone(),
            ));
        }
    }

    let mut out = Vec::<LayerReport>::new();

    for (source, state, keys) in layers {
        let keys = keys
            .into_iter()
            .map(|key| {
                let merges_over = out
                    .iter()
                    .filter(|layer| layer.keys.iter().any(|k| overlaps(&k.key, &key)))
                    .map(|layer| layer.source.clone())
                    .collect();

                KeyReport { key, merges_over }
            })
            .collect();

        out.push(LayerReport {
            source,
            state,
            keys,
        });
    }

    out
}

/// Test if two dotted keys refer to overlapping configuration.
fn overlaps(a: &str, b: &str) -> bool {
    fn prefix(a: &str, b: &str) -> bool {
        a.strip_prefix(b).is_some_and(|rest| rest.starts_with('.'))
    }

    a == b || prefix(a, b) || prefix(b, a)
}

fn effective(
    cx: &Inspect<'_>,
    opts: &Opts,
    repo: &Repo,
    layers: &[LayerReport],
) -> EffectiveReport {
    let config = cx.config;
    let base_build = config.build(repo);
    let repo_dir = absolute(cx.fs, &cx.paths.to_path(repo.path()));

    let configured = |section: &str| {
        layers
            .iter()
            .any(|layer| layer.keys.iter().any(|k| overlaps(&k.key, section)))
    };

    let globals = config.variables(repo);

    let install = section(
        cx.fs,
        &config.install(repo),
        Section::Install,
        configured("install"),
        &base_build,
        &globals,
        &repo_dir,
        opts,
    );

    let deploy = section(
        cx.fs,
        &config.deploy(repo),
        Section::Deploy,
        configured("deploy"),
        &base_build,
        &globals,
        &repo_dir,
        opts,
    );

    EffectiveReport {
        name: config.name(repo).map(str::to_owned),
        cargo_toml: config.cargo_toml(repo).map(|p| p.to_string()),
        branch: config.branch(repo).map(str::to_owned),
        os: config.os(repo).iter().map(|os| os.to_string()).collect(),
        build: build_report(&base_build, DefaultBinary::Either),
        install,
        deploy,
    }
}

fn section(
    fs: &Filesystem,
    base: &Deploy,
    section: Section,
    configured: bool,
    base_build: &Build,
    globals: &Table,
    repo_dir: &Path,
    opts: &Opts,
) -> SectionReport {
    let (profile, profile_error) = match choose_profile(base, section, opts.to.as_deref(), false) {
        Ok(Choice::Base) => (None, None),
        Ok(Choice::Profile(name)) => (Some(name.to_owned()), None),
        Ok(Choice::Ask(..)) => (None, None),
        Err(error) => (None, Some(error.to_string())),
    };

    let config = profile
        .as_deref()
        .and_then(|name| base.with_profile(name))
        .unwrap_or_else(|| base.clone());

    // NB: Inspecting has no install or deploy options, so it reports what a
    // deployment without any does.
    let plan = Plan::new(
        section,
        base,
        config,
        profile.clone(),
        base_build,
        &Common::default(),
    );

    let config = &plan.config;
    let kind = plan.kind;
    let scope = plan.scope;

    // NB: A local deployment expands `~` against the home directory of the
    // user running kick, which is known up front, while the home directory on
    // a remote host only is once it has been logged into.
    let home = match kind {
        DeployKind::Local => local_home(),
        DeployKind::Ssh => None,
    };

    let home = home.as_deref();
    let dirs = plan.dirs.expand(home).unwrap_or_else(|_| plan.dirs.clone());

    let expand_variables = |variables: &Table| {
        let mut variables = variables.clone();

        if home.is_some() {
            // NB: Nothing is left unexpanded when the home directory is known.
            _ = plan.expand_variables(&mut variables, home);
        }

        variables
    };

    let systemd = plan.systemd.as_ref().map(|systemd_config| {
        let binary = plan.binary.as_ref();
        let bin_dir = &dirs.bin_dir;
        let unit_dir = &dirs.unit_dir;
        let name = plan.unit_name(binary.map(String::as_str));

        let host = match kind {
            DeployKind::Local => Provided::Value(string(LOCAL_HOST)),
            DeployKind::Ssh => match &config.host[..] {
                [] => Provided::Note("from --host"),
                [host] => Provided::Value(string(bare_host(host))),
                hosts => Provided::Value(Value::Array(
                    hosts.iter().map(|host| string(bare_host(host))).collect(),
                )),
            },
        };

        let known = |value: Option<&String>, note: &'static str| match value {
            Some(value) => Provided::Value(string(value)),
            None => Provided::Note(note),
        };

        let exec = binary.map(|binary| plan::exec(bin_dir, binary));

        let state_directory = match &name {
            Some(name) => plan
                .state_directory(name)
                .map(|dir| Provided::Value(string(&dir))),
            None => plan
                .state_directory("")
                .map(|_| Provided::Note("same as name")),
        };

        let builtins =
            |kind: UnitKind, name: Option<&String>, note: &'static str, peer: Option<Provided>| {
                Builtins {
                    name: known(name, note),
                    binary: known(binary, "the only bin target in Cargo.toml"),
                    exec: known(exec.as_ref(), "<bin_dir>/<binary>"),
                    bin_dir: Provided::Value(string(bin_dir)),
                    unit_dir: Provided::Value(string(unit_dir)),
                    host: host.clone(),
                    scope: Provided::Value(string(scope.as_str())),
                    peer,
                    state_directory: state_directory.clone(),
                }
                .into_vec(kind)
            };

        let label = format!("[{}.systemd]", section.as_str());

        let socket = plan.socket();
        let socket_name = plan.socket_name(name.as_deref());

        let provided = builtins(
            UnitKind::Service,
            name.as_ref(),
            "same as binary",
            socket.map(|_| {
                known(
                    socket_name
                        .as_ref()
                        .map(|n| plan::unit_file(n, UnitKind::Socket))
                        .as_ref(),
                    "<name>.socket",
                )
            }),
        );

        let unit = unit_report(
            UnitKind::Service,
            &label,
            systemd_config.template.as_ref(),
            globals,
            &systemd_config.variables,
            &expand_variables(&systemd_config.variables),
            &systemd_config.directives,
            provided,
        );

        let socket = socket.map(|s| {
            let provided = builtins(
                UnitKind::Socket,
                socket_name.as_ref(),
                "same as the service",
                Some(known(
                    name.as_ref()
                        .map(|n| plan::unit_file(n, UnitKind::Service))
                        .as_ref(),
                    "<name>.service",
                )),
            );

            SocketReport {
                template: s.template.as_ref().map(|t| absolute(fs, &t.path)),
                name: s.name.clone(),
                unit: unit_report(
                    UnitKind::Socket,
                    &format!("[{}.systemd.socket]", section.as_str()),
                    s.template.as_ref(),
                    globals,
                    &s.variables,
                    &expand_variables(&s.variables),
                    &s.directives,
                    provided,
                ),
            }
        });

        let sysusers = plan.sysusers().map(|s| SysusersReport {
            file: s.file.as_ref().map(|f| absolute(fs, &f.path)),
            dest: format!(
                "{}/{}",
                dirs.sysusers_dir,
                plan.sysusers_file(name.as_deref())
                    .unwrap_or_else(|| String::from("<name>.conf"))
            ),
            home: s.home.clone(),
            members: s.members.clone(),
        });

        SystemdReport {
            template: systemd_config
                .template
                .as_ref()
                .map(|t| absolute(fs, &t.path)),
            name: systemd_config.name.clone(),
            enable: systemd_config.enable,
            scope: scope.to_string(),
            unit,
            socket,
            sysusers,
        }
    });

    SectionReport {
        configured,
        profiles: plan.profiles.clone(),
        profile,
        profile_error,
        kind: kind.to_string(),
        hosts: config.host.clone(),
        user: config.user.clone(),
        port: config.port,
        sudo: config.sudo,
        bin_dir: config.bin_dir.clone(),
        unit_dir: config.unit_dir.clone(),
        staging_dir: config.staging_dir.clone(),
        build: build_report(
            &plan.build,
            match plan.installs_every_binary() {
                true => DefaultBinary::Every,
                false => DefaultBinary::Only,
            },
        ),
        commands: commands(&config.commands),
        files: config
            .files
            .iter()
            .map(|file| DeployFileReport {
                source: file.source.to_string(),
                resolved: normalize(&file.source.to_path(repo_dir)),
                dest: file.dest.clone(),
                mode: file.mode.as_ref().map(|m| format!("{m:?}")),
            })
            .collect(),
        post_install: commands(&config.post_install),
        post_start: commands(&config.post_start),
        systemd,
    }
}

/// A variable kick provides to a unit template.
#[derive(Clone)]
enum Provided {
    /// The value is known up front.
    Value(Value),
    /// The value is only known when deploying, and comes from what is noted.
    Note(&'static str),
}

fn string(value: &str) -> Value {
    Value::String(value.to_owned())
}

/// The host without any login user, which is what a unit template sees.
fn bare_host(host: &str) -> &str {
    host.rsplit_once('@').map_or(host, |(_, host)| host)
}

/// Report what a unit is rendered with, the same way `kick deploy` layers it.
///
/// `configured` are the variables as configured, which is what is linted, and
/// `expanded` are the same with `~` expanded the way deploying does.
#[allow(clippy::too_many_arguments)]
fn unit_report(
    kind: UnitKind,
    label: &str,
    template: Option<&UnitTemplate>,
    globals: &Table,
    configured: &Table,
    expanded: &Table,
    directives: &Directives,
    provided: Vec<(&'static str, Provided)>,
) -> UnitReport {
    let source = template.map(|t| &*t.source);
    let mut variables = systemd::configured(source, globals, expanded);
    let mut notes = Vec::new();

    for (name, value) in provided {
        match value {
            Provided::Value(value) => variables.provide(name, value),
            // NB: A configured `exec` overrides what kick would provide.
            Provided::Note(..) if variables.origin(name) == Some(systemd::Origin::Configured) => {}
            Provided::Note(note) => notes.push(VariableReport {
                name: name.to_owned(),
                value: None,
                origin: systemd::Origin::BuiltIn.as_str(),
                note: Some(note.to_owned()),
            }),
        }
    }

    let mut report = variables
        .iter()
        .map(|(name, value, origin)| VariableReport {
            name: name.to_owned(),
            value: Some(value.clone()),
            origin: origin.as_str(),
            note: None,
        })
        .collect::<Vec<_>>();

    report.extend(notes);

    UnitReport {
        variables: report,
        directives: directives
            .iter(kind)
            .map(|(section, directive, values)| DirectiveReport {
                section,
                directive: directive.to_owned(),
                values: values.into_iter().map(str::to_owned).collect(),
            })
            .collect(),
        warnings: systemd::lint(kind, label, source, configured, directives),
    }
}

/// Which binaries are installed when `binary` is not set.
enum DefaultBinary {
    /// Every bin target, which is what an install without a unit does.
    Every,
    /// The only bin target.
    Only,
    /// Either, depending on what is installed.
    Either,
}

fn build_report(build: &Build, default: DefaultBinary) -> BuildReport {
    let default_binary = match default {
        DefaultBinary::Every => "(every bin target in Cargo.toml)",
        DefaultBinary::Only => "(the only bin target in Cargo.toml)",
        DefaultBinary::Either => {
            "(every bin target in Cargo.toml for an install without a unit, else the only one)"
        }
    };

    BuildReport {
        binary: build.binary.clone(),
        default_binary,
        package: build.package.clone(),
        profile: build.profile.clone(),
        features: build.features.clone(),
        pre_build: commands(&build.pre_build),
        trug: trug::command(build, build.profile.as_deref().unwrap_or("release"))
            .map(|c| c.display().to_string()),
        commands: commands(&build.commands),
    }
}

fn commands(commands: &[ConfigCommand]) -> Vec<String> {
    commands
        .iter()
        .map(|c| {
            let line = c.argv().join(" ");

            if c.sudo { format!("sudo {line}") } else { line }
        })
        .collect()
}

fn display_repo(path: &RelativePath) -> String {
    if path.as_str().is_empty() {
        String::from(".")
    } else {
        path.to_string()
    }
}

/// Make a path absolute, resolving symlinks if it exists.
fn absolute(fs: &Filesystem, path: &Path) -> PathBuf {
    if let Ok(path) = fs.canonicalize(path) {
        return path;
    }

    normalize(&crate::fs::absolute(fs, path).unwrap_or_else(|_| path.to_owned()))
}

/// Lexically normalize a path, removing `.` and resolving `..` components.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();

    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(c);
                }
            }
            c => out.push(c),
        }
    }

    out
}

/// Write a list of errors or warnings, indenting their continuation lines.
fn write_problems(o: &mut impl Write, problems: &[String]) -> io::Result<()> {
    for problem in problems {
        let mut lines = problem.lines();

        if let Some(first) = lines.next() {
            writeln!(o, "  - {first}")?;
        }

        for line in lines {
            writeln!(o, "    {line}")?;
        }
    }

    Ok(())
}

fn write_text(o: &mut impl Write, r: &Report) -> io::Result<()> {
    writeln!(o, "Root: {}", r.root.tilde())?;

    if let Some(current) = &r.current {
        let current = if current.is_empty() { "." } else { current };
        writeln!(o, "Current: {current} (relative to the root)")?;
    }

    match &r.worktree {
        Some(w) => writeln!(o, "Worktree: repo {} uses {}", w.repo, w.path.tilde())?,
        None => writeln!(o, "Worktree: none")?,
    }

    writeln!(o)?;
    writeln!(o, "Configuration, in load order:")?;

    for (index, source) in r.config.iter().enumerate() {
        let n = index.saturating_add(1);

        match &source.path {
            Some(path) => writeln!(o, "  {n}. {} ({})", path.tilde(), source.state)?,
            None => writeln!(o, "  {n}. {} ({})", source.name, source.state)?,
        }

        match &source.applies_to {
            Some(repo) => writeln!(o, "       applies to repo {repo}")?,
            None if source.kind == "file" => writeln!(o, "       applies to every repo")?,
            None if source.kind == "global" => match &source.config_repo {
                Some(repo) => writeln!(
                    o,
                    "       global user configuration from {REPOS_D}/{}, priority {}, applies to repos listed in it",
                    repo.name, repo.priority
                )?,
                None => writeln!(
                    o,
                    "       global user configuration, applies to every repo as the least specific layer"
                )?,
            },
            None => {}
        }

        match &source.version {
            Some(version) if source.outdated => writeln!(
                o,
                "       version {version}, update it with `kick config fix`"
            )?,
            Some(version) => writeln!(o, "       version {version}")?,
            None if source.outdated => {
                writeln!(o, "       no version, update it with `kick config fix`")?
            }
            None => {}
        }

        if !source.keys.is_empty() {
            writeln!(o, "       sets: {}", source.keys.join(", "))?;
        }

        for section in &source.repo_sections {
            let ignored = if section.ignored {
                " (ignored, matches no repo of the project)"
            } else {
                ""
            };

            writeln!(
                o,
                "       [repo.\"{}\"]: {}{ignored}",
                section.path,
                section.keys.join(", ")
            )?;
        }

        for discovered in &source.discovered {
            let section = if discovered.has_section {
                " (has a [repo] section)"
            } else {
                ""
            };

            writeln!(
                o,
                "       discover = [\"{}\"] found {}{section}",
                discovered.entry,
                discovered.path.tilde()
            )?;
        }

        for error in &source.errors {
            writeln!(o, "       error: {error}")?;
        }

        for warning in &source.warnings {
            writeln!(o, "       warning: {warning} (ignored)")?;
        }
    }

    writeln!(o)?;

    match &r.user_config.dir {
        Some(dir) => writeln!(
            o,
            "User configuration: {} (`{KICK_TOML}`, `{USER_D}/**/*.toml`, `{REPOS_D}/<name>/` and `{GITHUB_TOKEN}`)",
            dir.tilde()
        )?,
        None => writeln!(o, "User configuration: no directory")?,
    }

    let mut shown = Vec::new();

    if r.user_config.layers.len() > 1 {
        writeln!(o, "  global layers, least to most specific:")?;
    }

    for (index, layer) in r.user_config.layers.iter().enumerate() {
        let indent = if r.user_config.layers.len() > 1 {
            let n = index.saturating_add(1);

            match &layer.config_repo {
                Some(repo) => writeln!(
                    o,
                    "  {n}. {REPOS_D}/{} (priority {}): {}",
                    repo.name,
                    repo.priority,
                    layer.dir.tilde()
                )?,
                None => writeln!(o, "  {n}. top-level: {}", layer.dir.tilde())?,
            }

            "       "
        } else {
            "  "
        };

        for file in &layer.files {
            let state = if file.exists { "present" } else { "absent" };
            writeln!(o, "{indent}{} ({state})", file.path.tilde())?;
            shown.push(&file.path);
        }
    }

    for file in &r.user_config.files {
        if shown.contains(&&file.path) {
            continue;
        }

        let state = if file.exists { "present" } else { "absent" };
        writeln!(o, "  {} ({state})", file.path.tilde())?;
    }

    if !r.errors.is_empty() {
        writeln!(o)?;
        writeln!(
            o,
            "Errors ({}), other commands refuse to run until they are fixed:",
            r.errors.len()
        )?;

        write_problems(o, &r.errors)?;
    }

    if !r.warnings.is_empty() {
        writeln!(o)?;
        writeln!(
            o,
            "Warnings ({}), other commands ignore these settings:",
            r.warnings.len()
        )?;

        write_problems(o, &r.warnings)?;
    }

    writeln!(o)?;
    writeln!(o, "Selection:")?;

    let s = &r.selection;
    writeln!(o, "  --all: {}", if s.all { "yes" } else { "no" })?;

    if !s.paths.is_empty() {
        writeln!(o, "  -p: {}", s.paths.join(", "))?;
    }

    if !s.names.is_empty() {
        writeln!(o, "  -n: {}", s.names.join(", "))?;
    }

    if !s.sets.is_empty() {
        writeln!(o, "  --set: {}", s.sets.join(", "))?;
    }

    if s.supported_os {
        writeln!(o, "  --supported-os: {}", s.os)?;
    }

    if let Some(current) = &s.current_dir {
        writeln!(
            o,
            "  limited to the repo containing the current directory `{current}`"
        )?;
    }

    if let Some(error) = &s.error {
        writeln!(o, "  error, other commands refuse to run:")?;

        for line in error.lines() {
            writeln!(o, "    {line}")?;
        }

        for hint in &s.hints {
            for line in format!("Hint: {hint}").lines() {
                writeln!(o, "    {line}")?;
            }
        }
    }

    writeln!(o)?;

    let from = match (r.repos_from, &r.global) {
        ("config", _) => format!("from [repo] sections in {KICK_TOML}"),
        ("global", Some(global)) => format!(
            "outside of a project, so from [repo] sections and `discover` in the global {}, {USER_D}/ and {REPOS_D}/",
            global.tilde()
        ),
        _ => String::from("no [repo] sections, so the git checkout at the root"),
    };

    let selected = r.repos.iter().filter(|repo| repo.selected).count();

    writeln!(
        o,
        "Repos ({} total, {selected} selected, {from}):",
        r.repos.len()
    )?;

    if r.repos.is_empty() {
        writeln!(o, "  none")?;
    }

    for repo in &r.repos {
        let mark = if repo.selected { "+" } else { "-" };
        writeln!(o, "  {mark} {}", repo.path)?;

        match &repo.excluded {
            Some(reason) => writeln!(o, "      excluded: {reason}")?,
            None if repo.selected => writeln!(o, "      selected")?,
            None => writeln!(o, "      not selected, see the selection error")?,
        }

        if let Some(name) = &repo.name {
            writeln!(o, "      name: {name}")?;
        }

        writeln!(o, "      from: {}", repo.sources.join(", "))?;

        // NB: The url of a discovered repo is only looked up if it is selected.
        if !repo.urls.is_empty() {
            writeln!(o, "      url: {}", repo.urls.join(", "))?;
        }

        // NB: Layers are only shown for selected repos to keep the output
        // readable with many repos, the JSON output has all of them.
        if !repo.selected {
            continue;
        }

        writeln!(o, "      layers, least to most specific:")?;

        for layer in &repo.layers {
            if layer.keys.is_empty() {
                let state = match layer.state {
                    "missing" | "invalid" => layer.state,
                    _ => "sets nothing",
                };

                writeln!(o, "        {} ({state})", layer.source)?;
                continue;
            }

            let keys = layer
                .keys
                .iter()
                .map(|k| {
                    if k.merges_over.is_empty() {
                        k.key.clone()
                    } else {
                        format!("{} (over {})", k.key, k.merges_over.join(", "))
                    }
                })
                .collect::<Vec<_>>();

            writeln!(o, "        {}: {}", layer.source, keys.join(", "))?;
        }
    }

    for repo in &r.repos {
        let Some(e) = &repo.effective else {
            continue;
        };

        writeln!(o)?;
        writeln!(o, "Effective configuration of {}:", repo.path)?;

        if let Some(name) = &e.name {
            writeln!(o, "  name: {name}")?;
        }

        if let Some(cargo_toml) = &e.cargo_toml {
            writeln!(o, "  cargo_toml: {cargo_toml}")?;
        }

        if let Some(branch) = &e.branch {
            writeln!(o, "  branch: {branch}")?;
        }

        if !e.os.is_empty() {
            writeln!(o, "  os: {}", e.os.join(", "))?;
        }

        writeln!(o, "  [build]")?;
        write_build(o, &e.build, "    ")?;
        write_section(o, "install", &e.install)?;
        write_section(o, "deploy", &e.deploy)?;
    }

    Ok(())
}

fn write_build(o: &mut impl Write, b: &BuildReport, indent: &str) -> io::Result<()> {
    let binary = b.binary.as_deref().unwrap_or(b.default_binary);
    writeln!(o, "{indent}binary: {binary}")?;

    if let Some(package) = &b.package {
        writeln!(o, "{indent}package: {package}")?;
    }

    writeln!(
        o,
        "{indent}profile: {}",
        b.profile.as_deref().unwrap_or("release")
    )?;

    if !b.features.is_empty() {
        writeln!(o, "{indent}features: {}", b.features.join(", "))?;
    }

    for command in &b.pre_build {
        writeln!(o, "{indent}pre_build: {command}")?;
    }

    if let Some(command) = &b.trug {
        writeln!(o, "{indent}trug: {command}")?;
    }

    for command in &b.commands {
        writeln!(o, "{indent}command: {command}")?;
    }

    Ok(())
}

fn write_section(o: &mut impl Write, name: &str, s: &SectionReport) -> io::Result<()> {
    if !s.configured {
        writeln!(o, "  [{name}] not configured")?;
        return Ok(());
    }

    writeln!(o, "  [{name}]")?;

    if !s.profiles.is_empty() {
        writeln!(o, "    profiles: {}", s.profiles.join(", "))?;
    }

    match (&s.profile, &s.profile_error) {
        (Some(profile), _) => writeln!(o, "    profile: {profile}")?,
        (None, Some(error)) => writeln!(o, "    profile: none, {error}")?,
        (None, None) => {}
    }

    writeln!(o, "    kind: {}", s.kind)?;

    if !s.hosts.is_empty() {
        writeln!(o, "    host: {}", s.hosts.join(", "))?;
    } else if s.kind == DeployKind::Ssh.to_string() {
        writeln!(o, "    host: from --host")?;
    }

    if let Some(user) = &s.user {
        writeln!(o, "    user: {user}")?;
    }

    if let Some(port) = s.port {
        writeln!(o, "    port: {port}")?;
    }

    if let Some(sudo) = s.sudo {
        writeln!(o, "    sudo: {sudo}")?;
    }

    for (key, value) in [
        ("bin_dir", &s.bin_dir),
        ("unit_dir", &s.unit_dir),
        ("staging_dir", &s.staging_dir),
    ] {
        if let Some(value) = value {
            writeln!(o, "    {key}: {value}")?;
        }
    }

    writeln!(o, "    build:")?;
    write_build(o, &s.build, "      ")?;

    for command in &s.commands {
        writeln!(o, "    command: {command}")?;
    }

    for file in &s.files {
        write!(
            o,
            "    file: {} -> {} ({})",
            file.source,
            file.dest,
            file.resolved.tilde()
        )?;

        if let Some(mode) = &file.mode {
            write!(o, " mode {mode}")?;
        }

        writeln!(o)?;
    }

    for command in &s.post_install {
        writeln!(o, "    post_install: {command}")?;
    }

    for command in &s.post_start {
        writeln!(o, "    post_start: {command}")?;
    }

    match &s.systemd {
        Some(systemd) => {
            let template = match &systemd.template {
                Some(path) => path.tilde().to_string(),
                None => String::from("built-in template"),
            };

            writeln!(o, "    systemd: {template}, {} scope", systemd.scope)?;

            if let Some(name) = &systemd.name {
                writeln!(o, "      name: {name}")?;
            }

            if let Some(enable) = systemd.enable {
                writeln!(o, "      enable: {enable}")?;
            }

            write_unit(o, &systemd.unit, "      ")?;

            if let Some(socket) = &systemd.socket {
                let template = match &socket.template {
                    Some(path) => path.tilde().to_string(),
                    None => String::from("built-in template"),
                };

                writeln!(o, "      socket: {template}")?;

                if let Some(name) = &socket.name {
                    writeln!(o, "        name: {name}")?;
                }

                write_unit(o, &socket.unit, "        ")?;
            }

            if let Some(sysusers) = &systemd.sysusers {
                let file = match &sysusers.file {
                    Some(path) => path.tilde().to_string(),
                    None => String::from("generated"),
                };

                writeln!(o, "      sysusers: {file} -> {}", sysusers.dest)?;

                if let Some(home) = &sysusers.home {
                    writeln!(o, "        home: {home}")?;
                }

                if !sysusers.members.is_empty() {
                    writeln!(o, "        members: {}", sysusers.members.join(", "))?;
                }
            }
        }
        None => writeln!(o, "    systemd: no unit")?,
    }

    Ok(())
}

fn write_unit(o: &mut impl Write, unit: &UnitReport, indent: &str) -> io::Result<()> {
    if !unit.variables.is_empty() {
        writeln!(o, "{indent}variables:")?;

        for variable in &unit.variables {
            match (&variable.value, &variable.note) {
                (Some(value), _) => writeln!(
                    o,
                    "{indent}  {} = {value} ({})",
                    variable.name, variable.origin
                )?,
                (None, Some(note)) => writeln!(
                    o,
                    "{indent}  {}: {note} ({})",
                    variable.name, variable.origin
                )?,
                (None, None) => writeln!(o, "{indent}  {} ({})", variable.name, variable.origin)?,
            }
        }
    }

    if !unit.directives.is_empty() {
        writeln!(o, "{indent}directives:")?;

        for directive in &unit.directives {
            for value in &directive.values {
                writeln!(
                    o,
                    "{indent}  [{}] {}={value}",
                    systemd::section_title(directive.section),
                    directive.directive
                )?;
            }
        }
    }

    for warning in &unit.warnings {
        writeln!(o, "{indent}warning: {warning}")?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::fs;
    use std::path::Path;

    use relative_path::{RelativePath, RelativePathBuf};

    use super::super::{Exclusion, PathFilter, RepoOptions, collect_repos, filter_repos};
    use super::{Collected, Inspect, Opts, Report, build, write_build};
    use crate::config::{self, Os, SourceState};
    use crate::ctxt::Paths;
    use crate::glob::Fragment;
    use crate::global::Global;
    use crate::model::{Repo, RepoSource};
    use crate::templates::Templating;
    use crate::testing::real;

    fn paths(root: &Path) -> Paths<'_> {
        Paths {
            root,
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        }
    }

    fn repos(config: &config::Config<'_>) -> Vec<Repo> {
        config
            .repos
            .iter()
            .map(|(path, c)| {
                Repo::new(
                    [RepoSource::Config(path.clone())],
                    path.clone(),
                    c.urls.iter().next().unwrap().clone(),
                )
            })
            .collect()
    }

    /// Build the report for every repo in `root` without any selection.
    fn report(root: &Path, opts: &Opts) -> Report {
        let templating = Templating::new().unwrap();
        let defaults = config::defaults();
        let loaded = config::load_all(&real(), paths(root), &templating, &defaults);
        let repos = repos(&loaded.config);
        let repo_opts = RepoOptions::default();

        let cx = Inspect {
            fs: &real(),
            paths: paths(root),
            worktree: None,
            config: &loaded.config,
            global: None,
            repos: &repos,
            from_group: true,
            in_repo_path: false,
            repo_opts: &repo_opts,
            os: &Os::Linux,
            collected: Collected {
                exclusions: vec![None; repos.len()],
                sources: loaded.sources,
                errors: loaded.errors,
                warnings: loaded.warnings,
                selection_error: None,
            },
        };

        build(&cx, opts)
    }

    #[test]
    fn global_config_repos_are_reported_by_layer() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        let home = dir.path().join("home");
        let kick = home.join(".config/kick");
        fs::create_dir_all(&root).unwrap();

        let write = |path: &Path, contents: &str| {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        };

        write(
            &root.join("Kick.toml"),
            "[repo.\"app\"]\nurl = \"https://example.com/app\"\n",
        );
        write(&kick.join("Kick.toml"), "license = \"top\"\n");
        write(
            &kick.join("repos.d/private/Kick.toml"),
            "priority = 10\nlicense = \"private\"\n",
        );
        write(
            &kick.join("repos.d/private/user.d/app.toml"),
            "[repo.\"~/app\"]\nbranch = \"main\"\n",
        );
        write(
            &kick.join("repos.d/public/Kick.toml"),
            "license = \"public\"\n",
        );

        let global = Global::new(&real(), &kick.join("Kick.toml"), &home, false);

        let templating = Templating::new().unwrap();
        let defaults = config::defaults();
        let loaded =
            config::load_all_with(&real(), paths(&root), &templating, &defaults, Some(&global));
        let repos = repos(&loaded.config);
        let repo_opts = RepoOptions::default();

        let cx = Inspect {
            fs: &real(),
            paths: paths(&root),
            worktree: None,
            config: &loaded.config,
            global: Some(&global),
            repos: &repos,
            from_group: true,
            in_repo_path: false,
            repo_opts: &repo_opts,
            os: &Os::Linux,
            collected: Collected {
                exclusions: vec![None; repos.len()],
                sources: loaded.sources,
                errors: loaded.errors,
                warnings: loaded.warnings,
                selection_error: None,
            },
        };

        let report = build(&cx, &Opts::default());
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);

        // Every global source is attributed to its layer, and the priority of
        // a repo orders it rather than being a key it sets.
        let sources = report
            .config
            .iter()
            .filter(|s| s.kind == "global")
            .map(|s| {
                let repo = s
                    .config_repo
                    .as_ref()
                    .map(|r| (r.name.as_str(), r.priority));
                let sections = s
                    .repo_sections
                    .iter()
                    .map(|r| r.path.as_str())
                    .collect::<Vec<_>>();
                (s.name.as_str(), repo, s.keys.clone(), sections)
            })
            .collect::<Vec<_>>();

        assert_eq!(
            sources,
            [
                (
                    "~/.config/kick/Kick.toml",
                    None,
                    vec![String::from("license")],
                    vec![]
                ),
                (
                    "~/.config/kick/repos.d/public/Kick.toml",
                    Some(("public", 0)),
                    vec![String::from("license")],
                    vec![]
                ),
                (
                    "~/.config/kick/repos.d/private/Kick.toml",
                    Some(("private", 10)),
                    vec![String::from("license")],
                    vec![]
                ),
                (
                    "~/.config/kick/repos.d/private/user.d/app.toml",
                    Some(("private", 10)),
                    vec![],
                    vec!["~/app"]
                ),
            ]
        );

        let layers = report
            .user_config
            .layers
            .iter()
            .map(|l| {
                let repo = l
                    .config_repo
                    .as_ref()
                    .map(|r| (r.name.as_str(), r.priority));
                let files = l
                    .files
                    .iter()
                    .map(|f| f.path.strip_prefix(&kick).unwrap().to_owned())
                    .collect::<Vec<_>>();
                (repo, files)
            })
            .collect::<Vec<_>>();

        assert_eq!(
            layers,
            [
                (None, vec![Path::new("Kick.toml").to_owned()]),
                (
                    Some(("public", 0)),
                    vec![Path::new("repos.d/public/Kick.toml").to_owned()]
                ),
                (
                    Some(("private", 10)),
                    vec![
                        Path::new("repos.d/private/Kick.toml").to_owned(),
                        Path::new("repos.d/private/user.d/app.toml").to_owned(),
                    ]
                ),
            ]
        );

        let mut text = Vec::new();
        super::write_text(&mut text, &report).unwrap();
        let text = String::from_utf8(text).unwrap();

        assert!(
            text.contains("global user configuration from repos.d/private, priority 10,"),
            "{text}"
        );
        assert!(
            text.contains("  global layers, least to most specific:\n"),
            "{text}"
        );
        assert!(
            text.contains("  2. repos.d/public (priority 0): "),
            "{text}"
        );
        assert!(
            text.contains("  3. repos.d/private (priority 10): "),
            "{text}"
        );
    }

    /// The report with the `global` configuration, as text with the temporary
    /// directory `base` stripped from it.
    fn global_text(base: &Path, root: &Path, global: &Global) -> String {
        let templating = Templating::new().unwrap();
        let defaults = config::defaults();
        let loaded =
            config::load_all_with(&real(), paths(root), &templating, &defaults, Some(global));
        let (repos, from_group) = collect_repos(
            &fanfare::testing::Recorder::new(),
            &real(),
            &loaded.config,
            root,
            None,
        )
        .unwrap();

        let cx = Inspect {
            fs: &real(),
            paths: paths(root),
            worktree: None,
            config: &loaded.config,
            global: Some(global),
            repos: &repos,
            from_group,
            in_repo_path: false,
            repo_opts: &RepoOptions::default(),
            os: &Os::Linux,
            collected: Collected {
                exclusions: vec![None; repos.len()],
                sources: loaded.sources,
                errors: loaded.errors,
                warnings: loaded.warnings,
                selection_error: None,
            },
        };

        let mut text = Vec::new();
        super::write_text(&mut text, &build(&cx, &Opts::default())).unwrap();

        String::from_utf8(text)
            .unwrap()
            .replace(&format!("{}/", base.display()), "")
    }

    #[test]
    fn discovered_repos_name_their_entry() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let home = base.join("home");
        let kick = home.join(".config/kick");

        let write = |path: &Path, contents: &str| {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        };

        write(
            &kick.join("repos.d/a/Kick.toml"),
            "license = \"a\"\ndiscover = [\"~/repo\"]\n",
        );
        write(
            &kick.join("repos.d/b/Kick.toml"),
            "license = \"b\"\n\n[repo.\"~/repo/section\"]\nbranch = \"main\"\n",
        );
        write(&home.join("repo/plain/Kick.toml"), "");
        write(
            &home.join("repo/project/Kick.toml"),
            "[repo.\".\"]\nurl = \"https://example.com/project\"\n",
        );
        write(&home.join("repo/section/Kick.toml"), "");

        let global = Global::new(&real(), &kick.join("Kick.toml"), &home, true);
        let text = global_text(&base, &home, &global);

        for expected in [
            "       discover = [\"~/repo\"] found home/repo/plain\n",
            "       discover = [\"~/repo\"] found home/repo/section (has a [repo] section)\n",
            "from [repo] sections and `discover` in the global",
            "  + repo/plain\n      selected\n      name: plain\n      from: global ~/.config/kick/repos.d/a/Kick.toml discover = [\"~/repo\"]\n      layers,",
            // The section decides which configuration applies.
            "        ~/.config/kick/repos.d/b/Kick.toml [repo.\"~/repo/section\"]: branch\n",
        ] {
            assert!(text.contains(expected), "{expected}\n{text}");
        }

        let layers = |repo: &str| {
            let (_, rest) = text.split_once(&format!("  + {repo}\n")).unwrap();
            let rest = rest.split("\n  + ").next().unwrap();
            ["a", "b"].map(|id| rest.contains(&format!("repos.d/{id}/Kick.toml: ")))
        };

        assert_eq!(layers("repo/plain"), [true, false], "{text}");
        assert_eq!(layers("repo/section"), [false, true], "{text}");

        // Inside of a project only the project itself is of interest.
        let global = Global::new(&real(), &kick.join("Kick.toml"), &home, false);
        let text = global_text(&base, &home.join("repo/plain"), &global);
        assert!(!text.contains("found home/repo/section"), "{text}");
    }

    #[test]
    fn global_layer_is_least_specific() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        let home = dir.path().join("home");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&home).unwrap();

        fs::write(
            root.join("Kick.toml"),
            "license = \"project\"\n[repo.\"app\"]\nurl = \"https://example.com/app\"\n",
        )
        .unwrap();

        let global_path = home.join(".config/kick/Kick.toml");
        fs::create_dir_all(global_path.parent().unwrap()).unwrap();
        fs::write(
            &global_path,
            "license = \"global\"\n[repo.\"~/other\"]\nurl = \"https://example.com/other\"\n",
        )
        .unwrap();

        let global = Global::new(&real(), &global_path, &home, false);

        let templating = Templating::new().unwrap();
        let defaults = config::defaults();
        let loaded =
            config::load_all_with(&real(), paths(&root), &templating, &defaults, Some(&global));
        let repos = repos(&loaded.config);
        let repo_opts = RepoOptions::default();

        let cx = Inspect {
            fs: &real(),
            paths: paths(&root),
            worktree: None,
            config: &loaded.config,
            global: Some(&global),
            repos: &repos,
            from_group: true,
            in_repo_path: false,
            repo_opts: &repo_opts,
            os: &Os::Linux,
            collected: Collected {
                exclusions: vec![None; repos.len()],
                sources: loaded.sources,
                errors: loaded.errors,
                warnings: loaded.warnings,
                selection_error: None,
            },
        };

        let report = build(&cx, &Opts::default());
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);

        let sources = report
            .config
            .iter()
            .map(|s| {
                let ignored = s.repo_sections.iter().any(|r| r.ignored);
                (s.name.as_str(), s.kind, ignored)
            })
            .collect::<Vec<_>>();

        // Loaded last.
        assert_eq!(
            sources,
            [
                ("built-in defaults", "defaults", false),
                ("Kick.toml", "file", false),
                ("app/Kick.toml", "file", false),
                ("~/.config/kick/Kick.toml", "global", true),
            ]
        );

        assert_eq!(report.repos.len(), 1);

        // But layered first, under the project configuration.
        let layers = report.repos[0]
            .layers
            .iter()
            .map(|l| l.source.as_str())
            .collect::<Vec<_>>();

        assert_eq!(
            layers,
            [
                "built-in defaults",
                "~/.config/kick/Kick.toml",
                "Kick.toml",
                "Kick.toml [repo.\"app\"]",
                "app/Kick.toml",
            ]
        );

        let license = report.repos[0].layers[2]
            .keys
            .iter()
            .find(|k| k.key == "license")
            .unwrap();
        assert_eq!(license.merges_over, ["~/.config/kick/Kick.toml"]);
    }

    #[test]
    fn crate_settings_are_listed_by_crate() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("app")).unwrap();

        fs::write(
            root.join("Kick.toml"),
            "[crate.one]\nlicense = \"MIT\"\n\
             [repo.\"app\"]\nurl = \"https://example.com/app\"\n\
             [repo.\"app\".crate.two]\nlicense = \"MIT\"\n",
        )
        .unwrap();

        fs::write(
            root.join("app/Kick.toml"),
            "[crate.one]\nauthors = [\"app\"]\nlicense = \"Zlib\"\n",
        )
        .unwrap();

        let report = report(root, &Opts::default());
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        assert_eq!(report.config[1].keys, ["crate.one.license"]);

        let layers = &report.repos[0].layers;

        let keys = |index: usize| {
            layers[index]
                .keys
                .iter()
                .map(|k| (k.key.as_str(), k.merges_over.join(", ")))
                .collect::<std::collections::BTreeMap<_, _>>()
        };

        assert_eq!(keys(2), [("crate.two.license", String::new())].into());
        assert_eq!(
            keys(3),
            [
                ("crate.one.authors", String::new()),
                ("crate.one.license", String::from("Kick.toml")),
            ]
            .into()
        );
    }

    #[test]
    fn nested_hierarchy() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        fs::write(
            root.join("Kick.toml"),
            "[deploy]\n\
             user = \"base\"\n\
             [variables]\n\
             ci_name = \"Build\"\n\
             [repo.\"repos/app\"]\n\
             url = \"https://example.com/app\"\n\
             deploy = { user = \"section\" }\n\
             [repo.\"repos/lib\"]\n\
             url = \"https://example.com/lib\"\n",
        )
        .unwrap();

        let app = root.join("repos/app");
        fs::create_dir_all(app.join("systemd")).unwrap();
        fs::write(app.join("systemd/app.service"), "[Service]\n").unwrap();
        fs::write(
            app.join("Kick.toml"),
            "[deploy]\n\
             default_profile = \"remote\"\n\
             [deploy.profiles.remote]\n\
             host = [\"remote.example.com\"]\n\
             systemd = \"systemd/app.service\"\n\
             [[deploy.files]]\n\
             source = \"config/*.toml\"\n\
             dest = \"/etc/app/\"\n",
        )
        .unwrap();

        let report = report(root, &Opts::default());
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);

        let sources = report
            .config
            .iter()
            .map(|s| (s.name.as_str(), s.state))
            .collect::<Vec<_>>();

        assert_eq!(
            sources,
            [
                ("built-in defaults", "built-in"),
                ("Kick.toml", "loaded"),
                ("repos/app/Kick.toml", "loaded"),
                ("repos/lib/Kick.toml", "missing"),
            ]
        );

        assert_eq!(report.config[1].keys, ["deploy", "variables"]);
        assert_eq!(report.config[1].repo_sections.len(), 2);
        assert_eq!(report.config[2].applies_to.as_deref(), Some("repos/app"));
        assert_eq!(
            report.config[1].path.as_deref(),
            Some(root.canonicalize().unwrap().join("Kick.toml").as_path())
        );

        let app = report.repos.iter().find(|r| r.path == "repos/app").unwrap();

        let layers = app
            .layers
            .iter()
            .map(|l| {
                let keys = l
                    .keys
                    .iter()
                    .map(|k| format!("{} < {}", k.key, k.merges_over.join(" < ")))
                    .collect::<Vec<_>>();
                (l.source.as_str(), keys)
            })
            .collect::<Vec<_>>();

        assert_eq!(
            layers,
            [
                (
                    "built-in defaults",
                    vec![
                        String::from("variables.ci_name < "),
                        String::from("variables.weekly_name < ")
                    ]
                ),
                (
                    "Kick.toml",
                    vec![
                        String::from("deploy < "),
                        String::from("variables < built-in defaults")
                    ]
                ),
                (
                    "Kick.toml [repo.\"repos/app\"]",
                    vec![String::from("deploy < Kick.toml")]
                ),
                (
                    "repos/app/Kick.toml",
                    vec![String::from(
                        "deploy < Kick.toml < Kick.toml [repo.\"repos/app\"]"
                    )]
                ),
            ]
        );

        let effective = app.effective.as_ref().unwrap();
        let deploy = &effective.deploy;
        assert!(deploy.configured);
        assert!(!effective.install.configured);
        assert_eq!(deploy.profile.as_deref(), Some("remote"));
        assert_eq!(deploy.hosts, ["remote.example.com"]);
        assert_eq!(deploy.user.as_deref(), Some("section"));

        let app_dir = root.canonicalize().unwrap().join("repos/app");
        let systemd = deploy.systemd.as_ref().unwrap();
        assert_eq!(
            systemd.template.as_deref(),
            Some(app_dir.join("systemd/app.service").as_path())
        );
        assert_eq!(deploy.files[0].resolved, app_dir.join("config/*.toml"));

        // `--to` picks another profile, which does not exist.
        let report = super::tests::report(
            root,
            &Opts {
                to: Some(String::from("missing")),
                ..Opts::default()
            },
        );
        let app = report.repos.iter().find(|r| r.path == "repos/app").unwrap();
        let deploy = &app.effective.as_ref().unwrap().deploy;
        assert!(deploy.profile.is_none());
        assert!(
            deploy
                .profile_error
                .as_deref()
                .unwrap()
                .contains("No profile named `missing`")
        );
    }

    /// The variables a unit is rendered with are reported along with where
    /// they come from, as are its directives and warnings.
    #[test]
    fn systemd_variables() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        fs::write(
            root.join("Kick.toml"),
            "[variables]\n\
             motd = \"hello\"\n\
             [repo.\"repos/app\"]\n\
             url = \"https://example.com/app\"\n",
        )
        .unwrap();

        let app = root.join("repos/app");
        fs::create_dir_all(app.join("systemd")).unwrap();
        fs::write(
            app.join("systemd/app.service"),
            "[Service]\nExecStart={{ exec }} {{ motd }}\n",
        )
        .unwrap();
        fs::write(
            app.join("Kick.toml"),
            "[build]\n\
             binary = \"app\"\n\
             [deploy.systemd]\n\
             user = \"app\"\n\
             exec = \"/usr/bin/wrapper /usr/local/bin/app\"\n\
             enabel = true\n\
             [deploy.systemd.service]\n\
             User = \"other\"\n\
             LimitNOFILE = 65536\n\
             [deploy.profiles.custom]\n\
             host = [\"login@moore\"]\n\
             [deploy.profiles.custom.systemd]\n\
             template = \"systemd/app.service\"\n\
             [deploy.profiles.plain]\n",
        )
        .unwrap();

        let opts = Opts {
            to: Some(String::from("plain")),
            ..Opts::default()
        };

        let report = report(root, &opts);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);

        let app = report.repos.iter().find(|r| r.path == "repos/app").unwrap();
        let deploy = &app.effective.as_ref().unwrap().deploy;
        let systemd = deploy.systemd.as_ref().unwrap();

        let variables = systemd
            .unit
            .variables
            .iter()
            .map(|v| {
                let value = match (&v.value, &v.note) {
                    (Some(value), _) => value.to_string(),
                    (None, Some(note)) => note.clone(),
                    (None, None) => String::new(),
                };

                format!("{} = {value} ({})", v.name, v.origin)
            })
            .collect::<Vec<_>>();

        // NB: The built-in template doesn't see global variables.
        assert_eq!(
            variables,
            [
                "user = \"app\" (configured)",
                "exec = \"/usr/bin/wrapper /usr/local/bin/app\" (configured)",
                "enabel = true (configured)",
                "name = \"app\" (built-in)",
                "binary = \"app\" (built-in)",
                "bin_dir = \"/usr/local/bin\" (built-in)",
                "unit_dir = \"/etc/systemd/system\" (built-in)",
                "scope = \"system\" (built-in)",
                "host = from --host (built-in)",
            ]
        );

        let directives = systemd
            .unit
            .directives
            .iter()
            .map(|d| format!("{}.{}={}", d.section, d.directive, d.values.join(",")))
            .collect::<Vec<_>>();

        assert_eq!(
            directives,
            ["service.LimitNOFILE=65536", "service.User=other"]
        );

        assert_eq!(
            systemd.unit.warnings,
            [
                "`enabel` in `[deploy.systemd]` is not used by the built-in template",
                "`user` in `[deploy.systemd]` is ignored since `User` is set in `[deploy.systemd.service]`",
            ]
        );

        let mut text = Vec::new();
        super::write_text(&mut text, &report).unwrap();
        let text = String::from_utf8(text).unwrap();
        assert!(text.contains("\n    host: from --host\n"), "{text}");
        assert!(
            text.contains("\n        host: from --host (built-in)\n"),
            "{text}"
        );
        assert!(
            text.contains("\n        [Service] LimitNOFILE=65536\n"),
            "{text}"
        );

        // A custom template sees the global variables, and is deployed to a
        // configured host.
        let opts = Opts {
            to: Some(String::from("custom")),
            ..Opts::default()
        };

        let report = super::tests::report(root, &opts);
        let app = report.repos.iter().find(|r| r.path == "repos/app").unwrap();
        let deploy = &app.effective.as_ref().unwrap().deploy;
        let unit = &deploy.systemd.as_ref().unwrap().unit;

        let origin = |name: &str| {
            unit.variables
                .iter()
                .find(|v| v.name == name)
                .map(|v| (v.value.as_ref().map(|v| v.to_string()), v.origin))
        };

        assert_eq!(
            origin("motd"),
            Some((Some(String::from("\"hello\"")), "global"))
        );
        assert_eq!(
            origin("host"),
            Some((Some(String::from("\"moore\"")), "built-in"))
        );

        assert_eq!(
            unit.warnings,
            [
                "`user` in `[deploy.systemd]` is not used by the unit template",
                "`enabel` in `[deploy.systemd]` is not used by the unit template",
                "Directives are configured for `[deploy.systemd]`, but the unit template never refers to `directives`",
            ]
        );
    }

    /// An install without a unit installs every bin target unless `binary`
    /// names one, while a deployment and an install with a unit install the
    /// only one.
    #[test]
    fn default_binaries() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        fs::write(
            root.join("Kick.toml"),
            "[repo.\"repos/app\"]\nurl = \"https://example.com/app\"\n",
        )
        .unwrap();

        let app = root.join("repos/app");
        fs::create_dir_all(&app).unwrap();

        let build = |kick: &str| {
            fs::write(app.join("Kick.toml"), kick).unwrap();
            let report = report(root, &Opts::default());
            assert!(report.errors.is_empty(), "{:?}", report.errors);
            let app = report.repos.iter().find(|r| r.path == "repos/app").unwrap();
            let effective = app.effective.as_ref().unwrap();

            let mut out = Vec::new();

            for b in [
                &effective.build,
                &effective.install.build,
                &effective.deploy.build,
            ] {
                write_build(&mut out, b, "").unwrap();
            }

            String::from_utf8(out)
                .unwrap()
                .lines()
                .filter(|line| line.starts_with("binary: "))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };

        assert_eq!(
            build("[install]\n"),
            [
                "binary: (every bin target in Cargo.toml for an install without a unit, else the only one)",
                "binary: (every bin target in Cargo.toml)",
                "binary: (the only bin target in Cargo.toml)",
            ]
        );

        assert_eq!(
            build("[install.systemd]\n")[1],
            "binary: (the only bin target in Cargo.toml)"
        );

        assert_eq!(
            build("[build]\nbinary = \"tool\"\n"),
            ["binary: tool", "binary: tool", "binary: tool"]
        );
    }

    /// The variables `kick inspect` reports for a unit are the variables
    /// `kick install` and `kick deploy` render it with, for the built-in
    /// templates of a local install with a user unit and of an ssh deployment
    /// with a system unit, each with a socket.
    #[test]
    fn variables_match_deploy() {
        use crate::cli::deploy::plan::{Plan, local_home};
        use crate::cli::deploy::{Common, Target, render_units};
        use crate::config::{DeployKind, Section};
        use crate::systemd::Variables;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        fs::write(
            root.join("Kick.toml"),
            "[variables]\n\
             motd = \"hello\"\n\
             [repo.\"repos/app\"]\n\
             url = \"https://example.com/app\"\n",
        )
        .unwrap();

        let app = root.join("repos/app");
        fs::create_dir_all(&app).unwrap();
        fs::write(
            app.join("Kick.toml"),
            "[build]\n\
             binary = \"app\"\n\
             [install.systemd]\n\
             working_directory = \"~/data\"\n\
             [install.systemd.socket.socket]\n\
             ListenStream = 8080\n\
             [deploy]\n\
             host = [\"login@moore\"]\n\
             [deploy.systemd]\n\
             user = \"app\"\n\
             working_directory = \"~/data\"\n\
             exec = \"/usr/bin/wrapper /usr/local/bin/app\"\n\
             [deploy.systemd.socket]\n\
             name = \"app-listen\"\n\
             [deploy.systemd.socket.socket]\n\
             ListenStream = 80\n",
        )
        .unwrap();

        let templating = Templating::new().unwrap();
        let defaults = config::defaults();
        let loaded = config::load_all(&real(), paths(root), &templating, &defaults);
        assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        let repos = repos(&loaded.config);
        let repo_opts = RepoOptions::default();
        let config = &loaded.config;

        let cx = Inspect {
            fs: &real(),
            paths: paths(root),
            worktree: None,
            config,
            global: None,
            repos: &repos,
            from_group: true,
            in_repo_path: false,
            repo_opts: &repo_opts,
            os: &Os::Linux,
            collected: Collected {
                exclusions: vec![None; repos.len()],
                sources: Vec::new(),
                errors: Vec::new(),
                warnings: Vec::new(),
                selection_error: None,
            },
        };

        let report = build(&cx, &Opts::default());
        let (index, repo) = repos
            .iter()
            .enumerate()
            .find(|(_, r)| r.path() == RelativePath::new("repos/app"))
            .unwrap();
        let effective = report.repos[index].effective.as_ref().unwrap();

        let reported = |unit: &super::UnitReport| {
            unit.variables
                .iter()
                .map(|v| {
                    let value = v.value.as_ref().map(|v| v.to_string());
                    format!("{} = {value:?} ({})", v.name, v.origin)
                })
                .collect::<Vec<_>>()
        };

        let rendered = |variables: &Variables| {
            variables
                .iter()
                .map(|(name, value, origin)| {
                    format!("{name} = {:?} ({origin})", Some(value.to_string()))
                })
                .collect::<Vec<_>>()
        };

        for (section, report) in [
            (Section::Install, &effective.install),
            (Section::Deploy, &effective.deploy),
        ] {
            let base = match section {
                Section::Install => config.install(repo),
                Section::Deploy => config.deploy(repo),
            };

            let opts = Common::default();
            let plan = Plan::new(
                section,
                &base,
                base.clone(),
                None,
                &config.build(repo),
                &opts,
            );

            let (target, home) = match plan.kind {
                DeployKind::Local => (Target::local(), local_home()),
                // NB: The home directory on a remote host comes from the
                // access check, which only matters to a user unit.
                DeployKind::Ssh => (
                    Target::new(plan.config.user.as_deref(), &plan.config.host[0]),
                    None,
                ),
            };

            let home = home.as_deref();
            let dirs = plan.dirs.expand(home).unwrap();
            let binary = plan.binary.as_deref().unwrap();
            let name = plan.unit_name(Some(binary)).unwrap();
            let socket_name = plan.socket_name(Some(&name));

            let units = render_units(
                &plan,
                &opts,
                &config.variables(repo),
                &target,
                home,
                &dirs,
                binary,
                &name,
                socket_name.as_deref(),
            )
            .unwrap();

            let systemd = report.systemd.as_ref().unwrap();
            let socket = units.socket.as_ref().unwrap();

            assert_eq!(
                reported(&systemd.unit),
                rendered(&units.service.variables),
                "{section:?} service"
            );
            assert_eq!(
                reported(&systemd.socket.as_ref().unwrap().unit),
                rendered(&socket.variables),
                "{section:?} socket"
            );

            for variable in ["name", "binary", "exec", "bin_dir", "unit_dir", "host"] {
                assert!(
                    units.service.variables.origin(variable).is_some(),
                    "{section:?} {variable}"
                );
            }
        }
    }

    #[test]
    fn broken_config_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        fs::write(
            root.join("Kick.toml"),
            "[repo.\"repos/app\"]\n\
             url = \"https://example.com/app\"\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("repos/app")).unwrap();
        fs::write(root.join("repos/app/Kick.toml"), "[deploy]\nhost = 5\n").unwrap();

        let templating = Templating::new().unwrap();
        let defaults = config::defaults();

        // Other commands load the configuration without the setting.
        assert!(config::load(&real(), paths(root), &templating, &defaults).is_ok());

        let loaded = config::load_all(&real(), paths(root), &templating, &defaults);
        assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
        assert_eq!(loaded.warnings.len(), 1);
        assert!(
            loaded
                .config
                .repos
                .contains_key(RelativePath::new("repos/app"))
        );

        let source = &loaded.sources[1];
        assert_eq!(source.config_path, "repos/app/Kick.toml");
        assert_eq!(source.state, SourceState::Loaded);
        assert!(source.errors.is_empty(), "{:?}", source.errors);
        assert_eq!(source.warnings.len(), 1);
        assert!(source.warnings[0].contains("expected string, got integer"));

        let report = report(root, &Opts::default());
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.warnings.len(), 1);
        assert!(report.warnings[0].contains("repos/app/Kick.toml"));

        // Invalid TOML in the root fails other commands.
        fs::write(root.join("Kick.toml"), "repo = [\n").unwrap();
        assert!(config::load(&real(), paths(root), &templating, &defaults).is_err());

        let loaded = config::load_all(&real(), paths(root), &templating, &defaults);
        assert_eq!(loaded.errors.len(), 1);
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        assert_eq!(loaded.sources.len(), 1);
        assert_eq!(loaded.sources[0].state, SourceState::Invalid);
        assert!(loaded.sources[0].errors[0].contains("TOML parse error"));
        assert!(loaded.config.repos.is_empty());
    }

    #[test]
    fn selection_filters() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        fs::write(
            root.join("Kick.toml"),
            "[repo.\"repos/a\"]\n\
             url = \"https://example.com/a\"\n\
             os = [\"windows\"]\n\
             [repo.\"repos/b\"]\n\
             url = \"https://example.com/b\"\n\
             [repo.\"other/c\"]\n\
             url = \"https://example.com/c\"\n",
        )
        .unwrap();

        let templating = Templating::new().unwrap();
        let defaults = config::defaults();
        let config = config::load(&real(), paths(root), &templating, &defaults).unwrap();

        let filter = |opts: &RepoOptions,
                      current: Option<&str>,
                      set: Option<&[&str]>|
         -> Vec<(String, Option<Exclusion>)> {
            let repos = repos(&config);
            let filters = opts
                .repos
                .iter()
                .map(|r| PathFilter::Glob(Fragment::parse(r).unwrap()))
                .collect::<Vec<_>>();
            let set = set.map(|s| {
                s.iter()
                    .map(RelativePathBuf::from)
                    .collect::<HashSet<RelativePathBuf>>()
            });

            let exclusions = filter_repos(
                &config,
                current.map(RelativePath::new),
                opts,
                &repos,
                &filters,
                set.as_ref(),
                &Os::Linux,
            )
            .unwrap();

            for (repo, exclusion) in repos.iter().zip(&exclusions) {
                assert_eq!(repo.is_disabled(), exclusion.is_some());
            }

            repos
                .iter()
                .map(|r| r.path().to_string())
                .zip(exclusions)
                .collect()
        };

        let none = RepoOptions::default();

        assert_eq!(
            filter(&none, None, None),
            [
                (String::from("other/c"), None),
                (String::from("repos/a"), None),
                (String::from("repos/b"), None),
            ]
        );

        let paths = RepoOptions {
            repos: vec![String::from("repos/*")],
            ..RepoOptions::default()
        };

        assert_eq!(
            filter(&paths, None, None),
            [
                (String::from("other/c"), Some(Exclusion::NoPathMatch)),
                (String::from("repos/a"), None),
                (String::from("repos/b"), None),
            ]
        );

        assert_eq!(
            filter(&none, Some("repos/b/src"), None),
            [
                (
                    String::from("other/c"),
                    Some(Exclusion::OutsideCurrent("repos/b/src".into()))
                ),
                (
                    String::from("repos/a"),
                    Some(Exclusion::OutsideCurrent("repos/b/src".into()))
                ),
                (String::from("repos/b"), None),
            ]
        );

        assert_eq!(
            filter(&none, None, Some(&["other/c"])),
            [
                (String::from("other/c"), None),
                (String::from("repos/a"), Some(Exclusion::NotInSet)),
                (String::from("repos/b"), Some(Exclusion::NotInSet)),
            ]
        );

        assert_eq!(
            filter(&none, Some("repos/b/src"), Some(&["other/c"])),
            [
                (String::from("other/c"), None),
                (String::from("repos/a"), Some(Exclusion::NotInSet)),
                (String::from("repos/b"), Some(Exclusion::NotInSet)),
            ]
        );

        let supported = RepoOptions {
            supported_os: true,
            ..RepoOptions::default()
        };

        assert_eq!(
            filter(&supported, None, None),
            [
                (String::from("other/c"), None),
                (
                    String::from("repos/a"),
                    Some(Exclusion::UnsupportedOs(vec![String::from("Windows")]))
                ),
                (String::from("repos/b"), None),
            ]
        );
    }
}
