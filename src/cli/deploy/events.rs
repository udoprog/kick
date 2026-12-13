//! What the script which carries out a deployment says as it runs.
//!
//! It reports each command as it starts and ends on its stdout, mixed with
//! whatever the commands print. [`Decoder`] tells the two apart.

use bstr::ByteSlice;

/// What lines with events start with.
///
/// This is random, so that nothing a command prints is taken for an event.
pub(super) struct Marker(String);

impl Marker {
    pub(super) fn random() -> Self {
        Self::new(rand::random())
    }

    pub(super) fn new(id: u128) -> Self {
        Self(format!("kick-{id:032x}"))
    }

    pub(super) fn split(&self) -> (&str, &str) {
        self.0.split_at_checked(16).unwrap_or((&self.0, ""))
    }
}

/// Something which happened while the script runs.
///
/// Commands are identified by the index of their step and their index in it.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Event {
    /// A command printed something.
    Output(Vec<u8>),
    Started {
        step: usize,
        command: usize,
    },
    Ended {
        step: usize,
        command: usize,
        code: i32,
    },
    /// The script is over.
    Exited {
        code: i32,
    },
}

impl Event {
    fn parse(line: &str) -> Option<Self> {
        let parts = line.split(' ').collect::<Vec<_>>();

        Some(match parts[..] {
            ["start", step, command] => Event::Started {
                step: step.parse().ok()?,
                command: command.parse().ok()?,
            },
            ["end", step, command, code] => Event::Ended {
                step: step.parse().ok()?,
                command: command.parse().ok()?,
                code: code.parse().ok()?,
            },
            ["exit", code] => Event::Exited {
                code: code.parse().ok()?,
            },
            _ => return None,
        })
    }
}

/// Splits the stdout of the script into events.
pub(super) struct Decoder {
    /// The marker and the space which follows it.
    marker: Vec<u8>,
    /// What might turn out to be an event once there is more of it.
    pending: Vec<u8>,
}

impl Decoder {
    pub(super) fn new(marker: &Marker) -> Self {
        Self {
            marker: format!("{} ", marker.0).into_bytes(),
            pending: Vec::new(),
        }
    }

    pub(super) fn feed(&mut self, bytes: &[u8]) -> Vec<Event> {
        let mut events = Vec::new();

        self.pending.extend_from_slice(bytes);
        let pending = std::mem::take(&mut self.pending);
        let mut rest = &pending[..];

        // NB: A command might not end what it prints with a newline, so the
        // marker can be anywhere in a line.
        while let Some((before, after)) = rest.split_once_str(&self.marker) {
            let Some((line, after)) = after.split_once_str("\n") else {
                self.pending = rest.to_vec();
                return events;
            };

            push_output(&mut events, before);

            match line.to_str().ok().and_then(Event::parse) {
                Some(event) => events.push(event),
                None => push_output(&mut events, line),
            }

            rest = after;
        }

        // NB: Anything which can't be the start of a marker is let through
        // right away, since it might be a prompt.
        let output = (1..self.marker.len())
            .rev()
            .filter_map(|n| rest.strip_suffix(self.marker.get(..n)?))
            .next()
            .unwrap_or(rest);

        self.pending = rest.strip_prefix(output).unwrap_or_default().to_vec();
        push_output(&mut events, output);
        events
    }

    /// What is left once there is nothing more to feed.
    pub(super) fn finish(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending)
    }
}

fn push_output(events: &mut Vec<Event>, output: &[u8]) {
    if !output.is_empty() {
        events.push(Event::Output(output.to_vec()));
    }
}

#[cfg(test)]
mod tests {
    use super::{Decoder, Event, Marker};

    const MARKER: &str = "kick-00000000000000000000000000000001";

    fn marker() -> Marker {
        Marker::new(1)
    }

    /// Decode the given chunks, with adjacent output joined.
    fn decode<'a>(chunks: impl IntoIterator<Item = &'a [u8]>) -> Vec<Event> {
        let mut decoder = Decoder::new(&marker());
        let mut events = Vec::new();

        for chunk in chunks {
            events.extend(decoder.feed(chunk));
        }

        events.push(Event::Output(decoder.finish()));

        let mut joined = Vec::<Event>::new();

        for event in events {
            match (joined.last_mut(), event) {
                (_, Event::Output(output)) if output.is_empty() => {}
                (Some(Event::Output(last)), Event::Output(output)) => last.extend(output),
                (_, event) => joined.push(event),
            }
        }

        joined
    }

    fn output(output: &str) -> Event {
        Event::Output(output.as_bytes().to_vec())
    }

    #[test]
    fn marker_is_random_and_splits() {
        assert_ne!(Marker::random().0, Marker::random().0);

        let marker = marker();
        let (head, tail) = marker.split();
        assert!(!head.is_empty() && !tail.is_empty());
        assert_eq!(format!("{head}{tail}"), MARKER);
    }

    /// Events are found wherever they are, however they are split up.
    #[test]
    fn decodes_in_any_chunks() {
        let stream = format!(
            "{MARKER} start 0 1\nhello\nunfinished{MARKER} end 0 1 0\n\
            kick-0000 start 1 0\n{MARKER} start 2 0\n{MARKER} exit 127\nrest kick-"
        );

        let expected = [
            Event::Started {
                step: 0,
                command: 1,
            },
            output("hello\nunfinished"),
            Event::Ended {
                step: 0,
                command: 1,
                code: 0,
            },
            output("kick-0000 start 1 0\n"),
            Event::Started {
                step: 2,
                command: 0,
            },
            Event::Exited { code: 127 },
            output("rest kick-"),
        ];

        for size in 1..=stream.len() {
            assert_eq!(decode(stream.as_bytes().chunks(size)), expected, "{size}");
        }
    }

    /// Output which isn't text is passed on as it is, and so is anything which
    /// isn't a valid event.
    #[test]
    fn passes_on_everything_else() {
        assert_eq!(
            decode([&b"\xff\x00\r\n"[..]]),
            [Event::Output(b"\xff\x00\r\n".to_vec())]
        );
        assert_eq!(
            decode([format!("{MARKER} start x 0\n").as_bytes()]),
            [output("start x 0")]
        );
    }

    /// A prompt without a newline isn't held back.
    #[test]
    fn output_is_let_through_right_away() {
        let mut decoder = Decoder::new(&marker());
        assert_eq!(decoder.feed(b"Continue? "), [output("Continue? ")]);
        assert_eq!(decoder.feed(b"kick"), []);
        assert_eq!(decoder.feed(b"ing\n"), [output("kicking\n")]);
    }
}
