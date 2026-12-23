use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::Path;
use std::rc::Rc;

use crate::error::{Context, Error, Message, Result};

use crate::config::Os;
use crate::process::OsArg;
use crate::rstr::{RStr, RString};
use crate::workflows::{Eval, Step, Tree, Unset};

use super::env::eval_step;
use super::{
    ActionConfig, ActionRunner, ActionRunners, Env, Interpreter, Run, RunOn, Session,
    SessionConfig, StepEnv, Uses,
};

/// Schedule outputs.
#[derive(Clone)]
pub(super) struct ScheduleOutputs {
    pub(super) env: Env,
    pub(super) outputs: Rc<BTreeMap<String, String>>,
}

#[derive(Clone)]
pub(super) struct ScheduleGroup {
    pub(super) name: Option<Rc<RStr>>,
    pub(super) id: Option<Rc<RStr>>,
    pub(super) steps: Rc<[Schedule]>,
    pub(super) outputs: Option<ScheduleOutputs>,
}

impl ScheduleGroup {
    /// Construct a schedule group.
    pub(super) fn new(name: Option<Rc<RStr>>, id: Option<Rc<RStr>>, steps: Rc<[Schedule]>) -> Self {
        Self {
            name,
            id,
            steps,
            outputs: None,
        }
    }

    /// Modify outputs of the group.
    pub(super) fn with_outputs(mut self, outputs: Option<ScheduleOutputs>) -> Self {
        self.outputs = outputs;
        self
    }
}

/// A scheduled action.
#[derive(Clone)]
pub(super) enum Schedule {
    Group(ScheduleGroup),
    BasicCommand(ScheduleBasicCommand),
    StaticSetup(ScheduleStaticSetup),
    NodeAction(ScheduleNodeAction),
    Run(ScheduleRun),
    Use(ScheduleUse),
}

impl Schedule {
    /// Add a preparation which matches the given schedule.
    ///
    /// A group adds every action used by its steps, including those of nested
    /// groups, so that they are synchronized together before the group runs.
    pub(super) fn prepare(&self, session: &mut Session) {
        match self {
            Schedule::Use(u) => {
                let uses = Uses::parse(u.uses()).with_context(|| Message::BadActionUse {
                    id: u.uses().to_exposed().into_owned(),
                });

                match uses {
                    Ok(uses) => {
                        if let UseKind::Run = UseKind::new(&uses) {
                            session.actions_mut().insert_action(uses.to_action());
                        }
                    }
                    Err(error) => {
                        let key = u.uses().to_exposed().into_owned();
                        session.runners.insert_error(key, error);
                    }
                }
            }
            Schedule::Group(g) => {
                for step in g.steps.iter() {
                    step.prepare(session);
                }
            }
            _ => {}
        }
    }
}

/// Add jobs from a workflows, matrix, and associated steps.
///
/// If the action `c` which the steps are part of is skipped, so is every step.
/// Every step gets `env`, unless it sets the same variables itself.
pub(super) fn build_steps(
    batch: &SessionConfig<'_, '_>,
    c: Option<&ActionConfig<'_>>,
    id: Option<&Rc<RStr>>,
    name: Option<&RStr>,
    steps: &[Rc<Step>],
    runner: Option<&ActionRunner>,
    env: &StepEnv,
) -> Result<Schedule> {
    let env = Env::new(batch, runner, c, env)?;
    let skipped = c.and_then(ActionConfig::skipped);

    let mut group = Vec::new();

    if !steps.is_empty() {
        for step in steps {
            let mut env = env.clone();

            if !step.tree.is_empty() {
                let tree = env.tree.with_extended(&step.tree);
                env = env.with_tree(Rc::new(tree));
            }

            if let Some(run) = &step.run {
                group.push(Schedule::Run(ScheduleRun::new(
                    Rc::from(run.as_str()),
                    step.clone(),
                    skipped,
                    env.clone(),
                )));
            }

            if let Some(uses) = &step.uses {
                group.push(Schedule::Use(ScheduleUse::new(
                    uses.clone(),
                    step.clone(),
                    skipped,
                    env.clone(),
                )));
            }
        }
    }

    let outputs = runner
        .zip(c)
        .and_then(|(runner, c)| runner.outputs(c, &env));

    let group = ScheduleGroup::new(name.map(RStr::as_rc), id.cloned(), group.into());
    Ok(Schedule::Group(group.with_outputs(outputs)))
}

#[derive(Clone)]
pub(crate) struct ScheduleBasicCommand {
    command: OsArg,
    args: Vec<OsArg>,
}

impl ScheduleBasicCommand {
    pub(super) fn new<C, A>(command: C, args: A) -> Self
    where
        C: Into<OsArg>,
        A: IntoIterator<Item: Into<OsArg>>,
    {
        Self {
            command: command.into(),
            args: args.into_iter().map(Into::into).collect(),
        }
    }

    pub(super) fn build(self) -> Run {
        Run::command(self.command, self.args)
    }
}

#[derive(Clone)]
pub(crate) struct ScheduleNodeAction {
    name: RString,
    /// What later steps find the outputs under, if they can.
    id: Option<Rc<RStr>>,
    path: Rc<Path>,
    node_version: u64,
    skipped: Option<String>,
    env: Env,
    condition: Option<String>,
}

impl ScheduleNodeAction {
    pub(crate) fn new(
        name: RString,
        path: Rc<Path>,
        node_version: u64,
        skipped: Option<&str>,
        env: Env,
        condition: Option<String>,
    ) -> Self {
        Self {
            name,
            id: None,
            path,
            node_version,
            skipped: skipped.map(str::to_owned),
            env,
            condition,
        }
    }

    pub(super) fn with_id(mut self, id: Option<Rc<RStr>>) -> Self {
        self.id = id;
        self
    }

    pub(super) fn build(
        self,
        written: &BTreeMap<String, RString>,
        run_on: RunOn,
        os: &Os,
    ) -> Result<Run> {
        let env = self.env.on(run_on, os).with_written(written);
        let eval = Eval::new(&env.tree);
        let skipped = skip_reason(self.skipped, self.condition.as_deref(), eval)?;

        let run = Run::node(self.node_version, self.path)
            .with_id(self.id)
            .with_name(Some(self.name))
            .with_skipped(skipped)
            .with_env(env.build_os_env());

        Ok(env.decorate(run))
    }
}

#[derive(Clone)]
pub(super) struct ScheduleStaticSetup {
    command: &'static str,
    name: &'static str,
    args: Vec<RString>,
    skipped: Option<String>,
    env: Rc<StepEnv>,
}

impl ScheduleStaticSetup {
    pub(super) fn new(
        command: &'static str,
        name: &'static str,
        args: Vec<RString>,
        skipped: Option<String>,
        env: Rc<StepEnv>,
    ) -> Self {
        Self {
            command,
            name,
            args,
            skipped,
            env,
        }
    }

    pub(super) fn build(self) -> Run {
        let env = self.env.values.iter();
        let env = env.map(|(k, v)| (k.clone(), OsArg::from(v))).collect();

        Run::command(self.command, self.args)
            .with_env(env)
            .with_name(Some(self.name))
            .with_skipped(self.skipped)
    }
}

#[derive(Clone)]
pub(crate) struct ScheduleRun {
    script: Rc<str>,
    step: Rc<Step>,
    skipped: Option<String>,
    env: Env,
}

impl ScheduleRun {
    pub(super) fn new(script: Rc<str>, step: Rc<Step>, skipped: Option<&str>, env: Env) -> Self {
        Self {
            script,
            step,
            skipped: skipped.map(str::to_owned),
            env,
        }
    }

    pub(super) fn build(
        self,
        parent: &Tree,
        written: &BTreeMap<String, RString>,
        run_on: RunOn,
        os: &Os,
    ) -> Result<Run> {
        let env = self.env.on(run_on, os).with_written(written);
        let (env, skipped) = enter_step(env, parent, &self.step, self.skipped)?;
        let eval = Eval::new(&env.tree);
        let is_skipped = skipped.is_some();

        let script = eval_step(eval, &self.script, is_skipped)?;

        // The shell of a step which is skipped might not be supported.
        let interpreter = match &self.step.shell {
            Some(shell) if !is_skipped => {
                to_interpreter(&eval.eval(shell).context(Message::WorkflowEvalExpr)?)?
            }
            _ => Interpreter::Bash { pipefail: false },
        };

        let name = self
            .step
            .name
            .as_ref()
            .map(|v| eval_step(eval, v, is_skipped))
            .transpose()?;

        let working_directory = self
            .step
            .working_directory
            .as_ref()
            .map(|v| Ok::<_, Error>(eval_step(eval, v, is_skipped)?.into_owned()))
            .transpose()?;

        let run = Run::script(script.as_ref(), interpreter)
            .with_id(self.step.id.clone())
            .with_name(name.as_deref())
            .with_env(env.build_os_env())
            .with_skipped(skipped)
            .with_working_directory(working_directory);

        Ok(env.decorate(run))
    }
}

fn to_interpreter(shell: &RStr) -> Result<Interpreter> {
    match shell.to_exposed().as_ref() {
        // GitHub only sets `pipefail` for steps which ask for bash.
        "bash" => Ok(Interpreter::Bash { pipefail: true }),
        "sh" => Ok(Interpreter::Sh),
        "powershell" => Ok(Interpreter::Powershell),
        "pwsh" => Ok(Interpreter::Pwsh),
        "python" => Ok(Interpreter::Command(split_command("python {0}".as_ref()))),
        _ if shell.as_raw().contains("{0}") => Ok(Interpreter::Command(split_command(shell))),
        _ => Err(Message::UnsupportedShell {
            shell: shell.to_string(),
        }
        .into()),
    }
}

/// Split a command at whitespace like GitHub does. Double quotes keep what they
/// surround together, and are only part of it if escaped with a backslash.
fn split_command(command: &RStr) -> Rc<[RString]> {
    let mut words = Vec::new();
    let mut word = None::<RString>;
    let mut quoted = false;
    let mut it = command.as_raw().chars().peekable();

    while let Some(c) = it.next() {
        match c {
            c if c.is_whitespace() && !quoted => words.extend(word.take()),
            '"' => {
                quoted = !quoted;
                word.get_or_insert_default();
            }
            '\\' if it.next_if_eq(&'"').is_some() => word.get_or_insert_default().push('"'),
            c => word.get_or_insert_default().push(c),
        }
    }

    words.extend(word);
    words.into()
}

/// Get the environment of a step, and why it is skipped if it is.
///
/// A variable which can't be evaluated is only an error if the step runs, or if
/// its condition might depend on the variable.
fn enter_step(
    env: Env,
    parent: &Tree,
    step: &Step,
    skipped: Option<String>,
) -> Result<(Env, Option<String>)> {
    // What only a step which is skipped reads is of no interest, unless it is
    // its condition.
    let unset = env.tree.unset().cloned().filter(|_| skipped.is_none());
    let of_env = Unset::default();

    let env = env.with_unset(Some(of_env.clone()));
    let (env, errors) = env.extend_with(parent, &step.env);
    let env = env.with_unset(unset.clone());

    let condition = step.condition.as_deref();

    let mut words = condition
        .unwrap_or_default()
        .split(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '-' | '*'));

    let is_needed = skipped.is_none()
        && words.any(|word| word == "*" || errors.iter().any(|(key, _)| key == word));

    let skipped = skip_reason(skipped, condition, Eval::new(&env.tree));

    if let Some((_, error)) = errors.into_iter().next()
        && (is_needed || !matches!(skipped, Ok(Some(_))))
    {
        return Err(error).context(Message::WorkflowEvalExpr);
    }

    let skipped = skipped?;

    if skipped.is_some() {
        return Ok((env.with_unset(None), skipped));
    }

    if let Some(unset) = unset {
        unset.extend(&of_env);
    }

    Ok((env, skipped))
}

/// Why a step is skipped, if it is.
///
/// The condition doesn't matter if the step is already `skipped`, since it is
/// then part of an action which is.
fn skip_reason(
    skipped: Option<String>,
    condition: Option<&str>,
    eval: &Eval,
) -> Result<Option<String>> {
    if skipped.is_some() {
        return Ok(skipped);
    }

    let Some(condition) = condition else {
        return Ok(None);
    };

    Ok((!eval.test(condition).context(Message::WorkflowEvalExpr)?)
        .then(|| format!("if: {condition}")))
}

/// How kick goes about an action.
enum UseKind {
    /// The action is fetched and run.
    Run,
    /// The action is never run, and why.
    Skip(&'static str),
    /// `dtolnay/rust-toolchain`, which kick does itself.
    DtolnayToolchain,
    /// `actions-rs/toolchain`, which kick does itself.
    ActionsRsToolchain,
}

impl UseKind {
    fn new(uses: &Uses<'_>) -> Self {
        let repository = uses.repository();

        match (&*repository.to_exposed(), &*uses.repo.to_exposed()) {
            _ if uses.is_in_directory() => Self::Run,
            ("dtolnay/rust-toolchain", _) => Self::DtolnayToolchain,
            ("actions-rs/toolchain", _) => Self::ActionsRsToolchain,
            (_, "checkout") => Self::Skip("already in the checkout"),
            (_, "rust-toolchain") => Self::Skip("the installed toolchain is used"),
            _ => Self::Run,
        }
    }
}

#[derive(Clone)]
pub(crate) struct ScheduleUse {
    uses: Rc<RStr>,
    step: Rc<Step>,
    skipped: Option<String>,
    inputs: BTreeMap<String, RString>,
    env: Env,
}

impl ScheduleUse {
    pub(super) fn new(uses: Rc<RStr>, step: Rc<Step>, skipped: Option<&str>, env: Env) -> Self {
        Self {
            uses,
            step,
            skipped: skipped.map(str::to_owned),
            inputs: BTreeMap::new(),
            env,
        }
    }

    /// Set inputs which are passed to the action as they are, in addition to
    /// those of the step.
    pub(super) fn with_inputs(mut self, inputs: BTreeMap<String, RString>) -> Self {
        self.inputs = inputs;
        self
    }

    /// Get what this scheduled use is using.
    pub(super) fn uses(&self) -> &RStr {
        &self.uses
    }

    pub(super) fn build(
        self,
        batch: &SessionConfig<'_, '_>,
        parent: &Tree,
        written: &BTreeMap<String, RString>,
        runners: &ActionRunners,
        run_on: RunOn,
        os: &Os,
    ) -> Result<RunGroup> {
        let env = self.env.on(run_on, os).with_written(written);
        let (env, skipped) = enter_step(env, parent, &self.step, self.skipped)?;
        let eval = Eval::new(&env.tree);
        let is_skipped = skipped.is_some();

        let id = self.step.id.as_ref();

        let mut main = Vec::new();
        let mut pre = Vec::new();
        let mut post = Vec::new();

        let uses_exposed = self.uses.to_exposed();

        if let Some(error) = runners.error(&uses_exposed) {
            let Some(reason) = skipped else {
                return Err(error.clone().into());
            };

            return Ok(RunGroup {
                main,
                pre,
                post,
                skipped: Some(Cow::Owned(reason)),
                written: BTreeMap::new(),
            });
        }

        let mut with = self
            .step
            .with
            .iter()
            .map(|(k, v)| Ok((k.clone(), eval_step(eval, v, is_skipped)?.into_owned())))
            .collect::<Result<BTreeMap<_, _>>>()?;

        with.extend(self.inputs);

        let uses = Uses::parse(&self.uses)?;
        let kind = UseKind::new(&uses);
        let mut skipped_use = None;
        let mut written = BTreeMap::new();

        if let UseKind::Skip(reason) = kind {
            skipped_use = Some(Cow::Borrowed(reason));
        } else if let Some(toolchain) = rust_toolchain(&kind, uses.version, &with) {
            let env = env.step_env.clone();
            written = install_toolchain(&toolchain, id, skipped, env, &mut main);
        } else {
            let c = ActionConfig::new(os, self.uses.as_ref())
                .repo_from_name()
                .with_run_on(run_on)
                .with_id(id)
                .with_skipped(skipped.as_ref())
                .with_inputs(with)
                .with_env(env.step_env.as_ref().clone());

            let steps = runners.build(batch, &c)?;

            main.push(steps.main);
            pre.extend(steps.pre);
            post.extend(steps.post);
        }

        Ok(RunGroup {
            main,
            pre,
            post,
            skipped: skipped_use,
            written,
        })
    }
}

pub(super) struct RunGroup {
    pub(super) main: Vec<Schedule>,
    pub(super) pre: Vec<Schedule>,
    pub(super) post: Vec<Schedule>,
    /// Why there is nothing to run, if kick never runs the action or doesn't
    /// know what it would have run.
    pub(super) skipped: Option<Cow<'static, str>>,
    /// Environment variables for every later step of the job, as if they had
    /// been written to `$GITHUB_ENV`.
    pub(super) written: BTreeMap<String, RString>,
}

struct RustToolchain<'a> {
    version: &'a RStr,
    components: Option<Cow<'a, RStr>>,
    targets: Option<Cow<'a, RStr>>,
}

/// Schedule the installation of a toolchain.
///
/// Returns the environment variables it sets for the later steps of the job.
fn install_toolchain(
    toolchain: &RustToolchain<'_>,
    id: Option<&Rc<RStr>>,
    skipped: Option<String>,
    env: Rc<StepEnv>,
    main: &mut Vec<Schedule>,
) -> BTreeMap<String, RString> {
    // NB: The toolchain is selected for the later steps of the job through
    // their environment rather than with `rustup default`, which would change
    // the default toolchain of the machine for good.
    let mut written = BTreeMap::new();

    if skipped.is_none() {
        written.insert(
            String::from("RUSTUP_TOOLCHAIN"),
            toolchain.version.to_owned(),
        );
    }

    let mut args = vec![
        RString::from("toolchain"),
        RString::from("install"),
        toolchain.version.to_owned(),
    ];

    if let Some(c) = toolchain.components.as_deref() {
        args.push(RString::from("-c"));
        args.push(RString::from(c));
    }

    if let Some(t) = toolchain.targets.as_deref() {
        args.push(RString::from("-t"));
        args.push(RString::from(t));
    }

    args.extend([
        RString::from("--profile"),
        RString::from("minimal"),
        RString::from("--no-self-update"),
    ]);

    let group = [Schedule::StaticSetup(ScheduleStaticSetup::new(
        "rustup",
        "install toolchain",
        args,
        skipped,
        env,
    ))];

    main.push(Schedule::Group(ScheduleGroup::new(
        Some(RStr::new("rust toolchain (builtin)").as_rc()),
        id.cloned(),
        Rc::from(group),
    )));

    written
}

/// What an action which installs a toolchain is asked for.
fn rust_toolchain<'a>(
    kind: &UseKind,
    version: &'a RStr,
    with: &'a BTreeMap<String, RString>,
) -> Option<RustToolchain<'a>> {
    let (version, targets) = match kind {
        UseKind::DtolnayToolchain => (version, "targets"),
        UseKind::ActionsRsToolchain => (RStr::new("stable"), "target"),
        UseKind::Run | UseKind::Skip(..) => return None,
    };

    Some(RustToolchain {
        version: with.get("toolchain").map_or(version, RString::as_rstr),
        components: with.get("components").map(|v| split_join(v, ',', ',')),
        targets: with.get(targets).map(|v| split_join(v, ',', ',')),
    })
}

fn split_join(value: &RStr, split: char, join: char) -> Cow<'_, RStr> {
    let Some((head, tail)) = value.split_once(split) else {
        return Cow::Borrowed(value.trim());
    };

    let mut out = RString::with_capacity(value.len());
    out.push_rstr(head.trim());
    let mut current = tail;

    while let Some((head, tail)) = current.split_once(split) {
        out.push(join);
        out.push_rstr(head.trim());
        current = tail;
    }

    out.push(join);
    out.push_rstr(current.trim());
    Cow::Owned(out)
}
