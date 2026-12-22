use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::mem::take;
use std::ops::Range;
use std::str::CharIndices;

use crate::error::{Context, Error, Message, Result};
use nondestructive::yaml::{self, Id};
use relative_path::RelativePathBuf;

use crate::actions::latest::LatestVersions;
use crate::actions::{self, Actions};
use crate::cargo::{Manifest, RustVersion};
use crate::changes::{Change, Warning, WorkflowError};
use crate::config::{WorkflowConfig, WorkflowFeature};
use crate::ctxt::Ctxt;
use crate::edits;
use crate::keys::Keys;
use crate::lints::{self, LintLevel};
use crate::model::Repo;
use crate::workflows::{
    Eval, Job, JobKind, Step, StepMapping, Tree, WorkflowManifest, WorkflowManifests, value_to_text,
};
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
    Doc,
    Rustc,
    Rustdoc,
    None,
}

struct Cargo {
    kind: CargoKind,
    lib: bool,
    workspace: bool,
    release: bool,
    msrv: bool,
    in_matrix: bool,
    manual_deny_warnings: bool,
    raw: String,
    features: CargoFeatures,
    missing_features: Vec<String>,
    features_list: Vec<String>,
    job_id: String,
    steps_id: Option<yaml::Id>,
    step_id: Option<yaml::Id>,
    run_id: Option<yaml::Id>,
    single_command_run: bool,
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
            CargoKind::Doc | CargoKind::Rustc | CargoKind::Rustdoc | CargoKind::None => false,
        }
    }

    fn is_test(&self) -> bool {
        self.kind == CargoKind::Test
    }

    fn is_ci_rust_build(&self) -> bool {
        match self.kind {
            CargoKind::Build => !self.release,
            CargoKind::Check
            | CargoKind::Test
            | CargoKind::Clippy
            | CargoKind::Doc
            | CargoKind::Rustc
            | CargoKind::Rustdoc => true,
            CargoKind::None => false,
        }
    }

    fn accepts_compiler_flags_after_sep(&self) -> bool {
        matches!(
            self.kind,
            CargoKind::Clippy | CargoKind::Rustc | CargoKind::Rustdoc
        )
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

    if cx.config.is_enabled(repo, lints::CI_ACTION_VERSIONS) {
        for latest in cx.config.action_latest(repo) {
            actions.latest(&latest.name, &latest.version);
        }

        if let Some(latest) = latest {
            actions.cached(latest);
        }

        for excluded in cx
            .config
            .lint_string_list(repo, lints::CI_ACTION_VERSIONS, "exclude")
        {
            actions.exclude(&excluded);
        }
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

    for id in workflows.ids() {
        let config = configs.remove(id).unwrap_or_default();

        if config.disable {
            continue;
        }

        if let Some(path) = workflows.left_out(id) {
            cx.warning(Warning::WorkflowLeftOut {
                path,
                used: workflows.path(id),
            });
        }

        match workflows.open(id) {
            Ok(Some(workflow)) => validate_workflow(cx, &mut ci, &workflow, &config)?,
            Ok(None) => {}
            Err(error) => not_understood(cx, workflows.path(id), &error),
        }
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

/// Report a workflow which kick can't make sense of, which leaves the rest of
/// the repo to be checked.
fn not_understood(cx: &Ctxt<'_>, path: RelativePathBuf, error: &Error) {
    cx.warning(Warning::WorkflowNotUnderstood {
        path,
        error: error.display_chain().to_string(),
    });
}

/// Validate the current model.
fn validate_workflow(
    cx: &Ctxt<'_>,

    ci: &mut Ci<'_>,
    w: &WorkflowManifest<'_, '_>,
    config: &WorkflowConfig,
) -> Result<()> {
    if let Some(expected) = &config.name {
        validate_name(cx, ci, w, expected);
    }

    if let Err(error) = validate_jobs(cx, ci, w, config) {
        not_understood(cx, w.path.clone(), &error);
    }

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

/// Validate that the workflow has the expected name, which is set if it has
/// none.
fn validate_name(cx: &Ctxt<'_>, ci: &mut Ci<'_>, w: &WorkflowManifest<'_, '_>, expected: &str) {
    let Some(table) = w.doc.as_ref().as_mapping() else {
        return;
    };

    let mut edits = ci.edits.for_lint(lints::CI);
    let reason = format!("name: expected `{expected}`");

    let Some(value) = table.get("name") else {
        let first = table.iter().next();
        let first = first.map(|(key, _)| key.to_string()).unwrap_or_default();
        edits.insert_before(table.id(), first, reason, "name".into(), expected.into());
        return;
    };

    match value_to_text(value) {
        Ok(Some(name)) if name == expected => {}
        Ok(Some(name)) => {
            cx.warning(Warning::WrongWorkflowName {
                path: w.path.clone(),
                actual: name,
                expected: expected.to_owned(),
            });
        }
        Ok(None) | Err(..) => edits.set(value.id(), reason, expected),
    }
}

/// Validate that jobs are modern.
fn validate_jobs(
    cx: &Ctxt<'_>,

    ci: &mut Ci<'_>,
    w: &WorkflowManifest<'_, '_>,
    config: &WorkflowConfig,
) -> Result<()> {
    let table = w.doc.as_ref().as_mapping();
    let table = table.context(Message::WorkflowRootNotMapping)?;

    if let Some(value) = table.get("on") {
        validate_on(cx, ci, w, config, value);
    }

    let jobs = w.jobs(&Tree::new(), &HashSet::new(), &[])?;

    // Missing features reported for this workflow, so that each is reported
    // at most once even if it appears in multiple jobs or matrix entries.
    let mut missing_features = HashSet::new();
    let mut edited_ids = HashSet::new();
    let mut rewritten_runs = HashMap::new();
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

    let rust_version = ci
        .package
        .as_package()
        .and_then(|p| p.rust_version(ci.crates));

    for job in jobs {
        JobChecks {
            doc: &w.doc,
            actions: &ci.actions,
            rust_version,
            edits: &mut ci.edits,
            errors: &mut ci.errors,
        }
        .check(&job)?;

        if job.id == "feature" || job.id == "features" {
            layout.has_feature_job = true;
        }

        if layout.checkout_uses.is_none() {
            layout.checkout_uses = job
                .steps()
                .iter()
                .flat_map(|(_, steps)| steps.steps.iter())
                .filter_map(|step| step.uses.as_deref())
                .map(|uses| uses.to_exposed().into_owned())
                .find(|uses| uses.starts_with("actions/checkout@"));
        }

        collect_job_cargos(
            cx,
            ci,
            w,
            &job,
            features.as_ref(),
            &feature_opts,
            &mut missing_features,
            &mut edited_ids,
            &mut rewritten_runs,
            &mut layout,
            &mut cargos,
        );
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
            &mut rewritten_runs,
        );
    }

    verify_deny_warnings(
        cx,
        ci,
        w,
        table,
        &cargos,
        &feature_opts,
        &mut rewritten_runs,
    );

    Ok(())
}

/// Checks of the actions and rust versions used by the jobs of a workflow.
struct JobChecks<'a> {
    doc: &'a yaml::Document,
    actions: &'a Actions<'a>,
    rust_version: Option<RustVersion>,
    edits: &'a mut edits::Edits,
    errors: &'a mut Vec<WorkflowError>,
}

impl JobChecks<'_> {
    fn check(&mut self, job: &Job) -> Result<()> {
        self.check_strategy_rust_version(job);

        if let JobKind::Reusable { uses, uses_id, .. } = &job.kind
            && let Some((base, _)) = uses.split_once('@')
        {
            self.check_uses(*uses_id, uses, base);
        }

        self.check_actions(job)
    }

    /// Test if the value at `id` contains an expression, so that what it
    /// evaluates to is defined somewhere else.
    fn is_expression(&self, id: Id) -> bool {
        let value = self.doc.value(id);
        value.as_str().is_some_and(|value| value.contains("${{"))
    }

    fn check_actions(&mut self, job: &Job) -> Result<()> {
        let policy = if job.id == "clippy" {
            RustVersionPolicy::Named("stable")
        } else {
            RustVersionPolicy::MinimumSupported
        };

        // Steps are repeated for every matrix entry.
        let mut seen_uses = HashSet::new();
        let mut seen_conditions = HashSet::new();

        for (_, steps) in job.steps() {
            for (step, mapping) in steps.steps.iter().zip(&steps.step_mappings) {
                if let (Some(value), Some(uses)) = (&step.uses, mapping.uses) {
                    let name = value.to_exposed();

                    if let Some((base, version)) = name.split_once('@')
                        && seen_uses.insert((uses, base.to_owned()))
                    {
                        self.check_action(step, mapping, uses, &name, base)?;
                        self.check_uses_rust_version(uses, base, version, policy);
                    }
                }

                if let (Some(value), Some(if_id)) = (&step.condition, mapping.condition)
                    && seen_conditions.insert(if_id)
                {
                    self.check_if_rust_version(if_id, value);
                }
            }
        }

        Ok(())
    }

    fn check_action(
        &mut self,
        step: &Step,
        mapping: &StepMapping,
        at: Id,
        name: &str,
        base: &str,
    ) -> Result<()> {
        self.check_uses(at, name, base);

        if let Some(check) = self.actions.get_check(base) {
            let uses = (!self.is_expression(at)).then_some(at);
            check.check(name, step, mapping, uses, self.edits, self.errors)?;
        }

        Ok(())
    }

    /// Check the version of an action or a reusable workflow, and that it isn't
    /// denied.
    fn check_uses(&mut self, at: Id, name: &str, base: &str) {
        if !self.is_expression(at)
            && let Some((reason, uses)) = self.actions.outdated(name)
        {
            self.edits
                .for_lint(lints::CI_ACTION_VERSIONS)
                .set(at, reason, uses);
        }

        if self.actions.is_denied(base) {
            let reason = match self.actions.get_deny_reason(base) {
                Some(reason) => reason.to_string(),
                None => String::from("Action is denied"),
            };

            self.errors.push(WorkflowError::Error {
                name: name.to_owned(),
                reason,
            });
        }
    }

    fn check_uses_rust_version(
        &mut self,
        at: Id,
        name: &str,
        version: &str,
        policy: RustVersionPolicy<'_>,
    ) {
        let Some((author, "rust-toolchain")) = name.split_once('/') else {
            return;
        };

        if self.is_expression(at) {
            return;
        }

        match policy {
            RustVersionPolicy::Named(name) => {
                if version != name {
                    self.edits.for_lint(lints::CI).set(
                        at,
                        "Expected stable rust toolchain",
                        format_args!("{author}/rust-toolchain@{name}"),
                    );
                }
            }
            RustVersionPolicy::MinimumSupported => {
                let Some((version, rust_version)) = self.outdated_rust_version(version) else {
                    return;
                };

                self.edits.for_lint(lints::CI).set(
                    at,
                    format_args!(
                        "Outdated rust version in rust-toolchain action: got `{version}` but expected `{rust_version}`"
                    ),
                    format_args!("{author}/rust-toolchain@{rust_version}"),
                );
            }
        }
    }

    fn check_if_rust_version(&mut self, at: Id, value: &str) {
        let Some((head, value)) = value.split_once("==") else {
            return;
        };

        if head.trim() != "matrix.rust" {
            return;
        }

        let value = value.trim().trim_matches(|c| matches!(c, '\'' | '"'));

        let Some((version, rust_version)) = self.outdated_rust_version(value) else {
            return;
        };

        self.edits.for_lint(lints::CI).set(
            at,
            format_args!(
                "Outdated matrix.rust condition: got `{version}` but expected `{rust_version}`"
            ),
            format_args!("matrix.rust == '{rust_version}'"),
        );
    }

    /// Check that the correct rust-version is used in a job.
    ///
    /// Entries which would be the same as another one once updated are removed.
    fn check_strategy_rust_version(&mut self, job: &Job) {
        let mut outdated = Vec::new();
        let mut seen = HashSet::new();

        for matrix in job.matrices().chain(&job.matrix_entries) {
            let Some((value, id)) = matrix.get_with_id("rust") else {
                continue;
            };

            if !seen.insert(id) || self.is_expression(id) {
                continue;
            }

            if let Some((version, rust_version)) = self.outdated_rust_version(&value.to_exposed()) {
                outdated.push((id, version, rust_version));
            }
        }

        let mut duplicates = HashMap::new();

        if let Some(rust_version) = self.rust_version {
            let mut ids = outdated.iter().map(|&(id, ..)| id).collect::<HashSet<_>>();

            for id in unmatched_excludes(self.doc, job, &ids, rust_version) {
                ids.remove(&id);
            }

            outdated.retain(|(id, ..)| ids.contains(id));
            duplicates = duplicate_entries(self.doc, job, &ids, rust_version);
        }

        let mut edits = self.edits.for_lint(lints::CI);

        for (id, version, rust_version) in outdated {
            let reason = format!(
                "build.{job}.strategy.matrix.rust: Found rust version `{version}` but expected `{rust_version}`",
                job = job.id,
            );

            if let Some(&(sequence, item)) = duplicates.get(&id) {
                edits.remove_item(
                    sequence,
                    item,
                    format_args!("{reason}, which is already in the matrix"),
                );
            } else {
                edits.set(id, reason, rust_version.to_string());
            }
        }
    }

    /// Parse `version` if it is older than the rust version of the package,
    /// which is returned with it.
    fn outdated_rust_version(&self, version: &str) -> Option<(RustVersion, RustVersion)> {
        let version = RustVersion::parse(version)?;
        let rust_version = self.rust_version?;
        (rust_version > version).then_some((version, rust_version))
    }
}

/// Find the outdated versions in `exclude` which have to stay as they are.
///
/// Once the versions in `outdated` are replaced with `rust_version`, all of them
/// are the same version in the matrix. An entry can only exclude that if the same
/// was excluded for each of them, and otherwise no longer has any effect.
fn unmatched_excludes(
    doc: &yaml::Document,
    job: &Job,
    outdated: &HashSet<Id>,
    rust_version: RustVersion,
) -> Vec<Id> {
    let rust_version = rust_version.to_string();

    let sequence = |key: &str| {
        let id = job.matrix_sequences.get(key);
        let sequence = id.and_then(|&id| doc.value(id).as_sequence());
        sequence.into_iter().flatten()
    };

    let text = |value: yaml::Value<'_>| match value_to_text(value) {
        Ok(text) => text.unwrap_or_default(),
        Err(..) => value.to_string(),
    };

    let replaced = sequence("rust")
        .map(|item| (item.id(), text(item)))
        .filter(|(id, version)| outdated.contains(id) || *version == rust_version)
        .map(|(_, version)| version)
        .collect::<HashSet<_>>();

    let mut entries = Vec::new();

    for mapping in sequence("exclude").filter_map(|item| item.as_mapping()) {
        let Some(version) = mapping.get("rust") else {
            continue;
        };

        let others = mapping
            .iter()
            .filter(|(key, _)| *key != "rust")
            .map(|(key, value)| (key.to_vec(), text(value)))
            .collect::<BTreeMap<_, _>>();

        entries.push((version.id(), text(version), others));
    }

    let is_excluded = |version: &String, others: &BTreeMap<_, _>| {
        let mut entries = entries.iter();
        entries.any(|(_, v, o)| v == version && o == others)
    };

    entries
        .iter()
        .filter(|(id, ..)| outdated.contains(id))
        .filter(|(_, version, others)| {
            !replaced.contains(version) || !replaced.iter().all(|v| is_excluded(v, others))
        })
        .map(|(id, ..)| *id)
        .collect()
}

/// Find matrix entries which duplicate another entry once the versions in
/// `outdated` are replaced with `rust_version`.
///
/// Returns the sequence and the item to remove from it by outdated version.
fn duplicate_entries(
    doc: &yaml::Document,
    job: &Job,
    outdated: &HashSet<Id>,
    rust_version: RustVersion,
) -> HashMap<Id, (Id, Id)> {
    let mut duplicates = HashMap::new();
    let rust_version = rust_version.to_string();

    let sequence = |key: &str| {
        let id = *job.matrix_sequences.get(key)?;
        doc.value(id).as_sequence()
    };

    // Values are compared as GitHub reads them, so that an unquoted `1.90`,
    // which is the number `1.9`, isn't taken for the version `1.90`.
    if let Some(sequence) = sequence("rust") {
        let mut found = sequence
            .iter()
            .filter_map(|item| value_to_text(item).ok()?)
            .any(|value| value == rust_version);

        for item in sequence.iter().filter(|item| outdated.contains(&item.id())) {
            if found {
                duplicates.insert(item.id(), (sequence.id(), item.id()));
            }

            found = true;
        }
    }

    for sequence in ["include", "exclude"].into_iter().filter_map(sequence) {
        let mut seen = HashSet::new();
        let mut updated = Vec::new();

        for item in sequence.iter() {
            let Some(mapping) = item.as_mapping() else {
                continue;
            };

            let version = mapping
                .get("rust")
                .map(|value| value.id())
                .filter(|id| outdated.contains(id));

            let entry = mapping
                .iter()
                .map(|(key, value)| {
                    let value = if Some(value.id()) == version {
                        Some(rust_version.clone())
                    } else {
                        value_to_text(value).ok()?
                    };

                    Some((key.to_vec(), value))
                })
                .collect::<Option<BTreeMap<_, _>>>();

            let Some(entry) = entry else {
                continue;
            };

            if let Some(version) = version {
                updated.push((version, item.id(), entry));
            } else {
                seen.insert(entry);
            }
        }

        for (version, item, entry) in updated {
            if !seen.insert(entry) {
                duplicates.insert(version, (sequence.id(), item));
            }
        }
    }

    duplicates
}

#[derive(Debug, Clone, Copy)]
enum RustVersionPolicy<'a> {
    Named(&'a str),
    MinimumSupported,
}

fn validate_on(
    cx: &Ctxt<'_>,
    ci: &mut Ci<'_>,
    w: &WorkflowManifest<'_, '_>,
    config: &WorkflowConfig,
    value: yaml::Value<'_>,
) {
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

    let Some(m) = value.as_mapping() else {
        let Some(events) = event_names(value) else {
            cx.warning(Warning::ActionMissingKey {
                path: w.path.clone(),
                key: Box::from("on"),
                expected: ActionExpected::Mapping,
                doc: w.doc.clone(),
                actual: Some(value.id()),
            });

            return;
        };

        // Only a mapping has a place for the configuration of an event.
        if !edits.is_empty() {
            for event in events {
                if edits.iter().all(|(key, _)| *key != event) {
                    edits.push((event, edits::Value::Mapping(Vec::new())));
                }
            }

            ci.edits.for_lint(lints::CI).set(
                value.id(),
                "on: expected mapping with the configuration of each event",
                edits,
            );
        }

        return;
    };

    if let Some(m) = m.get("pull_request").and_then(|v| v.as_mapping())
        && !m.is_empty()
    {
        cx.warning(Warning::ActionExpectedEmptyMapping {
            path: w.path.clone(),
            key: Box::from("on.pull_request"),
        });
    }

    if !edits.is_empty() {
        let mut keys = Keys::default();
        keys.field("on");

        ci.edits
            .for_lint(lints::CI)
            .edit_mapping(&mut keys, m, edits);
    }
}

/// The events of a workflow whose `on` is a single one or a list of them.
fn event_names(value: yaml::Value<'_>) -> Option<Vec<String>> {
    if let Some(event) = value.as_str() {
        return Some(vec![event.to_owned()]);
    }

    let events = value.as_sequence()?;
    let events = events.iter().map(|event| Some(event.as_str()?.to_owned()));
    events.collect()
}

#[derive(Debug, Clone)]
struct FeatureCheckOptions {
    feature_exists: bool,
    feature_exists_fix: bool,
    feature_combos: bool,
    feature_combos_level: LintLevel,
    required_features: Vec<String>,
    feature_matrix: bool,
    non_lib_feature_combos: bool,
    non_lib_feature_combos_fix: bool,
    non_lib_all_features: bool,
    deny_warnings: bool,
    no_manual_deny_warnings: bool,
}

impl Default for FeatureCheckOptions {
    fn default() -> Self {
        Self {
            feature_exists: true,
            feature_exists_fix: false,
            feature_combos: true,
            feature_combos_level: LintLevel::Standard,
            required_features: Vec::new(),
            feature_matrix: false,
            non_lib_feature_combos: true,
            non_lib_feature_combos_fix: false,
            non_lib_all_features: true,
            deny_warnings: true,
            no_manual_deny_warnings: true,
        }
    }
}

impl FeatureCheckOptions {
    fn from_config(cx: &Ctxt<'_>, repo: &Repo) -> Self {
        let mut required_features =
            cx.config
                .lint_string_list(repo, lints::CI_FEATURE_COMBOS, "required_features");
        required_features.sort();
        required_features.dedup();

        Self {
            feature_exists: cx.config.is_enabled(repo, lints::CI_FEATURE_EXISTS),
            feature_exists_fix: cx.config.is_enabled(repo, lints::CI_FEATURE_EXISTS_FIX),
            feature_combos: cx.config.is_enabled(repo, lints::CI_FEATURE_COMBOS),
            feature_combos_level: cx
                .config
                .lint_str(repo, lints::CI_FEATURE_COMBOS, "level")
                .and_then(LintLevel::parse)
                .unwrap_or_default(),
            required_features,
            feature_matrix: cx.config.is_enabled(repo, lints::CI_FEATURE_MATRIX),
            non_lib_feature_combos: cx.config.is_enabled(repo, lints::CI_NON_LIB_FEATURE_COMBOS),
            non_lib_feature_combos_fix: cx
                .config
                .is_enabled(repo, lints::CI_NON_LIB_FEATURE_COMBOS_FIX),
            non_lib_all_features: cx.config.is_enabled(repo, lints::CI_NON_LIB_ALL_FEATURES),
            deny_warnings: cx.config.is_enabled(repo, lints::CI_DENY_WARNINGS),
            no_manual_deny_warnings: cx
                .config
                .is_enabled(repo, lints::CI_NO_MANUAL_DENY_WARNINGS),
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

/// Return true if this `(matrix, steps)` entry belongs to a job named `msrv`
/// that is pinned to a specific Rust version.
fn is_msrv_entry(
    job: &Job,
    matrix: &crate::workflows::Matrix,
    steps: &crate::workflows::Steps,
) -> bool {
    let is_named_msrv = job.id.eq_ignore_ascii_case("msrv")
        || job
            .name
            .as_deref()
            .is_some_and(|n| n.eq_ignore_ascii_case("msrv"));

    if !is_named_msrv {
        return false;
    }

    if let Some((version, _)) = matrix.get_with_id("rust")
        && RustVersion::parse(version.to_exposed().as_ref()).is_some()
    {
        return true;
    }

    for step in &steps.steps {
        if let Some(uses) = &step.uses {
            let uses = uses.to_exposed();
            if let Some((name, version)) = uses.split_once('@')
                && name.ends_with("/rust-toolchain")
                && RustVersion::parse(version).is_some()
            {
                return true;
            }
        }

        if let Some(toolchain) = step.with.get("toolchain")
            && RustVersion::parse(toolchain).is_some()
        {
            return true;
        }
    }

    false
}

#[allow(clippy::too_many_arguments)]
fn collect_job_cargos(
    cx: &Ctxt<'_>,
    ci: &mut Ci<'_>,
    w: &WorkflowManifest<'_, '_>,
    job: &Job,
    features: Option<&HashSet<String>>,
    opts: &FeatureCheckOptions,
    reported: &mut HashSet<String>,
    edited_ids: &mut HashSet<yaml::Id>,
    rewritten_runs: &mut HashMap<yaml::Id, String>,
    layout: &mut WorkflowLayout,
    cargos: &mut Vec<Cargo>,
) {
    let empty_features = HashSet::new();
    let feature_set = features.unwrap_or(&empty_features);
    let has_matrix = job.has_matrix();

    for (matrix, steps) in job.steps() {
        let is_msrv = is_msrv_entry(job, matrix, steps);

        for (step, mapping) in steps.steps.iter().zip(&steps.step_mappings) {
            if let Some(run) = &step.run {
                let commands = split_commands(run);
                let single_command_run = commands.len() == 1 && !run.contains('\n');
                let single_literal_run = single_command_run && !run.contains("${{");

                for command in commands {
                    let args = evaluate_args(Eval::new(&step.tree), &command);
                    let identity = identify_command(&command, &args, feature_set);

                    if let RunIdentity::Cargo(mut cargo) = identity {
                        cargo.job_id.clone_from(&job.id);
                        cargo.steps_id = job.steps_id();
                        cargo.step_id = Some(mapping.id);
                        cargo.run_id = mapping.run;
                        cargo.msrv = is_msrv;
                        cargo.in_matrix = has_matrix;
                        cargo.single_command_run = single_command_run;
                        // Never edit a command unless it's known where the
                        // arguments to cargo end.
                        cargo.single_literal_run =
                            single_literal_run && split_redirects(&command).is_some();

                        if !cargo.msrv && cargo.is_lib_build() {
                            if !has_matrix
                                && layout.lib_job_steps.is_none()
                                && let Some(steps_id) = job.steps_id()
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
                                && let Some(&seq_id) = job.matrix_sequences.get(&var)
                            {
                                layout.feature_matrix_seq = Some(seq_id);
                            }
                        }

                        if features.is_some()
                            && opts.feature_exists
                            && !cargo.missing_features.is_empty()
                        {
                            let fix = missing_features_fix(&w.doc, job, matrix, &cargo);
                            let is_fixable = fix.is_some();

                            if opts.feature_exists_fix
                                && let Some(fix) = fix
                            {
                                fix.apply(ci, &cargo, edited_ids, rewritten_runs);
                            } else {
                                for feature in &cargo.missing_features {
                                    if !reported.insert(feature.clone()) {
                                        continue;
                                    }

                                    cx.warning(Warning::MissingFeature {
                                        path: w.path.clone(),
                                        feature: feature.clone(),
                                        is_fixable,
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

/// An edit which removes unknown features from a workflow.
#[derive(Debug, PartialEq, Eq)]
enum FeatureFix {
    Set {
        at: Id,
        reason: String,
        value: String,
    },
    RemoveItem {
        sequence: Id,
        item: Id,
        reason: String,
    },
}

impl FeatureFix {
    /// Stage the edit, unless something else is already edited there.
    fn apply(
        self,
        ci: &mut Ci<'_>,
        cargo: &Cargo,
        edited_ids: &mut HashSet<yaml::Id>,
        rewritten_runs: &mut HashMap<yaml::Id, String>,
    ) {
        let mut edits = ci.edits.for_lint(lints::CI_FEATURE_EXISTS_FIX);

        match self {
            FeatureFix::Set { at, reason, value } => {
                if edited_ids.insert(at) {
                    edits.set(at, reason, value.as_str());

                    if cargo.run_id == Some(at) {
                        rewritten_runs.insert(at, value);
                    }
                }
            }
            FeatureFix::RemoveItem {
                sequence,
                item,
                reason,
            } => {
                if edited_ids.insert(item) {
                    edits.remove_item(sequence, item, reason);
                }
            }
        }
    }
}

/// Find how to remove the unknown features which a command uses, if they are
/// somewhere they can be removed from.
fn missing_features_fix(
    doc: &yaml::Document,
    job: &Job,
    matrix: &crate::workflows::Matrix,
    cargo: &Cargo,
) -> Option<FeatureFix> {
    let missing_set: HashSet<&str> = cargo.missing_features.iter().map(String::as_str).collect();

    if cargo.single_literal_run {
        return Some(FeatureFix::Set {
            at: cargo.run_id?,
            reason: format!("remove unknown feature(s) from `{}`", cargo.raw),
            value: remove_missing_features_from_cmd(&cargo.raw, &missing_set)?,
        });
    }

    // Matrix-driven feature or args entry.
    for (key, &sequence) in &job.matrix_sequences {
        if !reads_matrix(&cargo.raw, key) {
            continue;
        }

        let Some((val, item)) = matrix.get_with_id(key) else {
            continue;
        };

        let val = val.to_exposed();
        let val = val.as_ref();

        // The value might be that of an `include` instead.
        let items = doc.value(sequence).as_sequence();
        let is_item = items.is_some_and(|items| items.iter().any(|v| v.id() == item));

        // These would no longer apply to the value once it is changed.
        let is_referred_to = job.matrix_entries.iter().any(|entry| {
            let value = entry.get_with_id(key);
            value.is_some_and(|(value, _)| value.str_eq(val))
        });

        if is_item && is_referred_to {
            continue;
        }

        if missing_set.contains(val) {
            if !is_item {
                continue;
            }

            return Some(FeatureFix::RemoveItem {
                sequence,
                item,
                reason: format!("remove unknown feature `{val}` from matrix.{key}"),
            });
        }

        if let Some(value) = remove_missing_features_from_cmd(val, &missing_set) {
            let duplicate = job.matrices().any(|other| {
                other.get_with_id(key).is_some_and(|(other_val, other_id)| {
                    other_id != item && other_val.to_exposed().as_ref() == value
                })
            });

            if duplicate && is_item {
                return Some(FeatureFix::RemoveItem {
                    sequence,
                    item,
                    reason: format!(
                        "remove matrix.{key} entry `{val}` (duplicates `{value}` after removing unknown feature)"
                    ),
                });
            }

            return Some(FeatureFix::Set {
                at: item,
                reason: format!("remove unknown feature(s) from matrix.{key} entry `{val}`"),
                value,
            });
        }
    }

    None
}

/// Test if a command has an expression which reads the matrix variable `key`.
fn reads_matrix(command: &str, key: &str) -> bool {
    let is_name = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-');

    command.split("matrix.").skip(1).any(|rest| {
        let rest = rest.strip_prefix(key);
        rest.is_some_and(|rest| !rest.starts_with(is_name))
    })
}

#[derive(Debug, Default, PartialEq, Eq)]
struct FeatureComboReport {
    no_features: bool,
    missing_empty: bool,
    missing_all: bool,
    uncovered: Vec<String>,
    msrv_bad_builds: Vec<String>,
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
    let lib_builds: Vec<&Cargo> = cargos
        .iter()
        .filter(|c| !c.msrv && c.is_lib_build())
        .collect();
    let featured_non_lib: Vec<&Cargo> = cargos
        .iter()
        .filter(|c| !c.msrv && c.is_build_or_check() && !c.lib && c.has_feature_flags())
        .collect();

    let mut report = FeatureComboReport::default();

    // Check MSRV jobs: they are ignored for feature-combo coverage and should
    // always build `--lib` (with `--all-features` when the crate defines features).
    if opts.feature_combos {
        let mut seen_msrv = HashSet::new();
        for cargo in cargos {
            if !cargo.msrv || !cargo.is_build_or_check() {
                continue;
            }

            let bad = !cargo.lib
                || (!features.is_empty()
                    && (!matches!(cargo.features, CargoFeatures::AllFeatures)
                        || !cargo.features_list.is_empty()));

            if bad && seen_msrv.insert(cargo.raw.clone()) {
                report.msrv_bad_builds.push(cargo.raw.clone());
            }
        }
    }

    if features.is_empty() {
        if opts.feature_exists {
            report.no_features = cargos
                .iter()
                .filter(|c| c.is_build_or_check())
                .any(|c| c.has_feature_flags());
        }
        return report;
    }

    // Warn when tests or other non-`--lib` target builds use feature
    // combinations or omit `--all-features`.
    let mut seen_combo = HashSet::new();
    let mut seen_missing_all = HashSet::new();

    for cargo in cargos {
        if cargo.msrv || !cargo.is_non_lib_target() {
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

    let msrv_has_feature_combos = cargos
        .iter()
        .any(|c| c.msrv && c.is_build_or_check() && c.has_feature_combo_flags());

    let has_ci_cargo = match opts.feature_combos_level {
        LintLevel::Standard => {
            !lib_builds.is_empty() || !featured_non_lib.is_empty() || msrv_has_feature_combos
        }
        LintLevel::Pedantic => {
            !lib_builds.is_empty()
                || !featured_non_lib.is_empty()
                || msrv_has_feature_combos
                || cargos.iter().any(|c| {
                    !c.msrv && c.is_non_lib_target() && !(c.kind == CargoKind::Build && c.release)
                })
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

    let req_set: HashSet<&str> = opts.required_features.iter().map(String::as_str).collect();
    let optional_features: Vec<&String> = features
        .iter()
        .filter(|f| !req_set.contains(f.as_str()))
        .collect();

    let minimal_features = if !req_set.is_empty() && optional_features.is_empty() {
        true
    } else {
        lib_builds.iter().any(|c| {
            matches!(c.features, CargoFeatures::NoDefaultFeatures)
                && c.features_list
                    .iter()
                    .map(String::as_str)
                    .collect::<HashSet<_>>()
                    == req_set
        })
    };
    let all_features = lib_builds
        .iter()
        .any(|c| matches!(c.features, CargoFeatures::AllFeatures));

    report.missing_empty = !minimal_features;
    report.missing_all = !all_features;

    if optional_features.len() > 1 {
        let covered: HashSet<&str> = lib_builds
            .iter()
            .flat_map(|c| c.features_list.iter().map(String::as_str))
            .collect();

        let mut uncovered: Vec<String> = optional_features
            .into_iter()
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
    rewritten_runs: &mut HashMap<yaml::Id, String>,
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
                !c.msrv
                    && !c.in_matrix
                    && c.is_build_or_check()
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

    let req_joined = opts.required_features.join(",");
    let req_prefix = if req_joined.is_empty() {
        String::new()
    } else {
        format!("{req_joined},")
    };

    if report.missing_empty {
        if let Some((steps_id, uses_workspace, verb)) = lib_job_steps {
            let ws = if uses_workspace { "--workspace " } else { "" };
            let cmd = if req_joined.is_empty() {
                format!("cargo {verb} {ws}--lib --no-default-features")
            } else {
                format!("cargo {verb} {ws}--lib --no-default-features --features {req_joined}")
            };
            let reason = format!("add `{cmd}`");
            ci.edits.for_lint(lints::CI_FEATURE_COMBOS).push(
                steps_id,
                reason,
                edits::Value::Mapping(vec![("run".into(), edits::Value::String(cmd))]),
            );
        } else {
            cx.warning(Warning::MissingEmptyFeatures {
                path: w.path.clone(),
                command: report.command,
                required_features: opts.required_features.clone(),
            });
        }
    }

    if report.missing_all {
        if let Some((steps_id, uses_workspace, verb)) = lib_job_steps {
            let ws = if uses_workspace { "--workspace " } else { "" };
            let cmd = format!("cargo {verb} {ws}--lib --all-features");
            let reason = format!("add `{cmd}`");
            ci.edits.for_lint(lints::CI_FEATURE_COMBOS).push(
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
            let mut edits = ci.edits.for_lint(lints::CI_FEATURE_COMBOS);
            for feat in &report.uncovered {
                let entry = format!("{req_prefix}{feat}");
                edits.push(
                    seq_id,
                    format_args!("add uncovered feature `{feat}` to matrix"),
                    entry,
                );
            }
        } else if report.uncovered.len() <= 2
            && let Some((steps_id, uses_workspace, verb)) = lib_job_steps
        {
            let ws = if uses_workspace { "--workspace " } else { "" };
            let mut edits = ci.edits.for_lint(lints::CI_FEATURE_COMBOS);
            for feat in &report.uncovered {
                let cmd = format!(
                    "cargo {verb} {ws}--lib --no-default-features --features {req_prefix}{feat}"
                );
                let reason = format!("add `{cmd}`");
                edits.push(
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
                "cargo check {ws}--lib --no-default-features --features {req_prefix}${{{{ matrix.feature }}}}"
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
            ci.edits.for_lint(lints::CI_FEATURE_MATRIX).insert(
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
                required_features: opts.required_features.clone(),
                command: report.command,
            });
        }
    }

    let mut fixed_msrv = HashSet::new();

    if opts.feature_combos {
        let mut edits = ci.edits.for_lint(lints::CI_FEATURE_COMBOS);
        stage_msrv_edits(
            features,
            cargos,
            &mut edits,
            edited_ids,
            rewritten_runs,
            &mut fixed_msrv,
        );
    }

    for command in report.msrv_bad_builds {
        if fixed_msrv.contains(&command) {
            continue;
        }

        cx.warning(Warning::MsrvBuildFlags {
            path: w.path.clone(),
            command,
            has_features: !features.is_empty(),
        });
    }

    let mut fixed_combos = HashSet::new();

    if !features.is_empty() && opts.non_lib_feature_combos && opts.non_lib_feature_combos_fix {
        let mut edits = ci.edits.for_lint(lints::CI_NON_LIB_FEATURE_COMBOS_FIX);
        stage_non_lib_combo_edits(
            cargos,
            &mut edits,
            edited_ids,
            rewritten_runs,
            &mut fixed_combos,
        );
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
        let mut edits = ci.edits.for_lint(lints::CI_NON_LIB_ALL_FEATURES);
        for cargo in cargos {
            if cargo.msrv
                || !cargo.is_non_lib_target()
                || cargo.has_feature_combo_flags()
                || !matches!(cargo.features, CargoFeatures::Default)
                || (cargo.kind == CargoKind::Build && cargo.release)
                || !cargo.single_literal_run
            {
                continue;
            }

            if let Some(run_id) = cargo.run_id {
                if edited_ids.insert(run_id) {
                    let current = rewritten_runs
                        .get(&run_id)
                        .map(String::as_str)
                        .unwrap_or(&cargo.raw);
                    let rewritten = insert_cargo_flag(current, "--all-features");
                    edits.set(
                        run_id,
                        format_args!("add `--all-features` to `{}`", cargo.raw),
                        rewritten.as_str(),
                    );
                    rewritten_runs.insert(run_id, rewritten);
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

fn stage_non_lib_combo_edits(
    cargos: &[Cargo],
    edits: &mut edits::LintEdits<'_>,
    edited_ids: &mut HashSet<yaml::Id>,
    rewritten_runs: &mut HashMap<yaml::Id, String>,
    fixed_combos: &mut HashSet<String>,
) {
    for cargo in cargos {
        if cargo.msrv
            || !cargo.is_non_lib_target()
            || !cargo.has_feature_combo_flags()
            || !cargo.single_literal_run
        {
            continue;
        }

        match cargo.kind {
            CargoKind::Build | CargoKind::Check => {
                if let Some(run_id) = cargo.run_id {
                    if edited_ids.insert(run_id) {
                        let current = rewritten_runs
                            .get(&run_id)
                            .map(String::as_str)
                            .unwrap_or(&cargo.raw);
                        let rewritten = replace_targets_with_lib(current);
                        edits.set(
                            run_id,
                            format_args!("use `--lib` in `{}`", cargo.raw),
                            rewritten.as_str(),
                        );
                        rewritten_runs.insert(run_id, rewritten);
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
                            edits.remove_item(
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
                        let current = rewritten_runs
                            .get(&run_id)
                            .map(String::as_str)
                            .unwrap_or(&cargo.raw);
                        let rewritten = replace_feature_flags_with_all(current);
                        edits.set(
                            run_id,
                            format_args!("use `--all-features` in `{}`", cargo.raw),
                            rewritten.as_str(),
                        );
                        rewritten_runs.insert(run_id, rewritten);
                    }
                    fixed_combos.insert(cargo.raw.clone());
                }
            }
            CargoKind::Clippy => {
                if let Some(run_id) = cargo.run_id {
                    if edited_ids.insert(run_id) {
                        let current = rewritten_runs
                            .get(&run_id)
                            .map(String::as_str)
                            .unwrap_or(&cargo.raw);
                        let rewritten = replace_feature_flags_with_all(current);
                        edits.set(
                            run_id,
                            format_args!("use `--all-features` in `{}`", cargo.raw),
                            rewritten.as_str(),
                        );
                        rewritten_runs.insert(run_id, rewritten);
                    }
                    fixed_combos.insert(cargo.raw.clone());
                }
            }
            CargoKind::Doc | CargoKind::Rustc | CargoKind::Rustdoc | CargoKind::None => {}
        }
    }
}

fn normalized_cargo_tokens(cmd: &str) -> Vec<String> {
    let mut tokens: Vec<String> = cmd.split_whitespace().map(str::to_owned).collect();
    tokens.sort();
    tokens
}

fn stage_msrv_edits(
    features: &HashSet<String>,
    cargos: &[Cargo],
    edits: &mut edits::LintEdits<'_>,
    edited_ids: &mut HashSet<yaml::Id>,
    rewritten_runs: &mut HashMap<yaml::Id, String>,
    fixed_msrv: &mut HashSet<String>,
) {
    // Seed with MSRV builds that already satisfy `--lib` / `--lib --all-features`
    // so rewriting another step in the same job never creates duplicate commands.
    let mut msrv_present: HashSet<(String, Vec<String>)> = HashSet::new();
    for cargo in cargos {
        if !cargo.msrv || !cargo.is_build_or_check() {
            continue;
        }

        let ok = cargo.lib
            && (features.is_empty()
                || (matches!(cargo.features, CargoFeatures::AllFeatures)
                    && cargo.features_list.is_empty()));
        if ok {
            msrv_present.insert((cargo.job_id.clone(), normalized_cargo_tokens(&cargo.raw)));
        }
    }

    for cargo in cargos {
        if !cargo.msrv || !cargo.is_build_or_check() || !cargo.single_literal_run {
            continue;
        }

        let needs_lib = !cargo.lib;
        let needs_all = !features.is_empty()
            && (!matches!(cargo.features, CargoFeatures::AllFeatures)
                || !cargo.features_list.is_empty());

        if !(needs_lib || needs_all) {
            continue;
        }

        let mut rewritten = cargo
            .run_id
            .and_then(|id| rewritten_runs.get(&id).cloned())
            .unwrap_or_else(|| cargo.raw.clone());

        if needs_lib {
            rewritten = replace_targets_with_lib(&rewritten);
        }

        if needs_all {
            if cargo.has_feature_combo_flags() {
                rewritten = replace_feature_flags_with_all(&rewritten);
            } else {
                rewritten = insert_cargo_flag(&rewritten, "--all-features");
            }
        }

        let key = (cargo.job_id.clone(), normalized_cargo_tokens(&rewritten));
        if !msrv_present.insert(key) {
            if let (Some(steps_id), Some(step_id)) = (cargo.steps_id, cargo.step_id) {
                if edited_ids.insert(step_id) {
                    edits.remove_item(
                        steps_id,
                        step_id,
                        format_args!("remove redundant MSRV build `{}`", cargo.raw),
                    );
                }
                fixed_msrv.insert(cargo.raw.clone());
            }
            continue;
        }

        if let Some(run_id) = cargo.run_id {
            if edited_ids.insert(run_id) {
                let expected = if !features.is_empty() {
                    "--lib --all-features"
                } else {
                    "--lib"
                };

                edits.set(
                    run_id,
                    format_args!("use `{expected}` in MSRV build `{}`", cargo.raw),
                    rewritten.as_str(),
                );
                rewritten_runs.insert(run_id, rewritten);
            }
            fixed_msrv.insert(cargo.raw.clone());
        }
    }
}

/// Check top-level `env.RUSTFLAGS` / `env.RUSTDOCFLAGS` deny-warnings and
/// remove redundant manual `-D warnings` flags from cargo invocations.
fn verify_deny_warnings(
    cx: &Ctxt<'_>,
    ci: &mut Ci<'_>,
    w: &WorkflowManifest<'_, '_>,
    table: yaml::Mapping<'_>,
    cargos: &[Cargo],
    opts: &FeatureCheckOptions,
    rewritten_runs: &mut HashMap<yaml::Id, String>,
) {
    if opts.deny_warnings
        && cargos.iter().any(Cargo::is_ci_rust_build)
        && let Some(actual) = check_env_deny_warnings(table, &mut ci.edits)
    {
        cx.warning(Warning::ActionMissingKey {
            path: w.path.clone(),
            key: Box::from("env"),
            expected: ActionExpected::Mapping,
            doc: w.doc.clone(),
            actual: Some(actual),
        });
    }

    if !opts.no_manual_deny_warnings {
        return;
    }

    let mut fixed_run_ids = HashSet::new();
    let mut warned_commands = HashSet::new();

    for cargo in cargos {
        if !cargo.accepts_compiler_flags_after_sep() || !cargo.manual_deny_warnings {
            continue;
        }

        if cargo.single_command_run
            && let Some(run_id) = cargo.run_id
        {
            if fixed_run_ids.contains(&run_id) {
                continue;
            }

            let current = rewritten_runs
                .get(&run_id)
                .map(String::as_str)
                .unwrap_or(&cargo.raw);

            if let Some(rewritten) = remove_manual_deny_warnings(current) {
                fixed_run_ids.insert(run_id);
                ci.edits.for_lint(lints::CI_NO_MANUAL_DENY_WARNINGS).set(
                    run_id,
                    format_args!("remove manual `-D warnings` from `{}`", cargo.raw),
                    rewritten.as_str(),
                );
                rewritten_runs.insert(run_id, rewritten);
                continue;
            }
        }

        if warned_commands.insert(cargo.raw.clone()) {
            cx.warning(Warning::ManualDenyWarnings {
                path: w.path.clone(),
                command: cargo.raw.clone(),
            });
        }
    }
}

/// Check that top-level `env:` defines `RUSTFLAGS` and `RUSTDOCFLAGS` with
/// `-D warnings`, staging edits to add or update them.
///
/// Returns `Some(env_id)` if `env:` exists as a non-mapping, non-null value.
fn check_env_deny_warnings(table: yaml::Mapping<'_>, edits: &mut edits::Edits) -> Option<yaml::Id> {
    const DENY: &str = "-D warnings";
    const KEYS: [&str; 2] = ["RUSTFLAGS", "RUSTDOCFLAGS"];

    let mut edits = edits.for_lint(lints::CI_DENY_WARNINGS);

    let default_env = || {
        edits::Value::Mapping(vec![
            (
                String::from("RUSTFLAGS"),
                edits::Value::String(String::from(DENY)),
            ),
            (
                String::from("RUSTDOCFLAGS"),
                edits::Value::String(String::from(DENY)),
            ),
        ])
    };

    let Some(env_val) = table.get("env") else {
        edits.insert_before(
            table.id(),
            String::from("jobs"),
            "add top-level `env` with `RUSTFLAGS` and `RUSTDOCFLAGS` set to `-D warnings`",
            String::from("env"),
            default_env(),
        );
        return None;
    };

    let Some(env) = env_val.as_mapping() else {
        if matches!(env_val.as_any(), yaml::Any::Null) {
            edits.set(
                env_val.id(),
                "set top-level `env` with `RUSTFLAGS` and `RUSTDOCFLAGS` set to `-D warnings`",
                default_env(),
            );
            return None;
        }

        return Some(env_val.id());
    };

    for key in KEYS {
        let Some(val) = env.get(key) else {
            edits.insert(
                env.id(),
                format_args!("set `env.{key}` to `{DENY}`"),
                String::from(key),
                edits::Value::String(String::from(DENY)),
            );
            continue;
        };

        if let Some(existing) = val.as_str() {
            if !flags_deny_warnings(existing) {
                let updated = if existing.trim().is_empty() {
                    String::from(DENY)
                } else {
                    format!("{} {DENY}", existing.trim_end())
                };
                edits.set(
                    val.id(),
                    format_args!("add `{DENY}` to `env.{key}`"),
                    updated,
                );
            }
        } else if matches!(val.as_any(), yaml::Any::Null) {
            edits.set(val.id(), format_args!("set `env.{key}` to `{DENY}`"), DENY);
        }
    }

    None
}

/// Test whether a `RUSTFLAGS` / `RUSTDOCFLAGS` string already denies or forbids
/// warnings.
fn flags_deny_warnings(flags: &str) -> bool {
    let mut it = flags.split_whitespace();

    while let Some(arg) = it.next() {
        let arg = arg.trim_matches(|c| matches!(c, '\'' | '"'));
        match arg {
            "-Dwarnings" | "--deny=warnings" | "-Fwarnings" | "--forbid=warnings" => {
                return true;
            }
            "-D" | "--deny" | "-F" | "--forbid" => {
                if let Some(next) = it.next()
                    && next.trim_matches(|c| matches!(c, '\'' | '"')) == "warnings"
                {
                    return true;
                }
            }
            _ => {}
        }
    }

    false
}

/// Test whether evaluated cargo arguments pass a manual warning-denial flag
/// (`-D warnings`, `-Dwarnings`, `--deny warnings`, `--deny=warnings`) after `--`.
fn has_manual_deny_warnings(args: &[Option<String>]) -> bool {
    let mut it = args.iter().map(Option::as_deref);

    for arg in it.by_ref() {
        if arg == Some("--") {
            break;
        }
    }

    while let Some(arg) = it.next() {
        let Some(arg) = arg else {
            continue;
        };

        match arg {
            "-Dwarnings" | "--deny=warnings" => return true,
            "-D" | "--deny" => {
                if let Some(Some(next)) = it.next()
                    && next == "warnings"
                {
                    return true;
                }
            }
            _ => {}
        }
    }

    false
}

/// Remove manual warning-denial flags (`-D warnings`, `-Dwarnings`,
/// `--deny warnings`, `--deny=warnings`) passed after `--`, dropping a trailing
/// `--` when no other arguments remain after it.
fn remove_manual_deny_warnings(cmd: &str) -> Option<String> {
    let (cmd, rest) = split_redirects(cmd)?;
    let mut it = split_args(cmd)?.into_iter();
    let sep = it.find(|arg| arg.value == "--")?;
    let mut edits = Vec::new();
    let mut kept = false;

    while let Some(arg) = it.next() {
        match arg.value.as_str() {
            "-Dwarnings" | "--deny=warnings" => edits.push(arg.removal()),
            "-D" | "--deny" => match it.next() {
                Some(next) if next.value == "warnings" => {
                    edits.push(arg.removal());
                    edits.push(next.removal());
                }
                _ => kept = true,
            },
            _ => kept = true,
        }
    }

    if edits.is_empty() {
        return None;
    }

    if !kept {
        edits.insert(0, sep.removal());
    }

    Some(format!("{}{rest}", edit_args(cmd, &edits)?))
}

/// Split a command ahead of its first unquoted pipe, redirect, `&`, or comment,
/// into the arguments of the program being run and the rest of the command,
/// which includes the whitespace separating the two.
///
/// Returns `None` if it can't be determined where the arguments end, due to
/// unbalanced quotes or a subshell.
fn split_redirects(cmd: &str) -> Option<(&str, &str)> {
    let mut it = cmd.char_indices();
    let mut quote = None;
    let mut word = None;
    let mut end = cmd.len();

    while let Some((i, c)) = it.next() {
        let tail = cmd.get(i..)?;

        // Expressions are expanded before the shell sees them.
        if tail.starts_with("${{") {
            let (_, after) = tail.split_once("}}")?;

            while it.as_str().len() > after.len() {
                it.next()?;
            }

            word.get_or_insert(i);
            continue;
        }

        match (quote, c) {
            (Some(q), c) if c == q => {
                quote = None;
            }
            (Some('\''), _) => {}
            (_, '\\') => {
                it.next();
                word.get_or_insert(i);
            }
            (_, '`') => return None,
            (Some(_), '$') if tail.starts_with("$(") => return None,
            (Some(_), _) => {}
            (None, '\'' | '"') => {
                quote = Some(c);
                word.get_or_insert(i);
            }
            (None, '(' | ')') => return None,
            (None, '<' | '>') => {
                // A file descriptor like `2>` belongs to the redirect.
                end = word
                    .filter(|&w| {
                        cmd.get(w..i)
                            .is_some_and(|fd| fd.bytes().all(|b| b.is_ascii_digit()))
                    })
                    .unwrap_or(i);
                break;
            }
            (None, '|' | '&') => {
                end = i;
                break;
            }
            (None, '#') if word.is_none() => {
                end = i;
                break;
            }
            (None, c) if c.is_whitespace() => {
                word = None;
            }
            (None, _) => {
                word.get_or_insert(i);
            }
        }
    }

    if quote.is_some() {
        return None;
    }

    cmd.split_at_checked(cmd.get(..end)?.trim_end().len())
}

/// Add `flag` to the arguments of cargo, unless it's already one of them.
fn insert_cargo_flag(cmd: &str, flag: &str) -> String {
    try_insert_cargo_flag(cmd, flag).unwrap_or_else(|| cmd.to_owned())
}

fn try_insert_cargo_flag(cmd: &str, flag: &str) -> Option<String> {
    let (args, rest) = split_redirects(cmd)?;

    for arg in split_args(args)? {
        if arg.value == flag {
            return Some(cmd.to_owned());
        }

        if arg.value == "--" {
            let (before, after) = args.split_at_checked(arg.range.start)?;
            return Some(format!("{before}{flag} {after}{rest}"));
        }
    }

    Some(format!("{args} {flag}{rest}"))
}

/// Replace every target selection with a single `--lib`.
fn replace_targets_with_lib(cmd: &str) -> String {
    try_replace_targets_with_lib(cmd).unwrap_or_else(|| cmd.to_owned())
}

fn try_replace_targets_with_lib(cmd: &str) -> Option<String> {
    let (cmd, rest) = split_redirects(cmd)?;
    let mut edits = Vec::new();
    let mut it = split_args(cmd)?.into_iter();

    while let Some(arg) = it.next() {
        match arg.value.as_str() {
            "--" => break,
            "--lib" | "--all-targets" | "--bins" | "--examples" | "--tests" | "--benches" => {
                edits.push(arg.removal());
            }
            "--bin" | "--example" | "--test" | "--bench" => {
                edits.push(arg.removal());
                edits.extend(it.next().map(|name| name.removal()));
            }
            selector
                if selector.starts_with("--bin=")
                    || selector.starts_with("--example=")
                    || selector.starts_with("--test=")
                    || selector.starts_with("--bench=") =>
            {
                edits.push(arg.removal());
            }
            _ => {}
        }
    }

    let args = try_insert_cargo_flag(&edit_args(cmd, &edits)?, "--lib")?;
    Some(format!("{args}{rest}"))
}

/// Replace every feature selection with a single `--all-features`.
fn replace_feature_flags_with_all(cmd: &str) -> String {
    try_replace_feature_flags_with_all(cmd).unwrap_or_else(|| cmd.to_owned())
}

fn try_replace_feature_flags_with_all(cmd: &str) -> Option<String> {
    let (cmd, rest) = split_redirects(cmd)?;
    let mut edits = Vec::new();
    let mut it = split_args(cmd)?.into_iter();

    while let Some(arg) = it.next() {
        match arg.value.as_str() {
            "--" => break,
            "--no-default-features" | "--all-features" => edits.push(arg.removal()),
            "--features" | "-F" => {
                edits.push(arg.removal());
                edits.extend(it.next().map(|list| list.removal()));
            }
            value if value.starts_with("--features=") || value.starts_with("-F=") => {
                edits.push(arg.removal());
            }
            _ => {}
        }
    }

    let args = try_insert_cargo_flag(&edit_args(cmd, &edits)?, "--all-features")?;
    Some(format!("{args}{rest}"))
}

/// Remove missing features from the feature lists of a command, along with the
/// flag of a list which ends up empty.
///
/// Returns `None` if there is nothing to remove, or the command can't be edited.
fn remove_missing_features_from_cmd(cmd: &str, missing: &HashSet<&str>) -> Option<String> {
    let (cmd, rest) = split_redirects(cmd)?;
    let mut edits = Vec::new();
    let mut it = split_args(cmd)?.into_iter();

    while let Some(arg) = it.next() {
        let (flag, prefix, list) = match arg.value.as_str() {
            "--" => break,
            "--features" | "-F" => {
                let Some(list) = it.next() else {
                    break;
                };

                (Some(arg), "", list)
            }
            value if value.starts_with("--features=") => (None, "--features=", arg),
            value if value.starts_with("-F=") => (None, "-F=", arg),
            _ => continue,
        };

        let features = list.value.strip_prefix(prefix)?;

        let Some(kept) = remove_from_feature_list(features, missing) else {
            continue;
        };

        if kept.is_empty() {
            edits.extend(flag.map(|flag| flag.removal()));
            edits.push(list.removal());
        } else {
            let quote = list.rewrite_quote(&kept)?;
            edits.push((list.range, format!("{prefix}{quote}{kept}{quote}")));
        }
    }

    if edits.is_empty() {
        return None;
    }

    Some(format!("{}{rest}", edit_args(cmd, &edits)?))
}

/// Remove missing features from a list separated by commas or whitespace,
/// keeping the separators between the ones which remain.
///
/// Returns `None` if none of them are in the list.
fn remove_from_feature_list(list: &str, missing: &HashSet<&str>) -> Option<String> {
    let mut out = String::new();
    let mut separator = String::new();
    let mut removed = false;
    let mut after_removed = false;

    for part in list.split_inclusive(is_feature_separator) {
        let feature = part.trim_end_matches(is_feature_separator);

        if missing.contains(feature) {
            removed = true;
            after_removed = true;
            continue;
        }

        if !feature.is_empty() {
            if !out.is_empty() {
                out.push_str(&separator);
            }

            out.push_str(feature);
            separator.clear();
            after_removed = false;
        }

        if !after_removed {
            separator.push_str(part.strip_prefix(feature).unwrap_or_default());
        }
    }

    removed.then_some(out)
}

/// Cargo separates features by commas and whitespace.
fn is_feature_separator(c: char) -> bool {
    c == ',' || c.is_whitespace()
}

fn extract_matrix_feature_var(cmd: &str) -> Option<String> {
    let (cmd, _) = split_redirects(cmd)?;
    let mut it = split_args(cmd)?.into_iter().map(|arg| arg.value);

    while let Some(arg) = it.next() {
        if arg == "--" {
            break;
        }

        let val = match arg.as_str() {
            "--features" | "-F" => it.next(),
            arg => arg
                .strip_prefix("--features=")
                .or_else(|| arg.strip_prefix("-F="))
                .map(str::to_owned),
        };

        if let Some(val) = val
            && let Some(inner) = val.strip_prefix("${{").and_then(|s| s.strip_suffix("}}"))
            && let Some(var) = inner.trim().strip_prefix("matrix.")
            && !var.is_empty()
            && !var.contains('.')
        {
            return Some(var.to_owned());
        }
    }

    None
}

/// Split a `run:` script into individual commands on newlines, `;` and `&&`,
/// joining backslash-newline continuations and keeping quotes, comments and
/// `${{ ... }}` expressions intact.
fn split_commands(run: &str) -> Vec<String> {
    let mut commands = Vec::new();
    let mut command = String::new();
    let mut quote = None;
    let mut in_word = false;
    let mut it = run.char_indices();

    let push_command = |commands: &mut Vec<String>, command: &mut String| {
        let trimmed = command.trim();

        if !trimmed.is_empty() && !trimmed.starts_with('#') {
            commands.push(trimmed.to_owned());
        }

        command.clear();
    };

    while let Some((i, c)) = it.next() {
        let tail = run.get(i..).unwrap_or_default();

        if tail.starts_with("${{") {
            command.push_str(take_expression(&mut it, tail));
            in_word = true;
            continue;
        }

        match (quote, c) {
            (Some(q), c) if c == q => {
                quote = None;
                command.push(c);
            }
            (Some('\''), c) => command.push(c),
            (_, '\\') => {
                if tail.starts_with("\\\n") || tail.starts_with("\\\r\n") {
                    it.by_ref().find(|(_, c)| *c == '\n');
                    command.push(' ');
                    in_word &= quote.is_some();
                } else {
                    command.push(c);
                    command.extend(it.next().map(|(_, c)| c));
                    in_word = true;
                }
            }
            (Some(_), c) => command.push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                command.push(c);
                in_word = true;
            }
            (None, '#') if !in_word => {
                let comment = tail.split('\n').next().unwrap_or_default();
                command.push_str(comment);

                while tail.len().saturating_sub(it.as_str().len()) < comment.len() {
                    it.next();
                }
            }
            (None, '\n' | ';') => {
                push_command(&mut commands, &mut command);
                in_word = false;
            }
            (None, '&') if tail.starts_with("&&") => {
                it.next();
                push_command(&mut commands, &mut command);
                in_word = false;
            }
            (None, c) => {
                command.push(c);
                in_word = !c.is_whitespace() && !matches!(c, '&' | '|' | '(' | ')');
            }
        }
    }

    push_command(&mut commands, &mut command);
    commands
}

/// Advance past the expression at the start of `tail`, the first character of
/// which has been consumed, and return it. An unterminated expression extends to
/// the end.
fn take_expression<'a>(it: &mut CharIndices<'_>, tail: &'a str) -> &'a str {
    let after = tail.split_once("}}").map_or("", |(_, after)| after);

    while it.as_str().len() > after.len() {
        it.next();
    }

    tail.strip_suffix(after).unwrap_or(tail)
}

/// An argument of a command.
#[derive(Debug)]
struct Arg<'a> {
    /// The argument as written.
    source: &'a str,
    /// The argument with quotes and escapes removed, but expressions kept.
    value: String,
    /// The range of the argument in the command.
    range: Range<usize>,
    /// Where the previous argument ends.
    previous_end: usize,
}

impl Arg<'_> {
    /// An edit which removes the argument and the whitespace ahead of it.
    fn removal(&self) -> (Range<usize>, String) {
        (self.previous_end..self.range.end, String::new())
    }

    /// The quote to put around a value replacing part of this argument, which is
    /// empty if the argument isn't quoted.
    ///
    /// Returns `None` if the value might not mean the same in those quotes.
    fn rewrite_quote(&self, value: &str) -> Option<&'static str> {
        if self.source.contains('\\') || value.contains(['\'', '"']) {
            return None;
        }

        match (self.source.contains('\''), self.source.contains('"')) {
            (false, false) => Some(""),
            (true, false) => Some("'"),
            (false, true) => Some("\""),
            (true, true) => None,
        }
    }
}

/// Apply edits, which must be in order, to the arguments of a command.
fn edit_args(cmd: &str, edits: &[(Range<usize>, String)]) -> Option<String> {
    let mut out = String::with_capacity(cmd.len());
    let mut last = 0;

    for (range, replacement) in edits {
        out.push_str(cmd.get(last..range.start)?);
        out.push_str(replacement);
        last = range.end;
    }

    out.push_str(cmd.get(last..)?);
    Some(out.trim_start().to_owned())
}

/// Split a command into arguments like a shell does, keeping GitHub expressions
/// like `${{ matrix.feature }}` within a single argument.
///
/// Returns `None` if a quote is unbalanced.
fn split_args(command: &str) -> Option<Vec<Arg<'_>>> {
    let mut args = Vec::new();
    let mut word: Option<(usize, String)> = None;
    let mut quote = None;
    let mut previous_end = 0;
    let mut it = command.char_indices();

    let mut push_arg = |start: usize, end: usize, value: String| {
        args.push(Arg {
            source: command.get(start..end)?,
            value,
            range: start..end,
            previous_end,
        });

        previous_end = end;
        Some(())
    };

    while let Some((i, c)) = it.next() {
        if quote.is_none() && c.is_whitespace() {
            if let Some((start, value)) = word.take() {
                push_arg(start, i, value)?;
            }

            continue;
        }

        let (_, value) = word.get_or_insert_with(|| (i, String::new()));
        let tail = command.get(i..)?;

        // Expressions are expanded before the shell sees them.
        if tail.starts_with("${{") {
            value.push_str(take_expression(&mut it, tail));
            continue;
        }

        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('\''), c) => value.push(c),
            (_, '\\') => match it.next() {
                Some((_, '\n')) => {}
                Some((_, c)) => {
                    // Only some characters can be escaped in double quotes.
                    if quote.is_some() && !matches!(c, '$' | '`' | '"' | '\\') {
                        value.push('\\');
                    }

                    value.push(c);
                }
                None => value.push('\\'),
            },
            (None, '\'' | '"') => quote = Some(c),
            (_, c) => value.push(c),
        }
    }

    if quote.is_some() {
        return None;
    }

    if let Some((start, value)) = word {
        push_arg(start, command.len(), value)?;
    }

    Some(args)
}

/// Split the arguments of a run command, up to any pipe or redirect, and
/// evaluate any GitHub expressions in them using the step's environment, like
/// its matrix.
///
/// An argument with an expression which cannot be evaluated to a non-empty
/// value is `None`, since nothing can be said about its value. A command which
/// can't be split has no arguments.
fn evaluate_args(eval: &Eval, command: &str) -> Vec<Option<String>> {
    let mut out = Vec::new();
    let command = split_redirects(command).map_or(command, |(args, _)| args);

    for arg in split_args(command).unwrap_or_default() {
        if !arg.source.contains("${{") {
            out.push(Some(arg.value));
            continue;
        }

        let value = eval.eval(arg.source).ok();
        let value = value.as_ref().map(|value| value.to_exposed());

        // The shell sees the expanded value, so it might be several arguments.
        let expanded = value
            .as_deref()
            .filter(|value| !value.contains("${{"))
            .and_then(split_args)
            .unwrap_or_default();

        if expanded.iter().all(|arg| arg.value.is_empty()) {
            out.push(None);
        } else {
            out.extend(expanded.into_iter().map(|arg| Some(arg.value)));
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
            Some(Some("doc")) => CargoKind::Doc,
            Some(Some("rustc")) => CargoKind::Rustc,
            Some(Some("rustdoc")) => CargoKind::Rustdoc,
            _ => CargoKind::None,
        };

        let manual_deny_warnings = has_manual_deny_warnings(args);
        let (lib, workspace, release, cargo_features, missing_features, features_list) =
            process_features(it, features);

        return RunIdentity::Cargo(Cargo {
            kind,
            lib,
            workspace,
            release,
            msrv: false,
            in_matrix: false,
            manual_deny_warnings,
            raw: raw.to_owned(),
            features: cargo_features,
            missing_features,
            features_list,
            job_id: String::new(),
            steps_id: None,
            step_id: None,
            run_id: None,
            single_command_run: false,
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
        for feature in arg.split(is_feature_separator).filter(|s| !s.is_empty()) {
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
    use std::collections::{HashMap, HashSet};
    use std::path::Path;

    use crate::actions::{Actions, ActionsRsToolchainActionsCheck};
    use crate::cargo::RustVersion;
    use crate::changes::{WorkflowError, edited_workflow};
    use crate::edits;
    use crate::lints::{self, LintLevel};
    use crate::workflows::{Eval, RunDefaults, Tree, build_job};

    use super::{
        Cargo, FeatureCheckOptions, FeatureComboReport, JobChecks, RunIdentity,
        check_env_deny_warnings, check_feature_combos, evaluate_args, flags_deny_warnings,
        has_manual_deny_warnings, identify_command, insert_cargo_flag, remove_manual_deny_warnings,
        remove_missing_features_from_cmd, replace_feature_flags_with_all, replace_targets_with_lib,
        split_args, split_commands, split_redirects, stage_msrv_edits, stage_non_lib_combo_edits,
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

    fn sources(command: &str) -> Vec<&str> {
        let args = split_args(command).unwrap();
        args.into_iter().map(|arg| arg.source).collect()
    }

    fn values(command: &str) -> Vec<String> {
        let args = split_args(command).unwrap();
        args.into_iter().map(|arg| arg.value).collect()
    }

    #[test]
    fn split_args_keeps_expressions() {
        assert_eq!(
            sources("cargo check  --features ${{ matrix.feature }} --lib"),
            [
                "cargo",
                "check",
                "--features",
                "${{ matrix.feature }}",
                "--lib"
            ]
        );
        assert_eq!(
            sources("cargo test -F a,${{ matrix.x }}"),
            ["cargo", "test", "-F", "a,${{ matrix.x }}"]
        );
        assert_eq!(
            values("cargo \"${{ matrix.a || 'b' }}\""),
            ["cargo", "${{ matrix.a || 'b' }}"]
        );
        assert_eq!(sources("cargo ${{ a }}"), ["cargo", "${{ a }}"]);
        assert_eq!(sources("  "), Vec::<&str>::new());
    }

    #[test]
    fn split_args_follows_quotes_and_escapes() {
        let command = r#"cargo  --features "a b" --features='a b' a\ b "\"\d" '\' "" x'y'"z""#;

        assert_eq!(
            sources(command),
            [
                "cargo",
                "--features",
                "\"a b\"",
                "--features='a b'",
                "a\\ b",
                r#""\"\d""#,
                r"'\'",
                "\"\"",
                "x'y'\"z\"",
            ]
        );
        assert_eq!(
            values(command),
            [
                "cargo",
                "--features",
                "a b",
                "--features=a b",
                "a b",
                r#""\d"#,
                r"\",
                "",
                "xyz",
            ]
        );

        for arg in split_args(command).unwrap() {
            assert_eq!(&command[arg.range], arg.source);
        }

        assert!(split_args("cargo build \"a").is_none());
        assert!(split_args("cargo build don't").is_none());
    }

    #[test]
    fn split_commands_skips_comments() {
        for (run, expected) in [
            (
                "# don't forget this\ncargo test --features nope\n",
                &["cargo test --features nope"][..],
            ),
            (
                "cargo test # don't; stop && here\ncargo build",
                &["cargo test # don't; stop && here", "cargo build"],
            ),
            ("# not continued \\\ncargo test", &["cargo test"]),
            ("true;# don't\ncargo test", &["true", "cargo test"]),
            (
                "echo a#b's c' && cargo test",
                &["echo a#b's c'", "cargo test"],
            ),
            (
                "echo '# a' \"# b\" \\# && cargo test",
                &["echo '# a' \"# b\" \\#", "cargo test"],
            ),
            (
                "echo \\\" \"\\\"\" && cargo test",
                &["echo \\\" \"\\\"\"", "cargo test"],
            ),
            (
                "cargo test \\\n--lib \\\r\n--all-features",
                &["cargo test  --lib  --all-features"],
            ),
            (
                "cargo test ${{ matrix.a && 'b;c' }}; cargo build",
                &["cargo test ${{ matrix.a && 'b;c' }}", "cargo build"],
            ),
        ] {
            assert_eq!(split_commands(run), expected, "{run}");
        }

        let cargos = parse_cargos(
            &["# don't forget this\ncargo test --features nope\n"],
            &features(),
        );
        assert_eq!(cargos.len(), 1);
        assert_eq!(cargos[0].missing_features, ["nope"]);
    }

    #[test]
    fn quoted_features_are_separated_by_commas_and_whitespace() {
        let eval = Eval::empty();

        for command in [
            "cargo check --features \"std nope\"",
            "cargo check --features 'std nope'",
            "cargo check --features='std nope'",
            "cargo check \"--features=std, nope\"",
            "cargo check -F std\\ nope",
        ] {
            assert_eq!(missing(eval, command), ["nope"], "{command}");
        }

        let mut tree = Tree::new();
        tree.insert(["matrix", "args"], "--features \"std nope\"");
        tree.insert(["matrix", "features"], "std nope");

        for command in [
            "cargo check ${{ matrix.args }}",
            "cargo check --features \"${{ matrix.features }}\"",
        ] {
            assert_eq!(missing(Eval::new(&tree), command), ["nope"], "{command}");
        }
    }

    #[test]
    fn unknown_features_are_removed_from_quoted_lists() {
        let unknown = HashSet::from(["nope"]);

        for (command, expected) in [
            (
                "cargo check --lib --features \"std nope\"",
                "cargo check --lib --features \"std\"",
            ),
            (
                "cargo check --features 'nope std yaml'  --lib",
                "cargo check --features 'std yaml'  --lib",
            ),
            (
                "cargo check --features='std nope yaml'",
                "cargo check --features='std yaml'",
            ),
            (
                "cargo check \"--features=std, nope, yaml\"",
                "cargo check --features=\"std, yaml\"",
            ),
            (
                "cargo check -F=nope,std -- \"a  b\"",
                "cargo check -F=std -- \"a  b\"",
            ),
            ("cargo check --features \"nope\" --lib", "cargo check --lib"),
            ("--features 'nope' --lib", "--lib"),
        ] {
            assert_eq!(
                remove_missing_features_from_cmd(command, &unknown).as_deref(),
                Some(expected),
                "{command}"
            );
        }

        for command in [
            "cargo check --features \"std nope",
            "cargo check --features \"std yaml\"",
            "cargo check --features std\\ nope\\ yaml",
        ] {
            assert_eq!(remove_missing_features_from_cmd(command, &unknown), None);
        }
    }

    #[test]
    fn quoted_arguments_are_rewritten_whole() {
        for command in [
            "cargo build --features \"a b\"",
            "cargo build --features 'a b'",
            "cargo build --features='a b'",
            "cargo build \"--features=a b\"",
            "cargo build -F a\\ b",
        ] {
            let (updated, fixed) = fix_job(
                &[command],
                &HashSet::from(["a".to_owned(), "b".to_owned()]),
                true,
            );
            assert_eq!(
                updated,
                job(&["cargo build --lib --all-features"]),
                "{command}"
            );
            assert!(fixed.contains(command), "{command}");
        }

        assert_eq!(
            replace_targets_with_lib("cargo build --bin 'a b' --config  'x = \"a  b\"'"),
            "cargo build --config  'x = \"a  b\"' --lib"
        );
        assert_eq!(
            insert_cargo_flag("cargo build --config 'a -- b' -- c", "--lib"),
            "cargo build --config 'a -- b' --lib -- c"
        );
        assert_eq!(
            remove_manual_deny_warnings("cargo clippy --config 'a  b' -- '-D' \"warnings\""),
            Some("cargo clippy --config 'a  b'".into())
        );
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
                msrv_bad_builds: Vec::new(),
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
                msrv_bad_builds: Vec::new(),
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
            feature_combos_level: LintLevel::Pedantic,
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
                msrv_bad_builds: Vec::new(),
                non_lib_feature_combos: Vec::new(),
                non_lib_missing_all_features: Vec::new(),
            }
        );

        // Disabling individual features suppresses their warnings.
        let disabled = FeatureCheckOptions {
            feature_exists: false,
            feature_exists_fix: false,
            feature_combos: false,
            feature_combos_level: LintLevel::Pedantic,
            required_features: Vec::new(),
            feature_matrix: false,
            non_lib_feature_combos: false,
            non_lib_feature_combos_fix: false,
            non_lib_all_features: false,
            deny_warnings: false,
            no_manual_deny_warnings: false,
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
                msrv_bad_builds: Vec::new(),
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
                msrv_bad_builds: Vec::new(),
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
                msrv_bad_builds: Vec::new(),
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
            Some("feature".into())
        );
        assert_eq!(
            extract_matrix_feature_var("cargo check --lib --features=\"${{ matrix.feature }}\""),
            Some("feature".into())
        );
        assert_eq!(
            extract_matrix_feature_var("cargo check --lib --features=std"),
            None
        );
    }

    #[test]
    fn flags_deny_warnings_detection() {
        assert!(flags_deny_warnings("-D warnings"));
        assert!(flags_deny_warnings("-Dwarnings"));
        assert!(flags_deny_warnings("--deny warnings"));
        assert!(flags_deny_warnings("--deny=warnings"));
        assert!(flags_deny_warnings("-F warnings"));
        assert!(flags_deny_warnings("--forbid=warnings"));
        assert!(flags_deny_warnings("--cfg docsrs -D warnings"));
        assert!(flags_deny_warnings("-D warnings -C target-cpu=native"));
        assert!(flags_deny_warnings("\"-D\" \"warnings\""));

        assert!(!flags_deny_warnings(""));
        assert!(!flags_deny_warnings("--cfg docsrs"));
        assert!(!flags_deny_warnings("-D clippy::all"));
        assert!(!flags_deny_warnings("-W warnings"));
        assert!(!flags_deny_warnings("-D"));
    }

    #[test]
    fn env_deny_warnings_adds_and_updates_without_clobbering() {
        // 1. Missing top-level `env:` inserts both RUSTFLAGS and RUSTDOCFLAGS.
        let doc = nondestructive::yaml::from_slice(
            "name: CI\non:\n  push: {}\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - run: cargo test\n",
        )
        .unwrap();
        let mut edits = edits::Edits::default();
        assert!(check_env_deny_warnings(doc.as_ref().as_mapping().unwrap(), &mut edits).is_none());
        assert!(!edits.is_empty());

        let updated = edited_workflow(Path::new("ci.yml"), &doc, &edits).unwrap();
        assert_eq!(
            updated.to_string(),
            "name: CI\non:\n  push: {}\n\nenv:\n  RUSTFLAGS: -D warnings\n  RUSTDOCFLAGS: -D warnings\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - run: cargo test\n"
        );
        let reparsed = nondestructive::yaml::from_slice(updated.to_string()).unwrap();
        let keys: Vec<_> = reparsed
            .as_ref()
            .as_mapping()
            .unwrap()
            .iter()
            .map(|(k, _)| k.to_string())
            .collect();
        assert_eq!(keys, ["name", "on", "env", "jobs"]);
        let env = reparsed
            .as_ref()
            .as_mapping()
            .unwrap()
            .get("env")
            .unwrap()
            .as_mapping()
            .unwrap();
        assert_eq!(env.get("RUSTFLAGS").unwrap().as_str(), Some("-D warnings"));
        assert_eq!(
            env.get("RUSTDOCFLAGS").unwrap().as_str(),
            Some("-D warnings")
        );

        // Re-running on the updated document produces no edits.
        let mut second_edits = edits::Edits::default();
        assert!(
            check_env_deny_warnings(reparsed.as_ref().as_mapping().unwrap(), &mut second_edits)
                .is_none()
        );
        assert!(second_edits.is_empty());

        // 2. Existing `env:` with unrelated keys and custom flags preserves them.
        let doc = nondestructive::yaml::from_slice(
            "name: CI\nenv:\n  CARGO_TERM_COLOR: always\n  RUSTFLAGS: --cfg tokio_unstable\njobs:\n  test:\n    steps:\n      - run: cargo test\n",
        )
        .unwrap();
        let mut edits = edits::Edits::default();
        assert!(check_env_deny_warnings(doc.as_ref().as_mapping().unwrap(), &mut edits).is_none());

        let updated = edited_workflow(Path::new("ci.yml"), &doc, &edits).unwrap();
        let reparsed = nondestructive::yaml::from_slice(updated.to_string()).unwrap();
        let env = reparsed
            .as_ref()
            .as_mapping()
            .unwrap()
            .get("env")
            .unwrap()
            .as_mapping()
            .unwrap();
        assert_eq!(
            env.get("CARGO_TERM_COLOR").unwrap().as_str(),
            Some("always")
        );
        assert_eq!(
            env.get("RUSTFLAGS").unwrap().as_str(),
            Some("--cfg tokio_unstable -D warnings")
        );
        assert_eq!(
            env.get("RUSTDOCFLAGS").unwrap().as_str(),
            Some("-D warnings")
        );

        // 3. Existing `env:` with RUSTFLAGS already denying warnings only inserts RUSTDOCFLAGS.
        let doc = nondestructive::yaml::from_slice(
            "name: CI\nenv:\n  RUSTFLAGS: -Dwarnings\njobs:\n  test:\n    steps:\n      - run: cargo test\n",
        )
        .unwrap();
        let mut edits = edits::Edits::default();
        assert!(check_env_deny_warnings(doc.as_ref().as_mapping().unwrap(), &mut edits).is_none());
        assert_eq!(edits.changes().count(), 1);

        let updated = edited_workflow(Path::new("ci.yml"), &doc, &edits).unwrap();
        let reparsed = nondestructive::yaml::from_slice(updated.to_string()).unwrap();
        let env = reparsed
            .as_ref()
            .as_mapping()
            .unwrap()
            .get("env")
            .unwrap()
            .as_mapping()
            .unwrap();
        assert_eq!(env.get("RUSTFLAGS").unwrap().as_str(), Some("-Dwarnings"));
        assert_eq!(
            env.get("RUSTDOCFLAGS").unwrap().as_str(),
            Some("-D warnings")
        );

        // 4. Non-mapping `env:` reports its id rather than panicking.
        let doc = nondestructive::yaml::from_slice("name: CI\nenv: invalid\njobs: {}\n").unwrap();
        let mut edits = edits::Edits::default();
        assert!(check_env_deny_warnings(doc.as_ref().as_mapping().unwrap(), &mut edits).is_some());
        assert!(edits.is_empty());

        // 5. Missing `jobs:` falls back to appending `env:` at the end with a leading blank line.
        let doc = nondestructive::yaml::from_slice("name: CI\non:\n  push: {}\n").unwrap();
        let mut edits = edits::Edits::default();
        assert!(check_env_deny_warnings(doc.as_ref().as_mapping().unwrap(), &mut edits).is_none());
        let updated = edited_workflow(Path::new("ci.yml"), &doc, &edits).unwrap();
        assert_eq!(
            updated.to_string(),
            "name: CI\non:\n  push: {}\n\nenv:\n  RUSTFLAGS: -D warnings\n  RUSTDOCFLAGS: -D warnings\n"
        );

        // 6. Spaced workflow with blank lines between top-level sections keeps blank lines around `env:`.
        let doc = nondestructive::yaml::from_slice(
            "name: CI\n\non:\n  push: {}\n\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - run: cargo test\n",
        )
        .unwrap();
        let mut edits = edits::Edits::default();
        assert!(check_env_deny_warnings(doc.as_ref().as_mapping().unwrap(), &mut edits).is_none());
        let updated = edited_workflow(Path::new("ci.yml"), &doc, &edits).unwrap();
        assert_eq!(
            updated.to_string(),
            "name: CI\n\non:\n  push: {}\n\nenv:\n  RUSTFLAGS: -D warnings\n  RUSTDOCFLAGS: -D warnings\n\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - run: cargo test\n"
        );
    }

    #[test]
    fn ci_rust_build_scoping() {
        let feats = HashSet::new();

        // Non-Rust / pages workflow has no cargos.
        let pages = parse_cargos(
            &["trug build -c site/Trug.toml --release --locked --public-url /kick/"],
            &feats,
        );
        assert!(!pages.iter().any(Cargo::is_ci_rust_build));

        // Release-only workflow is skipped.
        let release = parse_cargos(&["cargo build --release"], &feats);
        assert!(!release.iter().any(Cargo::is_ci_rust_build));

        // Format-only workflow is skipped.
        let fmt_only = parse_cargos(&["cargo fmt --check --all"], &feats);
        assert!(!fmt_only.iter().any(Cargo::is_ci_rust_build));

        // Standard CI Rust commands (build, check, test, clippy, doc) are included.
        for cmd in [
            "cargo build --workspace",
            "cargo check --lib",
            "cargo test --all-features",
            "cargo clippy --workspace --all-targets",
            "cargo doc --no-deps",
            "cargo rustdoc -- -D warnings",
        ] {
            let cargos = parse_cargos(&[cmd], &feats);
            assert!(cargos.iter().any(Cargo::is_ci_rust_build), "{cmd}");
        }
    }

    #[test]
    fn manual_deny_warnings_detection_and_removal() {
        // Basic forms with dangling `--` removed.
        assert_eq!(
            remove_manual_deny_warnings(
                "cargo clippy --workspace --all-features --all-targets -- -D warnings"
            ),
            Some("cargo clippy --workspace --all-features --all-targets".into())
        );
        assert_eq!(
            remove_manual_deny_warnings("cargo clippy --all-targets -- -Dwarnings"),
            Some("cargo clippy --all-targets".into())
        );
        assert_eq!(
            remove_manual_deny_warnings("cargo clippy --all-targets -- --deny warnings"),
            Some("cargo clippy --all-targets".into())
        );
        assert_eq!(
            remove_manual_deny_warnings("cargo clippy --all-targets -- --deny=warnings"),
            Some("cargo clippy --all-targets".into())
        );

        // Keeps `--` and other flags when additional arguments remain.
        assert_eq!(
            remove_manual_deny_warnings(
                "cargo clippy --all-targets -- -D warnings -W clippy::pedantic"
            ),
            Some("cargo clippy --all-targets -- -W clippy::pedantic".into())
        );
        assert_eq!(
            remove_manual_deny_warnings(
                "cargo clippy --all-targets -- -A clippy::needless_return -D warnings"
            ),
            Some("cargo clippy --all-targets -- -A clippy::needless_return".into())
        );

        // Preserves GitHub expressions in cargo args while stripping `-D warnings`.
        assert_eq!(
            remove_manual_deny_warnings(
                "cargo clippy --features ${{ matrix.feature }} -- -D warnings"
            ),
            Some("cargo clippy --features ${{ matrix.feature }}".into())
        );

        // Leaves non-warnings lint flags untouched.
        assert_eq!(
            remove_manual_deny_warnings("cargo clippy --all-targets -- -D clippy::all"),
            None
        );
        assert_eq!(
            remove_manual_deny_warnings("cargo clippy --all-targets -- -W clippy::pedantic"),
            None
        );
        assert_eq!(
            remove_manual_deny_warnings("cargo clippy --all-targets"),
            None
        );

        // Composes cleanly with inserting `--all-features`.
        let with_all = insert_cargo_flag(
            "cargo clippy --workspace --all-targets -- -D warnings",
            "--all-features",
        );
        assert_eq!(
            remove_manual_deny_warnings(&with_all),
            Some("cargo clippy --workspace --all-targets --all-features".into())
        );

        // Only clippy / rustc / rustdoc accept compiler flags after `--`.
        let feats = HashSet::new();
        let clippy = parse_cargos(&["cargo clippy -- -D warnings"], &feats);
        assert!(clippy[0].accepts_compiler_flags_after_sep());
        assert!(clippy[0].manual_deny_warnings);

        let rustdoc = parse_cargos(&["cargo rustdoc -- -D warnings"], &feats);
        assert!(rustdoc[0].accepts_compiler_flags_after_sep());
        assert!(rustdoc[0].manual_deny_warnings);

        let test_cmd = parse_cargos(&["cargo test -- -D warnings"], &feats);
        assert!(!test_cmd[0].accepts_compiler_flags_after_sep());

        let run_cmd = parse_cargos(&["cargo run -- -D warnings"], &feats);
        assert!(!run_cmd[0].accepts_compiler_flags_after_sep());

        // Matrix-evaluated args are detected by `has_manual_deny_warnings`.
        let mut tree = Tree::new();
        tree.insert(["matrix", "args"], "--all-targets -- -D warnings");
        let args = evaluate_args(Eval::new(&tree), "cargo clippy ${{ matrix.args }}");
        assert!(has_manual_deny_warnings(&args));
    }

    #[test]
    fn msrv_builds_ignored_in_feature_combos_and_checked_for_lib_all_features() {
        let feats = features();

        // An MSRV job running `cargo build --lib --all-features` is ignored by
        // feature-combo coverage (so standard mode does not complain when no
        // other job does `--lib` builds) and passes its own MSRV check.
        let mut msrv_ok = parse_cargos(&["cargo build --lib --all-features"], &feats);
        msrv_ok[0].msrv = true;
        assert_eq!(
            check_feature_combos(&feats, &msrv_ok, &FeatureCheckOptions::default()),
            FeatureComboReport::default()
        );

        // An MSRV job missing `--all-features` or `--lib` (without feature-combo
        // flags) is flagged in `msrv_bad_builds` and still does not trigger
        // feature-combo checks.
        let mut msrv_bad =
            parse_cargos(&["cargo build --lib", "cargo build --all-features"], &feats);
        for c in &mut msrv_bad {
            c.msrv = true;
        }
        let report = check_feature_combos(&feats, &msrv_bad, &FeatureCheckOptions::default());
        assert!(!report.missing_empty);
        assert!(!report.missing_all);
        assert!(report.uncovered.is_empty());
        assert!(report.non_lib_feature_combos.is_empty());
        assert!(report.non_lib_missing_all_features.is_empty());
        assert_eq!(
            report.msrv_bad_builds,
            vec!["cargo build --lib", "cargo build --all-features"]
        );

        // When an MSRV job runs feature-combination builds and there is no
        // regular non-MSRV `--lib` build, flag both the bad MSRV builds and the
        // missing regular feature-combo coverage.
        let mut msrv_combos = parse_cargos(
            &[
                "cargo build --lib",
                "cargo build --lib --no-default-features",
                "cargo build --lib --all-features",
                "cargo build --lib --no-default-features --features std",
            ],
            &feats,
        );
        for c in &mut msrv_combos {
            c.msrv = true;
        }
        let report = check_feature_combos(&feats, &msrv_combos, &FeatureCheckOptions::default());
        assert!(report.missing_empty);
        assert!(report.missing_all);
        assert_eq!(report.uncovered, vec!["serde", "std", "yaml"]);
        assert_eq!(
            report.msrv_bad_builds,
            vec![
                "cargo build --lib",
                "cargo build --lib --no-default-features",
                "cargo build --lib --no-default-features --features std",
            ]
        );

        // On a crate with no features, `cargo build --lib` in MSRV is valid,
        // while `cargo build` (missing `--lib`) is flagged.
        let no_feats = HashSet::new();
        let mut msrv_no_feats_ok = parse_cargos(&["cargo build --lib"], &no_feats);
        msrv_no_feats_ok[0].msrv = true;
        assert_eq!(
            check_feature_combos(
                &no_feats,
                &msrv_no_feats_ok,
                &FeatureCheckOptions::default()
            ),
            FeatureComboReport::default()
        );

        let mut msrv_no_feats_bad = parse_cargos(&["cargo build"], &no_feats);
        msrv_no_feats_bad[0].msrv = true;
        let report = check_feature_combos(
            &no_feats,
            &msrv_no_feats_bad,
            &FeatureCheckOptions::default(),
        );
        assert_eq!(report.msrv_bad_builds, vec!["cargo build"]);

        // An MSRV build does not satisfy `--all-features` for non-MSRV feature-combo jobs.
        let mut mixed = parse_cargos(
            &[
                "cargo build --lib --all-features",
                "cargo check --lib --no-default-features",
                "cargo check --lib --no-default-features --features std,yaml,serde",
            ],
            &feats,
        );
        mixed[0].msrv = true;
        let report = check_feature_combos(&feats, &mixed, &FeatureCheckOptions::default());
        assert!(report.missing_all);
        assert!(report.msrv_bad_builds.is_empty());
    }

    #[test]
    fn required_features_adjusts_minimal_and_uncovered_checks() {
        let feats: HashSet<String> = ["alloc", "std", "serde"]
            .into_iter()
            .map(String::from)
            .collect();

        let opts = FeatureCheckOptions {
            required_features: vec!["alloc".into()],
            ..FeatureCheckOptions::default()
        };

        // Satisfied when minimal build uses `--no-default-features --features alloc`
        // and optional features `std` and `serde` are covered alongside `alloc`.
        let cargos = parse_cargos(
            &[
                "cargo check --lib --no-default-features --features alloc",
                "cargo check --lib --no-default-features --features alloc,std",
                "cargo check --lib --no-default-features --features alloc,serde",
                "cargo check --lib --all-features",
            ],
            &feats,
        );
        assert_eq!(
            check_feature_combos(&feats, &cargos, &opts),
            FeatureComboReport {
                command: "check",
                ..FeatureComboReport::default()
            }
        );

        // Bare `--no-default-features` does NOT satisfy required_features = ["alloc"],
        // and `alloc` itself is not listed as an uncovered optional feature.
        let cargos = parse_cargos(
            &[
                "cargo check --lib --no-default-features",
                "cargo check --lib --all-features",
            ],
            &feats,
        );
        let report = check_feature_combos(&feats, &cargos, &opts);
        assert!(report.missing_empty);
        assert!(!report.missing_all);
        assert_eq!(report.uncovered, vec!["serde", "std"]);

        // Crate with one required feature and one optional feature only needs
        // minimal (`alloc`) + `--all-features`.
        let two_feats: HashSet<String> = ["alloc", "std"].into_iter().map(String::from).collect();
        let cargos = parse_cargos(
            &[
                "cargo check --lib --no-default-features --features alloc",
                "cargo check --lib --all-features",
            ],
            &two_feats,
        );
        assert_eq!(
            check_feature_combos(&two_feats, &cargos, &opts),
            FeatureComboReport {
                command: "check",
                ..FeatureComboReport::default()
            }
        );

        // Crate where all features are required only needs `--all-features`.
        let one_feat: HashSet<String> = ["alloc"].into_iter().map(String::from).collect();
        let cargos = parse_cargos(&["cargo check --lib --all-features"], &one_feat);
        assert_eq!(
            check_feature_combos(&one_feat, &cargos, &opts),
            FeatureComboReport {
                command: "check",
                ..FeatureComboReport::default()
            }
        );
    }

    #[test]
    fn msrv_edits_deduplicate_instead_of_repeating_all_features() {
        let feats: HashSet<String> = ["futures_rs", "parking_lot"]
            .into_iter()
            .map(String::from)
            .collect();

        let parse_msrv_job = |yaml_src: &str| {
            let doc = nondestructive::yaml::from_slice(yaml_src).unwrap();
            let steps = doc
                .as_ref()
                .as_mapping()
                .unwrap()
                .get("jobs")
                .unwrap()
                .as_mapping()
                .unwrap()
                .get("msrv")
                .unwrap()
                .as_mapping()
                .unwrap()
                .get("steps")
                .unwrap()
                .as_sequence()
                .unwrap();
            let steps_id = steps.id();
            let mut cargos = Vec::new();
            for step in steps.iter() {
                let mapping = step.as_mapping().unwrap();
                let Some(run_val) = mapping.get("run") else {
                    continue;
                };
                let raw = run_val.as_str().unwrap();
                let args = evaluate_args(Eval::empty(), raw);
                if let RunIdentity::Cargo(mut cargo) = identify_command(raw, &args, &feats) {
                    cargo.job_id = "msrv".into();
                    cargo.steps_id = Some(steps_id);
                    cargo.step_id = Some(step.id());
                    cargo.run_id = Some(run_val.id());
                    cargo.msrv = true;
                    cargo.single_command_run = true;
                    cargo.single_literal_run = true;
                    cargos.push(cargo);
                }
            }
            (doc, cargos)
        };

        // 1. Existing `--lib --all-features` step is kept; redundant MSRV builds
        // are removed rather than rewritten into duplicates.
        let (doc, cargos) = parse_msrv_job(
            "jobs:\n  msrv:\n    runs-on: ubuntu-latest\n    steps:\n    - uses: actions/checkout@v7\n    - uses: dtolnay/rust-toolchain@1.95\n    - run: cargo build --workspace --lib\n    - run: cargo build --workspace --lib --no-default-features\n    - run: cargo build --workspace --lib --all-features\n    - run: cargo build --workspace --lib --no-default-features --features futures_rs\n    - run: cargo build --workspace --lib --no-default-features --features parking_lot\n",
        );
        let mut edits = edits::Edits::default();
        let mut edited_ids = HashSet::new();
        let mut rewritten_runs = HashMap::new();
        let mut fixed_msrv = HashSet::new();
        stage_msrv_edits(
            &feats,
            &cargos,
            &mut edits.for_lint(lints::CI_FEATURE_COMBOS),
            &mut edited_ids,
            &mut rewritten_runs,
            &mut fixed_msrv,
        );
        let updated = edited_workflow(Path::new("ci.yml"), &doc, &edits).unwrap();
        assert_eq!(
            updated.to_string(),
            "jobs:\n  msrv:\n    runs-on: ubuntu-latest\n    steps:\n    - uses: actions/checkout@v7\n    - uses: dtolnay/rust-toolchain@1.95\n    - run: cargo build --workspace --lib --all-features\n"
        );

        // 2. When no `--lib --all-features` step exists yet, rewrite the first
        // one and remove the remaining redundant steps.
        let (doc, cargos) = parse_msrv_job(
            "jobs:\n  msrv:\n    runs-on: ubuntu-latest\n    steps:\n    - run: cargo build --workspace --lib\n    - run: cargo build --workspace --lib --no-default-features\n    - run: cargo build --workspace --lib --no-default-features --features futures_rs\n",
        );
        let mut edits = edits::Edits::default();
        let mut edited_ids = HashSet::new();
        let mut rewritten_runs = HashMap::new();
        let mut fixed_msrv = HashSet::new();
        stage_msrv_edits(
            &feats,
            &cargos,
            &mut edits.for_lint(lints::CI_FEATURE_COMBOS),
            &mut edited_ids,
            &mut rewritten_runs,
            &mut fixed_msrv,
        );
        let updated = edited_workflow(Path::new("ci.yml"), &doc, &edits).unwrap();
        assert_eq!(
            updated.to_string(),
            "jobs:\n  msrv:\n    runs-on: ubuntu-latest\n    steps:\n    - run: cargo build --workspace --lib --all-features\n"
        );

        // 3. Distinct package builds are each rewritten without removing one another.
        let (doc, cargos) = parse_msrv_job(
            "jobs:\n  msrv:\n    runs-on: ubuntu-latest\n    steps:\n    - run: cargo build -p foo\n    - run: cargo build -p bar\n",
        );
        let mut edits = edits::Edits::default();
        let mut edited_ids = HashSet::new();
        let mut rewritten_runs = HashMap::new();
        let mut fixed_msrv = HashSet::new();
        stage_msrv_edits(
            &feats,
            &cargos,
            &mut edits.for_lint(lints::CI_FEATURE_COMBOS),
            &mut edited_ids,
            &mut rewritten_runs,
            &mut fixed_msrv,
        );
        let updated = edited_workflow(Path::new("ci.yml"), &doc, &edits).unwrap();
        assert_eq!(
            updated.to_string(),
            "jobs:\n  msrv:\n    runs-on: ubuntu-latest\n    steps:\n    - run: cargo build -p foo --lib --all-features\n    - run: cargo build -p bar --lib --all-features\n"
        );
    }

    /// Stage a fix for a job made up of the given `run` steps, returning the
    /// resulting workflow and the commands which were considered fixed.
    fn fix_job(runs: &[&str], features: &HashSet<String>, msrv: bool) -> (String, HashSet<String>) {
        let mut source = String::from("jobs:\n  test:\n    steps:\n");

        for run in runs {
            source.push_str(&format!("    - run: {run}\n"));
        }

        let doc = nondestructive::yaml::from_slice(&source).unwrap();
        let jobs = doc.as_ref().as_mapping().unwrap().get("jobs").unwrap();
        let job = jobs.as_mapping().unwrap().get("test").unwrap();
        let steps = job.as_mapping().unwrap().get("steps").unwrap();
        let steps = steps.as_sequence().unwrap();
        let mut cargos = Vec::new();

        for step in steps.iter() {
            let run = step.as_mapping().unwrap().get("run").unwrap();
            let raw = run.as_str().unwrap();
            let args = evaluate_args(Eval::empty(), raw);

            if let RunIdentity::Cargo(mut cargo) = identify_command(raw, &args, features) {
                cargo.job_id = "test".into();
                cargo.steps_id = Some(steps.id());
                cargo.step_id = Some(step.id());
                cargo.run_id = Some(run.id());
                cargo.msrv = msrv;
                cargo.single_command_run = true;
                cargo.single_literal_run = !raw.contains("${{") && split_redirects(raw).is_some();
                cargos.push(cargo);
            }
        }

        let mut edits = edits::Edits::default();
        let mut edited_ids = HashSet::new();
        let mut rewritten_runs = HashMap::new();
        let mut fixed = HashSet::new();

        if msrv {
            stage_msrv_edits(
                features,
                &cargos,
                &mut edits.for_lint(lints::CI_FEATURE_COMBOS),
                &mut edited_ids,
                &mut rewritten_runs,
                &mut fixed,
            );
        } else {
            stage_non_lib_combo_edits(
                &cargos,
                &mut edits.for_lint(lints::CI_NON_LIB_FEATURE_COMBOS_FIX),
                &mut edited_ids,
                &mut rewritten_runs,
                &mut fixed,
            );
        }

        let updated = edited_workflow(Path::new("ci.yml"), &doc, &edits).unwrap();
        (updated.to_string(), fixed)
    }

    fn job(runs: &[&str]) -> String {
        let mut out = String::from("jobs:\n  test:\n    steps:\n");

        for run in runs {
            out.push_str(&format!("    - run: {run}\n"));
        }

        out
    }

    #[test]
    fn msrv_edits_replace_target_selections_with_lib() {
        let commands = [
            "cargo build --all-targets",
            "cargo build --all-targets --lib",
            "cargo build --bins --lib",
            "cargo build --lib --bin foo --example=bar --test baz --benches",
            "cargo build '--all-targets' \"--lib\"",
        ];

        for (features, expected) in [
            (HashSet::new(), "cargo build --lib"),
            (features(), "cargo build --lib --all-features"),
        ] {
            for command in commands {
                let (updated, fixed) = fix_job(&[command], &features, true);
                assert_eq!(updated, job(&[expected]), "{command}");
                assert!(fixed.contains(command), "{command}");

                let cargos = parse_cargos(&[expected], &features);
                assert!(cargos.iter().all(|c| c.lib), "{expected}");

                let (updated, fixed) = fix_job(&[expected], &features, true);
                assert_eq!(updated, job(&[expected]));
                assert!(fixed.is_empty());
            }
        }

        let (updated, _) = fix_job(
            &["cargo build -p foo --release --all-targets -- --tests"],
            &HashSet::new(),
            true,
        );
        assert_eq!(
            updated,
            job(&["cargo build -p foo --release --lib -- --tests"])
        );

        let (updated, _) = fix_job(
            &["cargo build --lib", "cargo build --all-targets --lib"],
            &HashSet::new(),
            true,
        );
        assert_eq!(updated, job(&["cargo build --lib"]));
    }

    #[test]
    fn msrv_edits_leave_target_selections_from_expressions() {
        let command = "cargo build ${{ matrix.targets }}";
        let (updated, fixed) = fix_job(&[command], &HashSet::new(), true);
        assert_eq!(updated, job(&[command]));
        assert!(fixed.is_empty());
    }

    #[test]
    fn non_lib_combo_edits_replace_target_selections_with_lib() {
        for command in [
            "cargo check --all-targets --features std",
            "cargo check --all-targets --lib --features std",
            "cargo check --bins --lib --features std",
        ] {
            let (updated, fixed) = fix_job(&[command], &features(), false);
            let expected = "cargo check --features std --lib";
            assert_eq!(updated, job(&[expected]), "{command}");
            assert!(fixed.contains(command), "{command}");

            let (updated, fixed) = fix_job(&[expected], &features(), false);
            assert_eq!(updated, job(&[expected]));
            assert!(fixed.is_empty());
        }
    }

    #[test]
    fn inserted_flags_are_not_repeated() {
        assert_eq!(
            insert_cargo_flag("cargo build --lib", "--lib"),
            "cargo build --lib"
        );
        assert_eq!(
            insert_cargo_flag("cargo clippy -- --lib", "--lib"),
            "cargo clippy --lib -- --lib"
        );
    }

    #[test]
    fn cargo_arguments_end_at_pipes_and_redirects() {
        for (command, args, rest) in [
            ("cargo test", "cargo test", ""),
            (
                "cargo test 2>&1 | tee test.log",
                "cargo test",
                " 2>&1 | tee test.log",
            ),
            ("cargo test >log", "cargo test", " >log"),
            ("cargo test>>log", "cargo test", ">>log"),
            ("cargo test &>log", "cargo test", " &>log"),
            ("cargo test |& tee log", "cargo test", " |& tee log"),
            ("cargo test <input", "cargo test", " <input"),
            ("cargo test || true", "cargo test", " || true"),
            ("cargo test # all of them", "cargo test", " # all of them"),
            ("cargo test -j2>log", "cargo test -j2", ">log"),
            (
                "cargo test -- --skip 'a|b' \">c\" d\\|e",
                "cargo test -- --skip 'a|b' \">c\" d\\|e",
                "",
            ),
            (
                "cargo test ${{ matrix.a || '>' }} | tee log",
                "cargo test ${{ matrix.a || '>' }}",
                " | tee log",
            ),
        ] {
            assert_eq!(split_redirects(command), Some((args, rest)), "{command}");
        }
    }

    #[test]
    fn flags_are_inserted_ahead_of_pipes_and_redirects() {
        for (command, expected) in [
            (
                "cargo test 2>&1 | tee test.log",
                "cargo test --all-features 2>&1 | tee test.log",
            ),
            ("cargo test >log", "cargo test --all-features >log"),
            (
                "cargo test -- --nocapture | tee log",
                "cargo test --all-features -- --nocapture | tee log",
            ),
            (
                "cargo test | grep --all-features",
                "cargo test --all-features | grep --all-features",
            ),
            (
                "cargo test -- --skip 'a|b'",
                "cargo test --all-features -- --skip 'a|b'",
            ),
        ] {
            assert_eq!(insert_cargo_flag(command, "--all-features"), expected);
        }

        assert_eq!(
            replace_targets_with_lib("cargo build --all-targets | grep --tests x"),
            "cargo build --lib | grep --tests x"
        );
        assert_eq!(
            replace_feature_flags_with_all("cargo test --features std | cut -F 1"),
            "cargo test --all-features | cut -F 1"
        );
        assert_eq!(
            remove_manual_deny_warnings("cargo clippy -- -D warnings 2>&1 | tee log"),
            Some("cargo clippy 2>&1 | tee log".into())
        );
        assert_eq!(
            remove_manual_deny_warnings("cargo clippy | grep -- -Dwarnings"),
            None
        );

        let cargos = parse_cargos(&["cargo build | grep --lib"], &features());
        assert!(cargos.iter().all(|c| !c.lib));
    }

    #[test]
    fn commands_with_unknown_argument_ends_are_not_edited() {
        for command in [
            "cargo build \"--all-targets | tee log",
            "cargo build -p $(cat name) --all-targets",
            "cargo build -p \"$(cat \"a|b\")\" --all-targets",
            "cargo build -p `cat name` --all-targets",
        ] {
            assert_eq!(split_redirects(command), None, "{command}");

            let (updated, fixed) = fix_job(&[command], &features(), true);
            assert_eq!(updated, job(&[command]));
            assert!(fixed.is_empty(), "{command}");
        }
    }

    /// Check a job called `test` with the given lines in a package with
    /// `rust-version = "1.90"`, returning the edited lines and what is reported.
    fn check_job(lines: &str) -> (String, Vec<String>) {
        const RUNS_ON: &str = "    runs-on: ubuntu-latest\n";

        let (updated, reported) = check_job_with(&format!("{RUNS_ON}{lines}"));
        (updated.strip_prefix(RUNS_ON).unwrap().to_owned(), reported)
    }

    /// Like [`check_job`], but for the lines of the whole job.
    fn check_job_with(lines: &str) -> (String, Vec<String>) {
        const HEAD: &str = "jobs:\n  test:\n";

        let doc = nondestructive::yaml::from_slice(format!("{HEAD}{lines}")).unwrap();
        let jobs = doc.as_ref().as_mapping().unwrap().get("jobs").unwrap();
        let job = jobs.as_mapping().unwrap().get("test").unwrap();
        let job = job.as_mapping().unwrap();
        let job = build_job(
            "test",
            job,
            &HashSet::new(),
            &[],
            &RunDefaults::default(),
            Eval::empty(),
        )
        .unwrap();

        let mut actions = Actions::default();
        actions.check("actions-rs/toolchain", &ActionsRsToolchainActionsCheck);
        actions.latest("actions/checkout", "v5");
        actions.latest("owner/repo/.github/workflows/test.yml", "v2");
        actions.deny("bad/action", Some("it is bad"));

        let mut edits = edits::Edits::default();
        let mut errors = Vec::new();

        JobChecks {
            doc: &doc,
            actions: &actions,
            rust_version: Some(RustVersion::new(1, 90)),
            edits: &mut edits,
            errors: &mut errors,
        }
        .check(&job)
        .unwrap();

        let mut reported = Vec::new();
        reported.extend(edits.changes().map(|change| change.reason().to_owned()));
        reported.extend(errors.iter().map(|error| match error {
            WorkflowError::Error { name, reason } => format!("{name}: {reason}"),
        }));

        let updated = edited_workflow(Path::new("ci.yml"), &doc, &edits).unwrap();
        let updated = updated.to_string();
        (updated.strip_prefix(HEAD).unwrap().to_owned(), reported)
    }

    #[test]
    fn matrix_toolchains_are_updated_in_the_matrix() {
        let (updated, reported) = check_job(
            r#"    strategy:
      matrix:
        rust: ["1.80", stable, 1.70]
    steps:
    - uses: dtolnay/rust-toolchain@${{matrix.rust}}
    - uses: actions/checkout@v4
    - uses: bad/action@v1
    - run: cargo test
      if: matrix.rust == '1.80'
"#,
        );

        assert_eq!(
            updated,
            r#"    strategy:
      matrix:
        rust: ['1.90', stable]
    steps:
    - uses: dtolnay/rust-toolchain@${{matrix.rust}}
    - uses: actions/checkout@v5
    - uses: bad/action@v1
    - run: cargo test
      if: "matrix.rust == '1.90'"
"#
        );

        assert_eq!(
            reported,
            [
                "build.test.strategy.matrix.rust: Found rust version `1.80` but expected `1.90`",
                "build.test.strategy.matrix.rust: Found rust version `1.70` but expected `1.90`, which is already in the matrix",
                "Outdated action: got `v4` but expected `v5`",
                "Outdated matrix.rust condition: got `1.80` but expected `1.90`",
                "bad/action@v1: it is bad",
            ]
        );
    }

    #[test]
    fn updated_matrix_entries_are_not_duplicated() {
        for (matrix, expected) in [
            ("rust: ['1.80', '1.90']", "rust: ['1.90']"),
            // Unquoted, this is the number 1.9.
            ("rust: ['1.80', 1.90]", "rust: ['1.90', 1.90]"),
            ("rust: [stable, beta]", "rust: [stable, beta]"),
            (
                "{rust: ['1.80', 1.90], v: [3.10, 0x10], flag: [False, ~], include: [{v: 1.0}]}",
                "{rust: ['1.90', 1.90], v: [3.10, 0x10], flag: [False, ~], include: [{v: 1.0}]}",
            ),
            (
                "rust: ['${{ env.MSRV || 1.80 }}', stable]",
                "rust: ['${{ env.MSRV || 1.80 }}', stable]",
            ),
            (
                "include: [{rust: '1.80', os: a}, {rust: '1.85', os: b}, {os: a, rust: '1.70'}]",
                "include: [{rust: '1.90', os: a}, {rust: '1.90', os: b}]",
            ),
            (
                "rust:\n        - '1.80'\n        - '1.85'\n        - stable",
                "rust:\n        - '1.90'\n        - stable",
            ),
            // Entries which refer to a version follow it.
            (
                "{rust: ['1.80', stable], os: [a, b], exclude: [{rust: '1.80', os: a}], include: [{rust: '1.80', x: y}]}",
                "{rust: ['1.90', stable], os: [a, b], exclude: [{rust: '1.90', os: a}], include: [{rust: '1.90', x: y}]}",
            ),
            (
                "{rust: ['1.80', '1.85'], os: [a, b], exclude: [{rust: '1.80', os: a}, {rust: '1.85', os: a}]}",
                "{rust: ['1.90'], os: [a, b], exclude: [{rust: '1.90', os: a}]}",
            ),
            // The version which is left isn't excluded for `a`.
            (
                "{rust: ['1.80', '1.90'], os: [a, b], exclude: [{rust: '1.80', os: a}]}",
                "{rust: ['1.90'], os: [a, b], exclude: [{rust: '1.80', os: a}]}",
            ),
            (
                "{rust: ['1.90'], os: [a, b], exclude: [{rust: '1.80', os: a}]}",
                "{rust: ['1.90'], os: [a, b], exclude: [{rust: '1.80', os: a}]}",
            ),
        ] {
            let job = |matrix| format!("    strategy:\n      matrix:\n        {matrix}\n");
            assert_eq!(check_job(&job(matrix)).0, job(expected), "{matrix}");
        }
    }

    #[test]
    fn reusable_workflows_are_checked() {
        let strategy = |rust| format!("    strategy:\n      matrix:\n        rust: ['{rust}']\n");

        let (updated, reported) = check_job_with(&format!(
            "    uses: owner/repo/.github/workflows/test.yml@v1\n{}",
            strategy("1.80")
        ));

        assert_eq!(
            updated,
            format!(
                "    uses: owner/repo/.github/workflows/test.yml@v2\n{}",
                strategy("1.90")
            )
        );
        assert_eq!(reported.len(), 2, "{reported:?}");

        let (_, reported) = check_job_with("    uses: bad/action@v1\n");
        assert_eq!(reported, ["bad/action@v1: it is bad"]);

        let local = "    uses: ./.github/workflows/test.yml\n";
        assert_eq!(check_job_with(local), (local.to_owned(), Vec::new()));
    }

    #[test]
    fn literal_toolchains_are_updated() {
        let (updated, reported) = check_job(
            "    strategy:\n      matrix:\n        os: [a, b]\n    steps:\n    - uses: dtolnay/rust-toolchain@1.80\n",
        );

        assert!(updated.ends_with("- uses: dtolnay/rust-toolchain@1.90\n"));
        assert_eq!(reported.len(), 1);
    }

    #[test]
    fn replacing_actions_rs_toolchain_keeps_inputs() {
        for (step, expected) in [
            (
                r#"actions-rs/toolchain@v1
      with:
        toolchain: stable
        profile: minimal
        components: clippy, rustfmt
        target: wasm32-unknown-unknown
        override: true
"#,
                r#"dtolnay/rust-toolchain@stable
      with:
        components: clippy, rustfmt
        targets: wasm32-unknown-unknown
"#,
            ),
            (
                r#"actions-rs/toolchain@v1
      with:
        toolchain: ${{ matrix.rust }}
        target: ${{ matrix.target }}
        default: true
        components: clippy
"#,
                r#"dtolnay/rust-toolchain@master
      with:
        toolchain: ${{ matrix.rust }}
        targets: ${{ matrix.target }}
        components: clippy
"#,
            ),
            (
                r#"actions-rs/toolchain@v1
      with:
        toolchain: nightly-2024-01-01
        override: true
"#,
                r#"dtolnay/rust-toolchain@master
      with:
        toolchain: nightly-2024-01-01
"#,
            ),
            (
                r#"actions-rs/toolchain@v1
      with:
        toolchain: "1.91"
        override: true
"#,
                "dtolnay/rust-toolchain@1.91\n",
            ),
            (
                "actions-rs/toolchain@v1\n      with: {toolchain: beta, target: a, override: true}\n",
                "dtolnay/rust-toolchain@beta\n      with: {targets: a}\n",
            ),
            (
                "actions-rs/toolchain@v1\n",
                "dtolnay/rust-toolchain@stable\n",
            ),
        ] {
            let job = |step| format!("    steps:\n    - uses: {step}    - run: cargo test\n");
            assert_eq!(check_job(&job(step)).0, job(expected), "{step}");
        }
    }

    #[test]
    fn expressions_in_actions_rs_toolchain_are_only_reported() {
        let job = "    strategy:\n      matrix:\n        v: [v1, v2]\n    steps:\n    - uses: actions-rs/toolchain@${{ matrix.v }}\n      with:\n        toolchain: stable\n";
        let (updated, reported) = check_job(job);

        assert_eq!(updated, job);
        assert_eq!(
            reported,
            ["actions-rs/toolchain@v1: there are better alternatives"]
        );
    }
}
