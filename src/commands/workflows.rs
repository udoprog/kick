use std::mem::take;
use std::rc::Rc;
use std::str;

use relative_path::RelativePathBuf;

use crate::error::{Error, Message, Result};

use crate::config::{Distribution, Os};
use crate::rstr::RStr;
use crate::workflows::{Filtered, Job, JobKind, Matrix, RunsOn, Steps, WorkflowManifest};

use super::{Batch, RunOn, SessionConfig, StepEnv, build_steps};

/// A collection of loaded workflows.
pub(crate) struct LoadedWorkflow<'a, 'cx> {
    workflows: &'a LoadedWorkflows<'a, 'cx>,
    manifest: &'a WorkflowManifest<'a, 'cx>,
    jobs: &'a [Job],
}

impl<'cx> LoadedWorkflow<'_, 'cx> {
    /// Get the identifier of the workflow.
    pub(crate) fn id(&self) -> &str {
        self.manifest.id()
    }

    /// Iterate over all jobs in the current workflow.
    pub(crate) fn jobs(&self) -> impl Iterator<Item = LoadedJob<'_, 'cx>> + '_ {
        let workflow_id = self.manifest.id();
        self.jobs.iter().map(move |job| LoadedJob {
            workflows: self.workflows,
            workflow_id,
            job,
        })
    }
}

/// A single loaded job.
pub(crate) struct LoadedJob<'a, 'cx> {
    workflows: &'a LoadedWorkflows<'a, 'cx>,
    workflow_id: &'a str,
    job: &'a Job,
}

impl<'cx> LoadedJob<'_, 'cx> {
    /// Get the identifier of the job.
    pub(crate) fn id(&self) -> &str {
        &self.job.id
    }

    /// The reusable workflow called by the job, which has no matrices to build.
    pub(crate) fn uses(&self) -> Option<&str> {
        match &self.job.kind {
            JobKind::Reusable { uses, .. } => Some(uses),
            JobKind::Steps { .. } => None,
        }
    }

    /// What came out of filtering its matrix.
    pub(crate) fn filtered(&self) -> &Filtered {
        &self.job.filtered
    }

    /// The number of combinations of its matrix which are left, also if it
    /// calls a reusable workflow.
    pub(crate) fn combinations(&self) -> usize {
        self.job.matrices().count()
    }

    /// Iterate over all matrices of the current job.
    pub(crate) fn matrices(&self) -> impl Iterator<Item = LoadedJobMatrix<'_, 'cx>> + '_ {
        let workflow_id = self.workflow_id;
        let job_id = self.job.id.as_str();
        self.job
            .steps()
            .iter()
            .map(move |(matrix, steps)| LoadedJobMatrix {
                workflows: self.workflows,
                workflow_id,
                job_id,
                matrix,
                steps,
            })
    }
}

/// A single loaded job.
pub(crate) struct LoadedJobMatrix<'a, 'cx> {
    workflows: &'a LoadedWorkflows<'a, 'cx>,
    workflow_id: &'a str,
    job_id: &'a str,
    matrix: &'a Matrix,
    steps: &'a Steps,
}

impl LoadedJobMatrix<'_, '_> {
    /// Get the expanded name of a job.
    pub(crate) fn name(&self) -> Option<&RStr> {
        self.steps.name.as_deref()
    }

    /// Get the matrix associated with the loaded job.
    pub(crate) fn matrix(&self) -> &Matrix {
        self.matrix
    }

    /// Build a batch from the current job matrix.
    pub(crate) fn build(
        &self,
        parent_step_id: Option<&Rc<RStr>>,
        same_os: bool,
        current_os: &Os,
    ) -> Result<Batch> {
        let label = format!("{} / {}", self.workflow_id, self.job_id);
        self.workflows.build_batch(
            Some(label),
            self.matrix,
            self.steps,
            parent_step_id,
            same_os,
            current_os,
        )
    }
}

/// Loaded workflows.
pub(crate) struct LoadedWorkflows<'a, 'cx> {
    batch: &'a SessionConfig<'a, 'cx>,
    workflows: Vec<(WorkflowManifest<'a, 'cx>, Vec<Job>)>,
    unread: Vec<(String, Error)>,
    left_out: Vec<(RelativePathBuf, RelativePathBuf)>,
}

impl<'a, 'cx> LoadedWorkflows<'a, 'cx> {
    /// Construct a new collection of loaded workflows.
    pub(super) fn new(batch: &'a SessionConfig<'a, 'cx>) -> Self {
        Self {
            batch,
            workflows: Vec::new(),
            unread: Vec::new(),
            left_out: Vec::new(),
        }
    }

    pub(super) fn insert(&mut self, workflow: WorkflowManifest<'a, 'cx>, jobs: Vec<Job>) {
        self.workflows.push((workflow, jobs));
    }

    pub(super) fn insert_unread(&mut self, id: &str, error: Error) {
        self.unread.push((id.to_owned(), error));
    }

    pub(super) fn insert_left_out(&mut self, path: RelativePathBuf, used: RelativePathBuf) {
        self.left_out.push((path, used));
    }

    /// Test if there is no workflow which could be read.
    pub(crate) fn is_empty(&self) -> bool {
        self.workflows.is_empty()
    }

    /// Take the identifiers of the workflows which couldn't be read, and why.
    pub(crate) fn take_unread(&mut self) -> Vec<(String, Error)> {
        take(&mut self.unread)
    }

    /// The files which aren't used, and the one which is used instead of each.
    pub(crate) fn left_out(&self) -> &[(RelativePathBuf, RelativePathBuf)] {
        &self.left_out
    }

    /// Iterate over workflows.
    pub(crate) fn iter(&self) -> impl Iterator<Item = LoadedWorkflow<'_, 'cx>> + '_ {
        self.workflows
            .iter()
            .map(|(manifest, jobs)| LoadedWorkflow {
                workflows: self,
                manifest,
                jobs,
            })
    }

    /// Add jobs from a workflows, matrix, and associated steps.
    pub(super) fn build_batch(
        &self,
        label: Option<String>,
        matrix: &Matrix,
        steps: &Steps,
        parent_step_id: Option<&Rc<RStr>>,
        same_os: bool,
        current_os: &Os,
    ) -> Result<Batch> {
        let (run_on, os) = if same_os {
            (RunOn::Same, current_os.clone())
        } else {
            let Some((os, dist)) = system(&steps.runs_on) else {
                return Err(Message::UnsupportedRunsOn {
                    runs_on: steps.runs_on.to_string(),
                }
                .into());
            };

            (RunOn::from_os(self.batch, &os, dist)?, os)
        };

        let env = StepEnv::from_job(self.batch.job_env(&steps.env));

        self.batch.unset.extend(&steps.unset);

        let commands = build_steps(
            self.batch,
            None,
            parent_step_id,
            None,
            &steps.steps,
            None,
            &env,
        )?;

        Ok(Batch::new(
            run_on,
            os,
            vec![commands],
            if !matrix.is_empty() {
                Some(matrix.clone())
            } else {
                None
            },
            label,
        ))
    }
}

/// The system asked for by the first label which names one, like those of the
/// runners hosted by GitHub, and `linux` which self-hosted runners have.
fn system(runs_on: &RunsOn) -> Option<(Os, Distribution)> {
    runs_on.labels.iter().find_map(|label| {
        let label = label.to_exposed();
        let name = label.split('-').next()?.to_ascii_lowercase();

        match name.as_str() {
            "ubuntu" | "linux" => Some((Os::Linux, Distribution::Ubuntu)),
            "windows" => Some((Os::Windows, Distribution::Other)),
            "macos" => Some((Os::Mac, Distribution::Other)),
            _ => None,
        }
    })
}

#[cfg(test)]
mod tests {
    use crate::config::Os;
    use crate::rstr::RString;
    use crate::workflows::RunsOn;

    #[test]
    fn system_is_that_of_the_first_label_which_names_one() {
        for (labels, expected) in [
            (&["ubuntu-latest"][..], Some(Os::Linux)),
            (&["windows-2025"], Some(Os::Windows)),
            (&["macos-latest"], Some(Os::Mac)),
            (&["self-hosted", "linux", "x64"], Some(Os::Linux)),
            (&["self-hosted", "macOS", "ARM64"], Some(Os::Mac)),
            (&["self-hosted", "gpu"], None),
            (&[], None),
        ] {
            let runs_on = RunsOn {
                group: None,
                labels: labels.iter().map(|&label| RString::from(label)).collect(),
            };

            let system = super::system(&runs_on).map(|(os, _)| os);
            assert_eq!(system, expected, "{labels:?}");
        }
    }
}
