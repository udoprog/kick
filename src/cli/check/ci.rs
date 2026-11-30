use std::collections::HashSet;
use std::fmt;
use std::mem::take;

use anyhow::{Result, anyhow};
use nondestructive::yaml::{self, Id};

use crate::actions::latest::LatestVersions;
use crate::actions::{self, Actions};
use crate::cargo::{Manifest, RustVersion};
use crate::changes::{Change, Warning, WorkflowError};
use crate::config::{WorkflowConfig, WorkflowFeature};
use crate::ctxt::Ctxt;
use crate::edits;
use crate::features::{self, FeatureLevel};
use crate::keys::Keys;
use crate::model::Repo;
use crate::rstr::RStr;
use crate::workflows::{Eval, Job, Step, StepMapping, WorkflowManifest, WorkflowManifests};
use crate::workspace::Crates;

pub(crate) struct Ci<'a> {
    workflows: &'a WorkflowManifests<'a, 'a>,
    actions: Actions<'a>,
    repo: &'a Repo,
    package: &'a Manifest,
    crates: &'a Crates,
    edits: edits::Edits,
    errors: Vec<WorkflowError>,
}

pub(crate) enum ActionExpected {
    Mapping,
}

impl fmt::Display for ActionExpected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ActionExpected::Mapping => write!(f, "mapping"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CargoKind {
    Build,
    Check,
    Test,
    Clippy,
    None,
}

struct Cargo {
    kind: CargoKind,
    lib: bool,
    workspace: bool,
    release: bool,
    raw: String,
    features: CargoFeatures,
    missing_features: Vec<String>,
    features_list: Vec<String>,
    job_id: String,
    steps_id: Option<yaml::Id>,
    step_id: Option<yaml::Id>,
    run_id: Option<yaml::Id>,
    single_literal_run: bool,
}

impl Cargo {
    fn is_build_or_check(&self) -> bool {
        matches!(self.kind, CargoKind::Build | CargoKind::Check)
    }

    fn is_lib_build(&self) -> bool {
        self.is_build_or_check() && self.lib
    }

    fn is_non_lib_target(&self) -> bool {
        match self.kind {
            CargoKind::Test => true,
            CargoKind::Build | CargoKind::Check | CargoKind::Clippy => !self.lib,
            CargoKind::None => false,
        }
    }

    fn is_test(&self) -> bool {
        self.kind == CargoKind::Test
    }

    fn has_feature_flags(&self) -> bool {
        !matches!(self.features, CargoFeatures::Default) || !self.features_list.is_empty()
    }

    fn has_feature_combo_flags(&self) -> bool {
        matches!(self.features, CargoFeatures::NoDefaultFeatures) || !self.features_list.is_empty()
    }
}

enum RunIdentity {
    /// A cargo build command.
    Cargo(Cargo),
    /// Empty run identity.
    None,
}

enum CargoFeatures {
    Default,
    NoDefaultFeatures,
    AllFeatures,
}

/// Build ci change.
///
/// Actions are upgraded to the versions in `latest`, unless `[actions.latest]`
/// sets their version.
pub(crate) fn build(
    cx: &Ctxt<'_>,
    package: &Manifest,
    repo: &Repo,
    crates: &Crates,
    latest: Option<&LatestVersions>,
) -> Result<()> {
    let mut actions = Actions::default();

    for latest in cx.config.action_latest(repo) {
        actions.latest(&latest.name, &latest.version);
    }

    if let Some(latest) = latest {
        actions.cached(latest);
    }

    for deny in cx.config.action_deny(repo) {
        actions.deny(&deny.name, deny.reason.as_deref());
    }

    actions.check(
        "actions-rs/toolchain",
        &actions::ActionsRsToolchainActionsCheck,
    );

    let workflows = WorkflowManifests::new(cx, repo)?;

    let mut ci = Ci {
        workflows: &workflows,
        actions,
        repo,
        package,
        crates,
        edits: edits::Edits::default(),
        errors: Vec::new(),
    };

    let mut configs = cx.config.workflows(ci.repo)?;

    for workflow in workflows.workflows() {
        let workflow = workflow?;
        let config = configs.remove(workflow.id()).unwrap_or_default();

        if config.disable {
            continue;
        }

        validate_workflow(cx, &mut ci, &workflow, &config)?;
    }

    for (id, _) in configs {
        cx.change(Change::MissingWorkflow {
            id: id.clone(),
            path: ci.workflows.path(&id),
            repo: (**ci.repo).clone(),
        })?;
    }

    Ok(())
}

/// Validate the current model.
fn validate_workflow(
    cx: &Ctxt<'_>,

    ci: &mut Ci<'_>,
    w: &WorkflowManifest<'_, '_>,
    config: &WorkflowConfig,
) -> Result<()> {
    let name = w
        .doc
        .as_ref()
        .as_mapping()
        .and_then(|m| m.get("name")?.as_str())
        .ok_or_else(|| anyhow!("{}: missing .name", w.path))?;

    if let Some(expected) = &config.name
        && name != expected
    {
        cx.warning(Warning::WrongWorkflowName {
            path: w.path.clone(),
            actual: name.to_owned(),
            expected: expected.clone(),
        });
    }

    validate_jobs(cx, ci, w, config)?;

    if !ci.edits.is_empty() || !ci.errors.is_empty() {
        cx.change(Change::BadWorkflow {
            path: w.path.clone(),
            doc: w.doc.clone(),
            edits: take(&mut ci.edits),
            errors: take(&mut ci.errors),
        })?;
    }

    Ok(())
}

/// Validate that jobs are modern.
fn validate_jobs(
    cx: &Ctxt<'_>,

    ci: &mut Ci<'_>,
    w: &WorkflowManifest<'_, '_>,
    config: &WorkflowConfig,
) -> Result<()> {
    let Some(table) = w.doc.as_ref().as_mapping() else {
        return Ok(());
    };

    if let Some(value) = table.get("on") {
        validate_on(cx, ci, w, config, value);
    }

    // Missing features reported for this workflow, so that each is reported
    // at most once even if it appears in multiple jobs or matrix entries.
    let mut missing_features = HashSet::new();
    let mut edited_ids = HashSet::new();
    let features = if ci.crates.is_single_crate() {
        Some(ci.package.features())
    } else {
        None
    };
    let feature_opts = FeatureCheckOptions::from_config(cx, ci.repo);
    let mut cargos = Vec::new();
    let mut layout = WorkflowLayout {
        jobs_id: table
            .get("jobs")
            .and_then(|v| v.as_mapping())
            .map(|m| m.id()),
        ..WorkflowLayout::default()
    };

    for job in w.jobs(&HashSet::new(), &[])? {
        check_strategy_rust_version(ci, &job);
        check_actions(ci, &job)?;

        if job.id == "feature" || job.id == "features" {
            layout.has_feature_job = true;
        }

        if layout.checkout_uses.is_none() {
            layout.checkout_uses = job
                .matrices
                .iter()
                .flat_map(|(_, steps)| steps.steps.iter())
                .filter_map(|step| step.uses.as_deref())
                .map(|uses| uses.to_exposed().into_owned())
                .find(|uses| uses.starts_with("actions/checkout@"));
        }

        if let Some(features) = &features {
            collect_job_cargos(
                cx,
                ci,
                w,
                &job,
                features,
                &feature_opts,
                &mut missing_features,
                &mut edited_ids,
                &mut layout,
                &mut cargos,
            );
        }
    }

    if let Some(features) = &features {
        verify_feature_combos(
            cx,
            ci,
            w,
            features,
            &cargos,
            &feature_opts,
            &layout,
            &mut edited_ids,
        );
    }

    Ok(())
}

fn check_actions(ci: &mut Ci<'_>, job: &Job) -> Result<()> {
    let policy = if job.id == "clippy" {
        RustVersionPolicy::Named("stable")
    } else {
        RustVersionPolicy::MinimumSupported
    };

    for (_, steps) in &job.matrices {
        for (step, mapping) in steps.steps.iter().zip(&steps.step_mappings) {
            if let (Some(value), Some(uses)) = (&step.uses, mapping.uses) {
                check_action(ci, step, mapping, uses, value)?;
                check_uses_rust_version(ci, uses, value, policy)?;
            }

            if let (Some(value), Some(if_id)) = (&step.condition, mapping.condition) {
                check_if_rust_version(ci, if_id, value)?;
            }
        }
    }

    Ok(())
}

fn check_action(
    ci: &mut Ci<'_>,
    step: &Step,
    mapping: &StepMapping,
    at: Id,
    name: &RStr,
) -> Result<()> {
    let name = name.to_exposed();

    let Some((base, _)) = name.split_once('@') else {
        return Ok(());
    };

    if let Some((reason, uses)) = ci.actions.outdated(&name) {
        ci.edits.set(at, reason, uses);
    }

    if ci.actions.is_denied(base) {
        let reason = match ci.actions.get_deny_reason(base) {
            Some(reason) => reason.to_string(),
            None => String::from("Action is denied"),
        };

        ci.errors.push(WorkflowError::Error {
            name: AsRef::<str>::as_ref(&name).to_owned(),
            reason,
        });
    }

    if let Some(check) = ci.actions.get_check(base) {
        check.check(name.as_ref(), step, mapping, &mut ci.edits, &mut ci.errors)?;
    }

    Ok(())
}

#[derive(Debug, Clone, Copy)]
enum RustVersionPolicy<'a> {
    Named(&'a str),
    MinimumSupported,
}

fn check_uses_rust_version(
    ci: &mut Ci<'_>,
    at: Id,
    name: &RStr,
    policy: RustVersionPolicy,
) -> Result<()> {
    let name = name.to_exposed();

    let Some((name, version)) = name.split_once('@') else {
        return Ok(());
    };

    let Some((author, "rust-toolchain")) = name.split_once('/') else {
        return Ok(());
    };

    match policy {
        RustVersionPolicy::Named(name) => {
            if version != name {
                ci.edits.set(
                    at,
                    "Expected stable rust toolchain",
                    format_args!("{author}/rust-toolchain@{name}"),
                );
            }
        }
        RustVersionPolicy::MinimumSupported => {
            let Some(version) = RustVersion::parse(version) else {
                return Ok(());
            };

            let Some(rust_version) = ci.package.ensure_package()?.rust_version() else {
                return Ok(());
            };

            if rust_version > version {
                ci.edits.set(
                    at,
                    format_args!(
                        "Outdated rust version in rust-toolchain action: got `{version}` but expected `{rust_version}`"
                    ),
                    format_args!("{author}/rust-toolchain@{rust_version}"),
                );
            }
        }
    }

    Ok(())
}

fn check_if_rust_version(ci: &mut Ci<'_>, at: Id, value: &str) -> Result<()> {
    let Some(rust_version) = ci.package.ensure_package()?.rust_version() else {
        return Ok(());
    };

    let Some((head, value)) = value.split_once("==") else {
        return Ok(());
    };

    if head.trim() != "matrix.rust" {
        return Ok(());
    }

    let Some(version) = RustVersion::parse(value.trim().trim_matches(|c| matches!(c, '\'' | '"')))
    else {
        return Ok(());
    };

    if rust_version > version {
        ci.edits.set(
            at,
            format_args!(
                "Outdated matrix.rust condition: got `{version}` but expected `{rust_version}`"
            ),
            format_args!("matrix.rust == '{rust_version}'"),
        );
    }

    Ok(())
}

/// Check that the correct rust-version is used in a job.
fn check_strategy_rust_version(ci: &mut Ci, job: &Job) {
    let Some(rust_version) = ci.package.as_package().and_then(|p| p.rust_version()) else {
        return;
    };

    for (matrix, _) in &job.matrices {
        let Some((version, id)) = matrix.get_with_id("rust") else {
            continue;
        };

        let version = &version.to_exposed();

        let Some(version) = RustVersion::parse(version.as_ref()) else {
            continue;
        };

        if rust_version > version {
            ci.edits.set(
                id,
                format_args!(
                    "build.{id}.strategy.matrix.rust: Found rust version `{version}` but expected `{rust_version}`",
                    id = job.id,
                ),
                rust_version.to_string(),
            );
        }
    }
}

fn validate_on(
    cx: &Ctxt<'_>,
    ci: &mut Ci<'_>,
    w: &WorkflowManifest<'_, '_>,
    config: &WorkflowConfig,
    value: yaml::Value<'_>,
) {
    let mut keys = Keys::default();

    let Some(m) = value.as_mapping() else {
        cx.warning(Warning::ActionMissingKey {
            path: w.path.clone(),
            key: Box::from("on"),
            expected: ActionExpected::Mapping,
            doc: w.doc.clone(),
            actual: Some(value.id()),
        });

        return;
    };

    keys.field("on");

    let mut edits = Vec::new();

    if let Some(branch) = &config.branch {
        edits.push((
            String::from("push"),
            edits::Value::Mapping(vec![(
                String::from("branches"),
                edits::Value::Array(vec![edits::Value::String(branch.clone())]),
            )]),
        ));
    }

    if config
        .features
        .contains(&WorkflowFeature::ScheduleRandomWeekly)
    {
        let random = ci.repo.random();
        let string = format!("{} {} * * {}", random.minute, random.hour, random.day);

        edits.push((
            String::from("schedule"),
            edits::Value::Array(vec![edits::Value::Mapping(vec![(
                String::from("cron"),
                edits::Value::String(string),
            )])]),
        ));
    }

    if let Some(m) = m.get("pull_request").and_then(|v| v.as_mapping())
        && !m.is_empty()
    {
        cx.warning(Warning::ActionExpectedEmptyMapping {
            path: w.path.clone(),
            key: Box::from("on.pull_request"),
        });
    }

    if !edits.is_empty() {
        ci.edits.edit_mapping(&mut keys, m, edits);
    }
}

#[derive(Debug, Clone, Copy)]
struct FeatureCheckOptions {
    feature_exists: bool,
    feature_exists_fix: bool,
    feature_combos: bool,
    feature_combos_level: FeatureLevel,
    feature_matrix: bool,
    non_lib_feature_combos: bool,
    non_lib_feature_combos_fix: bool,
    non_lib_all_features: bool,
}

impl Default for FeatureCheckOptions {
    fn default() -> Self {
        Self {
            feature_exists: true,
            feature_exists_fix: false,
            feature_combos: true,
            feature_combos_level: FeatureLevel::Standard,
            feature_matrix: false,
            non_lib_feature_combos: true,
            non_lib_feature_combos_fix: false,
            non_lib_all_features: true,
        }
    }
}

impl FeatureCheckOptions {
    fn from_config(cx: &Ctxt<'_>, repo: &Repo) -> Self {
        Self {
            feature_exists: cx.config.is_enabled(repo, features::CI_FEATURE_EXISTS),
            feature_exists_fix: cx.config.is_enabled(repo, features::CI_FEATURE_EXISTS_FIX),
            feature_combos: cx.config.is_enabled(repo, features::CI_FEATURE_COMBOS),
            feature_combos_level: cx
                .config
                .feature_str(repo, features::CI_FEATURE_COMBOS, "level")
                .and_then(FeatureLevel::parse)
                .unwrap_or_default(),
            feature_matrix: cx.config.is_enabled(repo, features::CI_FEATURE_MATRIX),
            non_lib_feature_combos: cx
                .config
                .is_enabled(repo, features::CI_NON_LIB_FEATURE_COMBOS),
            non_lib_feature_combos_fix: cx
                .config
                .is_enabled(repo, features::CI_NON_LIB_FEATURE_COMBOS_FIX),
            non_lib_all_features: cx
                .config
                .is_enabled(repo, features::CI_NON_LIB_ALL_FEATURES),
        }
    }
}

#[derive(Default)]
struct WorkflowLayout {
    jobs_id: Option<yaml::Id>,
    has_feature_job: bool,
    checkout_uses: Option<String>,
    lib_job_steps: Option<(yaml::Id, bool, &'static str)>,
    feature_matrix_seq: Option<yaml::Id>,
}

#[allow(clippy::too_many_arguments)]
fn collect_job_cargos(
    cx: &Ctxt<'_>,
    ci: &mut Ci<'_>,
    w: &WorkflowManifest<'_, '_>,
    job: &Job,
    features: &HashSet<String>,
    opts: &FeatureCheckOptions,
    reported: &mut HashSet<String>,
    edited_ids: &mut HashSet<yaml::Id>,
    layout: &mut WorkflowLayout,
    cargos: &mut Vec<Cargo>,
) {
    for (matrix, steps) in &job.matrices {
        for (step, mapping) in steps.steps.iter().zip(&steps.step_mappings) {
            if let Some(run) = &step.run {
                let commands = split_commands(run);
                let single_literal_run = commands.len() == 1 && !run.contains("${{");

                for command in commands {
                    let args = evaluate_args(Eval::new(&step.tree), &command);
                    let identity = identify_command(&command, &args, features);

                    if let RunIdentity::Cargo(mut cargo) = identity {
                        cargo.job_id.clone_from(&job.id);
                        cargo.steps_id = job.steps_id;
                        cargo.step_id = Some(mapping.id);
                        cargo.run_id = mapping.run;
                        cargo.single_literal_run = single_literal_run;

                        if cargo.is_lib_build() {
                            if layout.lib_job_steps.is_none()
                                && let Some(steps_id) = job.steps_id
                            {
                                let verb = if cargo.kind == CargoKind::Build {
                                    "build"
                                } else {
                                    "check"
                                };
                                layout.lib_job_steps = Some((steps_id, cargo.workspace, verb));
                            }

                            if layout.feature_matrix_seq.is_none()
                                && let Some(var) = extract_matrix_feature_var(&command)
                                && let Some(&seq_id) = job.matrix_sequences.get(var)
                            {
                                layout.feature_matrix_seq = Some(seq_id);
                            }
                        }

                        if opts.feature_exists && !cargo.missing_features.is_empty() {
                            let fixed = opts.feature_exists_fix
                                && try_fix_missing_features(ci, job, matrix, &cargo, edited_ids);

                            if !fixed {
                                for feature in &cargo.missing_features {
                                    if !reported.insert(feature.clone()) {
                                        continue;
                                    }

                                    cx.warning(Warning::MissingFeature {
                                        path: w.path.clone(),
                                        feature: feature.clone(),
                                    });
                                }
                            }
                        }

                        cargos.push(cargo);
                    }
                }
            }
        }
    }
}

fn try_fix_missing_features(
    ci: &mut Ci<'_>,
    job: &Job,
    matrix: &crate::workflows::Matrix,
    cargo: &Cargo,
    edited_ids: &mut HashSet<yaml::Id>,
) -> bool {
    let missing_set: HashSet<&str> = cargo.missing_features.iter().map(String::as_str).collect();

    if cargo.single_literal_run {
        if let Some(run_id) = cargo.run_id
            && let Some(rewritten) = remove_missing_features_from_cmd(&cargo.raw, &missing_set)
        {
            if edited_ids.insert(run_id) {
                ci.edits.set(
                    run_id,
                    format_args!("remove unknown feature(s) from `{}`", cargo.raw),
                    rewritten,
                );
            }
            return true;
        }
        return false;
    }

    // Matrix-driven feature or args entry.
    for (key, &seq_id) in &job.matrix_sequences {
        let Some((val, item_id)) = matrix.get_with_id(key) else {
            continue;
        };

        let val = val.to_exposed();
        let val = val.as_ref();

        if missing_set.contains(val) {
            if edited_ids.insert(item_id) {
                ci.edits.remove_item(
                    seq_id,
                    item_id,
                    format_args!("remove unknown feature `{val}` from matrix.{key}"),
                );
            }
            return true;
        }

        if let Some(rewritten) = remove_missing_features_from_cmd(val, &missing_set) {
            let duplicate = job.matrices.iter().any(|(other, _)| {
                other.get_with_id(key).is_some_and(|(other_val, other_id)| {
                    other_id != item_id && other_val.to_exposed().as_ref() == rewritten
                })
            });

            if edited_ids.insert(item_id) {
                if duplicate {
                    ci.edits.remove_item(
                        seq_id,
                        item_id,
                        format_args!(
                            "remove matrix.{key} entry `{val}` (duplicates `{rewritten}` after removing unknown feature)"
                        ),
                    );
                } else {
                    ci.edits.set(
                        item_id,
                        format_args!("remove unknown feature(s) from matrix.{key} entry `{val}`"),
                        rewritten,
                    );
                }
            }
            return true;
        }
    }

    false
}

#[derive(Debug, Default, PartialEq, Eq)]
struct FeatureComboReport {
    no_features: bool,
    missing_empty: bool,
    missing_all: bool,
    uncovered: Vec<String>,
    command: &'static str,
    non_lib_feature_combos: Vec<(String, bool)>,
    non_lib_missing_all_features: Vec<(String, bool)>,
}

/// Inspect all cargo commands across all jobs of a workflow for feature
/// combination coverage on `--lib` builds, and check that tests and other
/// non-`--lib` target builds use `--all-features` rather than feature
/// combinations.
fn check_feature_combos(
    features: &HashSet<String>,
    cargos: &[Cargo],
    opts: &FeatureCheckOptions,
) -> FeatureComboReport {
    let lib_builds: Vec<&Cargo> = cargos.iter().filter(|c| c.is_lib_build()).collect();
    let featured_non_lib: Vec<&Cargo> = cargos
        .iter()
        .filter(|c| c.is_build_or_check() && !c.lib && c.has_feature_flags())
        .collect();

    let mut report = FeatureComboReport::default();

    if features.is_empty() {
        if opts.feature_exists && (!lib_builds.is_empty() || !featured_non_lib.is_empty()) {
            report.no_features = lib_builds
                .iter()
                .chain(featured_non_lib.iter())
                .any(|c| c.has_feature_flags());
        }
        return report;
    }

    // Warn when tests or other non-`--lib` target builds use feature
    // combinations or omit `--all-features`.
    let mut seen_combo = HashSet::new();
    let mut seen_missing_all = HashSet::new();

    for cargo in cargos {
        if !cargo.is_non_lib_target() {
            continue;
        }

        if cargo.has_feature_combo_flags() {
            if opts.non_lib_feature_combos {
                let key = (cargo.raw.clone(), cargo.is_test());
                if seen_combo.insert(key.clone()) {
                    report.non_lib_feature_combos.push(key);
                }
            }
        } else if matches!(cargo.features, CargoFeatures::Default)
            && !(cargo.kind == CargoKind::Build && cargo.release)
            && opts.non_lib_all_features
        {
            let key = (cargo.raw.clone(), cargo.is_test());
            if seen_missing_all.insert(key.clone()) {
                report.non_lib_missing_all_features.push(key);
            }
        }
    }

    if !opts.feature_combos {
        return report;
    }

    let has_ci_cargo = match opts.feature_combos_level {
        FeatureLevel::Standard => !lib_builds.is_empty() || !featured_non_lib.is_empty(),
        FeatureLevel::Pedantic => {
            !lib_builds.is_empty()
                || !featured_non_lib.is_empty()
                || cargos
                    .iter()
                    .any(|c| c.is_non_lib_target() && !(c.kind == CargoKind::Build && c.release))
        }
    };

    if !has_ci_cargo {
        return report;
    }

    let style_source = if !lib_builds.is_empty() {
        &lib_builds
    } else {
        &featured_non_lib
    };

    report.command = if style_source.iter().any(|c| c.kind == CargoKind::Build)
        && !style_source.iter().any(|c| c.kind == CargoKind::Check)
    {
        "build"
    } else {
        "check"
    };

    let empty_features = lib_builds.iter().any(|c| {
        matches!(c.features, CargoFeatures::NoDefaultFeatures) && c.features_list.is_empty()
    });
    let all_features = lib_builds
        .iter()
        .any(|c| matches!(c.features, CargoFeatures::AllFeatures));

    report.missing_empty = !empty_features;
    report.missing_all = !all_features;

    if features.len() > 1 {
        let covered: HashSet<&str> = lib_builds
            .iter()
            .flat_map(|c| c.features_list.iter().map(String::as_str))
            .collect();

        let mut uncovered: Vec<String> = features
            .iter()
            .filter(|f| !covered.contains(f.as_str()))
            .cloned()
            .collect();
        uncovered.sort();
        report.uncovered = uncovered;
    }

    report
}

/// Emit warnings and stage workflow edits for feature combination coverage
/// across all jobs of a workflow.
#[allow(clippy::too_many_arguments)]
fn verify_feature_combos(
    cx: &Ctxt<'_>,
    ci: &mut Ci<'_>,
    w: &WorkflowManifest<'_, '_>,
    features: &HashSet<String>,
    cargos: &[Cargo],
    opts: &FeatureCheckOptions,
    layout: &WorkflowLayout,
    edited_ids: &mut HashSet<yaml::Id>,
) {
    let report = check_feature_combos(features, cargos, opts);

    if report.no_features {
        cx.warning(Warning::NoFeatures {
            path: w.path.clone(),
        });
    }

    let lib_job_steps = layout.lib_job_steps.or_else(|| {
        if !opts.non_lib_feature_combos_fix {
            return None;
        }

        cargos
            .iter()
            .find(|c| {
                c.is_build_or_check()
                    && !c.lib
                    && c.has_feature_combo_flags()
                    && c.single_literal_run
            })
            .and_then(|c| {
                let verb = if c.kind == CargoKind::Build {
                    "build"
                } else {
                    "check"
                };
                Some((c.steps_id?, c.workspace, verb))
            })
    });

    if report.missing_empty {
        if let Some((steps_id, uses_workspace, verb)) = lib_job_steps {
            let ws = if uses_workspace { "--workspace " } else { "" };
            let cmd = format!("cargo {verb} {ws}--lib --no-default-features");
            let reason = format!("add `{cmd}`");
            ci.edits.push(
                steps_id,
                reason,
                edits::Value::Mapping(vec![("run".into(), edits::Value::String(cmd))]),
            );
        } else {
            cx.warning(Warning::MissingEmptyFeatures {
                path: w.path.clone(),
                command: report.command,
            });
        }
    }

    if report.missing_all {
        if let Some((steps_id, uses_workspace, verb)) = lib_job_steps {
            let ws = if uses_workspace { "--workspace " } else { "" };
            let cmd = format!("cargo {verb} {ws}--lib --all-features");
            let reason = format!("add `{cmd}`");
            ci.edits.push(
                steps_id,
                reason,
                edits::Value::Mapping(vec![("run".into(), edits::Value::String(cmd))]),
            );
        } else {
            cx.warning(Warning::MissingAllFeatures {
                path: w.path.clone(),
                command: report.command,
            });
        }
    }

    if !report.uncovered.is_empty() {
        if let Some(seq_id) = layout.feature_matrix_seq {
            for feat in &report.uncovered {
                ci.edits.push(
                    seq_id,
                    format_args!("add uncovered feature `{feat}` to matrix"),
                    feat.as_str(),
                );
            }
        } else if report.uncovered.len() <= 2
            && let Some((steps_id, uses_workspace, verb)) = lib_job_steps
        {
            let ws = if uses_workspace { "--workspace " } else { "" };
            for feat in &report.uncovered {
                let cmd = format!("cargo {verb} {ws}--lib --no-default-features --features {feat}");
                let reason = format!("add `{cmd}`");
                ci.edits.push(
                    steps_id,
                    reason,
                    edits::Value::Mapping(vec![("run".into(), edits::Value::String(cmd))]),
                );
            }
        } else if opts.feature_matrix
            && !layout.has_feature_job
            && let Some(jobs_id) = layout.jobs_id
        {
            let checkout = layout
                .checkout_uses
                .as_deref()
                .unwrap_or("actions/checkout@v7");
            let uses_workspace =
                lib_job_steps.is_some_and(|(_, ws, _)| ws) || cargos.iter().any(|c| c.workspace);
            let ws = if uses_workspace { "--workspace " } else { "" };
            let run_cmd = format!(
                "cargo check {ws}--lib --no-default-features --features ${{{{ matrix.feature }}}}"
            );
            let job_val = edits::Value::Mapping(vec![
                (
                    "runs-on".into(),
                    edits::Value::String("ubuntu-latest".into()),
                ),
                (
                    "strategy".into(),
                    edits::Value::Mapping(vec![(
                        "matrix".into(),
                        edits::Value::Mapping(vec![(
                            "feature".into(),
                            edits::Value::Array(
                                report
                                    .uncovered
                                    .iter()
                                    .cloned()
                                    .map(edits::Value::String)
                                    .collect(),
                            ),
                        )]),
                    )]),
                ),
                (
                    "steps".into(),
                    edits::Value::Array(vec![
                        edits::Value::Mapping(vec![(
                            "uses".into(),
                            edits::Value::String(checkout.to_owned()),
                        )]),
                        edits::Value::Mapping(vec![(
                            "uses".into(),
                            edits::Value::String("dtolnay/rust-toolchain@stable".into()),
                        )]),
                        edits::Value::Mapping(vec![("run".into(), edits::Value::String(run_cmd))]),
                    ]),
                ),
            ]);
            ci.edits.insert(
                jobs_id,
                format_args!(
                    "add `feature` matrix job covering {}",
                    report.uncovered.join(", ")
                ),
                "feature".into(),
                job_val,
            );
        } else {
            cx.warning(Warning::UncoveredFeatures {
                path: w.path.clone(),
                features: report.uncovered,
                command: report.command,
            });
        }
    }

    let mut fixed_combos = HashSet::new();

    if !features.is_empty() && opts.non_lib_feature_combos && opts.non_lib_feature_combos_fix {
        for cargo in cargos {
            if !cargo.is_non_lib_target()
                || !cargo.has_feature_combo_flags()
                || !cargo.single_literal_run
            {
                continue;
            }

            match cargo.kind {
                CargoKind::Build | CargoKind::Check => {
                    if let Some(run_id) = cargo.run_id {
                        if edited_ids.insert(run_id) {
                            let rewritten = insert_cargo_flag(&cargo.raw, "--lib");
                            ci.edits.set(
                                run_id,
                                format_args!("add `--lib` to `{}`", cargo.raw),
                                rewritten,
                            );
                        }
                        fixed_combos.insert(cargo.raw.clone());
                    }
                }
                CargoKind::Test => {
                    let job_has_all_features_test = cargos.iter().any(|other| {
                        other.job_id == cargo.job_id
                            && other.kind == CargoKind::Test
                            && matches!(other.features, CargoFeatures::AllFeatures)
                    });

                    if job_has_all_features_test {
                        if let (Some(steps_id), Some(step_id)) = (cargo.steps_id, cargo.step_id) {
                            if edited_ids.insert(step_id) {
                                ci.edits.remove_item(
                                    steps_id,
                                    step_id,
                                    format_args!(
                                        "remove redundant test feature-combo step `{}`",
                                        cargo.raw
                                    ),
                                );
                            }
                            fixed_combos.insert(cargo.raw.clone());
                        }
                    } else if let Some(run_id) = cargo.run_id {
                        if edited_ids.insert(run_id) {
                            let rewritten = replace_feature_flags_with_all(&cargo.raw);
                            ci.edits.set(
                                run_id,
                                format_args!("use `--all-features` in `{}`", cargo.raw),
                                rewritten,
                            );
                        }
                        fixed_combos.insert(cargo.raw.clone());
                    }
                }
                CargoKind::Clippy => {
                    if let Some(run_id) = cargo.run_id {
                        if edited_ids.insert(run_id) {
                            let rewritten = replace_feature_flags_with_all(&cargo.raw);
                            ci.edits.set(
                                run_id,
                                format_args!("use `--all-features` in `{}`", cargo.raw),
                                rewritten,
                            );
                        }
                        fixed_combos.insert(cargo.raw.clone());
                    }
                }
                CargoKind::None => {}
            }
        }
    }

    for (command, is_test) in report.non_lib_feature_combos {
        if fixed_combos.contains(&command) {
            continue;
        }

        cx.warning(Warning::NonLibFeatureCombo {
            path: w.path.clone(),
            command,
            is_test,
        });
    }

    let mut fixed_missing_all = HashSet::new();

    if !features.is_empty() && opts.non_lib_all_features {
        for cargo in cargos {
            if !cargo.is_non_lib_target()
                || cargo.has_feature_combo_flags()
                || !matches!(cargo.features, CargoFeatures::Default)
                || (cargo.kind == CargoKind::Build && cargo.release)
                || !cargo.single_literal_run
            {
                continue;
            }

            if let Some(run_id) = cargo.run_id {
                if edited_ids.insert(run_id) {
                    let rewritten = insert_cargo_flag(&cargo.raw, "--all-features");
                    ci.edits.set(
                        run_id,
                        format_args!("add `--all-features` to `{}`", cargo.raw),
                        rewritten,
                    );
                }
                fixed_missing_all.insert(cargo.raw.clone());
            }
        }
    }

    for (command, is_test) in report.non_lib_missing_all_features {
        if fixed_missing_all.contains(&command) {
            continue;
        }

        cx.warning(Warning::NonLibMissingAllFeatures {
            path: w.path.clone(),
            command,
            is_test,
        });
    }
}

fn insert_cargo_flag(cmd: &str, flag: &str) -> String {
    if let Some((before, after)) = cmd.split_once(" -- ") {
        format!("{before} {flag} -- {after}")
    } else if let Some(before) = cmd.strip_suffix(" --") {
        format!("{before} {flag} --")
    } else {
        format!("{cmd} {flag}")
    }
}

fn replace_feature_flags_with_all(cmd: &str) -> String {
    let mut out = Vec::new();
    let mut it = split_args(cmd).into_iter();
    let mut after_sep = false;

    while let Some(arg) = it.next() {
        if after_sep {
            out.push(arg);
            continue;
        }

        if arg == "--" {
            after_sep = true;
            out.push(arg);
            continue;
        }

        match arg {
            "--no-default-features" | "--all-features" => {}
            "--features" | "-F" => {
                it.next();
            }
            arg if arg.starts_with("--features=") || arg.starts_with("-F=") => {}
            _ => out.push(arg),
        }
    }

    insert_cargo_flag(&out.join(" "), "--all-features")
}

fn remove_missing_features_from_cmd(cmd: &str, missing: &HashSet<&str>) -> Option<String> {
    let mut out: Vec<String> = Vec::new();
    let mut it = split_args(cmd).into_iter();
    let mut after_sep = false;
    let mut changed = false;

    let filter_list = |raw: &str, changed: &mut bool| -> String {
        let kept: Vec<&str> = raw
            .split(',')
            .filter(|part| {
                let trimmed = part.trim();
                if missing.contains(trimmed) {
                    *changed = true;
                    false
                } else {
                    !trimmed.is_empty()
                }
            })
            .collect();
        kept.join(",")
    };

    while let Some(arg) = it.next() {
        if after_sep {
            out.push(arg.to_owned());
            continue;
        }

        if arg == "--" {
            after_sep = true;
            out.push(arg.to_owned());
            continue;
        }

        match arg {
            "--features" | "-F" => {
                if let Some(val) = it.next() {
                    let filtered = filter_list(val, &mut changed);
                    if !filtered.is_empty() {
                        out.push(arg.to_owned());
                        out.push(filtered);
                    }
                }
            }
            arg if let Some(val) = arg.strip_prefix("--features=") => {
                let filtered = filter_list(val, &mut changed);
                if !filtered.is_empty() {
                    out.push(format!("--features={filtered}"));
                }
            }
            arg if let Some(val) = arg.strip_prefix("-F=") => {
                let filtered = filter_list(val, &mut changed);
                if !filtered.is_empty() {
                    out.push(format!("-F={filtered}"));
                }
            }
            _ => out.push(arg.to_owned()),
        }
    }

    changed.then(|| out.join(" "))
}

fn extract_matrix_feature_var(cmd: &str) -> Option<&str> {
    let mut it = split_args(cmd).into_iter();

    while let Some(arg) = it.next() {
        if arg == "--" {
            break;
        }

        let val = match arg {
            "--features" | "-F" => it.next(),
            arg => arg
                .strip_prefix("--features=")
                .or_else(|| arg.strip_prefix("-F=")),
        };

        if let Some(val) = val {
            let trimmed = val.trim_matches(|c| matches!(c, '\'' | '"'));
            if let Some(inner) = trimmed
                .strip_prefix("${{")
                .and_then(|s| s.strip_suffix("}}"))
                && let Some(var) = inner.trim().strip_prefix("matrix.")
                && !var.is_empty()
                && !var.contains('.')
            {
                return Some(var);
            }
        }
    }

    None
}

/// Split a `run:` script into individual commands on newlines and `&&`,
/// joining backslash-newline continuations and keeping `${{ ... }}`
/// expressions intact.
fn split_commands(run: &str) -> Vec<String> {
    let joined = run.replace("\\\r\n", " ").replace("\\\n", " ");
    let mut commands = Vec::new();
    let mut start = 0;
    let mut in_expr = false;
    let mut quote = None;
    let mut it = joined.char_indices().peekable();

    let push_command = |commands: &mut Vec<String>, slice: &str| {
        let trimmed = slice.trim();
        if !trimmed.is_empty() && !trimmed.starts_with('#') {
            commands.push(trimmed.to_owned());
        }
    };

    while let Some((i, c)) = it.next() {
        if in_expr {
            if c == '}' && joined.get(i..).is_some_and(|s| s.starts_with("}}")) {
                it.next();
                in_expr = false;
            }
            continue;
        }

        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
            continue;
        }

        if joined.get(i..).is_some_and(|s| s.starts_with("${{")) {
            it.next();
            it.next();
            in_expr = true;
            continue;
        }

        match c {
            '\'' | '"' => quote = Some(c),
            '\n' | ';' => {
                if let Some(slice) = joined.get(start..i) {
                    push_command(&mut commands, slice);
                }
                start = i + c.len_utf8();
            }
            '&' if joined.get(i..).is_some_and(|s| s.starts_with("&&")) => {
                if let Some(slice) = joined.get(start..i) {
                    push_command(&mut commands, slice);
                }
                it.next();
                start = i + 2;
            }
            _ => {}
        }
    }

    if let Some(slice) = joined.get(start..) {
        push_command(&mut commands, slice);
    }
    commands
}

/// Split a run command into whitespace-separated arguments, keeping GitHub
/// expressions like `${{ matrix.feature }}` within a single argument.
fn split_args(command: &str) -> Vec<&str> {
    let mut args = Vec::new();
    let mut start = None;
    let mut in_expr = false;
    let mut it = command.char_indices().peekable();

    while let Some((i, c)) = it.next() {
        if in_expr {
            if c == '}' && command[i..].starts_with("}}") {
                it.next();
                in_expr = false;
            }

            continue;
        }

        if c.is_whitespace() {
            if let Some(s) = start.take() {
                args.push(&command[s..i]);
            }

            continue;
        }

        if start.is_none() {
            start = Some(i);
        }

        if command[i..].starts_with("${{") {
            it.next();
            it.next();
            in_expr = true;
        }
    }

    if let Some(s) = start {
        args.push(&command[s..]);
    }

    args
}

/// Split a run command into arguments and evaluate any GitHub expressions in
/// them using the step's environment, like its matrix.
///
/// An argument with an expression which cannot be evaluated to a non-empty
/// value is `None`, since nothing can be said about its value.
fn evaluate_args(eval: &Eval, command: &str) -> Vec<Option<String>> {
    let mut out = Vec::new();

    for arg in split_args(command) {
        let (quoted, inner) = if let Some(inner) = arg
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .or_else(|| arg.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
        {
            (true, inner)
        } else {
            (false, arg)
        };

        if !inner.contains("${{") {
            out.push(Some(inner.to_owned()));
            continue;
        }

        let Some(value) = eval.eval(inner).ok() else {
            out.push(None);
            continue;
        };

        let value = value.to_exposed();

        if value.is_empty() || value.contains("${{") {
            out.push(None);
            continue;
        }

        if quoted {
            out.push(Some(value.into_owned()));
        } else {
            let mut parts = value.split_whitespace().peekable();
            if parts.peek().is_none() {
                out.push(None);
            } else {
                for part in parts {
                    out.push(Some(part.to_owned()));
                }
            }
        }
    }

    out
}

fn identify_command(raw: &str, args: &[Option<String>], features: &HashSet<String>) -> RunIdentity {
    let mut it = args.iter().map(Option::as_deref).peekable();

    if matches!(it.next(), Some(Some("cargo"))) {
        // Consume arguments.
        while it
            .peek()
            .filter(|p| p.is_some_and(|p| p.starts_with('+') || p.starts_with('-')))
            .is_some()
        {
            it.next();
        }

        let kind = match it.next() {
            Some(Some("build")) => CargoKind::Build,
            Some(Some("check")) => CargoKind::Check,
            Some(Some("test")) => CargoKind::Test,
            Some(Some("clippy")) => CargoKind::Clippy,
            _ => CargoKind::None,
        };

        let (lib, workspace, release, cargo_features, missing_features, features_list) =
            process_features(it, features);

        return RunIdentity::Cargo(Cargo {
            kind,
            lib,
            workspace,
            release,
            raw: raw.to_owned(),
            features: cargo_features,
            missing_features,
            features_list,
            job_id: String::new(),
            steps_id: None,
            step_id: None,
            run_id: None,
            single_literal_run: false,
        });
    }

    RunIdentity::None
}

fn process_features<'a>(
    mut it: impl Iterator<Item = Option<&'a str>>,
    features: &HashSet<String>,
) -> (bool, bool, bool, CargoFeatures, Vec<String>, Vec<String>) {
    let mut has_lib = false;
    let mut has_other_targets = false;
    let mut workspace = false;
    let mut release = false;
    let mut cargo_features = CargoFeatures::Default;
    let mut missing_features = Vec::new();
    let mut features_list = Vec::new();

    let mut parse_feature_list = |arg: &str| {
        for feature in arg
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|s| !s.is_empty())
        {
            // `default` always exists, but is not included in
            // the set of features of the manifest.
            if feature != "default" && !features.contains(feature) {
                missing_features.push(feature.into());
            }

            features_list.push(feature.into());
        }
    };

    while let Some(arg) = it.next() {
        // An argument which could not be evaluated.
        let Some(arg) = arg else {
            continue;
        };

        if arg == "--" {
            break;
        }

        match arg {
            "--lib" => {
                has_lib = true;
            }
            "--workspace" => {
                workspace = true;
            }
            "--release" | "-r" => {
                release = true;
            }
            "--all-targets" | "--bins" | "--examples" | "--tests" | "--benches" => {
                has_other_targets = true;
            }
            "--bin" | "--example" | "--test" | "--bench" => {
                has_other_targets = true;
                it.next();
            }
            arg if arg.starts_with("--bin=")
                || arg.starts_with("--example=")
                || arg.starts_with("--test=")
                || arg.starts_with("--bench=") =>
            {
                has_other_targets = true;
            }
            "--no-default-features" => {
                cargo_features = CargoFeatures::NoDefaultFeatures;
            }
            "--all-features" => {
                cargo_features = CargoFeatures::AllFeatures;
            }
            "--features" | "-F" => {
                if let Some(Some(arg)) = it.next() {
                    parse_feature_list(arg);
                }
            }
            arg if let Some(val) = arg
                .strip_prefix("--features=")
                .or_else(|| arg.strip_prefix("-F=")) =>
            {
                parse_feature_list(val);
            }
            _ => {}
        }
    }

    (
        has_lib && !has_other_targets,
        workspace,
        release,
        cargo_features,
        missing_features,
        features_list,
    )
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use crate::features::FeatureLevel;
    use crate::workflows::{Eval, Tree};

    use super::{
        Cargo, FeatureCheckOptions, FeatureComboReport, RunIdentity, check_feature_combos,
        evaluate_args, identify_command, split_args, split_commands,
    };

    fn parse_cargos(commands: &[&str], features: &HashSet<String>) -> Vec<Cargo> {
        let mut out = Vec::new();
        for run in commands {
            for cmd in split_commands(run) {
                let args = evaluate_args(Eval::empty(), &cmd);
                if let RunIdentity::Cargo(cargo) = identify_command(&cmd, &args, features) {
                    out.push(cargo);
                }
            }
        }
        out
    }

    fn features() -> HashSet<String> {
        ["std", "yaml", "serde"]
            .into_iter()
            .map(String::from)
            .collect()
    }

    fn missing(eval: &Eval, command: &str) -> Vec<String> {
        match identify_command(command, &evaluate_args(eval, command), &features()) {
            RunIdentity::Cargo(cargo) => cargo.missing_features,
            RunIdentity::None => panic!("not a cargo command: {command}"),
        }
    }

    #[test]
    fn split_args_keeps_expressions() {
        assert_eq!(
            split_args("cargo check  --features ${{ matrix.feature }} --lib"),
            [
                "cargo",
                "check",
                "--features",
                "${{ matrix.feature }}",
                "--lib"
            ]
        );
        assert_eq!(
            split_args("cargo test -F a,${{ matrix.x }}"),
            ["cargo", "test", "-F", "a,${{ matrix.x }}"]
        );
        assert_eq!(split_args("cargo ${{ a }}"), ["cargo", "${{ a }}"]);
        assert_eq!(split_args("  "), Vec::<&str>::new());
    }

    #[test]
    fn matrix_features_are_evaluated() {
        let command = "cargo check --workspace --lib --features ${{ matrix.feature }}";

        for feature in ["std", "yaml", "serde", "default"] {
            let mut tree = Tree::new();
            tree.insert(["matrix", "feature"], feature);
            assert!(missing(Eval::new(&tree), command).is_empty(), "{feature}");
        }

        let mut tree = Tree::new();
        tree.insert(["matrix", "feature"], "bogus");
        assert_eq!(missing(Eval::new(&tree), command), ["bogus"]);
    }

    #[test]
    fn unevaluated_expressions_are_not_features() {
        let eval = Eval::empty();

        assert!(missing(eval, "cargo check --features ${{ matrix.feature }}").is_empty());
        assert!(missing(eval, "cargo check --features ${{ github.event.x }} --lib").is_empty());
        assert_eq!(
            missing(
                eval,
                "cargo check --features std,${{ matrix.feature }},bogus"
            ),
            ["bogus"]
        );
        assert!(missing(eval, "cargo check --features ${{ broken").is_empty());
    }

    #[test]
    fn feature_combos_across_jobs_and_only_lib_builds() {
        let feats = features();

        // Across multiple jobs: empty, all, and each feature covered via `--lib`,
        // alongside non-lib `cargo test --all-features` and `cargo build --workspace --all-features`.
        let cargos = parse_cargos(
            &[
                "cargo build --workspace --all-features",
                "cargo test --workspace --all-targets --all-features",
                "cargo clippy --workspace --all-features --all-targets -- -D warnings",
                "cargo check --lib --no-default-features\ncargo check --lib --all-features",
                "cargo check --lib --no-default-features --features std && cargo check --lib --no-default-features --features yaml",
                "cargo check --lib --no-default-features --features=serde",
            ],
            &feats,
        );
        assert_eq!(
            check_feature_combos(&feats, &cargos, &FeatureCheckOptions::default()),
            FeatureComboReport {
                no_features: false,
                missing_empty: false,
                missing_all: false,
                uncovered: Vec::new(),
                command: "check",
                non_lib_feature_combos: Vec::new(),
                non_lib_missing_all_features: Vec::new(),
            }
        );

        // Non-`--lib` builds and `cargo test` do not count toward feature coverage,
        // and running them with feature combinations warns.
        let cargos = parse_cargos(
            &[
                "cargo build --no-default-features",
                "cargo build --all-features",
                "cargo test --lib --no-default-features",
                "cargo build --lib --all-targets --all-features",
            ],
            &feats,
        );
        assert_eq!(
            check_feature_combos(&feats, &cargos, &FeatureCheckOptions::default()),
            FeatureComboReport {
                no_features: false,
                missing_empty: true,
                missing_all: true,
                uncovered: vec!["serde".into(), "std".into(), "yaml".into()],
                command: "build",
                non_lib_feature_combos: vec![
                    ("cargo build --no-default-features".into(), false),
                    ("cargo test --lib --no-default-features".into(), true),
                ],
                non_lib_missing_all_features: Vec::new(),
            }
        );
    }

    #[test]
    fn warns_on_tests_and_non_lib_builds_without_all_features_or_with_combos() {
        let feats = features();

        // Tests and non-lib builds without `--all-features`, or with feature combinations.
        let cargos = parse_cargos(
            &[
                "cargo test --workspace --all-targets",
                "cargo test --no-default-features --features std",
                "cargo build --workspace",
                "cargo clippy --workspace --all-targets",
                "cargo build --all-targets --features yaml",
                "cargo build --release",
            ],
            &feats,
        );

        let report = check_feature_combos(&feats, &cargos, &FeatureCheckOptions::default());
        assert_eq!(
            report.non_lib_feature_combos,
            vec![
                (
                    "cargo test --no-default-features --features std".into(),
                    true
                ),
                ("cargo build --all-targets --features yaml".into(), false),
            ]
        );
        assert_eq!(
            report.non_lib_missing_all_features,
            vec![
                ("cargo test --workspace --all-targets".into(), true),
                ("cargo build --workspace".into(), false),
                ("cargo clippy --workspace --all-targets".into(), false),
            ]
        );

        // When the crate has no features, non-lib builds without `--all-features` do not warn.
        let no_feats = HashSet::new();
        let cargos = parse_cargos(
            &[
                "cargo test --workspace --all-targets",
                "cargo build --workspace",
            ],
            &no_feats,
        );
        assert_eq!(
            check_feature_combos(&no_feats, &cargos, &FeatureCheckOptions::default()),
            FeatureComboReport::default()
        );
    }

    #[test]
    fn feature_toggles_and_pedantic_level() {
        let feats = features();
        let test_only = parse_cargos(&["cargo test --workspace --all-features"], &feats);

        // Standard level does not require `--lib` builds when none are present.
        assert_eq!(
            check_feature_combos(&feats, &test_only, &FeatureCheckOptions::default()),
            FeatureComboReport::default()
        );

        // Pedantic level requires `--lib` feature combination builds even on test-only workflows.
        let pedantic = FeatureCheckOptions {
            feature_combos_level: FeatureLevel::Pedantic,
            ..FeatureCheckOptions::default()
        };
        assert_eq!(
            check_feature_combos(&feats, &test_only, &pedantic),
            FeatureComboReport {
                no_features: false,
                missing_empty: true,
                missing_all: true,
                uncovered: vec!["serde".into(), "std".into(), "yaml".into()],
                command: "check",
                non_lib_feature_combos: Vec::new(),
                non_lib_missing_all_features: Vec::new(),
            }
        );

        // Disabling individual features suppresses their warnings.
        let disabled = FeatureCheckOptions {
            feature_exists: false,
            feature_exists_fix: false,
            feature_combos: false,
            feature_combos_level: FeatureLevel::Pedantic,
            feature_matrix: false,
            non_lib_feature_combos: false,
            non_lib_feature_combos_fix: false,
            non_lib_all_features: false,
        };
        let mixed = parse_cargos(
            &[
                "cargo test --no-default-features",
                "cargo test --workspace",
                "cargo build --lib --no-default-features",
            ],
            &feats,
        );
        assert_eq!(
            check_feature_combos(&feats, &mixed, &disabled),
            FeatureComboReport::default()
        );
    }

    #[test]
    fn feature_combos_reports_uncovered_and_single_feature_case() {
        let feats = features();
        let cargos = parse_cargos(
            &[
                "cargo check --lib --no-default-features",
                "cargo check --lib --all-features",
                "cargo check --lib --no-default-features --features std",
            ],
            &feats,
        );
        assert_eq!(
            check_feature_combos(&feats, &cargos, &FeatureCheckOptions::default()),
            FeatureComboReport {
                no_features: false,
                missing_empty: false,
                missing_all: false,
                uncovered: vec!["serde".into(), "yaml".into()],
                command: "check",
                non_lib_feature_combos: Vec::new(),
                non_lib_missing_all_features: Vec::new(),
            }
        );

        // Single-feature crate only needs empty + all.
        let single: HashSet<String> = ["std".into()].into_iter().collect();
        let cargos = parse_cargos(
            &[
                "cargo build --lib --no-default-features",
                "cargo build --lib --all-features",
            ],
            &single,
        );
        assert_eq!(
            check_feature_combos(&single, &cargos, &FeatureCheckOptions::default()),
            FeatureComboReport {
                no_features: false,
                missing_empty: false,
                missing_all: false,
                uncovered: Vec::new(),
                command: "build",
                non_lib_feature_combos: Vec::new(),
                non_lib_missing_all_features: Vec::new(),
            }
        );

        // Release workflow without `--lib` or feature flags does not warn.
        let release = parse_cargos(&["cargo build --release"], &feats);
        assert_eq!(
            check_feature_combos(&feats, &release, &FeatureCheckOptions::default()),
            FeatureComboReport::default()
        );
    }

    #[test]
    fn matrix_args_expanding_to_multiple_flags() {
        let feats = features();
        let mut cargos = Vec::new();
        for flags in [
            "--no-default-features",
            "--all-features",
            "--no-default-features --features std",
            "--no-default-features --features yaml,serde",
        ] {
            let mut tree = Tree::new();
            tree.insert(["matrix", "args"], flags);
            let cmd = "cargo check --lib ${{ matrix.args }}";
            let args = evaluate_args(Eval::new(&tree), cmd);
            if let RunIdentity::Cargo(cargo) = identify_command(cmd, &args, &feats) {
                cargos.push(cargo);
            }
        }

        assert_eq!(
            check_feature_combos(&feats, &cargos, &FeatureCheckOptions::default()),
            FeatureComboReport {
                no_features: false,
                missing_empty: false,
                missing_all: false,
                uncovered: Vec::new(),
                command: "check",
                non_lib_feature_combos: Vec::new(),
                non_lib_missing_all_features: Vec::new(),
            }
        );
    }

    #[test]
    fn command_rewriting_helpers() {
        use super::{
            extract_matrix_feature_var, insert_cargo_flag, remove_missing_features_from_cmd,
            replace_feature_flags_with_all,
        };

        assert_eq!(
            insert_cargo_flag("cargo test --workspace --all-targets", "--all-features"),
            "cargo test --workspace --all-targets --all-features"
        );
        assert_eq!(
            insert_cargo_flag(
                "cargo clippy --all-targets -- -D warnings",
                "--all-features"
            ),
            "cargo clippy --all-targets --all-features -- -D warnings"
        );

        assert_eq!(
            replace_feature_flags_with_all("cargo test --workspace --no-default-features"),
            "cargo test --workspace --all-features"
        );
        assert_eq!(
            replace_feature_flags_with_all(
                "cargo clippy --no-default-features --features std,yaml -- -D warnings"
            ),
            "cargo clippy --all-features -- -D warnings"
        );

        let missing: HashSet<&str> = ["futures-core"].into_iter().collect();
        assert_eq!(
            remove_missing_features_from_cmd(
                "--no-default-features --features alloc,std,futures-core",
                &missing
            ),
            Some("--no-default-features --features alloc,std".into())
        );
        assert_eq!(
            remove_missing_features_from_cmd("cargo build --lib --features futures-core", &missing),
            Some("cargo build --lib".into())
        );
        assert_eq!(
            remove_missing_features_from_cmd("cargo build --lib --features std", &missing),
            None
        );

        assert_eq!(
            extract_matrix_feature_var("cargo check --lib --features ${{ matrix.feature }}"),
            Some("feature")
        );
        assert_eq!(
            extract_matrix_feature_var("cargo check --lib --features=std"),
            None
        );
    }
}
