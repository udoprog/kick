use std::borrow::Cow;
use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::rc::Rc;

use fanfare::Scope;

use crate::error::{Context, Message, Result};

use crate::config::Os;
use crate::rstr::{RStr, RString};
use crate::workflows::{Eval, Tree};

use super::{Run, RunOn, Schedule, ScheduleOutputs, Session, SessionConfig};

struct StackEntry {
    name: Option<Rc<RStr>>,
    tree: Tree,
    id: Option<Rc<RStr>>,
    main: VecDeque<Schedule>,
    pre: VecDeque<Schedule>,
    post: VecDeque<Schedule>,
    outputs: Option<ScheduleOutputs>,
}

/// What the scheduler came to.
pub(super) enum Next {
    Run(Box<Run>),
    /// A step which there is nothing to run for.
    Skipped {
        name: String,
        reason: Cow<'static, str>,
    },
}

pub(super) struct Scheduler {
    /// Where what is scheduled runs.
    run_on: RunOn,
    /// The system which that is.
    os: Os,
    /// Main queue of schedules to seed the scheduler.
    queue: VecDeque<Schedule>,
    /// Stack of tasks being executed.
    stack: Vec<StackEntry>,
    /// Environment variables which have been written to `$GITHUB_ENV`.
    env: BTreeMap<String, RString>,
    /// Paths which have been written to `$GITHUB_PATH`, the latest one last.
    paths: Vec<OsString>,
}

impl Scheduler {
    pub(super) fn new(run_on: RunOn, os: Os) -> Self {
        Self {
            run_on,
            os,
            queue: VecDeque::new(),
            stack: Vec::new(),
            env: BTreeMap::new(),
            paths: Vec::new(),
        }
    }

    /// Get a complete id of the thing being scheduled.
    pub(super) fn id(&self, separator: &str, tail: Option<&RStr>) -> Option<RString> {
        let mut it = self.stack.iter().flat_map(|e| e.id.as_deref()).chain(tail);

        let first = it.next()?;

        let mut o = RString::with_capacity(first.len());
        o.push_rstr(first);

        for step in it {
            o.push_rstr(separator);
            o.push_rstr(step);
        }

        Some(o)
    }

    /// Get the current name of the thing being scheduled.
    pub(super) fn name(&self, separator: &str, tail: Option<&RStr>) -> Option<RString> {
        let mut it = self
            .stack
            .iter()
            .flat_map(|e| e.name.as_deref())
            .chain(tail);

        let first = it.next()?;

        let mut o = RString::with_capacity(first.len());

        o.push_rstr(first);

        for step in it {
            o.push_rstr(separator);
            o.push_rstr(step);
        }

        Some(o)
    }

    /// Push back a schedule onto the main queue.
    pub(super) fn push_back(&mut self, schedule: Schedule) {
        self.queue.push_back(schedule);
    }

    pub(super) fn paths(&self) -> &[OsString] {
        &self.paths
    }

    pub(super) fn tree(&self) -> &Tree {
        self.stack.last().map(|e| &e.tree).unwrap_or_default()
    }

    pub(super) fn env_mut(&mut self) -> &mut BTreeMap<String, RString> {
        &mut self.env
    }

    pub(super) fn paths_mut(&mut self) -> &mut Vec<OsString> {
        &mut self.paths
    }

    pub(super) fn tree_mut(&mut self) -> Option<&mut Tree> {
        Some(&mut self.stack.last_mut()?.tree)
    }

    fn next_schedule(&mut self) -> Result<Option<Schedule>> {
        loop {
            let Some(e) = self.stack.last_mut() else {
                return Ok(self.queue.pop_front());
            };

            if let Some(item) = e.pre.pop_front() {
                return Ok(Some(item));
            }

            if let Some(item) = e.main.pop_front() {
                return Ok(Some(item));
            }

            if let Some(item) = e.post.pop_front() {
                // Defer running post action.
                self.queue.push_back(item);
                continue;
            };

            let e = self.stack.pop().context(Message::MissingStackEntry)?;

            // Without an id there is nothing which can refer to the outputs.
            if let (Some(o), Some(id)) = (e.outputs, e.id) {
                let raw_env = BTreeMap::new();
                let env = o.env.on(self.run_on, &self.os).with_written(&self.env);
                let (env, _) = env.extend_with(&e.tree, &raw_env);

                let id = id.to_exposed();
                let eval = Eval::new(&env.tree);

                let mut values = BTreeMap::new();

                for (key, value) in o.outputs.as_ref() {
                    let value = eval.eval(value);
                    let value = value.with_context(|| Message::StepOutputEval {
                        key: key.clone(),
                        id: id.to_string(),
                    })?;
                    values.insert(key.clone(), value.into_owned());
                }

                let tree = self.tree_mut().context(Message::MissingSchedulerTree)?;
                tree.insert_prefix(["steps", id.as_ref(), "outputs"], values);
            }
        }
    }

    /// The next run, after the preparations it needs, which are shown with
    /// `scope`.
    pub(super) fn advance(
        &mut self,
        scope: &Scope,
        config: &SessionConfig<'_, '_>,
        session: &mut Session,
    ) -> Result<Option<Next>> {
        while let Some(schedule) = self.next_schedule()? {
            schedule.prepare(session);

            // This will take care to synchronize any actions which are needed
            // to advance the scheduler.
            let remediations = session.prepare(scope, config, Eval::empty())?;

            if !remediations.is_empty() {
                if !config.fix {
                    remediations.print(scope, config);
                    return Err(Message::PrepareCommandsNeedsFix.into());
                }

                remediations.apply(scope, config)?;
            }

            match schedule {
                Schedule::Group(g) => {
                    self.stack.push(StackEntry {
                        name: g.name,
                        tree: Tree::new(),
                        id: g.id,
                        main: g.steps.iter().cloned().collect(),
                        pre: VecDeque::new(),
                        post: VecDeque::new(),
                        outputs: g.outputs,
                    });
                }
                Schedule::BasicCommand(command) => {
                    let run = command.build();
                    return Ok(Some(Next::Run(Box::new(run))));
                }
                Schedule::StaticSetup(setup) => {
                    let run = setup.build();
                    return Ok(Some(Next::Run(Box::new(run))));
                }
                Schedule::NodeAction(node) => {
                    let run = node.build(&self.env, self.run_on, &self.os)?;
                    return Ok(Some(Next::Run(Box::new(run))));
                }
                Schedule::Run(run) => {
                    let run = run.build(self.tree(), &self.env, self.run_on, &self.os)?;
                    return Ok(Some(Next::Run(Box::new(run))));
                }
                Schedule::Use(u) => {
                    let uses = u.uses().to_owned();
                    let group = u.build(
                        config,
                        self.tree(),
                        &self.env,
                        session.runners(),
                        self.run_on,
                        &self.os,
                    )?;

                    if let Some(reason) = group.skipped {
                        let name = self.name(" › ", Some(&uses));
                        let name = name.map(|name| name.to_string()).unwrap_or_default();
                        return Ok(Some(Next::Skipped { name, reason }));
                    }

                    self.env.extend(group.written);

                    let e = self
                        .stack
                        .last_mut()
                        .context(Message::MissingStackEntryForUse)?;

                    for run in group.pre {
                        e.pre.push_back(run);
                    }

                    for run in group.main.into_iter().rev() {
                        e.main.push_front(run);
                    }

                    for run in group.post.into_iter().rev() {
                        e.post.push_front(run);
                    }
                }
            }
        }

        Ok(None)
    }

    /// Insert new outputs with an associated id.
    pub(super) fn insert_new_outputs(
        &mut self,
        id: &str,
        values: impl IntoIterator<Item = (String, RString)>,
    ) -> Result<()> {
        let tree = self.tree_mut().context(Message::MissingSchedulerTree)?;
        tree.insert_prefix(["steps", id, "outputs"], values);
        Ok(())
    }
}
