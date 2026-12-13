use super::{RString, TAG_END, TAG_START, encode};

/// Secrets which are redacted wherever they occur in a string.
#[derive(Default)]
pub(crate) struct Secrets {
    values: Vec<String>,
}

impl Secrets {
    /// Add a secret, which is ignored if it contains characters which can't be
    /// redacted.
    pub(crate) fn insert(&mut self, secret: &str) {
        if !secret.is_empty() && secret.chars().all(|c| encode(c).is_some()) {
            self.values.push(secret.to_owned());
        }
    }

    /// Redact every occurrence of a secret, including those which overlap.
    pub(crate) fn redact(&self, value: &str) -> RString {
        let mut out = RString::with_capacity(value.len());
        let mut chars = value.chars();
        // How many more bytes are part of a secret.
        let mut secret = 0usize;

        loop {
            let rest = chars.as_str();
            let found = self.values.iter().filter(|s| rest.starts_with(&***s));
            let found = found.map(String::len).max().unwrap_or_default();

            let Some(c) = chars.next() else {
                break;
            };

            if secret == 0 && found > 0 {
                out.0.push_str(TAG_START);
            }

            secret = secret.max(found);

            if secret == 0 {
                out.0.push(c);
                continue;
            }

            out.0.extend(encode(c));
            secret = secret.saturating_sub(c.len_utf8());

            if secret == 0 {
                out.0.push_str(TAG_END);
            }
        }

        out
    }
}
