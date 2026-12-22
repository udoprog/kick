use std::borrow::Cow;
use std::mem;

use super::{REDACTION, RString, TAG_END, TAG_START, encode};

/// The least number of characters in a line of a secret for the line to be
/// redacted by itself. Shorter ones, such as the braces of a JSON document, are
/// found all over in what isn't secret.
const MIN_LINE: usize = 4;

/// Secrets which are redacted wherever they occur in a string.
#[derive(Default, Clone)]
pub(crate) struct Secrets {
    /// The secrets which can be kept encoded in an [`RString`].
    values: Vec<String>,
    /// Everything which is hidden in what is shown.
    patterns: Vec<Vec<u8>>,
}

impl Secrets {
    /// Add a secret.
    ///
    /// It is ignored by [`Secrets::redact`] if it contains characters which
    /// can't be redacted.
    pub(crate) fn insert(&mut self, secret: &str) {
        if !secret.is_empty() && secret.chars().all(|c| encode(c).is_some()) {
            self.values.push(secret.to_owned());
        }

        let secret = secret.trim();
        self.insert_pattern(secret);

        for line in secret.lines().map(str::trim) {
            if line.chars().count() >= MIN_LINE {
                self.insert_pattern(line);
            }
        }
    }

    /// Add every secret in `other`.
    pub(crate) fn extend(&mut self, other: &Self) {
        for value in &other.values {
            if !self.values.contains(value) {
                self.values.push(value.clone());
            }
        }

        for pattern in &other.patterns {
            if !self.patterns.contains(pattern) {
                self.patterns.push(pattern.clone());
            }
        }
    }

    /// Hide `text`, also as it is written in a JSON string.
    fn insert_pattern(&mut self, text: &str) {
        let json = serde_json::to_string(text).unwrap_or_default();
        let escaped = json.strip_prefix('"').and_then(|s| s.strip_suffix('"'));

        for pattern in [Some(text), escaped].into_iter().flatten() {
            let pattern = pattern.as_bytes();

            if !pattern.is_empty() && !self.patterns.iter().any(|p| p == pattern) {
                self.patterns.push(pattern.to_vec());
            }
        }
    }

    /// Replace every secret in `text` with `***`.
    ///
    /// Unlike [`Secrets::redact`] this can't be undone, and works for any
    /// secret. It is borrowed if there is nothing to hide.
    pub(crate) fn hide<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let hidden = self.hide_bytes(text.as_bytes());

        if hidden == text.as_bytes() {
            return Cow::Borrowed(text);
        }

        Cow::Owned(String::from_utf8_lossy(&hidden).into_owned())
    }

    /// Like [`Secrets::hide`], for what isn't necessarily text.
    pub(crate) fn hide_bytes(&self, bytes: &[u8]) -> Vec<u8> {
        let mut redactor = self.redactor();
        let mut out = redactor.push(bytes);
        out.extend(redactor.finish());
        out
    }

    /// Like [`Secrets::hide_bytes`], for what comes in pieces.
    pub(crate) fn redactor(&self) -> Redactor {
        Redactor {
            patterns: self.patterns.clone(),
            held: Vec::new(),
            secret: 0,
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

/// Hides secrets in bytes which come in pieces, see [`Secrets::redactor`].
pub(crate) struct Redactor {
    patterns: Vec<Vec<u8>>,
    /// The end of what has come so far, which could be the start of a secret.
    held: Vec<u8>,
    /// How many more bytes are part of a secret which is already replaced.
    secret: usize,
}

impl Redactor {
    /// Add what comes next, and get everything which is known not to be the
    /// start of a secret.
    pub(crate) fn push(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.held.extend_from_slice(bytes);
        self.take(false)
    }

    /// Get what is left once nothing more comes.
    pub(crate) fn finish(&mut self) -> Vec<u8> {
        self.take(true)
    }

    fn take(&mut self, is_end: bool) -> Vec<u8> {
        let held = mem::take(&mut self.held);
        let mut out = Vec::with_capacity(held.len());
        let mut rest = held.as_slice();

        while let Some((&byte, tail)) = rest.split_first() {
            let found = self.patterns.iter().filter(|p| rest.starts_with(p));
            let found = found.map(Vec::len).max().unwrap_or_default();

            if self.secret == 0 && found > 0 {
                out.extend_from_slice(REDACTION.as_bytes());
            }

            self.secret = self.secret.max(found);

            // A longer secret might start here, also if a shorter one does.
            let is_start = |p: &Vec<u8>| p.len() > rest.len() && p.starts_with(rest);

            if !is_end && self.patterns.iter().any(is_start) {
                break;
            }

            if self.secret == 0 {
                out.push(byte);
            }

            self.secret = self.secret.saturating_sub(1);
            rest = tail;
        }

        self.held = rest.to_vec();
        out
    }
}
