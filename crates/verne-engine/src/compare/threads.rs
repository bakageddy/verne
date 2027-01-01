//! Threads of two dumps matched by name: objects cannot be matched (the collector moves them),
//! thread names usually can. Threads that share a name are one row, with their count and
//! retained sizes added up in each dump; a row only in the newer dump is a new thread, one
//! only in the baseline a thread that is gone.
//!
//! Memory: one entry per thread of each dump.

use std::collections::HashMap;

use serde::Serialize;

use super::{delta, signed};
use crate::analyze::thread_objects;
use crate::report::ThreadNames;
use crate::view::HeapView;

/// One thread name in one dump.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ThreadSide {
    /// Thread objects with this name.
    pub threads: u64,
    /// Their retained sizes added up (threads never dominate each other's frames' objects
    /// twice: each object has one immediate dominator).
    pub retained_bytes: u64,
    /// The one that retains most.
    pub largest: u32,
}

/// Whether a name is in both dumps, only in the newer one, or only in the baseline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Presence {
    Both,
    New,
    Gone,
}

/// One thread name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ThreadDiffRow<'n> {
    /// `None` for threads whose name could not be read.
    pub name: Option<&'n str>,
    pub presence: Presence,
    pub baseline: Option<ThreadSide>,
    pub current: Option<ThreadSide>,
    /// Current minus baseline retained bytes (a missing side counts 0).
    pub retained_delta: i64,
}

/// The threads of both dumps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ThreadDiff<'n> {
    pub baseline_threads: u64,
    pub current_threads: u64,
    /// Names in both dumps, only in the newer one, only in the baseline.
    pub matched: u64,
    pub new: u64,
    pub gone: u64,
    /// Largest growth first; ties by name.
    pub rows: Vec<ThreadDiffRow<'n>>,
}

fn sides<'n>(view: &HeapView<'_>, names: &'n ThreadNames) -> HashMap<Option<&'n str>, ThreadSide> {
    let mut m: HashMap<Option<&'n str>, ThreadSide> = HashMap::new();
    for t in thread_objects(view) {
        let r = view.retained_of(t);
        let e = m.entry(names.get(t)).or_insert(ThreadSide {
            threads: 0,
            retained_bytes: 0,
            largest: t,
        });
        if e.threads > 0 && r > view.retained_of(e.largest) {
            e.largest = t;
        }
        e.threads += 1;
        e.retained_bytes += r;
    }
    m
}

/// The threads of `baseline` and `current` matched by name (`*_names` as read from each
/// dump), largest growth in retained size first.
pub fn thread_diff<'n>(
    baseline: &HeapView<'_>,
    baseline_names: &'n ThreadNames,
    current: &HeapView<'_>,
    current_names: &'n ThreadNames,
) -> ThreadDiff<'n> {
    let b = sides(baseline, baseline_names);
    let mut c = sides(current, current_names);
    let count = |m: &HashMap<Option<&str>, ThreadSide>| m.values().map(|s| s.threads).sum();
    let (baseline_threads, current_threads) = (count(&b), count(&c));
    let mut rows: Vec<ThreadDiffRow<'n>> = Vec::with_capacity(b.len() + c.len());
    for (name, bs) in b {
        let cs = c.remove(&name);
        rows.push(ThreadDiffRow {
            name,
            presence: if cs.is_some() {
                Presence::Both
            } else {
                Presence::Gone
            },
            baseline: Some(bs),
            current: cs,
            retained_delta: delta(cs.map_or(0, |s| s.retained_bytes), bs.retained_bytes),
        });
    }
    for (name, cs) in c {
        rows.push(ThreadDiffRow {
            name,
            presence: Presence::New,
            baseline: None,
            current: Some(cs),
            retained_delta: signed(cs.retained_bytes),
        });
    }
    rows.sort_by(|x, y| {
        y.retained_delta
            .cmp(&x.retained_delta)
            .then(x.name.cmp(&y.name))
    });
    let n = |p: Presence| rows.iter().filter(|r| r.presence == p).count() as u64;
    ThreadDiff {
        baseline_threads,
        current_threads,
        matched: n(Presence::Both),
        new: n(Presence::New),
        gone: n(Presence::Gone),
        rows,
    }
}
