use std::mem::take;

use super::{RStr, TAG_END, TAG_START, decode};

/// An iterator over the chunks of a redacted string.
///
/// See [`Redact::chunks`][super::Redact::chunks].
pub(crate) struct Chunks<'a> {
    string: &'a str,
}

impl<'a> Chunks<'a> {
    pub(crate) fn new(string: &'a str) -> Self {
        Self { string }
    }

    /// Get the remaining redacted string.
    pub(crate) fn as_rstr(&self) -> &'a RStr {
        RStr::new(self.string)
    }
}

impl<'a> Iterator for Chunks<'a> {
    type Item = Chunk<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.string.is_empty() {
            return None;
        }

        let string = take(&mut self.string);
        let (public, rest) = string.split_once(TAG_START).unwrap_or((string, ""));
        let (redacted, rest) = rest.split_once(TAG_END).unwrap_or((rest, ""));
        self.string = rest;

        Some(Chunk { public, redacted })
    }
}

/// A chunk of a redacted string.
///
/// See [`Redact::chunks`][super::Redact::chunks].
pub(crate) struct Chunk<'a> {
    public: &'a str,
    redacted: &'a str,
}

impl<'a> Chunk<'a> {
    /// Get the public part of the chunk.
    pub(crate) fn public(&self) -> &'a str {
        self.public
    }

    /// Get the redacted part of the chunk.
    #[inline]
    pub(crate) fn redacted(&self) -> Redacted<'a> {
        Redacted {
            string: self.redacted,
        }
    }
}

/// A redacted string.
pub(crate) struct Redacted<'a> {
    string: &'a str,
}

impl Redacted<'_> {
    /// Test if the redacted component is empty.
    pub(crate) fn is_empty(&self) -> bool {
        self.string.is_empty()
    }
}

impl Iterator for Redacted<'_> {
    type Item = char;

    fn next(&mut self) -> Option<Self::Item> {
        let mut it = self.string.chars();

        let Some(c) = it.next() else {
            self.string = "";
            return None;
        };

        self.string = it.as_str();

        Some(decode(c))
    }
}
