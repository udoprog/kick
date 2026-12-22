#[cfg(test)]
mod tests;

mod fns;
use self::fns::lookup_function;

mod eval;
mod grammar;
mod lexer;
mod parsing;

mod unset;
pub(crate) use self::unset::Unset;

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fmt;
use std::fs;
use std::mem::take;
use std::path::PathBuf;
use std::rc::Rc;
use std::str;

use crate::error::{Context, Message, Result};
use bstr::ByteSlice;
use nondestructive::yaml;
use relative_path::{RelativePath, RelativePathBuf};
use syntree::Span;

use crate::ctxt::Ctxt;
use crate::model::Repo;
use crate::rstr::{RStr, RString};
use crate::shell::Shell;

use self::eval::{EvalError, Expr};

static EMPTY_TREE: Tree = Tree::new();

type CustomFunction = for<'m> fn(&Span<u32>, &[Expr<'m>]) -> Result<Expr<'m>, eval::EvalError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(non_camel_case_types)]
enum Syntax {
    Number,
    Bool,
    Null,
    Ident,
    Star,
    Comma,
    Dot,
    Not,
    Eq,
    Neq,
    And,
    Or,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
    SingleString,
    DoubleString,
    Whitespace,
    Operator,
    // `(`.
    OpenParen,
    // `)`.
    CloseParen,
    // `${{`.
    OpenExpr,
    // `}}`.
    CloseExpr,
    // A lookup expression `<ident> [<dot> <ident>]*`.
    Lookup,
    // A function call.
    Function,
    // A unary operation.
    Unary,
    // A binary operation.
    Binary,
    // Precedence group.
    Group,
    // Enf of file.
    Eof,
    // An error.
    Error,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ExprError {
    NoExpressions(Box<str>),
    MultipleExpressions(Box<str>),
    EvalError(eval::EvalError, Box<str>),
    SynTree(syntree::Error),
    FormatError,
}

impl From<syntree::Error> for ExprError {
    fn from(e: syntree::Error) -> Self {
        Self::SynTree(e)
    }
}

impl fmt::Display for ExprError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            ExprError::NoExpressions(ref source) => write!(f, "No expressions: {source}"),
            ExprError::MultipleExpressions(ref source) => {
                write!(f, "Multiple expressions: {source}")
            }
            ExprError::EvalError(ref e, ref source) => {
                write!(f, "Evaluation error: {e}: `{source}`")
            }
            ExprError::SynTree(..) => write!(f, "Syntax tree error"),
            ExprError::FormatError => write!(f, "Failed to format expression"),
        }
    }
}

impl std::error::Error for ExprError {
    #[inline]
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match *self {
            ExprError::SynTree(ref e) => Some(e),
            _ => None,
        }
    }
}

pub(crate) struct WorkflowManifests<'a, 'cx> {
    cx: &'a Ctxt<'cx>,
    path: RelativePathBuf,
    files: BTreeMap<String, String>,
}

impl<'a, 'cx> WorkflowManifests<'a, 'cx> {
    /// Open the workflows directory in the specified repo.
    pub(crate) fn new(cx: &'a Ctxt<'cx>, repo: &Repo) -> Result<Self> {
        let path = workflows_dir(repo);
        let files = workflow_files(cx, repo)?;
        Ok(Self { cx, path, files })
    }

    /// Get ids of existing workflows.
    pub(crate) fn ids(&self) -> impl Iterator<Item = &str> {
        self.files.keys().map(String::as_str)
    }

    /// Open existing workflows.
    pub(crate) fn workflows(&self) -> impl Iterator<Item = Result<WorkflowManifest<'a, 'cx>>> + '_ {
        self.ids().flat_map(|id| self.open(id).transpose())
    }

    /// Return the path of a workflow, which for one that doesn't exist is where
    /// it is expected to be.
    pub(crate) fn path(&self, id: &str) -> RelativePathBuf {
        match self.files.get(id) {
            Some(name) => self.path.join(name),
            None => self.path.join(format!("{id}.yml")),
        }
    }

    /// Open a workflow by id.
    pub(crate) fn open(&self, id: &str) -> Result<Option<WorkflowManifest<'a, 'cx>>> {
        let path = self.path(id);
        let p = self.cx.to_path(&path);

        let Some(bytes) = self.cx.read_path(&p)? else {
            return Ok(None);
        };

        let doc = yaml::from_slice(bytes).with_context(|| Message::ReadingYaml(p))?;

        Ok(Some(WorkflowManifest {
            cx: self.cx,
            id: id.to_owned(),
            path,
            doc,
        }))
    }
}

pub(crate) fn build_job(
    id: &str,
    value: yaml::Mapping<'_>,
    ignore: &HashSet<String>,
    filter: &[(String, String)],
    eval: &Eval,
) -> Result<Job> {
    let tree = eval.tree().clone().with_own_unset();
    let eval = Eval::new(&tree);

    let name = value.get("name").and_then(|v| v.as_str());

    let kind = match value.get("uses").and_then(|v| Some((v.id(), v.as_str()?))) {
        Some((uses_id, uses)) => JobKind::Reusable {
            uses: uses.to_owned(),
            uses_id,
            matrices: build_matrices(&value, ignore, filter, eval)?,
        },
        None => JobKind::Steps {
            steps_id: value
                .get("steps")
                .and_then(|steps| steps.as_sequence())
                .map(|steps| steps.id()),
            matrices: build_steps(&value, name, ignore, filter, eval)?,
        },
    };

    let mut matrix_sequences = BTreeMap::new();

    if let Some(matrix) = value
        .get("strategy")
        .and_then(|s| s.as_mapping())
        .and_then(|s| s.get("matrix"))
        .and_then(|m| m.as_mapping())
    {
        for (key, value) in matrix {
            if let (Ok(key), Some(seq)) = (str::from_utf8(key), value.as_sequence()) {
                matrix_sequences.insert(key.to_owned(), seq.id());
            }
        }
    }

    Ok(Job {
        id: id.to_owned(),
        name: name.map(str::to_owned),
        matrix_sequences,
        kind,
    })
}

/// Build the steps of a job for each of its matrices.
fn build_steps(
    value: &yaml::Mapping<'_>,
    name: Option<&str>,
    ignore: &HashSet<String>,
    filter: &[(String, String)],
    eval: &Eval,
) -> Result<Vec<(Matrix, Steps)>> {
    let runs_on = value
        .get("runs-on")
        .filter(|runs_on| !runs_on.is_null())
        .context(Message::WorkflowMissingRunsOn)?;

    let mut matrices = Vec::new();

    for matrix in build_matrices(value, ignore, filter, eval)? {
        let tree = eval.tree().with_prefix(["matrix"], matrix.matrix.clone());
        let tree = tree.with_own_unset();
        let eval = Eval::new(&tree);

        let (steps, step_mappings, tree) = load_steps(value, eval)?;
        let eval = Eval::new(&tree);

        let steps = Steps {
            runs_on: build_runs_on(eval, runs_on).context(Message::WorkflowKey {
                name: String::from("runs-on"),
            })?,
            name: name
                .map(|name| eval.eval(name).context(Message::WorkflowEvalExpr))
                .transpose()?
                .map(Cow::into_owned),
            env: tree.children(["env"]),
            unset: tree.unset.clone().unwrap_or_default(),
            steps,
            step_mappings,
        };

        matrices.push((matrix, steps));
    }

    Ok(matrices)
}

/// Build `runs-on`, which is a label, a list of them, or a mapping with a
/// `group` and `labels`.
fn build_runs_on(eval: &Eval, value: yaml::Value<'_>) -> Result<RunsOn> {
    let value = value.resolve_alias().unwrap_or(value);

    let Some(mapping) = value.as_mapping() else {
        return Ok(RunsOn {
            group: None,
            labels: build_labels(eval, value)?,
        });
    };

    let key = |name: &str| Message::WorkflowKey {
        name: name.to_owned(),
    };

    let group = match get_text(&mapping, "group")? {
        Some(group) => {
            let group = eval.eval(&group).context(Message::WorkflowEvalExpr);
            Some(group.with_context(|| key("group"))?.into_owned())
        }
        None => None,
    };

    let labels = match mapping.get("labels") {
        Some(labels) => build_labels(eval, labels).with_context(|| key("labels"))?,
        None => Vec::new(),
    };

    Ok(RunsOn { group, labels })
}

fn build_labels(eval: &Eval, value: yaml::Value<'_>) -> Result<Vec<RString>> {
    let value = value.resolve_alias().unwrap_or(value);
    let mut labels = Vec::new();

    if let Some(sequence) = value.as_sequence() {
        for value in sequence {
            if let Some(label) = value_to_text(value)? {
                let label = eval.eval(&label).context(Message::WorkflowEvalExpr)?;
                labels.push(label.into_owned());
            }
        }
    } else if let Some(label) = value_to_text(value)? {
        labels = eval.eval_list(&label).context(Message::WorkflowEvalExpr)?;
    }

    Ok(labels)
}

/// Load steps from the given YAML value.
pub(crate) fn load_steps(
    mapping: &yaml::Mapping<'_>,
    eval: &Eval,
) -> Result<(Vec<Rc<Step>>, Vec<StepMapping>, Rc<Tree>)> {
    let mut steps = Vec::new();
    let mut step_mappings = Vec::new();

    let Some(seq) = mapping.get("steps").and_then(|steps| steps.as_sequence()) else {
        return Ok((steps, step_mappings, Rc::new(eval.tree().clone())));
    };

    let tree = eval
        .tree()
        .with_prefix(["env"], extract_env(eval, mapping)?);

    let tree = Rc::new(tree);
    let eval = Eval::new(tree.as_ref());

    for (index, value) in seq.into_iter().enumerate() {
        let Some(value) = value.as_mapping() else {
            continue;
        };

        let at = || Message::WorkflowStepIndex(index);
        let text = |key| get_text(&value, key).with_context(at);

        let env = extract_text(&value, "env").with_context(at)?;
        let with = extract_text(&value, "with").with_context(at)?;
        let working_directory = text("working-directory")?;

        let mut condition = None;
        let mut condition_mapping = None;

        if let Some(value) = value.get("if") {
            condition = match value.as_any() {
                yaml::Any::Bool(b) => Some(b.to_string()),
                yaml::Any::Number(n) => Some(
                    n.as_raw()
                        .to_str()
                        .context(Message::WorkflowDecodeUtf8)?
                        .to_owned(),
                ),
                yaml::Any::String(s) => {
                    Some(s.to_str().context(Message::WorkflowDecodeUtf8)?.to_owned())
                }
                _ => None,
            };

            condition_mapping = condition.is_some().then(|| value.id());
        }

        let mut uses = None;
        let mut uses_mapping = None;

        if let Some((id, s)) = value.get("uses").and_then(|v| Some((v.id(), v.as_str()?))) {
            uses = Some(eval.eval(s).context(Message::WorkflowEvalExpr)?.as_rc());
            uses_mapping = Some(id);
        }

        let id = text("id")?;
        let id = id
            .as_ref()
            .map(|id| eval.eval(id).context(Message::WorkflowEvalExpr))
            .transpose()?;
        let name = text("name")?;
        let run = text("run")?;
        let run_mapping = value.get("run").filter(|_| run.is_some()).map(|v| v.id());
        let shell = text("shell")?;

        steps.push(Rc::new(Step {
            id: id.map(Cow::into_owned).map(RString::into_rc),
            uses,
            tree: tree.clone(),
            env,
            working_directory,
            condition,
            with,
            name,
            run,
            shell,
        }));

        step_mappings.push(StepMapping {
            id: value.id(),
            condition: condition_mapping,
            uses: uses_mapping,
            run: run_mapping,
            with: value.get("with").and_then(|v| Some(v.as_mapping()?.id())),
        });
    }

    Ok((steps, step_mappings, tree))
}

/// Iterate over all matrices.
fn build_matrices(
    value: &yaml::Mapping<'_>,
    ignore: &HashSet<String>,
    filter: &[(String, String)],
    eval: &Eval,
) -> Result<Vec<Matrix>> {
    let mut matrices = Vec::new();
    let mut included = Vec::new();
    let mut variables = Vec::new();

    'bail: {
        let Some(strategy) = value.get("strategy").and_then(|s| s.as_mapping()) else {
            break 'bail;
        };

        let Some(matrix) = strategy
            .get("matrix")
            .and_then(|matrix| matrix.as_mapping())
        else {
            break 'bail;
        };

        let filter = |key: &str, value: &RStr| {
            let mut has_key = false;

            for (k, v) in filter {
                if k == key {
                    has_key = true;

                    if value.str_eq(v) {
                        return true;
                    }
                }
            }

            !has_key
        };

        for (key, value) in matrix {
            let key = str::from_utf8(key).context(Message::WorkflowBadMatrixKey)?;

            if key == "include" {
                for (index, mapping) in value
                    .as_sequence()
                    .into_iter()
                    .flatten()
                    .flat_map(|v| v.as_mapping())
                    .enumerate()
                {
                    let mut matrix = Matrix::new();

                    for (key, value) in mapping {
                        let id = value.id();
                        let key = str::from_utf8(key).context(Message::WorkflowBadMatrixKey)?;

                        if let Some(sequence) = value.as_sequence() {
                            for value in sequence {
                                let id = value.id();

                                let value = value_as_string(eval, value)?.with_context(|| {
                                    Message::WorkflowIncludeArrayNotScalar {
                                        index,
                                        key: key.to_owned(),
                                    }
                                })?;

                                if filter(key, value.as_ref()) {
                                    matrix.insert_with_id(key, value, id);
                                }
                            }
                        }

                        let value = value_as_string(eval, value)?.with_context(|| {
                            Message::WorkflowIncludeNotScalar {
                                index,
                                key: key.to_owned(),
                            }
                        })?;

                        if filter(key, value.as_ref()) {
                            matrix.insert_with_id(key, value, id);
                        }
                    }

                    included.push(matrix);
                }

                continue;
            }

            if ignore.contains(key) {
                continue;
            }

            let mut values = Vec::new();
            let id = value.id();

            if let Some(sequence) = value.as_sequence() {
                for (index, value) in sequence.iter().enumerate() {
                    let id = value.id();

                    let value = value_as_string(eval, value)?.with_context(|| {
                        Message::WorkflowMatrixArrayNotScalar {
                            key: key.to_owned(),
                            index,
                        }
                    })?;

                    if filter(key, value.as_ref()) {
                        values.push((value, id));
                    }
                }
            }

            if let Some(value) = value_as_string(eval, value)?
                && filter(key, &value)
            {
                values.push((value, id));
            }

            if !values.is_empty() {
                variables.push((key, values));
            }
        }
    };

    if !variables.is_empty() {
        let mut positions = vec![0usize; variables.len()];

        'outer: loop {
            let mut matrix = Matrix::new();

            for (n, &p) in positions.iter().enumerate() {
                let (key, ref values) = variables[n];
                let (ref value, id) = values[p];
                matrix.insert_with_id(key, value, id);
            }

            matrices.push(matrix);

            for (p, (_, values)) in positions.iter_mut().zip(&variables) {
                *p += 1;

                if *p < values.len() {
                    continue 'outer;
                }

                *p = 0;
            }

            break;
        }
    }

    matrices.extend(included);

    if matrices.is_empty() {
        matrices.push(Matrix::new());
    }

    Ok(matrices)
}

fn value_as_string(eval: &Eval, value: yaml::Value<'_>) -> Result<Option<RString>> {
    match value.as_any() {
        yaml::Any::Bool(b) => Ok(Some(RString::from(if b { "true" } else { "false" }))),
        yaml::Any::Number(n) => Ok(Some(RString::from(
            n.as_raw().to_str().context(Message::WorkflowDecodeUtf8)?,
        ))),
        yaml::Any::String(value) => Ok(Some(
            eval.eval(value.to_str().context(Message::WorkflowDecodeUtf8)?)
                .context(Message::WorkflowEvalExpr)?
                .into_owned(),
        )),
        _ => Ok(None),
    }
}

fn extract_env(eval: &Eval, m: &yaml::Mapping<'_>) -> Result<BTreeMap<String, RString>> {
    extract_text(m, "env")?
        .into_iter()
        .map(|(key, value)| {
            let value = eval
                .eval(&value)
                .context(Message::WorkflowEvalExpr)?
                .into_owned();
            Ok((key, value))
        })
        .collect()
}

/// Get every value of the mapping at `name` as text, where null is empty.
fn extract_text(m: &yaml::Mapping<'_>, name: &str) -> Result<BTreeMap<String, String>> {
    let mut values = BTreeMap::new();

    let Some(m) = m.get(name).and_then(|v| v.as_mapping()) else {
        return Ok(values);
    };

    for (key, value) in m {
        let key = str::from_utf8(key).context(Message::WorkflowDecodingKey)?;
        let value = value_to_text(value).with_context(|| Message::WorkflowMappingKey {
            name: name.to_owned(),
            key: key.to_owned(),
        })?;
        values.insert(key.to_owned(), value.unwrap_or_default());
    }

    Ok(values)
}

fn get_text(m: &yaml::Mapping<'_>, name: &str) -> Result<Option<String>> {
    let Some(value) = m.get(name) else {
        return Ok(None);
    };

    value_to_text(value).with_context(|| Message::WorkflowKey {
        name: name.to_owned(),
    })
}

/// Get the text which GitHub turns a value into, or `None` if it is null.
pub(crate) fn value_to_text(value: yaml::Value<'_>) -> Result<Option<String>> {
    let value = value.resolve_alias().unwrap_or(value);

    let found = match value.into_any() {
        yaml::Any::Null => return Ok(None),
        yaml::Any::Bool(b) => return Ok(Some(b.to_string())),
        yaml::Any::Number(n) => {
            return Ok(Some(match n.as_f64() {
                Some(n) => number_to_text(n),
                None => n
                    .as_raw()
                    .to_str()
                    .context(Message::WorkflowDecodeUtf8)?
                    .to_owned(),
            }));
        }
        yaml::Any::String(s) => {
            return Ok(Some(
                s.to_str().context(Message::WorkflowDecodeUtf8)?.to_owned(),
            ));
        }
        yaml::Any::Mapping(..) => "a mapping",
        yaml::Any::Sequence(..) => "a list",
        _ => "something else",
    };

    Err(Message::WorkflowExpectedScalar { found }.into())
}

/// Format a number like GitHub does, which is how .NET formats it with `G15`.
///
/// Notably this means that `3.10` becomes `3.1`.
fn number_to_text(n: f64) -> String {
    const DIGITS: i32 = 15;

    if n.is_nan() {
        return String::from("NaN");
    }

    if n.is_infinite() {
        return String::from(if n > 0.0 { "Infinity" } else { "-Infinity" });
    }

    let trim = |s: &str| {
        if s.contains('.') {
            s.trim_end_matches('0').trim_end_matches('.').to_owned()
        } else {
            s.to_owned()
        }
    };

    let scientific = format!("{n:.14e}");

    let Some((mantissa, exponent)) = scientific
        .split_once('e')
        .and_then(|(m, e)| Some((m, e.parse::<i32>().ok()?)))
    else {
        return n.to_string();
    };

    if exponent > -5
        && exponent < DIGITS
        && let Ok(decimals) = usize::try_from(DIGITS - 1 - exponent)
    {
        return trim(&format!("{n:.decimals$}"));
    }

    let sign = if exponent < 0 { '-' } else { '+' };
    format!("{}E{sign}{:02}", trim(mantissa), exponent.unsigned_abs())
}

pub(crate) struct WorkflowManifest<'a, 'cx> {
    cx: &'a Ctxt<'cx>,
    pub(crate) id: String,
    pub(crate) path: RelativePathBuf,
    pub(crate) doc: yaml::Document,
}

impl WorkflowManifest<'_, '_> {
    /// Get the identifier of the workflow.
    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    /// Iterate over all jobs, whose expressions see what is in `context`.
    pub(crate) fn jobs(
        &self,
        context: &Tree,
        ignore: &HashSet<String>,
        filter: &[(String, String)],
    ) -> Result<Vec<Job>> {
        let Some(mapping) = self.doc.as_ref().as_mapping() else {
            return Err(Message::WorkflowRootNotMapping.into());
        };

        let mut tree = context.clone().with_own_unset();

        if let Some(auth) = self.cx.github_auth()
            && let Some(owned) = RString::redacted(auth.as_secret())
        {
            tree.insert(["github", "token"], &owned);
            tree.insert(["secrets", "GITHUB_TOKEN"], &owned);
        }

        let new_env = extract_env(Eval::new(&tree), &mapping)?;
        tree.insert_prefix(["env"], new_env);

        let eval = Eval::new(&tree);

        let jobs = mapping
            .get("jobs")
            .and_then(|jobs| jobs.as_mapping())
            .into_iter()
            .flatten()
            .flat_map(|(key, job)| Some((key, job.as_mapping()?)));

        let mut outputs = Vec::new();

        for (name, job) in jobs {
            let name = str::from_utf8(name).context(Message::WorkflowDecodingJobName)?;

            outputs.push(build_job(name, job, ignore, filter, eval).with_context(|| {
                Message::WorkflowBuildingJob {
                    name: name.to_owned(),
                }
            })?);
        }

        Ok(outputs)
    }
}

pub(crate) struct Job {
    pub(crate) id: String,
    #[allow(unused)]
    pub(crate) name: Option<String>,
    pub(crate) matrix_sequences: BTreeMap<String, yaml::Id>,
    pub(crate) kind: JobKind,
}

pub(crate) enum JobKind {
    /// A job which runs steps, for each of its matrices.
    Steps {
        steps_id: Option<yaml::Id>,
        matrices: Vec<(Matrix, Steps)>,
    },
    /// A job which calls a reusable workflow.
    Reusable {
        uses: String,
        uses_id: yaml::Id,
        matrices: Vec<Matrix>,
    },
}

impl Job {
    /// The steps of each matrix, of which a job calling a reusable workflow has
    /// none.
    pub(crate) fn steps(&self) -> &[(Matrix, Steps)] {
        match &self.kind {
            JobKind::Steps { matrices, .. } => matrices,
            JobKind::Reusable { .. } => &[],
        }
    }

    pub(crate) fn steps_id(&self) -> Option<yaml::Id> {
        match self.kind {
            JobKind::Steps { steps_id, .. } => steps_id,
            JobKind::Reusable { .. } => None,
        }
    }

    pub(crate) fn matrices(&self) -> impl Iterator<Item = &Matrix> {
        let reusable: &[_] = match &self.kind {
            JobKind::Steps { .. } => &[],
            JobKind::Reusable { matrices, .. } => matrices.as_slice(),
        };

        let steps = self.steps().iter().map(|(matrix, _)| matrix);
        steps.chain(reusable)
    }

    /// Returns `true` if this job defines a `strategy.matrix`.
    pub(crate) fn has_matrix(&self) -> bool {
        !self.matrix_sequences.is_empty()
            || self.matrices().count() > 1
            || self.matrices().any(|matrix| !matrix.is_empty())
    }
}

/// The runner which a job asks for.
#[derive(Debug)]
pub(crate) struct RunsOn {
    pub(crate) group: Option<RString>,
    pub(crate) labels: Vec<RString>,
}

impl fmt::Display for RunsOn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut separator = "";

        if let Some(group) = &self.group {
            write!(f, "group {group}")?;
            separator = ", ";
        }

        for label in &self.labels {
            write!(f, "{separator}{label}")?;
            separator = ", ";
        }

        Ok(())
    }
}

pub(crate) struct Steps {
    pub(crate) runs_on: RunsOn,
    pub(crate) name: Option<RString>,
    /// The environment which the workflow and the job give every step.
    pub(crate) env: BTreeMap<String, RString>,
    /// What was read while loading the job, but isn't set.
    pub(crate) unset: Unset,
    pub(crate) steps: Vec<Rc<Step>>,
    pub(crate) step_mappings: Vec<StepMapping>,
}

pub(crate) struct StepMapping {
    pub(crate) id: yaml::Id,
    pub(crate) condition: Option<yaml::Id>,
    pub(crate) uses: Option<yaml::Id>,
    pub(crate) run: Option<yaml::Id>,
    pub(crate) with: Option<yaml::Id>,
}

#[derive(Default, Debug, Clone)]
pub(crate) struct Step {
    pub(crate) id: Option<Rc<RStr>>,
    pub(crate) uses: Option<Rc<RStr>>,
    pub(crate) tree: Rc<Tree>,
    pub(crate) env: BTreeMap<String, String>,
    pub(crate) working_directory: Option<String>,
    pub(crate) condition: Option<String>,
    pub(crate) with: BTreeMap<String, String>,
    pub(crate) name: Option<String>,
    pub(crate) run: Option<String>,
    pub(crate) shell: Option<String>,
}

#[derive(Default, Clone)]
struct Node {
    value: Option<RString>,
    children: BTreeMap<String, Node>,
}

impl Node {
    const fn new() -> Self {
        Self {
            value: None,
            children: BTreeMap::new(),
        }
    }
}

/// A tree used for variable evaluation.
#[derive(Default, Clone)]
pub(crate) struct Tree {
    root: Node,
    /// Where to keep the names which expressions read but aren't set.
    unset: Option<Unset>,
}

impl Tree {
    /// Construct a new tree.
    pub(crate) const fn new() -> Self {
        Tree {
            root: Node::new(),
            unset: None,
        }
    }

    /// Keep the names which expressions read but aren't set in `unset`.
    pub(crate) fn set_unset(&mut self, unset: Option<Unset>) {
        self.unset = unset;
    }

    /// Where the names which expressions read but aren't set are kept.
    pub(crate) fn unset(&self) -> Option<&Unset> {
        self.unset.as_ref()
    }

    /// Keep what is read from here on apart from the tree this is a clone of.
    fn with_own_unset(mut self) -> Self {
        self.unset = self.unset.as_ref().map(Unset::fork);
        self
    }

    /// Test if the tree is empty.
    pub(crate) fn is_empty(&self) -> bool {
        self.root.value.is_none() && self.root.children.is_empty()
    }

    /// Return a modified clone of the current tree with the given prefix set.
    pub(crate) fn with_prefix<I, V, U>(&self, key: I, vars: V) -> Self
    where
        I: IntoIterator<Item: AsRef<str>>,
        V: IntoIterator<Item = (String, U)>,
        RString: From<U>,
    {
        let mut tree = self.clone();
        tree.insert_prefix(key, vars);
        tree
    }

    /// Modify the current tree and return it.
    pub(crate) fn with_extended(&self, other: &Self) -> Self {
        let mut this = self.clone();
        this.extend(other);
        this
    }

    /// Extend this tree with another tree.
    pub(crate) fn extend(&mut self, other: &Self) {
        let mut queue = VecDeque::new();

        if self.root.value.is_none() {
            self.root.value.clone_from(&other.root.value);
        }

        queue.push_back((&mut self.root, &other.root));

        while let Some((this, other)) = queue.pop_front() {
            for (key, other) in other.children.iter() {
                let node = this.children.entry(key.clone()).or_default();

                if node.value.is_none() {
                    node.value.clone_from(&other.value);
                }
            }

            for (key, this) in this.children.iter_mut() {
                if let Some(other) = other.children.get(key) {
                    queue.push_back((this, other));
                }
            }
        }
    }

    /// Insert a prefix into the current tree.
    pub(crate) fn insert_prefix<I, V, K, U>(&mut self, key: I, vars: V)
    where
        I: IntoIterator<Item: AsRef<str>>,
        V: IntoIterator<Item = (K, U)>,
        String: From<K>,
        RString: From<U>,
    {
        let mut current = &mut self.root;

        for key in key {
            let key = key.as_ref();
            current = current.children.entry(key.to_owned()).or_default();
        }

        for (key, value) in vars {
            let key = String::from(key);
            current.children.entry(key).or_default().value = Some(RString::from(value));
        }
    }

    /// Insert a value into the tree.
    pub(crate) fn insert(
        &mut self,
        keys: impl IntoIterator<Item: AsRef<str>>,
        value: impl AsRef<RStr>,
    ) {
        let mut current = &mut self.root;

        for key in keys {
            let key = key.as_ref();
            current = current.children.entry(key.to_owned()).or_default();
        }

        current.value = Some(value.as_ref().to_owned());
    }

    /// Get every value directly under the given key.
    fn children(&self, key: impl IntoIterator<Item: AsRef<str>>) -> BTreeMap<String, RString> {
        let mut current = &self.root;

        for key in key {
            let Some(node) = current.children.get(key.as_ref()) else {
                return BTreeMap::new();
            };

            current = node;
        }

        let children = current.children.iter();

        children
            .filter_map(|(key, node)| Some((key.clone(), node.value.clone()?)))
            .collect()
    }

    /// Get a value from the tree.
    pub(crate) fn get<K>(&self, key: K) -> Vec<&RStr>
    where
        K: IntoIterator<Item: AsRef<str>, IntoIter: Clone>,
    {
        let key = key.into_iter();

        let mut output = Vec::new();

        let mut queue = VecDeque::new();
        queue.push_back((&self.root, key));

        while let Some((node, mut keys)) = queue.pop_front() {
            let Some(head) = keys.next() else {
                output.extend(node.value.as_deref());
                continue;
            };

            let head = head.as_ref();

            if head == "*" {
                queue.extend(node.children.values().map(|n| (n, keys.clone())));
            } else {
                queue.extend(node.children.get(head).map(|n| (n, keys.clone())));
            }
        }

        output
    }
}

impl Default for &Tree {
    #[inline]
    fn default() -> Self {
        &EMPTY_TREE
    }
}

impl fmt::Debug for Tree {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tree").finish_non_exhaustive()
    }
}

/// An evaluation environment.
#[repr(transparent)]
pub(crate) struct Eval {
    tree: Tree,
}

impl Eval {
    pub(crate) const fn new(tree: &Tree) -> &Self {
        // SAFETY: Eval is repr transparent around a tree.
        unsafe { &*(tree as *const Tree as *const Self) }
    }

    /// Return an empty eval.
    pub(crate) fn empty() -> &'static Self {
        Self::new(&EMPTY_TREE)
    }

    /// Get a function by name.
    fn function(&self, name: &str) -> Option<CustomFunction> {
        lookup_function(name)
    }

    /// Clone the current tree so that it can be modified.
    #[inline]
    pub(crate) fn tree(&self) -> &Tree {
        &self.tree
    }

    /// Evaluate a string with matrix variables.
    #[inline]
    pub(crate) fn eval<'s, S>(&self, source: &'s S) -> Result<Cow<'s, RStr>, ExprError>
    where
        S: ?Sized + AsRef<str>,
    {
        self.eval_inner(source.as_ref())
    }

    fn eval_inner<'s>(&self, source: &'s str) -> Result<Cow<'s, RStr>, ExprError> {
        use std::fmt::Write;

        let Some(i) = source.find("${{") else {
            return Ok(Cow::Borrowed(RStr::new(source)));
        };

        let (mut head, mut current) = source.split_at(i);
        let mut result = RString::new();
        let mut found = false;

        loop {
            let Some(rest) = current.strip_prefix("${{") else {
                let mut it = current.chars();

                let Some(c) = it.next() else {
                    return Ok(Cow::Owned(result));
                };

                result.push_rstr(take(&mut head));
                result.push(c);
                current = it.as_str();
                continue;
            };

            let mut e = 0;
            let mut level = 2usize;

            let expr = 'expr: {
                let mut it = rest.chars();

                loop {
                    if level == 2
                        && let Some(o) = it.as_str().strip_prefix("}}")
                    {
                        current = o;
                        found = true;
                        break 'expr &rest[..e];
                    };

                    let Some(c) = it.next() else {
                        break;
                    };

                    level = level.wrapping_add_signed(match c {
                        '{' => 1,
                        '}' => -1,
                        _ => 0,
                    });

                    e += c.len_utf8();
                }

                if !found {
                    return Ok(Cow::Borrowed(RStr::new(source)));
                }

                result.push_rstr(take(&mut head));
                result.push_rstr(current);
                return Ok(Cow::Owned(result));
            };

            result.push_rstr(take(&mut head));

            match self.expr(expr)? {
                Expr::Array(..) => {}
                Expr::String(s) => result.push_rstr(s.as_ref()),
                Expr::Float(f) => {
                    write!(result, "{f}").map_err(|_| ExprError::FormatError)?;
                }
                Expr::Bool(b) => {
                    result.push_rstr(if b { "true" } else { "false" });
                }
                Expr::Null => {}
            }
        }
    }

    /// Evaluate text which might be nothing but an expression that gives a
    /// list, such as `${{ fromJSON('["a", "b"]') }}`.
    fn eval_list(&self, source: &str) -> Result<Vec<RString>, ExprError> {
        let expr = source.trim().strip_prefix("${{");
        let expr = expr.and_then(|expr| expr.strip_suffix("}}"));
        let expr = expr.filter(|expr| !expr.contains("${{"));

        if let Some(expr) = expr
            && let Expr::Array(values) = self.expr(expr)?
        {
            let values = values.iter().filter_map(Expr::as_str);
            return Ok(values.map(RStr::to_owned).collect());
        }

        Ok(vec![self.eval(source)?.into_owned()])
    }

    fn expr<'expr>(&'expr self, source: &'expr str) -> Result<Expr<'expr>, ExprError> {
        let mut p = parsing::Parser::new(source);
        grammar::root(&mut p)?;
        let tree = p.tree.build()?;

        let mut it = self::eval::eval(&tree, source, self);

        let Some(expr) = it.next() else {
            return Err(ExprError::NoExpressions(source.into()));
        };

        if it.next().is_some() {
            return Err(ExprError::MultipleExpressions(source.into()));
        }

        match expr {
            Ok(expr) => Ok(expr),
            Err(e) => {
                let source = source[e.span.range()].into();
                Err(ExprError::EvalError(e, source))
            }
        }
    }

    pub(crate) fn test(&self, source: &str) -> Result<bool, ExprError> {
        Ok(self.expr(source)?.as_bool())
    }

    /// Get a variable from the matrix.
    fn lookup<I>(&self, key: I) -> Vec<&RStr>
    where
        I: IntoIterator<Item: AsRef<str>, IntoIter: Clone>,
    {
        let key = key.into_iter();
        let values = self.tree.get(key.clone());

        if values.is_empty()
            && let Some(unset) = &self.tree.unset
        {
            unset.read(key);
        }

        values
    }
}

/// A matrix of variables.
#[derive(Clone)]
pub(crate) struct Matrix {
    matrix: BTreeMap<String, RString>,
    ids: BTreeMap<String, yaml::Id>,
}

impl Matrix {
    /// Create a new matrix.
    pub(crate) fn new() -> Self {
        Self {
            matrix: BTreeMap::new(),
            ids: BTreeMap::new(),
        }
    }

    /// Get a value from the matrix.
    pub(crate) fn get_with_id(&self, key: &str) -> Option<(&RStr, yaml::Id)> {
        let value = self.matrix.get(key)?;
        let id = self.ids.get(key)?;
        Some((value, *id))
    }

    /// Insert a value into the matrix.
    pub(crate) fn insert_with_id<K, V>(&mut self, key: K, value: V, id: yaml::Id)
    where
        K: AsRef<str>,
        V: AsRef<RStr>,
    {
        self.matrix
            .insert(key.as_ref().to_owned(), value.as_ref().to_owned());
        self.ids.insert(key.as_ref().to_owned(), id);
    }

    /// Test if the matrix is empty.
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.matrix.is_empty()
    }

    #[inline]
    pub(crate) fn display(&self) -> Display<'_> {
        Display {
            matrix: &self.matrix,
        }
    }
}

impl fmt::Debug for Matrix {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.matrix.fmt(f)
    }
}

pub(crate) struct Display<'a> {
    matrix: &'a BTreeMap<String, RString>,
}

impl fmt::Display for Display<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut it = self.matrix.iter();

        let shell = Shell::Bash;

        write!(f, "{{")?;

        if let Some((key, value)) = it.next() {
            let value = value.to_string_lossy();
            write!(f, "{key}={}", shell.escape(value.as_ref()))?;

            for (key, value) in it {
                let value = value.to_string_lossy();
                write!(f, ", {key}={}", shell.escape(value.as_ref()))?;
            }
        }

        write!(f, "}}")?;
        Ok(())
    }
}

impl fmt::Debug for Display<'_> {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.matrix.fmt(f)
    }
}

/// List the paths of entries in the workflows directory, including files
/// which are pending to be written.
fn list_workflow_paths(cx: &Ctxt<'_>, path: &RelativePath) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();

    let path = cx.to_path(path);

    let read_dir = match fs::read_dir(&path) {
        Ok(read_dir) => Some(read_dir),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| Message::ListingDir(path)),
    };

    for e in read_dir.into_iter().flatten() {
        let entry = e.with_context(|| Message::ListingDir(path.clone()))?;
        paths.push(entry.path());
    }

    // Workflows which are pending to be written.
    paths.extend(cx.overlay.pending_in(&path));
    Ok(paths)
}

fn workflows_dir(repo: &Repo) -> RelativePathBuf {
    repo.path().join(".github").join("workflows")
}

/// List the workflow files in the `.github/workflows` directory of a repo,
/// mapping each workflow identifier (the file stem) to its file name, such as
/// `ci` to `ci.yaml`.
///
/// Only files with a `.yml` or `.yaml` extension count as workflows. Should
/// both exist for one identifier, the `.yml` file is used.
pub(crate) fn workflow_files(cx: &Ctxt<'_>, repo: &Repo) -> Result<BTreeMap<String, String>> {
    let paths = list_workflow_paths(cx, &workflows_dir(repo))?;
    Ok(workflow_file_names(paths))
}

/// Map workflow identifiers to file names among the given paths, as
/// [`workflow_files`] does.
fn workflow_file_names(paths: impl IntoIterator<Item = PathBuf>) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();

    for path in paths {
        let (Some(id), Some(name), Some(ext)) = (
            path.file_stem().and_then(|s| s.to_str()),
            path.file_name().and_then(|s| s.to_str()),
            path.extension().and_then(|s| s.to_str()),
        ) else {
            continue;
        };

        match ext {
            "yml" => {
                files.insert(id.to_owned(), name.to_owned());
            }
            "yaml" => {
                files
                    .entry(id.to_owned())
                    .or_insert_with(|| name.to_owned());
            }
            _ => {}
        }
    }

    files
}
