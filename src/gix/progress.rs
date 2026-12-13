//! Progress reporting for fetches of GitHub actions.
//!
//! A fetch leaves no line behind unless gix learns that the pack it receives
//! holds objects, which is when it starts indexing them. Fetches which find
//! everything in the cache receive no pack, or an empty one.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, Thread};
use std::time::Duration;

use gix::odb::pack::bundle::write::ProgressId as BundleProgressId;
use gix::odb::pack::index::write::ProgressId as IndexProgressId;
use gix::progress::prodash::progress::Step;
use gix::progress::{AtomicStep, Id, MessageLevel, StepShared, UNKNOWN, Unit};
use gix::{Count, NestedProgress, Progress};

use crate::error::Result;
use crate::tui;

/// How often the counters of a fetch are shown anew.
const INTERVAL: Duration = Duration::from_millis(100);

/// Run `f` as the task of fetching `label`, showing what it reports.
pub(crate) fn fetch<T>(
    progress: &tui::Progress,
    label: &str,
    f: impl FnOnce(&mut Fetch) -> Result<T>,
) -> Result<T> {
    let task = progress.start_task(label);
    let received = Arc::new(Received::default());
    let mut fetch = Fetch::new(received.clone(), String::new(), UNKNOWN);

    let result = {
        let _current = task.enter();
        let result = show_while(&received, || f(&mut fetch));

        if result.is_ok()
            && let Some(summary) = received.summary()
        {
            tui::set_result(summary);
        }

        result
    };

    match &result {
        Err(..) => task.finish_err(),
        // NB: Without a terminal, every task which is finished leaves a line.
        Ok(..) if received.summary().is_none() && !tui::is_enabled() => drop(task),
        Ok(..) => task.finish_ok(),
    }

    result
}

/// Show what is received while `f` runs.
///
/// The counters are polled, since gix increments them directly, from threads of
/// its own and far more often than is worth showing.
fn show_while<T>(received: &Received, f: impl FnOnce() -> T) -> T {
    struct Stop<'a>(&'a AtomicBool, Thread);

    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
            self.1.unpark();
        }
    }

    if !tui::is_enabled() {
        return f();
    }

    let stopped = AtomicBool::new(false);

    thread::scope(|scope| {
        let handle = scope.spawn(tui::inherit(|| {
            while !stopped.load(Ordering::Acquire) {
                received.show();
                thread::park_timeout(INTERVAL);
            }
        }));

        let _stop = Stop(&stopped, handle.thread().clone());
        f()
    })
}

/// What a fetch has received so far.
#[derive(Default)]
struct Received {
    /// How many objects the pack holds, known once its header is read.
    total: OnceLock<Step>,
    /// Bytes read of the pack.
    bytes: OnceLock<StepShared>,
    /// Objects indexed from the pack.
    objects: OnceLock<StepShared>,
}

impl Received {
    fn bytes(&self) -> u64 {
        self.bytes
            .get()
            .map_or(0, |bytes| bytes.load(Ordering::Relaxed) as u64)
    }

    fn objects(&self) -> Step {
        self.objects
            .get()
            .map_or(0, |objects| objects.load(Ordering::Relaxed))
    }

    fn show(&self) {
        if let Some(total) = self.total.get() {
            tui::set_byte_progress(self.bytes(), None);
            tui::set_step(format!("{}/{total} objects", self.objects()));
        }
    }

    /// Describe what was received, or `None` if it was nothing.
    fn summary(&self) -> Option<String> {
        let total = self.total.get()?;
        let s = if *total == 1 { "" } else { "s" };
        Some(format!(
            "{total} object{s}, {}",
            tui::format_bytes(self.bytes())
        ))
    }
}

/// The progress of one fetch or a part of it, handed to gix.
pub(crate) struct Fetch {
    received: Arc<Received>,
    name: String,
    id: Id,
    counter: StepShared,
    max: Option<Step>,
    unit: Option<Unit>,
}

impl Fetch {
    fn new(received: Arc<Received>, name: String, id: Id) -> Self {
        let counter = Arc::new(AtomicStep::new(0));

        if id == Id::from(BundleProgressId::ReadPackBytes) {
            _ = received.bytes.set(counter.clone());
        } else if id == Id::from(IndexProgressId::IndexObjects) {
            _ = received.objects.set(counter.clone());
        }

        Self {
            received,
            name,
            id,
            counter,
            max: None,
            unit: None,
        }
    }
}

impl Progress for Fetch {
    fn init(&mut self, max: Option<Step>, unit: Option<Unit>) {
        self.max = max;
        self.unit = unit;

        if self.id == Id::from(IndexProgressId::IndexObjects)
            && let Some(max) = max.filter(|&max| max > 0)
        {
            _ = self.received.total.set(max);
        }
    }

    fn unit(&self) -> Option<Unit> {
        self.unit.clone()
    }

    fn max(&self) -> Option<Step> {
        self.max
    }

    fn set_max(&mut self, max: Option<Step>) -> Option<Step> {
        std::mem::replace(&mut self.max, max)
    }

    fn set_name(&mut self, name: String) {
        self.name = name;
    }

    fn name(&self) -> Option<String> {
        Some(self.name.clone())
    }

    fn id(&self) -> Id {
        self.id
    }

    fn message(&self, level: MessageLevel, message: String) {
        tracing::trace!("{level:?}: {}: {message}", self.name);
    }
}

impl NestedProgress for Fetch {
    type SubProgress = Fetch;

    fn add_child(&mut self, name: impl Into<String>) -> Self::SubProgress {
        self.add_child_with_id(name, UNKNOWN)
    }

    fn add_child_with_id(&mut self, name: impl Into<String>, id: Id) -> Self::SubProgress {
        Fetch::new(self.received.clone(), name.into(), id)
    }
}

impl Count for Fetch {
    fn set(&self, step: Step) {
        self.counter.store(step, Ordering::Relaxed);
    }

    fn step(&self) -> Step {
        self.counter.load(Ordering::Relaxed)
    }

    fn inc_by(&self, step: Step) {
        self.counter.fetch_add(step, Ordering::Relaxed);
    }

    fn counter(&self) -> StepShared {
        self.counter.clone()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn part(fetch: &mut Fetch, id: impl Into<Id>) -> Fetch {
        // Parts are nested at any depth.
        fetch.add_child("pack").add_child_with_id("part", id.into())
    }

    #[test]
    fn counts_what_is_received() {
        let received = Arc::new(Received::default());
        let mut fetch = Fetch::new(received.clone(), String::new(), UNKNOWN);

        let bytes = part(&mut fetch, BundleProgressId::ReadPackBytes);
        bytes.inc_by(1000);
        bytes.counter().fetch_add(500, Ordering::Relaxed);

        let mut objects = part(&mut fetch, IndexProgressId::IndexObjects);
        assert_eq!(received.summary(), None);

        objects.init(Some(3), None);
        objects.inc();

        assert_eq!(received.objects(), 1);
        assert_eq!(received.summary().as_deref(), Some("3 objects, 1.5 kB"));
    }

    #[test]
    fn empty_pack_is_nothing() {
        let received = Arc::new(Received::default());
        let mut fetch = Fetch::new(received.clone(), String::new(), UNKNOWN);

        part(&mut fetch, BundleProgressId::ReadPackBytes).inc_by(32);
        part(&mut fetch, IndexProgressId::IndexObjects).init(Some(0), None);

        assert_eq!(received.summary(), None);
    }
}
