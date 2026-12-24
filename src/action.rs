use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs::{self, File};
use std::io;
use std::io::Write;
use std::path::Path;
use std::rc::Rc;
use std::str::{self, FromStr};

use gix::objs::Kind;
use gix::objs::tree::EntryMode;
use gix::{Id, ObjectId, Repository};
use nondestructive::yaml;
use relative_path::{RelativePath, RelativePathBuf};

use crate::commands::StringObjectId;
use crate::error::{Context, Message, Result};
use crate::workflows::{self, Eval, RunDefaults, Step};

/// Configuration of an action.
pub(super) struct Action {
    pub(super) kind: ActionKind,
    pub(super) defaults: BTreeMap<String, String>,
    pub(super) outputs: BTreeMap<String, String>,
}

#[derive(Debug)]
pub(super) enum ActionKind {
    Node {
        main: Rc<Path>,
        pre: Option<Rc<Path>>,
        pre_if: Option<String>,
        post: Option<Rc<Path>>,
        post_if: Option<String>,
        node_version: u64,
    },
    Composite {
        steps: Vec<Rc<Step>>,
    },
}

/// The names of the file which describes an action, in the order they are
/// looked for.
const MANIFESTS: [&str; 2] = ["action.yml", "action.yaml"];

/// Load the action in the directory `dir` of the given repository.
///
/// Every file of the repository is a part of the action, since it might use
/// those outside of its directory.
pub(super) fn load<'repo>(
    repo: &'repo Repository,
    eval: &Eval,
    id: ObjectId,
    dir: &RelativePath,
    files: &mut Vec<(RelativePathBuf, StringObjectId)>,
) -> Result<(ActionRunnerKind, ActionContext<'repo>)> {
    let mut cx = ActionContext {
        dir: dir.to_owned(),
        ..ActionContext::default()
    };

    let mut queue = VecDeque::new();

    let object = repo.find_object(id).context(Message::ActionGitObject)?;
    queue.push_back((
        object.peel_to_tree().context(Message::ActionGitObject)?,
        RelativePathBuf::default(),
    ));

    while let Some((tree, parent)) = queue.pop_front() {
        for entry in tree.iter() {
            let entry = entry.context(Message::ActionGitObject)?;
            let id = entry.id();

            let filename = str::from_utf8(entry.filename()).context(Message::WorkflowDecodeUtf8)?;
            let path = parent.join(filename);

            // The commit of a submodule is in another repository, so all there
            // is of it is an empty directory.
            if entry.mode().is_commit() {
                tracing::trace!(?path, "submodule");
                cx.dirs.push((path, entry.mode()));
                continue;
            }

            let header = id.header().context(Message::ActionGitObject)?;

            match header.kind() {
                Kind::Blob => {
                    tracing::trace!(?path, "blob");
                    files.push((path.clone(), StringObjectId(ObjectId::from(id))));
                    cx.paths.insert(path, (id, entry.mode()));
                }
                Kind::Tree => {
                    tracing::trace!(?path, "tree");

                    cx.dirs.push((path.clone(), entry.mode()));
                    let object = id.object().context(Message::ActionGitObject)?;
                    queue.push_back((
                        object.peel_to_tree().context(Message::ActionGitObject)?,
                        path,
                    ));
                }
                kind => {
                    return Err(Message::UnsupportedGitObject {
                        kind: kind.to_string(),
                    }
                    .into());
                }
            }
        }
    }

    let manifests = MANIFESTS.map(|name| dir.join(name));

    let manifest = manifests
        .iter()
        .find_map(|path| Some((path, cx.paths.get(path)?.0)));

    let Some((path, id)) = manifest else {
        return Err(Message::ActionMissingManifest {
            path: manifests.map(|path| path.to_string()).join(" or "),
        }
        .into());
    };

    tracing::trace!(?path, "Processing action manifest");

    let object = id.object().context(Message::ActionGitObject)?;

    let action_yml = yaml::from_slice(&object.data)
        .with_context(|| Message::ReadingActionPath(path.to_string()))?;

    cx.process_actions_yml(&action_yml, eval)
        .with_context(|| Message::ProcessingActionPath(path.to_string()))?;

    let kind = cx.kind.take().context(Message::ActionUnknownRunnerKind)?;
    Ok((kind, cx))
}

/// A determined action runner kind.
#[derive(Debug)]
pub(super) enum ActionRunnerKind {
    Node(Box<str>),
    Composite,
}

/// The context of an action loaded from a repo.
#[derive(Default)]
pub(super) struct ActionContext<'repo> {
    kind: Option<ActionRunnerKind>,
    /// The directory of the action in the repository.
    dir: RelativePathBuf,
    main: Option<RelativePathBuf>,
    pre: Option<RelativePathBuf>,
    pre_if: Option<String>,
    post: Option<RelativePathBuf>,
    post_if: Option<String>,
    steps: Vec<Rc<Step>>,
    defaults: BTreeMap<String, String>,
    outputs: BTreeMap<String, String>,
    required: BTreeSet<String>,
    paths: HashMap<RelativePathBuf, (Id<'repo>, EntryMode)>,
    dirs: Vec<(RelativePathBuf, EntryMode)>,
}

impl<'repo> ActionContext<'repo> {
    /// Load the action, exporting its tree into `dir` if `export` is set.
    ///
    /// The whole tree is exported for every kind of action, so that scripts
    /// can resolve sibling modules (such as code-split chunks) and
    /// `package.json` relative to their original location, just like on a
    /// GitHub runner.
    pub(super) fn load(self, kind: ActionRunnerKind, dir: &Path, export: bool) -> Result<Action> {
        let kind = match kind {
            ActionRunnerKind::Node(node) => {
                let Ok(node_version) = u64::from_str(node.as_ref()) else {
                    return Err(Message::ActionInvalidNodeVersion {
                        node: node.to_string(),
                    }
                    .into());
                };

                let main = self
                    .script(dir, self.main.as_deref(), "main")?
                    .context(Message::ActionMissingMainScript)?;
                let pre = self.script(dir, self.pre.as_deref(), "pre")?;
                let post = self.script(dir, self.post.as_deref(), "post")?;

                ActionKind::Node {
                    main,
                    pre,
                    pre_if: self.pre_if,
                    post,
                    post_if: self.post_if,
                    node_version,
                }
            }
            ActionRunnerKind::Composite => ActionKind::Composite { steps: self.steps },
        };

        if export {
            tracing::debug!(?dir, "Exporting action");
            export_tree(dir, &self.dirs, &self.paths)?;
        }

        Ok(Action {
            kind,
            defaults: self.defaults,
            outputs: self.outputs,
        })
    }

    /// Resolve a script of a node action to its path in the exported tree.
    fn script(
        &self,
        dir: &Path,
        relative_path: Option<&RelativePath>,
        name: &str,
    ) -> Result<Option<Rc<Path>>> {
        let Some(relative_path) = relative_path else {
            return Ok(None);
        };

        let relative_path = self.dir.join(relative_path).normalize();

        if !self.paths.contains_key(&relative_path) {
            return Err(Message::ActionMissingScript {
                name: name.to_owned(),
                path: relative_path.to_string(),
            }
            .into());
        }

        Ok(Some(Rc::from(relative_path.to_path(dir))))
    }

    fn process_actions_yml(&mut self, action_yml: &yaml::Document, eval: &Eval) -> Result<()> {
        let Some(action_yml) = action_yml.as_ref().as_mapping() else {
            return Err(Message::ActionExpectedMapping.into());
        };

        let runs = action_yml.get("runs").and_then(|v| v.as_mapping());

        if let Some(runs) = runs {
            let using = runs
                .get("using")
                .and_then(|v| v.as_str())
                .context(Message::ActionMissingRunsUsing)?;

            if let Some(version) = using.strip_prefix("node") {
                self.kind = Some(ActionRunnerKind::Node(version.trim().into()));
            } else if using == "composite" {
                self.kind = Some(ActionRunnerKind::Composite);
            } else {
                return Err(Message::ActionUnsupportedRunsUsing {
                    using: using.to_owned(),
                }
                .into());
            }

            let (steps, _, _) = workflows::load_steps(&runs, &RunDefaults::default(), eval)?;
            self.steps = steps;

            if let Some(s) = runs.get("pre").and_then(|v| v.as_str()) {
                self.pre = Some(RelativePathBuf::from(s.trim().to_owned()));
            }

            if let Some(s) = runs.get("pre-if").and_then(|v| v.as_str()) {
                self.pre_if = Some(s.to_owned());
            }

            if let Some(s) = runs.get("main").and_then(|v| v.as_str()) {
                self.main = Some(RelativePathBuf::from(s.trim().to_owned()));
            }

            if let Some(s) = runs.get("post").and_then(|v| v.as_str()) {
                self.post = Some(RelativePathBuf::from(s.trim().to_owned()));
            }

            if let Some(s) = runs.get("post-if").and_then(|v| v.as_str()) {
                self.post_if = Some(s.to_owned());
            }
        }

        let inputs = action_yml
            .get("inputs")
            .and_then(|value| value.as_mapping());

        if let Some(inputs) = inputs {
            for (key, value) in inputs.iter() {
                let (Ok(key), Some(value)) = (str::from_utf8(key), value.as_mapping()) else {
                    continue;
                };

                if let Some(default) = value.get("default") {
                    let value = workflows::value_to_text(default).with_context(|| {
                        Message::ActionInputDefault {
                            key: key.to_owned(),
                        }
                    })?;
                    self.defaults
                        .insert(key.to_owned(), value.unwrap_or_default());
                }

                if let Some(true) = value.get("required").and_then(|v| v.as_bool()) {
                    self.required.insert(key.to_owned());
                }
            }
        }

        let outputs = action_yml
            .get("outputs")
            .and_then(|value| value.as_mapping());

        if let Some(outputs) = outputs {
            for (key, value) in outputs.iter() {
                let (Ok(key), Some(value)) = (str::from_utf8(key), value.as_mapping()) else {
                    continue;
                };

                if let Some(value) = value.get("value") {
                    let value = workflows::value_to_text(value).with_context(|| {
                        Message::ActionOutputValue {
                            key: key.to_owned(),
                        }
                    })?;
                    self.outputs
                        .insert(key.to_owned(), value.unwrap_or_default());
                }
            }
        }

        Ok(())
    }
}

/// Export the given directories and files of an action into `dir`.
#[allow(
    clippy::disallowed_methods,
    reason = "the action is run from the directory"
)]
fn export_tree(
    dir: &Path,
    dirs: &[(RelativePathBuf, EntryMode)],
    paths: &HashMap<RelativePathBuf, (Id<'_>, EntryMode)>,
) -> Result<()> {
    // Directories are in breadth-first order, so parents come first.
    for (path, _) in dirs {
        let path = path.to_path(dir);

        match fs::create_dir(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                return Err(e).with_context(|| Message::CreatingDir(path));
            }
        }
    }

    for (path, (id, mode)) in paths {
        let path = path.to_path(dir);
        let object = id.object().context(Message::ActionGitObject)?;

        let mut f = File::create(&path).with_context(|| Message::CreatingFile(path.clone()))?;

        f.write_all(&object.data[..])
            .with_context(|| Message::WritingFile(path.clone()))?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let meta = f
                .metadata()
                .with_context(|| Message::ReadingMetadata(path.clone()))?;
            let mut perm = meta.permissions();
            perm.set_mode(mode.value() as u32);

            f.set_permissions(perm)
                .with_context(|| Message::SettingPermissions(path.clone()))?;
        }

        #[cfg(not(unix))]
        {
            _ = mode;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::process::Command;

    use gix::ObjectId;
    use gix::objs::tree::EntryKind;
    use relative_path::RelativePath;

    use super::ActionKind;
    use crate::workflows::Eval;

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(["-c", "user.name=kick", "-c", "user.email=kick@example.com"])
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?} failed: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    #[test]
    fn defaults_and_outputs_become_text() {
        let src = "inputs:\n  none: {default: }\n  float: {default: 3.10}\n  no: {default: false}\n\
                   outputs:\n  one: {value: 1}\n";
        let doc = nondestructive::yaml::from_slice(src).unwrap();
        let mut cx = super::ActionContext::default();
        cx.process_actions_yml(&doc, Eval::empty()).unwrap();

        assert_eq!(cx.defaults["none"], "");
        assert_eq!(cx.defaults["float"], "3.1");
        assert_eq!(cx.defaults["no"], "false");
        assert_eq!(cx.outputs["one"], "1");
    }

    /// Load the action in `dir` of a repository with the given files, where
    /// `None` is a submodule.
    fn load_from(
        dir: &str,
        files: &[(&str, Option<&str>)],
    ) -> Result<(super::Action, Vec<String>), String> {
        let tmp = tempfile::tempdir().unwrap();
        let repo = gix::init_bare(tmp.path()).unwrap();
        let mut tree = repo.empty_tree().edit().unwrap();

        for &(path, contents) in files {
            let (kind, id) = match contents {
                Some(contents) => (EntryKind::Blob, repo.write_blob(contents).unwrap().detach()),
                None => (EntryKind::Commit, ObjectId::from([1; 20])),
            };

            tree.upsert(path, kind, id).unwrap();
        }

        let id = tree.write().unwrap().detach();
        let mut files = Vec::new();
        let dir = RelativePath::new(dir);

        let (kind, cx) = super::load(&repo, Eval::empty(), id, dir, &mut files)
            .map_err(|error| error.display_chain().to_string())?;

        let action = cx.load(kind, Path::new("/work"), false);
        let action = action.map_err(|error| error.display_chain().to_string())?;
        let files = files.iter().map(|(path, _)| path.to_string()).collect();
        Ok((action, files))
    }

    fn main_of(action: &super::Action) -> &Path {
        match &action.kind {
            ActionKind::Node { main, .. } => main,
            kind => panic!("expected a node action, got {kind:?}"),
        }
    }

    const NODE: &str = "runs:\n  using: node20\n  main: dist/index.js\n";
    const RESTORE: &str = "runs:\n  using: node20\n  main: ../dist/restore.js\n";
    const DOCKER: &str = "runs:\n  using: docker\n";

    #[test]
    fn only_the_manifest_of_the_action_is_used() {
        let files = [
            ("action.yml", Some(NODE)),
            ("dist/index.js", Some("")),
            ("dist/restore.js", Some("")),
            ("restore/action.yaml", Some(RESTORE)),
            ("tests/bad/action.yml", Some(DOCKER)),
            ("tests/both/action.yaml", Some(DOCKER)),
            ("tests/both/action.yml", Some(RESTORE)),
        ];

        let (action, found) = load_from("", &files).unwrap();
        assert_eq!(main_of(&action), Path::new("/work/dist/index.js"));
        assert_eq!(found.len(), files.len());

        let (action, found) = load_from("restore", &files).unwrap();
        assert_eq!(main_of(&action), Path::new("/work/dist/restore.js"));
        assert_eq!(found.len(), files.len());

        for (dir, expected) in [
            (
                "tests/bad",
                "Processing tests/bad/action.yml: Unsupported .runs.using: docker",
            ),
            (
                "tests/both",
                "Missing main script in repo: tests/dist/restore.js",
            ),
            ("tests", "There is no tests/action.yml or tests/action.yaml"),
        ] {
            assert_eq!(load_from(dir, &files).err().as_deref(), Some(expected));
        }
    }

    #[test]
    fn submodules_are_left_out() {
        let files = [
            ("action.yml", Some(NODE)),
            ("dist/index.js", Some("")),
            ("vendor/module", None),
        ];

        let (action, found) = load_from("", &files).unwrap();
        assert_eq!(main_of(&action), Path::new("/work/dist/index.js"));
        assert_eq!(found, ["action.yml", "dist/index.js"]);
    }

    /// A node action whose main script imports a code-split sibling chunk, as
    /// produced by rollup, esbuild or vite.
    #[test]
    fn node_action_imports_sibling_module() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let work = tmp.path().join("work");
        fs::create_dir_all(src.join("dist")).unwrap();
        fs::create_dir_all(&work).unwrap();

        fs::write(
            src.join("action.yml"),
            "name: test\nruns:\n  using: node24\n  main: ./dist/main.js\n  post: dist/post.js\n",
        )
        .unwrap();
        fs::write(src.join("package.json"), r#"{"type": "module"}"#).unwrap();
        fs::write(
            src.join("dist/chunk-ABC123.js"),
            "export const greeting = 'hello from chunk';\n",
        )
        .unwrap();
        fs::write(
            src.join("dist/main.js"),
            "import { greeting } from './chunk-ABC123.js';\nconsole.log(greeting);\n",
        )
        .unwrap();
        fs::write(
            src.join("dist/post.js"),
            "import { greeting } from './chunk-ABC123.js';\nconsole.log('post: ' + greeting);\n",
        )
        .unwrap();

        git(&src, &["init", "-q"]);
        git(&src, &["add", "."]);
        git(&src, &["commit", "-q", "-m", "action"]);
        let id = git(&src, &["rev-parse", "HEAD"]);
        let id = ObjectId::from_hex(id.trim().as_bytes()).unwrap();

        let repo = gix::open(&src).unwrap();
        let mut files = Vec::new();
        let (kind, cx) =
            super::load(&repo, Eval::empty(), id, RelativePath::new(""), &mut files).unwrap();
        let action = cx.load(kind, &work, true).unwrap();

        let ActionKind::Node {
            main,
            pre,
            post,
            node_version,
            ..
        } = &action.kind
        else {
            panic!("expected a node action, got {:?}", action.kind);
        };

        assert_eq!(*node_version, 24);
        assert_eq!(&**main, work.join("dist/main.js"));
        assert!(pre.is_none());
        assert_eq!(post.as_deref(), Some(&*work.join("dist/post.js")));
        assert!(work.join("dist/chunk-ABC123.js").is_file());
        assert!(work.join("package.json").is_file());
        assert!(work.join("action.yml").is_file());

        // Run the exported script the way kick does, if node is available.
        if let Ok(output) = Command::new("node").arg(&**main).output() {
            assert!(output.status.success(), "node failed: {output:?}");
            assert_eq!(
                String::from_utf8(output.stdout).unwrap(),
                "hello from chunk\n"
            );
        }
    }
}
