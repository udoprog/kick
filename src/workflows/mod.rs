#[cfg(test)]
mod tests;

mod fns;
use self::fns::{CustomFunction, lookup_function};

mod eval;
mod grammar;
mod hash_files;
mod lexer;
mod lookup;
mod parsing;

mod unset;
pub(crate) use self::unset::Unset;

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::fmt;
use std::fs;
use std::mem::take;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::str;
use std::sync::Arc;

use crate::error::{Context, Message, Result};
use crate::utils::split_before;
use bstr::ByteSlice;
use nondestructive::yaml;
use relative_path::{RelativePath, RelativePathBuf};

use crate::ctxt::Ctxt;
use crate::model::Repo;
use crate::rstr::{RStr, RString};
use crate::shell::Shell;

use self::eval::{EvalError, Expr};
use self::lookup::Place;

static EMPTY_TREE: Tree = Tree::new();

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
    // `[`.
    OpenIndex,
    // `]`.
    CloseIndex,
    // The value between `[` and `]`.
    Index,
    // A value, and the keys which are looked up in it.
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
    files: WorkflowFiles,
}

impl<'a, 'cx> WorkflowManifests<'a, 'cx> {
    /// Open the workflows directory in the specified repo.
    pub(crate) fn new(cx: &'a Ctxt<'cx>, repo: &Repo) -> Result<Self> {
        let path = workflows_dir(repo);
        let files = find_workflow_files(cx, repo)?;
        Ok(Self { cx, path, files })
    }

    /// Get ids of existing workflows.
    pub(crate) fn ids(&self) -> impl Iterator<Item = &str> {
        self.files.names.keys().map(String::as_str)
    }

    /// Open existing workflows.
    pub(crate) fn workflows(&self) -> impl Iterator<Item = Result<WorkflowManifest<'a, 'cx>>> + '_ {
        self.ids().flat_map(|id| self.open(id).transpose())
    }

    /// Return the path of a workflow, which for one that doesn't exist is where
    /// it is expected to be.
    pub(crate) fn path(&self, id: &str) -> RelativePathBuf {
        match self.files.names.get(id) {
            Some(name) => self.path.join(name),
            None => self.path.join(format!("{id}.yml")),
        }
    }

    /// Return the path of the file which isn't used for a workflow, since there
    /// is another one with the same id.
    pub(crate) fn left_out(&self, id: &str) -> Option<RelativePathBuf> {
        Some(self.path.join(self.files.left_out.get(id)?))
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
    defaults: &RunDefaults,
    eval: &Eval,
) -> Result<Job> {
    let tree = eval.tree().clone().with_own_unset();
    let eval = Eval::new(&tree);

    let name = value.get("name").and_then(|v| v.as_str());

    let Matrices {
        combinations,
        entries,
        filtered,
    } = build_matrices(&value, ignore, filter, eval)?;

    let kind = match value.get("uses").and_then(|v| Some((v.id(), v.as_str()?))) {
        Some((uses_id, uses)) => JobKind::Reusable {
            uses: uses.to_owned(),
            uses_id,
            matrices: combinations,
        },
        None => JobKind::Steps {
            steps_id: value
                .get("steps")
                .and_then(|steps| steps.as_sequence())
                .map(|steps| steps.id()),
            matrices: {
                let defaults = RunDefaults::load(&value, defaults)?;
                build_steps(&value, name, combinations, &defaults, eval)?
            },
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
        matrix_entries: entries,
        filtered,
        kind,
    })
}

/// Build the steps of a job for each of its matrices.
fn build_steps(
    value: &yaml::Mapping<'_>,
    name: Option<&str>,
    combinations: Vec<Matrix>,
    defaults: &RunDefaults,
    eval: &Eval,
) -> Result<Vec<(Matrix, Steps)>> {
    let runs_on = value
        .get("runs-on")
        .filter(|runs_on| !runs_on.is_null())
        .context(Message::WorkflowMissingRunsOn)?;

    let mut matrices = Vec::new();

    for matrix in combinations {
        let tree = eval.tree().with_matrix(&matrix);
        let tree = tree.with_own_unset();
        let eval = Eval::new(&tree);

        let (steps, step_mappings, tree) = load_steps(value, defaults, eval)?;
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
        let values = eval.eval_list(&label).context(Message::WorkflowEvalExpr)?;
        labels.extend(values.iter().map(|value| value.to_text().into_owned()));
    }

    Ok(labels)
}

/// What the scripts of a job use where a step doesn't say, which is
/// `defaults.run` of the job over that of the workflow.
#[derive(Default, Clone)]
pub(crate) struct RunDefaults {
    shell: Option<String>,
    working_directory: Option<String>,
}

impl RunDefaults {
    /// Load what a workflow or a job sets, over what is around it.
    fn load(mapping: &yaml::Mapping<'_>, outer: &Self) -> Result<Self> {
        let run = get_mapping(mapping, "defaults");
        let run = run.and_then(|defaults| get_mapping(&defaults, "run"));

        let Some(run) = run else {
            return Ok(outer.clone());
        };

        let text = |key| {
            get_text(&run, key).with_context(|| Message::WorkflowKey {
                name: String::from("defaults.run"),
            })
        };

        Ok(Self {
            shell: text("shell")?.or_else(|| outer.shell.clone()),
            working_directory: text("working-directory")?
                .or_else(|| outer.working_directory.clone()),
        })
    }
}

/// Load steps from the given YAML value.
pub(crate) fn load_steps(
    mapping: &yaml::Mapping<'_>,
    defaults: &RunDefaults,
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
        let mut working_directory = text("working-directory")?;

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
        let mut shell = text("shell")?;

        if run.is_some() {
            shell = shell.or_else(|| defaults.shell.clone());
            working_directory = working_directory.or_else(|| defaults.working_directory.clone());
        }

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

/// The matrix strategy of a job.
struct Matrices {
    combinations: Vec<Matrix>,
    /// The entries of `include` and `exclude`.
    entries: Vec<Matrix>,
    filtered: Filtered,
}

/// What came out of filtering the combinations of a matrix.
#[derive(Default)]
pub(crate) struct Filtered {
    /// The values there are of the variables which are filtered.
    pub(crate) values: BTreeSet<(String, String)>,
    /// The filters which match a combination, also if another one doesn't.
    pub(crate) matched: BTreeSet<(String, String)>,
    /// The number of combinations which were removed.
    pub(crate) removed: usize,
}

impl Filtered {
    pub(crate) fn extend(&mut self, other: &Self) {
        self.values.extend(other.values.iter().cloned());
        self.matched.extend(other.matched.iter().cloned());
        self.removed = self.removed.saturating_add(other.removed);
    }
}

/// Build every combination of a matrix by the rules of GitHub: `exclude` removes
/// the combinations it matches, and then each entry of `include` is added to
/// those it doesn't change a value of, or is one of its own if there are none.
fn build_matrices(
    value: &yaml::Mapping<'_>,
    ignore: &HashSet<String>,
    filter: &[(String, String)],
    eval: &Eval,
) -> Result<Matrices> {
    let matrix = value
        .get("strategy")
        .and_then(|strategy| strategy.as_mapping())
        .and_then(|strategy| strategy.get("matrix"))
        .and_then(|matrix| matrix.as_mapping());

    let mut variables = Vec::new();
    let mut include = Vec::new();
    let mut exclude = Vec::new();

    for (key, value) in matrix.into_iter().flatten() {
        let key = str::from_utf8(key).context(Message::WorkflowBadMatrixKey)?;

        match key {
            "include" => include = matrix_entries(eval, key, value)?,
            "exclude" => exclude = matrix_entries(eval, key, value)?,
            key if ignore.contains(key) => {}
            key => {
                let values = matrix_values(eval, value).with_context(|| matrix_key(key))?;

                if !values.is_empty() {
                    variables.push((key, values));
                }
            }
        }
    }

    let entries = include.iter().chain(&exclude).cloned().collect();

    for entry in &mut include {
        entry.values.retain(|key, _| !ignore.contains(key));
    }

    include.retain(|entry| !entry.is_empty());

    if variables.is_empty() && include.is_empty() {
        return Ok(Matrices {
            combinations: vec![Matrix::new()],
            entries,
            filtered: Filtered::default(),
        });
    }

    let mut originals = Vec::new();

    if !variables.is_empty() {
        originals.push(Matrix::new());
    }

    for (key, values) in variables {
        let mut next = Vec::new();

        for matrix in &originals {
            for (value, id) in &values {
                let mut matrix = matrix.clone();
                matrix.insert(key, value.clone(), *id);
                next.push(matrix);
            }
        }

        originals = next;
    }

    originals.retain(|matrix| !exclude.iter().any(|entry| matrix.is_excluded_by(entry)));

    let mut combinations = Vec::new();

    for original in &originals {
        let mut matrix = original.clone();

        for entry in include.iter().filter(|entry| original.accepts(entry)) {
            for (key, value) in &entry.values {
                if !original.values.contains_key(key) {
                    matrix.values.insert(key.clone(), value.clone());
                }
            }
        }

        combinations.push(matrix);
    }

    include.retain(|entry| !originals.iter().any(|original| original.accepts(entry)));
    combinations.extend(include);

    let mut filtered = Filtered::default();

    for (key, expected) in filter {
        for (value, _) in combinations.iter().filter_map(|m| m.values.get(key)) {
            filtered.values.insert((key.clone(), value.to_string()));

            if value.is_named(expected) {
                filtered.matched.insert((key.clone(), expected.clone()));
            }
        }
    }

    let total = combinations.len();

    // Jobs whose matrix has nothing to do with the filter are left alone.
    let filter = filter
        .iter()
        .filter(|(key, _)| combinations.iter().any(|m| m.values.contains_key(key)))
        .collect::<Vec<_>>();

    combinations.retain(|matrix| {
        filter.iter().all(|(key, _)| {
            let value = matrix.values.get(key);
            let mut expected = filter.iter().filter(|(k, _)| k == key);
            value.is_some_and(|(value, _)| expected.any(|(_, v)| value.is_named(v)))
        })
    });

    filtered.removed = total.saturating_sub(combinations.len());

    Ok(Matrices {
        combinations,
        entries,
        filtered,
    })
}

fn matrix_key(key: &str) -> Message {
    Message::WorkflowMappingKey {
        name: String::from("matrix"),
        key: key.to_owned(),
    }
}

/// Load the entries of `include` or `exclude`.
fn matrix_entries(eval: &Eval, name: &str, value: yaml::Value<'_>) -> Result<Vec<Matrix>> {
    let value = value.resolve_alias().unwrap_or(value);
    let mut entries = Vec::new();

    for (index, value) in value.as_sequence().into_iter().flatten().enumerate() {
        let value = value.resolve_alias().unwrap_or(value);
        let mut entry = Matrix::new();

        for (key, value) in value.as_mapping().into_iter().flatten() {
            let key = str::from_utf8(key).context(Message::WorkflowBadMatrixKey)?;

            let loaded =
                matrix_value(eval, value).with_context(|| Message::WorkflowMatrixEntry {
                    name: name.to_owned(),
                    index,
                    key: key.to_owned(),
                })?;

            entry.insert(key, loaded, value.id());
        }

        entries.push(entry);
    }

    Ok(entries)
}

/// Load the values of a matrix variable.
fn matrix_values(eval: &Eval, value: yaml::Value<'_>) -> Result<Vec<(MatrixValue, yaml::Id)>> {
    let id = value.id();
    let value = value.resolve_alias().unwrap_or(value);

    if let Some(sequence) = value.as_sequence() {
        return sequence
            .iter()
            .map(|value| Ok((matrix_value(eval, value)?, value.id())))
            .collect();
    }

    if value.is_null() {
        return Ok(Vec::new());
    }

    if let Some(source) = value.as_str() {
        let values = eval.eval_list(source).context(Message::WorkflowEvalExpr)?;
        let values = values.iter().map(|value| (MatrixValue::from(value), id));
        return Ok(values.collect());
    }

    Ok(vec![(matrix_value(eval, value)?, id)])
}

fn matrix_value(eval: &Eval, value: yaml::Value<'_>) -> Result<MatrixValue> {
    let value = value.resolve_alias().unwrap_or(value);

    if let Some(sequence) = value.as_sequence() {
        let values = sequence.iter().map(|value| matrix_value(eval, value));
        return Ok(MatrixValue::List(values.collect::<Result<_>>()?));
    }

    if let Some(mapping) = value.as_mapping() {
        let mut values = BTreeMap::new();

        for (key, value) in mapping {
            let key = str::from_utf8(key).context(Message::WorkflowBadMatrixKey)?;
            values.insert(key.to_owned(), matrix_value(eval, value)?);
        }

        return Ok(MatrixValue::Mapping(values));
    }

    match value.as_any() {
        yaml::Any::Null => Ok(MatrixValue::from(Scalar::Null)),
        yaml::Any::Bool(b) => Ok(MatrixValue::from(Scalar::Bool(b))),
        yaml::Any::Number(n) => {
            let written = n.as_raw().to_str().context(Message::WorkflowDecodeUtf8)?;
            let written = RString::from(written);

            Ok(match n.as_f64() {
                Some(n) => MatrixValue::Scalar {
                    value: Scalar::Number(n),
                    written: Some(written),
                },
                None => MatrixValue::from(Scalar::Text(written)),
            })
        }
        yaml::Any::String(source) => {
            let source = source.to_str().context(Message::WorkflowDecodeUtf8)?;
            let value = eval.eval_value(source).context(Message::WorkflowEvalExpr)?;
            Ok(MatrixValue::from(&value))
        }
        _ => Err(Message::WorkflowExpectedScalar {
            found: "something else",
        }
        .into()),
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

fn get_mapping<'a>(m: &yaml::Mapping<'a>, name: &str) -> Option<yaml::Mapping<'a>> {
    let value = m.get(name)?;
    value.resolve_alias().unwrap_or(value).as_mapping()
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
        && let Ok(decimals) = usize::try_from(DIGITS.saturating_sub(1).saturating_sub(exponent))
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
        let defaults = RunDefaults::load(&mapping, &RunDefaults::default())?;

        let jobs = mapping
            .get("jobs")
            .and_then(|jobs| jobs.as_mapping())
            .into_iter()
            .flatten()
            .flat_map(|(key, job)| Some((key, job.as_mapping()?)));

        let mut outputs = Vec::new();

        for (name, job) in jobs {
            let name = str::from_utf8(name).context(Message::WorkflowDecodingJobName)?;

            let job = build_job(name, job, ignore, filter, &defaults, eval);

            outputs.push(job.with_context(|| Message::WorkflowBuildingJob {
                name: name.to_owned(),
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
    /// The entries of `include` and `exclude` in the matrix.
    pub(crate) matrix_entries: Vec<Matrix>,
    pub(crate) filtered: Filtered,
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

/// A value which is neither a list nor a mapping.
#[derive(Clone)]
pub(crate) enum Scalar {
    Null,
    Bool(bool),
    Number(f64),
    Text(RString),
}

impl Scalar {
    fn to_expr(&self) -> Expr<'_> {
        match self {
            Self::Null => Expr::Null,
            Self::Bool(b) => Expr::Bool(*b),
            Self::Number(n) => Expr::Float(*n),
            Self::Text(text) => Expr::String(Cow::Borrowed(text)),
        }
    }

    /// Get the text which GitHub turns the value into.
    fn to_text(&self) -> Cow<'_, RStr> {
        Cow::Borrowed(match self {
            Self::Null => RStr::new(""),
            Self::Bool(true) => RStr::new("true"),
            Self::Bool(false) => RStr::new("false"),
            Self::Number(n) => return Cow::Owned(RString::from(number_to_text(*n))),
            Self::Text(text) => text,
        })
    }
}

#[derive(Default, Clone)]
struct Node {
    value: Option<Scalar>,
    children: BTreeMap<String, Node>,
    /// The items, if this is a list.
    items: Option<Vec<Node>>,
}

impl Node {
    const fn new() -> Self {
        Self {
            value: None,
            children: BTreeMap::new(),
            items: None,
        }
    }
}

impl From<&MatrixValue> for Node {
    fn from(value: &MatrixValue) -> Self {
        let mut node = Node::new();

        match value {
            MatrixValue::Scalar { value, .. } => node.value = Some(value.clone()),
            MatrixValue::List(values) => {
                node.items = Some(values.iter().map(Node::from).collect());
            }
            MatrixValue::Mapping(values) => {
                let values = values.iter();
                node.children = values.map(|(k, v)| (k.clone(), Node::from(v))).collect();
            }
        }

        node
    }
}

/// A tree used for variable evaluation.
#[derive(Default, Clone)]
pub(crate) struct Tree {
    root: Node,
    /// Where to keep the names which expressions read but aren't set.
    unset: Option<Unset>,
    /// The directory whose files expressions can hash.
    workspace: Option<Arc<Path>>,
}

impl Tree {
    /// Construct a new tree.
    pub(crate) const fn new() -> Self {
        Tree {
            root: Node::new(),
            unset: None,
            workspace: None,
        }
    }

    /// Keep the names which expressions read but aren't set in `unset`.
    pub(crate) fn set_unset(&mut self, unset: Option<Unset>) {
        self.unset = unset;
    }

    /// Set the directory whose files expressions can hash, as this system names
    /// it.
    pub(crate) fn set_workspace(&mut self, workspace: &Path) {
        self.workspace = Some(Arc::from(workspace));
    }

    fn workspace(&self) -> Option<&Path> {
        self.workspace.as_deref()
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

    /// Return a modified clone of the current tree with the given matrix set.
    fn with_matrix(&self, matrix: &Matrix) -> Self {
        let mut tree = self.clone();
        let node = tree.root.children.entry("matrix".to_owned()).or_default();

        for (key, (value, _)) in &matrix.values {
            node.children.insert(key.clone(), Node::from(value));
        }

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

        if self.workspace.is_none() {
            self.workspace.clone_from(&other.workspace);
        }

        queue.push_back((&mut self.root, &other.root));

        while let Some((this, other)) = queue.pop_front() {
            for (key, other) in other.children.iter() {
                let node = this.children.entry(key.clone()).or_default();

                if node.value.is_none() && node.items.is_none() {
                    node.value.clone_from(&other.value);
                    node.items.clone_from(&other.items);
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
            let value = Scalar::Text(RString::from(value));
            current.children.entry(key).or_default().value = Some(value);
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

        current.value = Some(Scalar::Text(value.as_ref().to_owned()));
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
            .filter_map(|(key, node)| {
                let value = node.value.as_ref()?;
                Some((key.clone(), value.to_text().into_owned()))
            })
            .collect()
    }

    /// Get text from the tree.
    pub(crate) fn get(&self, key: impl IntoIterator<Item: AsRef<str>>) -> Option<&RStr> {
        let mut current = &self.root;

        for key in key {
            current = current.children.get(key.as_ref())?;
        }

        match current.value.as_ref()? {
            Scalar::Text(text) => Some(text),
            _ => None,
        }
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
        let Some((mut head, mut current)) = split_before(source, "${{") else {
            return Ok(Cow::Borrowed(RStr::new(source)));
        };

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

            let Some((expr, rest)) = split_expression(rest) else {
                if !found {
                    return Ok(Cow::Borrowed(RStr::new(source)));
                }

                result.push_rstr(take(&mut head));
                result.push_rstr(current);
                return Ok(Cow::Owned(result));
            };

            current = rest;
            found = true;
            result.push_rstr(take(&mut head));
            result.push_rstr(self.expr(expr)?.to_text());
        }
    }

    /// Evaluate text, which is whatever its expression gives if there is
    /// nothing else in it.
    fn eval_value<'s>(&'s self, source: &'s str) -> Result<Expr<'s>, ExprError> {
        let expr = source.trim().strip_prefix("${{");

        if let Some((expr, "")) = expr.and_then(split_expression) {
            return self.expr(expr);
        }

        Ok(Expr::String(self.eval(source)?))
    }

    /// Evaluate text which might be nothing but an expression that gives a
    /// list, such as `${{ fromJSON('["a", "b"]') }}`.
    fn eval_list<'s>(&'s self, source: &'s str) -> Result<Vec<Expr<'s>>, ExprError> {
        Ok(match self.eval_value(source)? {
            Expr::Array(values) => values.into_vec(),
            value => vec![value],
        })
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
                let source = source.get(e.span.range()).unwrap_or(source).into();
                Err(ExprError::EvalError(e, source))
            }
        }
    }

    pub(crate) fn test(&self, source: &str) -> Result<bool, ExprError> {
        Ok(self.expr(source)?.as_bool())
    }

    /// Get what has the given name, such as `github`.
    fn context(&self, name: &str) -> Place<'_> {
        let node = self.tree.root.children.get(name);
        node.map_or(Place::Value(Expr::Null), Place::Node)
    }

    /// Note that something which isn't set has been read.
    fn read_unset(&self, path: &[Cow<'_, str>]) {
        if let Some(unset) = &self.tree.unset {
            unset.read(path.iter());
        }
    }
}

/// Split what comes after `${{` at the `}}` which ends the expression, which
/// isn't one in a string.
fn split_expression(source: &str) -> Option<(&str, &str)> {
    let mut in_string = false;

    for (i, c) in source.char_indices() {
        if c == '\'' {
            in_string = !in_string;
        }

        if !in_string
            && let Some((expr, rest)) = source.split_at_checked(i)
            && let Some(rest) = rest.strip_prefix("}}")
        {
            return Some((expr, rest));
        }
    }

    // The string has no end, which is told when it is evaluated.
    source.split_once("}}")
}

/// The value of a matrix variable.
#[derive(Clone)]
pub(crate) enum MatrixValue {
    Scalar {
        value: Scalar,
        /// How a number is written in the workflow, such as `3.10` for what is
        /// shown as `3.1`.
        written: Option<RString>,
    },
    List(Vec<MatrixValue>),
    Mapping(BTreeMap<String, MatrixValue>),
}

impl From<Scalar> for MatrixValue {
    fn from(value: Scalar) -> Self {
        Self::Scalar {
            value,
            written: None,
        }
    }
}

impl From<&Expr<'_>> for MatrixValue {
    fn from(value: &Expr<'_>) -> Self {
        match value {
            Expr::Array(values) => Self::List(values.iter().map(Self::from).collect()),
            Expr::Object(values) => {
                let values = values.iter();
                let values = values.map(|(k, v)| (k.to_string_lossy().into_owned(), Self::from(v)));
                Self::Mapping(values.collect())
            }
            Expr::String(value) => Self::from(Scalar::Text(value.clone().into_owned())),
            Expr::Float(n) => Self::from(Scalar::Number(*n)),
            Expr::Bool(b) => Self::from(Scalar::Bool(*b)),
            Expr::Null => Self::from(Scalar::Null),
        }
    }
}

impl MatrixValue {
    /// Test if the value is matched by one in `exclude`, where a mapping only
    /// has to have the keys to match.
    fn matches(&self, pattern: &Self) -> bool {
        match (self, pattern) {
            (Self::Scalar { value, .. }, Self::Scalar { value: pattern, .. }) => {
                value.to_text().exposed_eq(&pattern.to_text())
            }
            (Self::List(values), Self::List(patterns)) => {
                let mut pairs = values.iter().zip(patterns);
                values.len() == patterns.len() && pairs.all(|(v, p)| v.matches(p))
            }
            (Self::Mapping(values), Self::Mapping(patterns)) => patterns
                .iter()
                .all(|(key, p)| values.get(key).is_some_and(|v| v.matches(p))),
            _ => false,
        }
    }

    fn is_same(&self, other: &Self) -> bool {
        self.matches(other) && other.matches(self)
    }

    /// Test if this is what `text` stands for, which for a number is also how
    /// it is written in the workflow.
    fn is_named(&self, text: &str) -> bool {
        let Self::Scalar { value, written } = self else {
            return false;
        };

        let written = written.as_ref();
        value.to_text().str_eq(text) || written.is_some_and(|written| written.str_eq(text))
    }
}

impl fmt::Debug for MatrixValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Scalar {
                value: Scalar::Text(value),
                ..
            } => value.fmt(f),
            Self::Scalar { value, .. } => write!(f, "{}", value.to_text()),
            Self::List(values) => values.fmt(f),
            Self::Mapping(values) => values.fmt(f),
        }
    }
}

impl fmt::Display for MatrixValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Scalar { value, .. } => {
                let value = value.to_text();
                let value = value.to_string_lossy();
                write!(f, "{}", Shell::Bash.escape(value.as_ref()))
            }
            Self::List(values) => {
                write!(f, "[")?;

                for (index, value) in values.iter().enumerate() {
                    let separator = if index == 0 { "" } else { ", " };
                    write!(f, "{separator}{value}")?;
                }

                write!(f, "]")
            }
            Self::Mapping(values) => display_mapping(f, values),
        }
    }
}

fn display_mapping<'a>(
    f: &mut fmt::Formatter<'_>,
    values: impl IntoIterator<Item = (&'a String, &'a MatrixValue)>,
) -> fmt::Result {
    write!(f, "{{")?;

    for (index, (key, value)) in values.into_iter().enumerate() {
        let separator = if index == 0 { "" } else { ", " };
        write!(f, "{separator}{key}={value}")?;
    }

    write!(f, "}}")
}

/// A matrix of variables.
#[derive(Clone)]
pub(crate) struct Matrix {
    values: BTreeMap<String, (MatrixValue, yaml::Id)>,
}

impl Matrix {
    /// Create a new matrix.
    pub(crate) fn new() -> Self {
        Self {
            values: BTreeMap::new(),
        }
    }

    /// Get a value from the matrix which is neither a list nor a mapping, where
    /// a number is as it is written in the workflow.
    pub(crate) fn get_with_id(&self, key: &str) -> Option<(Cow<'_, RStr>, yaml::Id)> {
        let (MatrixValue::Scalar { value, written }, id) = self.values.get(key)? else {
            return None;
        };

        let written = written.as_deref().map(Cow::Borrowed);
        Some((written.unwrap_or_else(|| value.to_text()), *id))
    }

    fn insert(&mut self, key: &str, value: MatrixValue, id: yaml::Id) {
        self.values.insert(key.to_owned(), (value, id));
    }

    /// Test if the matrix has every value of an entry in `exclude`.
    fn is_excluded_by(&self, entry: &Self) -> bool {
        let is_match = |(key, (pattern, _)): (&String, &(MatrixValue, yaml::Id))| {
            let value = self.values.get(key);
            value.is_some_and(|(value, _)| value.matches(pattern))
        };

        !entry.is_empty() && entry.values.iter().all(is_match)
    }

    /// Test if an entry in `include` can be added without changing a value.
    fn accepts(&self, entry: &Self) -> bool {
        entry.values.iter().all(|(key, (added, _))| {
            let value = self.values.get(key);
            value.is_none_or(|(value, _)| value.is_same(added))
        })
    }

    /// Test if the matrix is empty.
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    #[inline]
    pub(crate) fn display(&self) -> Display<'_> {
        Display { matrix: self }
    }
}

impl fmt::Debug for Matrix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let values = self.values.iter().map(|(key, (value, _))| (key, value));
        f.debug_map().entries(values).finish()
    }
}

pub(crate) struct Display<'a> {
    matrix: &'a Matrix,
}

impl fmt::Display for Display<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let values = self.matrix.values.iter();
        display_mapping(f, values.map(|(key, (value, _))| (key, value)))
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
    Ok(find_workflow_files(cx, repo)?.names)
}

/// File names by workflow identifier.
#[derive(Debug, Default, PartialEq)]
struct WorkflowFiles {
    names: BTreeMap<String, String>,
    /// Those which aren't used, since there is another one.
    left_out: BTreeMap<String, String>,
}

fn find_workflow_files(cx: &Ctxt<'_>, repo: &Repo) -> Result<WorkflowFiles> {
    let paths = list_workflow_paths(cx, &workflows_dir(repo))?;
    Ok(workflow_file_names(paths))
}

/// Map workflow identifiers to file names among the given paths, as
/// [`workflow_files`] does.
fn workflow_file_names(paths: impl IntoIterator<Item = PathBuf>) -> WorkflowFiles {
    let mut files = WorkflowFiles::default();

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
                let other = files.names.insert(id.to_owned(), name.to_owned());

                if let Some(other) = other.filter(|other| other != name) {
                    files.left_out.insert(id.to_owned(), other);
                }
            }
            "yaml" => {
                let used = files.names.entry(id.to_owned());

                if used.or_insert_with(|| name.to_owned()) != name {
                    files.left_out.insert(id.to_owned(), name.to_owned());
                }
            }
            _ => {}
        }
    }

    files
}
