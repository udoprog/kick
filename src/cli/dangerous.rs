use std::fmt::Write;

use crate::cli::with_repos::repo_label;
use crate::ctxt::Ctxt;
use crate::error::{Message, Result};
use crate::model::{Repo, RepoSource};

/// An action which needs `--allow-dangerous <phrase>` when it affects more
/// than `threshold` things.
///
/// This guards against accidents rather than being an authorization, since
/// being refused tells which phrase to use.
pub(crate) struct Dangerous {
    /// What the action does, such as `publish crates from 2 repos`.
    pub(crate) action: String,
    /// A single word which needs no quoting, and differs when the extent of
    /// the action does.
    pub(crate) phrase: String,
    pub(crate) threshold: usize,
    pub(crate) affected: Vec<Affected>,
}

/// Something affected by a dangerous action.
pub(crate) struct Affected {
    pub(crate) name: String,
    pub(crate) details: Vec<String>,
}

impl Affected {
    /// A repo, whose name tells if it was found through `discover`.
    pub(crate) fn repo(cx: &Ctxt<'_>, repo: &Repo, details: Vec<String>) -> Self {
        let mut name = repo_label(cx, repo.path());

        if repo
            .source_list()
            .any(|s| matches!(s, RepoSource::Discovered(..)))
        {
            name.push_str(" (found through `discover`)");
        }

        Self { name, details }
    }
}

impl Dangerous {
    /// The phrase the action needs, if it needs one.
    pub(crate) fn required(&self) -> Option<&str> {
        (self.affected.len() > self.threshold).then_some(self.phrase.as_str())
    }

    /// Fail unless the action may go ahead with the `given` phrase.
    ///
    /// A phrase which is given must match even if none is needed, unless
    /// there is nothing to do.
    pub(crate) fn check(&self, given: Option<&str>) -> Result<()> {
        if self.affected.is_empty() || given == Some(self.phrase.as_str()) {
            return Ok(());
        }

        let required = self.required();

        if given.is_none() && required.is_none() {
            return Ok(());
        }

        let mut affected_lines = String::new();

        for affected in &self.affected {
            let _ = write!(
                affected_lines,
                "\n  {}: {}",
                affected.name,
                affected.details.join(", ")
            );
        }

        match given {
            Some(given) => Err(Message::DangerousWrongPhrase {
                given: given.to_owned(),
                action: self.action.clone(),
                affected: affected_lines,
                phrase: self.phrase.clone(),
                optional: if required.is_none() {
                    ", or leave the option out,"
                } else {
                    ""
                },
            }
            .into()),
            None => Err(Message::DangerousRefused {
                action: self.action.clone(),
                affected: affected_lines,
                phrase: self.phrase.clone(),
            }
            .into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Affected, Dangerous};

    fn dangerous(count: usize) -> Dangerous {
        Dangerous {
            action: format!("remove {count} things"),
            phrase: format!("remove-{count}-things"),
            threshold: 1,
            affected: (0..count)
                .map(|n| Affected {
                    name: format!("thing{n}"),
                    details: vec![String::from("a"), String::from("b")],
                })
                .collect(),
        }
    }

    fn error(count: usize, given: Option<&str>) -> String {
        dangerous(count).check(given).unwrap_err().to_string()
    }

    #[test]
    fn over_threshold_needs_exact_phrase() {
        assert_eq!(dangerous(2).required(), Some("remove-2-things"));
        assert!(dangerous(2).check(Some("remove-2-things")).is_ok());

        assert_eq!(
            error(2, None),
            "Refusing to remove 2 things:\n  \
             thing0: a, b\n  \
             thing1: a, b\n\
             Pass `--allow-dangerous remove-2-things` to go ahead"
        );

        for given in [
            "remove-1-things",
            "remove-3-things",
            "Remove-2-things",
            "remove-2-things ",
            "remove-2",
            "",
        ] {
            assert_eq!(
                error(2, Some(given)),
                format!(
                    "`--allow-dangerous {given}` is not the phrase needed to remove 2 things:\n  \
                     thing0: a, b\n  \
                     thing1: a, b\n\
                     Pass `--allow-dangerous remove-2-things` to go ahead"
                )
            );
        }
    }

    #[test]
    fn within_threshold_needs_no_phrase() {
        assert_eq!(dangerous(1).required(), None);
        assert!(dangerous(1).check(None).is_ok());
        assert!(dangerous(1).check(Some("remove-1-things")).is_ok());

        let error = error(1, Some("remove-2-things"));
        assert!(
            error.ends_with(
                "Pass `--allow-dangerous remove-1-things`, or leave the option out, to go ahead"
            ),
            "{error}"
        );
    }

    #[test]
    fn nothing_affected_is_allowed() {
        assert!(dangerous(0).check(None).is_ok());
        assert!(dangerous(0).check(Some("remove-2-things")).is_ok());
    }
}
