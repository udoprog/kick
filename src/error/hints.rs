use std::io;

use super::{Error, Message, Source};

/// Inspect the typed error chain and collect actionable hints for the user.
pub(super) fn collect_hints(error: &Error) -> Vec<String> {
    let mut hints = Vec::new();
    let leaf = error.leaf_source();

    for message in error.messages() {
        match message {
            Message::Spawning { program, .. } | Message::Executing { program, .. } => {
                if let Some(Source::Io(io_err)) = leaf
                    && io_err.kind() == io::ErrorKind::NotFound
                {
                    push_unique(
                        &mut hints,
                        format!("make sure `{program}` is installed and available on your PATH"),
                    );
                }
            }
            Message::RestoreFileChanged { path, kept } => {
                push_unique(
                    &mut hints,
                    format!(
                        "compare `{}` with `{}` and merge or restore manually",
                        path.display(),
                        kept.display()
                    ),
                );
            }
            _ => {}
        }
    }

    if hints.is_empty()
        && let Some(Source::Io(io_err)) = leaf
        && io_err.kind() == io::ErrorKind::PermissionDenied
    {
        push_unique(
            &mut hints,
            String::from("check file or directory permissions"),
        );
    }

    hints
}

fn push_unique(hints: &mut Vec<String>, hint: String) {
    if !hints.contains(&hint) {
        hints.push(hint);
    }
}
