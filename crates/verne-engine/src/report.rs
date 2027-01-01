//! The leak report's data: what [`crate::analyze`] returns. Every name is borrowed from the
//! index (class names) or from [`ThreadNames`] (thread names, the one owned copy); objects are
//! referred to by id. The JSON form is documented in `docs/report-json.md`.

use std::fmt;

use serde::{Serialize, Serializer};

/// Analysis settings.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Options {
    /// A suspect retains at least this share of the reachable heap, in percent.
    pub threshold_percent: f64,
    /// The descent to the accumulation point continues while the largest child retains at
    /// least this fraction of its parent.
    pub accumulation_ratio: f64,
    /// Threads shown with their stack and the objects each frame holds (thread suspects always
    /// are).
    pub thread_details: usize,
    /// Rows in the top-consumer tables.
    pub top: usize,
    /// Classes listed in an accumulation point's breakdown.
    pub holds_rows: usize,
    /// Objects shown on a collapsed accumulation chain (the suspect and the point included).
    pub chain_rows: usize,
    /// Same-class hops that make a linked run (see [`LinkedRun`]).
    pub min_run: u64,
    /// Objects the search for a path to a GC root may visit (by default what `verne path`
    /// allows: [`PathOptions::search_limit`](crate::PathOptions::search_limit)).
    pub path_search_limit: usize,
    /// Most suspects reported.
    pub max_suspects: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            threshold_percent: 10.0,
            accumulation_ratio: 0.7,
            thread_details: 5,
            top: 10,
            holds_rows: 10,
            chain_rows: 6,
            min_run: 8,
            path_search_limit: crate::PathOptions::default().search_limit,
            max_suspects: 20,
        }
    }
}

/// What kind of object an [`ObjectRef`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ObjectKind {
    Instance,
    Array,
    /// A `java.lang.Class` object; `describes` names the class.
    Class,
    /// An instance of a subclass of `java.lang.ClassLoader`.
    ClassLoader,
    /// A thread object (a `ROOT_THREAD_OBJECT` root).
    Thread,
}

/// One object, with its sizes.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct ObjectRef<'a> {
    pub id: u32,
    /// The object's class (`java.lang.Class` for class objects).
    pub class: &'a str,
    pub kind: ObjectKind,
    /// For class objects, the class it is.
    pub describes: Option<&'a str>,
    pub shallow_bytes: u64,
    pub retained_bytes: u64,
    pub retained_objects: u64,
    /// Retained bytes as a share of the reachable heap.
    pub retained_percent: f64,
}

/// Counts of GC root records of one kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct RootCount {
    pub kind: &'static str,
    /// Records the virtual root points at.
    pub roots: u64,
    /// Records attributed to their thread (edges from the thread object, as in MAT).
    pub thread_local: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Summary {
    /// Object ids, reachable or not.
    pub objects: u64,
    pub reachable_objects: u64,
    pub reachable_bytes: u64,
    pub unreachable_objects: u64,
    pub unreachable_bytes: u64,
    pub classes: u64,
    /// Objects dominated only by the virtual root.
    pub top_level_objects: u64,
    pub threads: u64,
    /// Kinds with at least one record, in kind order.
    pub gc_roots: Vec<RootCount>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SuspectKind {
    /// One top-level object.
    Object,
    /// One thread object.
    Thread,
    /// The instances of one class together.
    ClassGroup,
}

/// A class whose instances together retain the threshold.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Group<'a> {
    pub class: &'a str,
    pub class_id: u32,
    /// Instances counted: not inside a single-object suspect and not dominated by another
    /// instance of the class.
    pub instances: u64,
    /// The largest of them; the accumulation point and the path are this instance's.
    pub largest: ObjectRef<'a>,
}

/// One class in a retained set.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct ClassShare<'a> {
    pub class: &'a str,
    pub class_id: u32,
    pub objects: u64,
    pub shallow_bytes: u64,
    /// Shallow bytes as a share of the retained set's bytes.
    pub percent: f64,
}

/// The classes of a retained set not listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
pub struct Rest {
    pub classes: u64,
    pub objects: u64,
    pub shallow_bytes: u64,
}

/// One object on the path from a suspect down to its accumulation point.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct ChainLink<'a> {
    /// Hops below the suspect.
    pub depth: u64,
    pub object: ObjectRef<'a>,
}

/// A run of objects of one class, each dominating the next (a singly linked list): memory
/// spread along the run, not gathered under one object. The accumulation point is its head.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct LinkedRun<'a> {
    pub class: &'a str,
    pub objects: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Accumulation<'a> {
    /// Where the memory fans out.
    pub point: ObjectRef<'a>,
    /// Hops from the suspect to the point.
    pub depth: u64,
    /// The suspect, the largest objects (by shallow size) in between, and the point, in path
    /// order.
    pub chain: Vec<ChainLink<'a>>,
    pub linked_run: Option<LinkedRun<'a>>,
    /// The point's retained set by class, most shallow bytes first.
    pub holds: Vec<ClassShare<'a>>,
    pub holds_rest: Rest,
}

/// A stack frame, borrowed from the dump's metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Frame<'a> {
    /// Frame number in the thread's trace (0 = innermost).
    pub depth: u32,
    pub class: JvmName<'a>,
    pub method: Text<'a>,
    pub source: Option<Text<'a>>,
    /// HPROF line: `> 0` a line, `0` none, `-1` unknown, `-2` compiled, `-3` native.
    pub line: i32,
}

/// How a thread holds the next object on a path.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct ThreadHold<'a> {
    pub thread: u32,
    pub name: Option<&'a str>,
    /// The frame whose local variable holds it; `None` for a field of the thread object or a
    /// root record without a frame.
    pub frame: Option<Frame<'a>>,
    pub root_kind: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PathStatus {
    Found,
    /// The search stopped at [`Options::path_search_limit`] objects.
    SearchLimit,
    NotFound,
}

/// What keeps a suspect alive.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct KeptAlive<'a> {
    pub status: PathStatus,
    /// Kinds of the GC root records of `path[0]`.
    pub root_kinds: Vec<&'static str>,
    /// A shortest path through inbound references: the GC root first, the object last.
    pub path: Vec<ObjectRef<'a>>,
    /// When the path starts at a thread object.
    pub thread: Option<ThreadHold<'a>>,
    /// When the object is a class: its class loader.
    pub class_loader: Option<ObjectRef<'a>>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Suspect<'a> {
    pub kind: SuspectKind,
    pub retained_bytes: u64,
    pub retained_percent: f64,
    /// The object (kinds `object`, `thread`).
    pub object: Option<ObjectRef<'a>>,
    /// The thread's name (kind `thread`).
    pub thread_name: Option<&'a str>,
    /// The class (kind `class_group`).
    pub group: Option<Group<'a>>,
    pub accumulation: Accumulation<'a>,
    pub kept_alive_by: KeptAlive<'a>,
}

/// An object a thread's root records hold.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Local<'a> {
    pub object: ObjectRef<'a>,
    pub root_kind: &'static str,
    /// Whether the thread retains it (its immediate dominator is the thread).
    pub dominated_by_thread: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FrameLocals<'a> {
    pub frame: Frame<'a>,
    pub objects: Vec<Local<'a>>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Thread<'a> {
    pub object: ObjectRef<'a>,
    pub name: Option<&'a str>,
    pub is_suspect: bool,
    /// Whether `frames` and `other_locals` were filled in ([`Options::thread_details`]).
    pub detailed: bool,
    /// Innermost first, with the objects each frame's root records hold (the thread object
    /// itself left out), largest retained size first.
    pub frames: Vec<FrameLocals<'a>>,
    /// Held by root records with no frame in the trace (JNI locals, native stack, ...).
    pub other_locals: Vec<Local<'a>>,
}

/// One class in the top-consumer table.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct ClassRetained<'a> {
    pub class: &'a str,
    pub class_id: u32,
    /// Instances not dominated by another instance of the class.
    pub instances: u64,
    pub retained_bytes: u64,
    pub retained_percent: f64,
}

/// The leak report.
#[derive(Debug, Clone, PartialEq)]
pub struct Report<'a> {
    pub options: Options,
    /// [`Options::threshold_percent`] of the reachable heap, in bytes (rounded up).
    pub threshold_bytes: u64,
    pub summary: Summary,
    /// Largest retained size first.
    pub suspects: Vec<Suspect<'a>>,
    /// Every thread object, largest retained size first.
    pub threads: Vec<Thread<'a>>,
    pub top_classes: Vec<ClassRetained<'a>>,
    pub top_objects: Vec<ObjectRef<'a>>,
}

/// Version of the JSON structure.
pub const FORMAT: &str = "verne-report/1";

impl Serialize for Report<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Json<'r, 'a> {
            format: &'static str,
            verdict: crate::text::Verdict<'r, 'a>,
            options: &'r Options,
            threshold_bytes: u64,
            summary: &'r Summary,
            suspects: &'r [Suspect<'a>],
            threads: &'r [Thread<'a>],
            top_classes: &'r [ClassRetained<'a>],
            top_objects: &'r [ObjectRef<'a>],
        }
        Json {
            format: FORMAT,
            verdict: crate::text::Verdict(self),
            options: &self.options,
            threshold_bytes: self.threshold_bytes,
            summary: &self.summary,
            suspects: &self.suspects,
            threads: &self.threads,
            top_classes: &self.top_classes,
            top_objects: &self.top_objects,
        }
        .serialize(s)
    }
}

/// Modified UTF-8 bytes from the dump, shown lossily (no copy unless they are invalid).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Text<'a>(pub &'a [u8]);

impl fmt::Display for Text<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&String::from_utf8_lossy(self.0))
    }
}

impl fmt::Debug for Text<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", String::from_utf8_lossy(self.0))
    }
}

impl Serialize for Text<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

/// A JVM class name (`java/lang/Thread`) shown as a Java name (`java.lang.Thread`) while it is
/// written, without building a new string.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct JvmName<'a>(pub &'a [u8]);

impl fmt::Display for JvmName<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = String::from_utf8_lossy(self.0);
        for part in s.split_inclusive('/') {
            match part.strip_suffix('/') {
                Some(p) => {
                    f.write_str(p)?;
                    f.write_str(".")?;
                }
                None => f.write_str(part)?,
            }
        }
        Ok(())
    }
}

impl fmt::Debug for JvmName<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "\"{self}\"")
    }
}

impl Serialize for JvmName<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

/// Thread names read from the dump (they are not in the index). The one place the report owns
/// strings: decoding a `java.lang.String` from the dump's bytes has to produce new ones.
#[derive(Debug, Clone, Default)]
pub struct ThreadNames {
    /// Ascending thread ids, with their names.
    names: Vec<(u32, Option<String>)>,
}

impl ThreadNames {
    /// No names.
    pub fn none() -> Self {
        Self::default()
    }

    /// Names `threads` (ids, as from [`crate::thread_objects`]) with `name`.
    pub fn resolve<E>(
        threads: &[u32],
        mut name: impl FnMut(u32) -> Result<Option<String>, E>,
    ) -> Result<Self, E> {
        let mut names = Vec::with_capacity(threads.len());
        for &t in threads {
            names.push((t, name(t)?));
        }
        names.sort_unstable_by_key(|e| e.0);
        names.dedup_by_key(|e| e.0);
        Ok(Self { names })
    }

    pub fn get(&self, thread: u32) -> Option<&str> {
        let i = self.names.binary_search_by_key(&thread, |e| e.0).ok()?;
        self.names.get(i).and_then(|e| e.1.as_deref())
    }
}
