//! Analyses over a verne index: the leak report, which answers "which object is leaking, or
//! which thread is holding this much memory", and the queries an analyst runs next on one
//! object or class.
//!
//! # Queries
//!
//! - [`Objects`] decodes objects read back from the dump through an [`ObjectReader`] (the seam:
//!   [`DumpReader`] reads the dump file; the app or a test can bring its own), borrowing the
//!   record's buffer and the index's names.
//! - [`inspect`]: one object in full (fields, array elements, statics, dominator).
//! - [`outgoing`] and [`incoming`]: references with the field or index that holds each.
//! - [`path_to_root`] and [`merged_paths`]: what keeps an object alive, leaving out weak,
//!   soft and phantom referents as Eclipse MAT does ([`Excludes`], with MAT's two default lists).
//! - [`dominators`]: the dominator tree, optionally grouped by class, loader or package.
//! - [`instances`]: the objects of a class, largest retained first.
//! - [`threads`] and [`thread`]: the report's thread section on its own.
//! - [`big_drops`]: accumulation points in the dominator tree.
//! - [`gc_roots`]: the GC roots by kind and class.
//! - [`class_loaders`], [`duplicate_classes`]: class loaders with what they defined, and
//!   classes several loaders define.
//! - Passes that hand each string ([`visit_strings`]) or collection ([`visit_collections`])
//!   to a visitor, for callers that stream them (SQL tables), and can be stopped.
//! - [`histogram`]: objects, shallow and (lower-bound) retained bytes per class, superclass,
//!   class loader or package, over the heap, a set or the unreachable objects.
//! - [`immediate_dominators`]: who dominates the objects of a set, by class, skipping JDK
//!   classes.
//! - [`retained_set_of`]: what a set of objects keeps alive together, exactly.
//! - [`top_consumers`]: the biggest objects, classes, loaders and packages at the top of the
//!   dominator tree.
//! - Two dumps compared ([`histogram_diff`], [`dominator_diff`], [`thread_diff`]): by class
//!   name, class-name path in the dominator tree, or thread name.
//! - [`ObjectSet`]: a set of objects (explicit ids, the instances of classes or of a class
//!   loader's classes, a dominator subtree), the input and output of the set queries.
//!
//! Queries return data (ids, borrowed names, decoded values); they never print.
//!
//! A [`Session`] owns an opened index (on disk or in memory) with its dump and hands each
//! query its borrowed views ([`Query`]).
//!
//! Rules for this crate:
//! - The input is a [`HeapView`]: borrowed slices of an index, whoever owns them (a
//!   [`verne_index::HeapIndex`] in memory, a memory-mapped index later). Nothing is copied out
//!   of it; results refer to objects by id and borrow class names from it.
//! - No I/O: thread names, which live in the dump, come in through [`ThreadNames`].
//! - Builds for wasm32 and gives the same result on one thread (the `parallel` feature only
//!   splits the whole-heap pass across workers).
//! - No allocation proportional to the object count: per-class arrays, and stacks as deep as
//!   the dominator tree. The exceptions hold at most one bit per object: an [`ObjectSet`] in
//!   its bitmap form, and the marks of the set queries' passes.
//!
//! # The report
//!
//! [`analyze`] builds a [`Report`]:
//!
//! - **Suspects.** An object dominated only by the virtual root whose retained size is at least
//!   [`Options::threshold_percent`] of the reachable heap (a thread object is a thread suspect).
//!   A class whose instances together retain the threshold, counting an instance only when it is
//!   outside the single-object suspects, not dominated by another instance of the same class,
//!   and not dominated by an instance of a larger group's class (a group suspect). So suspects
//!   never overlap.
//! - **Accumulation point** of each suspect: from the suspect, follow the child that retains
//!   most while it keeps at least [`Options::accumulation_ratio`] of its parent's retained size;
//!   the point is where that stops (the memory fans out). If the path runs through at least
//!   [`Options::min_run`] hops of one class and that run drains the memory (its end keeps less
//!   than the ratio of its head), the memory is spread along a linked list and the head of the
//!   run is the point. The point's retained set is broken down by class.
//! - **What keeps it alive**: a shortest path from a GC root through inbound references; if it
//!   starts at a thread, the root record (and stack frame) that holds the next object; for a
//!   class, its class loader.
//! - **Threads**, the **summary** and the **top consumers** (classes with the same counting rule
//!   as groups, and top-level objects).
//!
//! The text form is [`TextReport`]; the JSON form is `serde` over [`Report`], documented in
//! `docs/report-json.md`.

// Report code reads best with short names for the report, frame, suspect and formatter.
#![allow(clippy::many_single_char_names)]

mod analyze;
mod arrays;
mod big_drops;
mod collquery;
mod colls;
mod compare;
mod contents;
mod domtree;
mod fields;
mod gc_roots;
mod histogram;
mod immediate;
mod inspect;
mod instances;
mod labels;
mod layouts;
mod loaders;
mod objects;
mod par;
mod paths;
mod pattern;
mod refs;
mod report;
mod retained_set;
mod session;
mod sets;
mod strings;
mod strquery;
mod sysprops;
mod text;
mod top;
mod totals;
mod view;

#[cfg(test)]
mod testheap;
#[cfg(test)]
mod tests;

pub use analyze::{
    accumulation, analyze, analyze_with, kept_alive_by, path_to_gc_root, thread, thread_frame,
    thread_objects, threads, threshold_bytes,
};
pub use arrays::{
    ArrayCounts, ArraySizeRow, ArraysBySize, ConstantArrays, ConstantRow, array_fill_ratio,
    arrays_by_size, constant_arrays,
};
pub use big_drops::{BigDrop, BigDrops, big_drops};
pub use collquery::{
    CollectionCounts, CollectionRow, CollectionScope, CollectionsBySize, RatioRow, Ratios, SizeRow,
    collection_fill_ratio, collections_by_size, map_collision_ratio, ratio_bucket,
    visit_collections,
};
pub use compare::{
    Comparison, ComparisonOptions, ComparisonText, DiffOptions, DiffRow, DiffSide, DiffSort,
    DiffTotals, DomDiff, DomDiffNode, DomDiffOptions, DomSide, GrownNode, HistogramDiff, Presence,
    SignedBytes, ThreadDiff, ThreadDiffRow, ThreadSide, compare_suspects, dominator_diff,
    histogram_diff, thread_diff,
};
pub use contents::{
    CONTENT_CHECKPOINT, CollectionContents, ContentCursor, ContentEntry, ContentItem,
    NotACollection, RawMember, collection_contents, collection_members,
};
pub use domtree::{
    CHILD_CHECKPOINT, DomChildren, DomGroup, DomOptions, DomRow, DomTree, Grouping,
    dominator_chain, dominators, dominators_where,
};
pub use gc_roots::{
    GcRoots, RootClassRow, RootKindRow, ThreadRoot, gc_roots, root_kind, root_objects,
    thread_roots, thread_scoped,
};
pub use histogram::{
    Histogram, HistogramGrouping, HistogramOptions, HistogramRow, HistogramScope, HistogramSort,
    histogram,
};
pub use immediate::{DominatorClassRow, ImmediateDominators, immediate_dominators};
pub use inspect::{
    ArrayContents, CharText, ClassDetails, ClassedRef, Dominator, Element, FieldDecl, FieldValue,
    InspectOptions, Inspection, ObjectBrief, ThreadAttributes, ThreadState, ValueView, array_page,
    brief, inspect, kind_of, root_kinds, static_value, thread_attributes, thread_name,
};
pub use instances::{
    ClassCount, InstanceOptions, InstanceOrder, InstancePage, RowFilter, classes_named, instances,
    instances_of, instances_where, sort_instances,
};
pub use labels::{LABEL_CHARS, Labeler};
pub use layouts::{CollectionKind, known_collections};
pub use loaders::{ClassDefinition, DuplicateClass, LoaderRow, class_loaders, duplicate_classes};
pub use objects::{
    ArrayRange, Body, DumpReader, Field, Fields, JavaString, Object, ObjectReader, Objects,
    QueryError, RecordBytes, primitive_element,
};
pub use paths::{
    AllReferences, Excludes, FrameLookup, GcRootPath, LEAK_EXCLUDES, MatExcludes, MergedPaths,
    PATH_EXCLUDES, PathFilter, PathNode, PathOptions, PathStep, PathThread, SetPathNode,
    SetPathOptions, SetPaths, merged_paths, path_search_visits, path_to_root, set_paths,
};
pub use pattern::{JDK_CLASSES, Pattern};
pub use refs::{
    REF_CHECKPOINT, REFERRER_CHECKPOINT, RefCursor, RefPage, Reference, Referrers, Via,
    first_vias_to, for_each_outgoing, incoming, outgoing, outgoing_page, vias_to,
};
pub use report::{
    Accumulation, ChainLink, ClassRetained, ClassShare, FORMAT, Frame, FrameLocals, Group, JvmName,
    KeptAlive, LinkedRun, Local, ObjectKind, ObjectRef, Options, PathStatus, Report, Rest,
    RootCount, Summary, Suspect, SuspectKind, Text, Thread, ThreadHold, ThreadNames,
};
pub use retained_set::{RetainedSet, retained_set_of};
pub use session::{LOCATOR_POOL, Query, Session};
pub use sets::{Iter as SetIter, ObjectSet, SetBuilder};
pub use strings::{StrText, StringKind, Visit as StringVisit};
pub use strquery::{
    CharArrayWaste, DuplicateRow, DuplicateStrings, FIND_CHARS, FoundStrings, StringReader,
    StringsIn, VisitedStrings, WastingArray, char_array_waste, duplicate_string_groups,
    duplicate_strings, find_strings, visit_strings,
};
pub use sysprops::{
    JvmInfo, PROPERTY_CHARS, Property, SystemProperties, jvm_info, system_properties,
};
pub use text::{At, Bytes, Count, TextReport, Verdict};
pub use top::{TopConsumers, TopGroup, TopObject, TopPackage, top_consumers};
pub use view::{Children, ClassLookup, HeapView, Stacks, Strings};

/// Errors building a [`HeapView`].
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum EngineError {
    #[error("{what} has {got} entries, expected {expected}")]
    Length {
        what: &'static str,
        expected: u64,
        got: u64,
    },
    #[error(transparent)]
    Graph(#[from] verne_graph::GraphError),
    /// The index has the graph stage only; the analyses need dominators.
    #[error("the index has no full stage (dominators and retained sizes)")]
    NoFullStage,
}
