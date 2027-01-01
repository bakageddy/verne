//! How to read the JDK's collections: a table of class names, each with the way Eclipse MAT
//! 1.17 reads its instances (MAT's "collection extractors"), resolved once per dump into byte
//! offsets per class ([`Layouts`]).
//!
//! An object takes the **first** entry of the table whose class it is or extends, as in MAT;
//! so `LinkedHashMap` is read as a `HashMap`, `Stack` as a `Vector`, and an unknown subclass
//! of `AbstractList` (the catch-alls at the end) as a collection with no content, which the
//! queries skip. MAT picks between JDK versions by the JDK version it detects; verne picks by
//! which fields exist: an entry whose fields are missing is passed over, and a class whose
//! first matching entry has no fields that resolve (and no later entry that does) has an
//! *unknown layout*, counted apart instead of giving wrong numbers.
//!
//! Three entries differ from MAT on purpose: `ImmutableCollections$Map1` (MAT has none, so
//! reads it as no content), `ConcurrentHashMap`, whose size includes its counter cells
//! (`counterCells`; MAT reads `baseCount` only), and `LinkedList`, whose null elements are
//! members (MAT's list leaves them out).
//!
//! Field paths of one step are resolved here; a path of two steps (`count.value`) is its
//! first field here and the second by name in the object it leads to.

use std::collections::HashMap;

use serde::Serialize;
use verne_hprof::BasicType;
use verne_index::HeapView as IndexView;

use crate::fields::{FieldAt, inherited_field};

/// What a collection holds, for display.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CollectionKind {
    /// Elements in order (lists, queues, deques).
    List,
    /// Distinct elements.
    Set,
    /// Key and value pairs.
    Map,
}

/// How a delegating entry relates to the collection it refers to.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Via {
    /// A collection view (MAT's `Wrapper`): the numbers of the inner one, not a map.
    Wrapper,
    /// A map view (MAT's `WrapperMap`): the inner one's numbers, collision ratio included.
    WrapperMap,
    /// A key set (MAT's `KeySet`): a map; its elements are the inner map's keys.
    KeySet,
    /// Values (MAT's `Values`): not a map; its elements are the inner map's values.
    Values,
    /// The inner collection read through a path of fields (`HashSet.map.table`,
    /// `Properties.map`, `DelayQueue.q`): the same numbers; a map when the inner one is.
    Path,
    /// `TreeSet.m`: the inner map's size, no fill ratio; a map.
    TreeSet,
}

/// One extractor with its own fields resolved for one class. Two-step paths keep the second
/// field's name.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Shape {
    /// An object array field with a size field (MAT's `FieldSizeArray`) or, without one, its
    /// non-null slots as the size (`FieldArray`, and the `@length` entries MAT never
    /// resolves).
    SizeArray {
        size: Option<FieldAt>,
        array: FieldAt,
    },
    /// A circular buffer (MAT's `IBM6ArrayList`): `ArrayDeque`, `ArrayBlockingQueue`.
    Circular {
        first: FieldAt,
        last: FieldAt,
        array: FieldAt,
        size: Option<FieldAt>,
    },
    /// `ArrayList$SubList`: `size` elements of `root.elementData` from `offset`.
    SubList {
        size: FieldAt,
        root: FieldAt,
        offset: FieldAt,
    },
    /// A hash table of entry chains (MAT's `HashMap`): `HashMap`, `Hashtable`, `WeakHashMap`,
    /// `ConcurrentHashMap` (JDK 8+), its JDK 7 segments, `ThreadLocalMap`.
    Hash {
        size: FieldAt,
        table: FieldAt,
        key: &'static str,
        value: &'static str,
        /// `ConcurrentHashMap.counterCells`: cells whose `value`s add to `size` (see
        /// [`crate::colls`]).
        cells: Option<FieldAt>,
    },
    /// JDK 7 `ConcurrentHashMap`: segments, each a [`Shape::Hash`].
    Segments { segments: FieldAt },
    /// Keys and values in alternate slots (`IdentityHashMap`, `ImmutableCollections$MapN`).
    Identity { size: FieldAt, table: FieldAt },
    /// A linked list (MAT's `LinkedList`): size from a field (or a field of the object it
    /// refers to), else counted; nodes from `lead`.
    Linked {
        size: Option<(FieldAt, Option<&'static str>)>,
        lead: (FieldAt, Option<&'static str>),
    },
    /// A red-black tree from `root` with a size (`TreeMap`).
    Tree { size: FieldAt, root: FieldAt },
    /// `ConcurrentSkipListMap`: the chain from `head.node`.
    SkipList {
        head: FieldAt,
        key: &'static str,
        value: &'static str,
    },
    /// A collection another field refers to.
    Delegate { inner: FieldAt, via: Via },
    /// A set over one of the small shapes below (MAT's `SetFrom`) with a fixed collision
    /// ratio, if any.
    SetFrom {
        inner: Small,
        collision: Option<f64>,
    },
    /// One of the small fixed shapes.
    Small(Small),
    /// `ImmutableCollections$SetN`: a set over an object array (size: its non-null slots;
    /// MAT's `SetFrom(FieldSizeArray)` with no collision ratio).
    SetN { array: FieldAt },
    /// `EnumMap`: a size and the value array.
    EnumMap { size: FieldAt, values: FieldAt },
    /// `RegularEnumSet`: a bit set over the enum's constants.
    EnumSet { bits: FieldAt, universe: FieldAt },
    /// Nothing to read (MAT's `NoContent`): the catch-all entries; skipped by the queries.
    NoContent,
}

/// Small collections held in fields.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Small {
    /// No elements (MAT's `Empty`; `EmptyMap` when `map`).
    Empty { map: bool },
    /// One element (`SingletonList`, `List1`).
    Singleton(FieldAt),
    /// One key and value (`SingletonMap`).
    SingletonMap(FieldAt, FieldAt),
    /// Two elements (`List2`).
    Pair(FieldAt, FieldAt),
    /// One or two elements, the second absent when it is not an object or the
    /// `ImmutableCollections.EMPTY` marker (`List12`, `Set12`).
    Pair12(FieldAt, FieldAt),
    /// `n` copies of one element (`Collections$CopiesList`).
    Replicated { n: FieldAt, element: FieldAt },
}

/// A field path by name: one step, or two.
type P = (&'static str, Option<&'static str>);

const fn p(a: &'static str) -> P {
    (a, None)
}

const fn p2(a: &'static str, b: &'static str) -> P {
    (a, Some(b))
}

/// An extractor by field names.
#[derive(Debug, Clone, Copy)]
enum Spec {
    SizeArray(Option<&'static str>, &'static str),
    Circular(
        &'static str,
        &'static str,
        &'static str,
        Option<&'static str>,
    ),
    SubList,
    Hash(&'static str, &'static str, &'static str, &'static str),
    /// A hash table whose size is a base count plus counter cells (`ConcurrentHashMap`).
    CountedHash(
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        &'static str,
    ),
    Segments,
    Identity(&'static str, &'static str),
    Linked(Option<P>, P),
    Tree,
    SkipList(&'static str),
    Delegate(&'static str, Via),
    SetFrom(SmallSpec, Option<f64>),
    Small(SmallSpec),
    EnumMap,
    EnumSet,
    NoContent,
}

#[derive(Debug, Clone, Copy)]
enum SmallSpec {
    Empty(bool),
    Singleton(&'static str),
    SingletonMap(&'static str, &'static str),
    Pair(&'static str, &'static str),
    Pair12(&'static str, &'static str),
    Replicated,
    /// `ImmutableCollections$SetN`: its elements array (a set over a `FieldSizeArray`).
    Elements,
}

/// One entry: a class name, what it holds (for display), how MAT reads it.
#[derive(Debug, Clone, Copy)]
struct Known {
    name: &'static str,
    kind: CollectionKind,
    spec: Spec,
}

use CollectionKind::{List as L, Map as M, Set as S};
use Via::{KeySet, Path, TreeSet, Values, Wrapper, WrapperMap};

const fn k(name: &'static str, kind: CollectionKind, spec: Spec) -> Known {
    Known { name, kind, spec }
}

/// MAT's table, in MAT's order, for the classes of `HotSpot` JDKs (see `docs/mat-parity.md`
/// for the entries left out: IBM JDK shapes, MAT's own collections, Eclipse and SAP
/// classes).
const KNOWN: &[Known] = &[
    k(
        "java.util.Collections$EmptyList",
        L,
        Spec::Small(SmallSpec::Empty(false)),
    ),
    k(
        "java.util.Collections$EmptySet",
        S,
        Spec::Small(SmallSpec::Empty(true)),
    ),
    k(
        "java.util.Collections$EmptyMap",
        M,
        Spec::Small(SmallSpec::Empty(true)),
    ),
    k(
        "java.util.concurrent.SynchronousQueue",
        L,
        Spec::Small(SmallSpec::Empty(false)),
    ),
    k(
        "java.util.ImmutableCollections$Set",
        S,
        Spec::Small(SmallSpec::Empty(true)),
    ),
    k(
        "java.util.ImmutableCollections$List0",
        L,
        Spec::Small(SmallSpec::Empty(false)),
    ),
    k(
        "java.util.concurrent.LinkedBlockingDeque",
        L,
        Spec::Linked(Some(p("count")), p2("first", "next")),
    ),
    k(
        "java.util.concurrent.LinkedBlockingQueue",
        L,
        Spec::Linked(Some(p2("count", "value")), p2("head", "next")),
    ),
    k(
        "java.util.concurrent.ArrayBlockingQueue",
        L,
        Spec::Circular("takeIndex", "putIndex", "items", Some("count")),
    ),
    k(
        "java.util.concurrent.CopyOnWriteArrayList",
        L,
        Spec::SizeArray(None, "array"),
    ),
    k(
        "java.util.concurrent.CopyOnWriteArraySet",
        S,
        Spec::Delegate("al", Path),
    ),
    k(
        "java.util.concurrent.ConcurrentLinkedDeque",
        L,
        Spec::Linked(None, p2("head", "next")),
    ),
    k(
        "java.util.concurrent.ConcurrentLinkedQueue",
        L,
        Spec::Linked(None, p2("head", "next")),
    ),
    k(
        "java.util.concurrent.LinkedTransferQueue",
        L,
        Spec::Linked(None, p2("head", "next")),
    ),
    k(
        "java.util.ArrayList",
        L,
        Spec::SizeArray(Some("size"), "elementData"),
    ),
    k(
        "java.util.LinkedList",
        L,
        Spec::Linked(Some(p("size")), p("header")),
    ),
    k("java.util.ArrayList$SubList", L, Spec::SubList),
    k(
        "java.util.Vector",
        L,
        Spec::SizeArray(Some("elementCount"), "elementData"),
    ),
    k(
        "java.util.PriorityQueue",
        L,
        Spec::SizeArray(Some("size"), "queue"),
    ),
    k(
        "java.util.concurrent.DelayQueue",
        L,
        Spec::Delegate("q", Path),
    ),
    k(
        "java.util.concurrent.PriorityBlockingQueue",
        L,
        Spec::SizeArray(Some("size"), "queue"),
    ),
    k("java.util.Arrays$ArrayList", L, Spec::SizeArray(None, "a")),
    k(
        "java.util.ArrayDeque",
        L,
        Spec::Circular("head", "tail", "elements", None),
    ),
    k(
        "java.util.IdentityHashMap",
        M,
        Spec::Identity("size", "table"),
    ),
    k(
        "java.util.IdentityHashMap$KeySet",
        S,
        Spec::Delegate("this$0", KeySet),
    ),
    k(
        "java.util.IdentityHashMap$Values",
        L,
        Spec::Delegate("this$0", Values),
    ),
    k(
        "java.util.IdentityHashMap$EntrySet",
        S,
        Spec::Delegate("this$0", WrapperMap),
    ),
    k(
        "java.util.HashMap",
        M,
        Spec::Hash("size", "table", "key", "value"),
    ),
    k(
        "java.util.HashMap$KeySet",
        S,
        Spec::Delegate("this$0", KeySet),
    ),
    k(
        "java.util.HashMap$Values",
        L,
        Spec::Delegate("this$0", Values),
    ),
    k(
        "java.util.HashMap$EntrySet",
        S,
        Spec::Delegate("this$0", WrapperMap),
    ),
    k(
        "java.util.LinkedHashMap$LinkedKeySet",
        S,
        Spec::Delegate("this$0", KeySet),
    ),
    k(
        "java.util.LinkedHashMap$LinkedValues",
        L,
        Spec::Delegate("this$0", Values),
    ),
    k(
        "java.util.LinkedHashMap$LinkedEntrySet",
        S,
        Spec::Delegate("this$0", WrapperMap),
    ),
    k(
        "java.beans.beancontext.BeanContextSupport",
        S,
        Spec::Delegate("children", Path),
    ),
    k("java.util.HashSet", S, Spec::Delegate("map", Path)),
    k(
        "javax.script.SimpleBindings",
        M,
        Spec::Delegate("map", WrapperMap),
    ),
    k(
        "javax.management.openmbean.TabularDataSupport",
        M,
        Spec::Delegate("dataMap", WrapperMap),
    ),
    k("java.util.jar.Attributes", M, Spec::Delegate("map", Path)),
    // JDK 9 and later: the entries are in a ConcurrentHashMap. JDK 8: a Hashtable (below).
    k("java.util.Properties", M, Spec::Delegate("map", Path)),
    k(
        "java.util.Properties$EntrySet",
        S,
        Spec::Delegate("entrySet", WrapperMap),
    ),
    k(
        "java.util.Hashtable",
        M,
        Spec::Hash("count", "table", "key", "value"),
    ),
    k(
        "java.util.Hashtable$KeySet",
        S,
        Spec::Delegate("this$0", KeySet),
    ),
    k(
        "java.util.Hashtable$ValueCollection",
        L,
        Spec::Delegate("this$0", Values),
    ),
    k(
        "java.util.Hashtable$EntrySet",
        S,
        Spec::Delegate("this$0", WrapperMap),
    ),
    k(
        "java.util.WeakHashMap",
        M,
        Spec::Hash("size", "table", "referent", "value"),
    ),
    k(
        "java.util.WeakHashMap$KeySet",
        S,
        Spec::Delegate("this$0", KeySet),
    ),
    k(
        "java.util.WeakHashMap$Values",
        L,
        Spec::Delegate("this$0", Values),
    ),
    k(
        "java.util.WeakHashMap$EntrySet",
        S,
        Spec::Delegate("this$0", WrapperMap),
    ),
    k(
        "java.lang.ThreadLocal$ThreadLocalMap",
        M,
        Spec::Hash("size", "table", "referent", "value"),
    ),
    k(
        "java.util.concurrent.ConcurrentHashMap$Segment",
        M,
        Spec::Hash("count", "table", "key", "value"),
    ),
    // JDK 8 and later, then JDK 7 and earlier.
    k(
        "java.util.concurrent.ConcurrentHashMap",
        M,
        Spec::CountedHash("baseCount", "table", "key", "val", "counterCells"),
    ),
    k("java.util.concurrent.ConcurrentHashMap", M, Spec::Segments),
    k(
        "java.util.concurrent.ConcurrentHashMap$KeySetView",
        S,
        Spec::Delegate("map", KeySet),
    ),
    k(
        "java.util.concurrent.ConcurrentHashMap$ValuesView",
        L,
        Spec::Delegate("map", Values),
    ),
    k(
        "java.util.concurrent.ConcurrentHashMap$EntrySetView",
        S,
        Spec::Delegate("map", WrapperMap),
    ),
    k(
        "java.util.concurrent.ConcurrentSkipListSet",
        S,
        Spec::Delegate("m", KeySet),
    ),
    k(
        "java.util.concurrent.ConcurrentSkipListMap",
        M,
        Spec::SkipList("val"),
    ),
    k(
        "java.util.concurrent.ConcurrentSkipListMap",
        M,
        Spec::SkipList("value"),
    ),
    k(
        "java.util.concurrent.ConcurrentSkipListMap$KeySet",
        S,
        Spec::Delegate("m", KeySet),
    ),
    k(
        "java.util.concurrent.ConcurrentSkipListMap$Values",
        L,
        Spec::Delegate("m", Values),
    ),
    k(
        "java.util.concurrent.ConcurrentSkipListMap$EntrySet",
        S,
        Spec::Delegate("m", WrapperMap),
    ),
    k("java.util.TreeMap", M, Spec::Tree),
    k("java.util.TreeSet", S, Spec::Delegate("m", TreeSet)),
    k("java.util.TreeMap$KeySet", S, Spec::Delegate("m", KeySet)),
    k(
        "java.util.TreeMap$Values",
        L,
        Spec::Delegate("this$0", Values),
    ),
    k(
        "java.util.TreeMap$EntrySet",
        S,
        Spec::Delegate("this$0", WrapperMap),
    ),
    k(
        "java.util.Collections$SynchronizedSet",
        S,
        Spec::Delegate("c", WrapperMap),
    ),
    k(
        "java.util.Collections$SynchronizedCollection",
        L,
        Spec::Delegate("c", Wrapper),
    ),
    k(
        "java.util.Collections$UnmodifiableSet",
        S,
        Spec::Delegate("c", WrapperMap),
    ),
    k(
        "java.util.Collections$UnmodifiableCollection",
        L,
        Spec::Delegate("c", Wrapper),
    ),
    k(
        "java.util.Collections$UnmodifiableMap",
        M,
        Spec::Delegate("m", WrapperMap),
    ),
    k(
        "java.util.Collections$SynchronizedMap",
        M,
        Spec::Delegate("m", WrapperMap),
    ),
    k(
        "java.util.Collections$CheckedSet",
        S,
        Spec::Delegate("c", WrapperMap),
    ),
    k(
        "java.util.Collections$CheckedCollection",
        L,
        Spec::Delegate("c", Wrapper),
    ),
    k(
        "java.util.Collections$CheckedMap",
        M,
        Spec::Delegate("m", WrapperMap),
    ),
    k(
        "java.util.Collections$CheckedMap$CheckedEntrySet",
        S,
        Spec::Delegate("s", WrapperMap),
    ),
    k(
        "java.util.Collections$SetFromMap",
        S,
        Spec::Delegate("m", KeySet),
    ),
    k(
        "java.awt.RenderingHints",
        M,
        Spec::Delegate("hintmap", WrapperMap),
    ),
    k(
        "java.util.Collections$SingletonSet",
        S,
        Spec::SetFrom(SmallSpec::Singleton("element"), Some(0.0)),
    ),
    k(
        "java.util.Collections$SingletonList",
        L,
        Spec::Small(SmallSpec::Singleton("element")),
    ),
    k(
        "java.util.Collections$SingletonMap",
        M,
        Spec::Small(SmallSpec::SingletonMap("k", "v")),
    ),
    k(
        "java.util.Collections$CopiesList",
        L,
        Spec::Small(SmallSpec::Replicated),
    ),
    k("java.util.EnumMap", M, Spec::EnumMap),
    k(
        "java.util.EnumMap$Values",
        L,
        Spec::Delegate("this$0", Values),
    ),
    k(
        "java.util.EnumMap$KeySet",
        S,
        Spec::Delegate("this$0", KeySet),
    ),
    k(
        "java.util.EnumMap$EntrySet",
        S,
        Spec::Delegate("this$0", WrapperMap),
    ),
    k("java.util.RegularEnumSet", S, Spec::EnumSet),
    k(
        "java.util.ImmutableCollections$Set0",
        S,
        Spec::Small(SmallSpec::Empty(true)),
    ),
    k(
        "java.util.ImmutableCollections$Set1",
        S,
        Spec::SetFrom(SmallSpec::Singleton("e0"), Some(0.0)),
    ),
    k(
        "java.util.ImmutableCollections$List1",
        L,
        Spec::Small(SmallSpec::Singleton("e0")),
    ),
    k(
        "java.util.ImmutableCollections$Set2",
        S,
        Spec::SetFrom(SmallSpec::Pair("e0", "e1"), None),
    ),
    k(
        "java.util.ImmutableCollections$List2",
        L,
        Spec::Small(SmallSpec::Pair("e0", "e1")),
    ),
    k(
        "java.util.ImmutableCollections$Set12",
        S,
        Spec::SetFrom(SmallSpec::Pair12("e0", "e1"), None),
    ),
    k(
        "java.util.ImmutableCollections$List12",
        L,
        Spec::Small(SmallSpec::Pair12("e0", "e1")),
    ),
    k(
        "java.util.ImmutableCollections$SetN",
        S,
        Spec::SetFrom(SmallSpec::Elements, None),
    ),
    k(
        "java.util.ImmutableCollections$ListN",
        L,
        Spec::SizeArray(None, "elements"),
    ),
    k(
        "java.util.ImmutableCollections$MapN",
        M,
        Spec::Identity("size", "table"),
    ),
    // Not in MAT's table (MAT reads `Map.of(k, v)` as an `AbstractMap` with no content).
    k(
        "java.util.ImmutableCollections$Map1",
        M,
        Spec::Small(SmallSpec::SingletonMap("k0", "v0")),
    ),
    k(
        "sun.util.resources.ParallelListResourceBundle",
        M,
        Spec::Delegate("lookup", WrapperMap),
    ),
    k(
        "sun.util.resources.ParallelListResourceBundle$KeySet",
        S,
        Spec::Delegate("set", WrapperMap),
    ),
    k("sun.util.PreHashedMap", M, Spec::NoContent),
    k("sun.misc.SoftCache", M, Spec::NoContent),
    k(
        "java.util.AbstractMap$1",
        S,
        Spec::Delegate("this$0", KeySet),
    ),
    k(
        "java.util.AbstractMap$2",
        L,
        Spec::Delegate("this$0", Values),
    ),
    k("java.util.AbstractList", L, Spec::NoContent),
    k("java.util.AbstractMap", M, Spec::NoContent),
    k("java.util.AbstractSet", S, Spec::NoContent),
    k("java.util.AbstractCollection", L, Spec::NoContent),
];

/// The layout of one class.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Layout {
    /// Read as the table's entry `name` says.
    Known {
        /// The table's class name (this class or the ancestor it inherits the layout from).
        name: &'static str,
        kind: CollectionKind,
        shape: Shape,
    },
    /// A class whose table entry's fields do not exist in this dump.
    Unknown {
        name: &'static str,
        kind: CollectionKind,
    },
}

impl Layout {
    #[cfg_attr(not(test), allow(dead_code))] // shown by the contents command
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::Known { name, .. } | Self::Unknown { name, .. } => name,
        }
    }

    pub(crate) fn kind(&self) -> CollectionKind {
        match self {
            Self::Known { kind, .. } | Self::Unknown { kind, .. } => *kind,
        }
    }
}

/// The layout of every class of a dump (`None`: not a collection).
#[derive(Debug, Clone)]
pub(crate) struct Layouts {
    per_class: Vec<Option<Layout>>,
    /// The `ImmutableCollections.EMPTY` marker (the absent second element of `List12` and
    /// `Set12` on JDK 11 and later), if the dump has it.
    pub(crate) empty_marker: Option<u64>,
}

impl Layouts {
    /// Resolves every class of `view`: one walk up the superclass chain per class, one field
    /// lookup per field of the entries tried.
    pub(crate) fn resolve(view: &IndexView<'_>) -> Self {
        let mut first: HashMap<&str, usize> = HashMap::new();
        for (i, e) in KNOWN.iter().enumerate() {
            first.entry(e.name).or_insert(i);
        }
        let n = view.classes.len();
        let mut per_class = Vec::with_capacity(n);
        for c in 0..u32::try_from(n).unwrap_or(u32::MAX) {
            per_class.push(resolve_class(view, c, &first));
        }
        let empty_marker = view
            .classes
            .by_name("java.util.ImmutableCollections")
            .next()
            .and_then(|c| view.classes.get(c))
            .and_then(|info| {
                info.statics.iter().find(|s| {
                    s.ty == BasicType::Object && view.strings.get(s.name_id) == Some(b"EMPTY")
                })
            })
            .map(|s| s.value)
            .filter(|&a| a != 0);
        Self {
            per_class,
            empty_marker,
        }
    }

    /// The layout of instances of `class`.
    pub(crate) fn of(&self, class: u32) -> Option<&Layout> {
        self.per_class.get(class as usize)?.as_ref()
    }

    /// One flag per class: whether it has a table entry (any layout).
    pub(crate) fn flags(&self) -> Vec<bool> {
        self.per_class.iter().map(Option::is_some).collect()
    }
}

/// The first table entry `class` is or extends whose fields resolve.
fn resolve_class(view: &IndexView<'_>, class: u32, first: &HashMap<&str, usize>) -> Option<Layout> {
    // Entries the class extends, by position in the table.
    let mut hits: Vec<usize> = Vec::new();
    let mut c = Some(class);
    for _ in 0..=view.classes.len() {
        let Some(info) = c.and_then(|c| view.classes.get(c)) else {
            break;
        };
        if info.is_array {
            return None;
        }
        if let Some(&i) = first.get(info.name.as_str()) {
            // Every entry of that name (JDK variants are consecutive).
            let mut j = i;
            while KNOWN.get(j).is_some_and(|e| e.name == info.name) {
                hits.push(j);
                j += 1;
            }
        }
        c = info.super_index.filter(|_| info.super_address != 0);
    }
    hits.sort_unstable();
    let mut unknown = None;
    for i in hits {
        let e = KNOWN.get(i)?;
        if let Some(shape) = shape_of(view, class, e.name, e.spec) {
            if shape == Shape::NoContent
                && let Some((name, kind)) = unknown
            {
                return Some(Layout::Unknown { name, kind });
            }
            return Some(Layout::Known {
                name: e.name,
                kind: e.kind,
                shape,
            });
        }
        unknown.get_or_insert((e.name, e.kind));
    }
    unknown.map(|(name, kind)| Layout::Unknown { name, kind })
}

/// `spec` resolved for instances of `class` (which extends `from`), or `None` when a field
/// is missing or has the wrong type.
#[allow(clippy::too_many_lines)] // one arm per extractor
fn shape_of(view: &IndexView<'_>, class: u32, from: &str, spec: Spec) -> Option<Shape> {
    let field = |name: &str| inherited_field(view, class, from, name);
    let obj = |name: &str| field(name).filter(|f| f.ty == BasicType::Object);
    // MAT reads sizes as any number (`intValue`).
    let num = |name: &str| field(name).filter(|f| f.ty != BasicType::Object);
    let path = |p: P, last_num: bool| -> Option<(FieldAt, Option<&'static str>)> {
        match p {
            (a, None) if last_num => Some((num(a)?, None)),
            (a, None) => Some((obj(a)?, None)),
            (a, Some(b)) => Some((obj(a)?, Some(b))),
        }
    };
    let small = |s: SmallSpec| -> Option<Small> {
        Some(match s {
            SmallSpec::Empty(map) => Small::Empty { map },
            SmallSpec::Singleton(a) => Small::Singleton(obj(a)?),
            SmallSpec::SingletonMap(a, b) => Small::SingletonMap(obj(a)?, obj(b)?),
            SmallSpec::Pair(a, b) => Small::Pair(obj(a)?, obj(b)?),
            SmallSpec::Pair12(a, b) => Small::Pair12(obj(a)?, obj(b)?),
            SmallSpec::Replicated => Small::Replicated {
                n: num("n")?,
                element: obj("element")?,
            },
            SmallSpec::Elements => return None,
        })
    };
    Some(match spec {
        Spec::SizeArray(size, array) => Shape::SizeArray {
            size: match size {
                Some(s) => Some(num(s)?),
                None => None,
            },
            array: obj(array)?,
        },
        Spec::Circular(first, last, array, size) => Shape::Circular {
            first: num(first)?,
            last: num(last)?,
            array: obj(array)?,
            size: match size {
                Some(s) => Some(num(s)?),
                None => None,
            },
        },
        Spec::SubList => Shape::SubList {
            size: num("size")?,
            root: obj("root")?,
            offset: num("offset")?,
        },
        Spec::Hash(size, table, key, value) => Shape::Hash {
            size: num(size)?,
            table: obj(table)?,
            key,
            value,
            cells: None,
        },
        Spec::CountedHash(size, table, key, value, cells) => Shape::Hash {
            size: num(size)?,
            table: obj(table)?,
            key,
            value,
            cells: obj(cells),
        },
        Spec::Segments => Shape::Segments {
            segments: obj("segments")?,
        },
        Spec::Identity(size, table) => Shape::Identity {
            size: num(size)?,
            table: obj(table)?,
        },
        Spec::Linked(size, lead) => Shape::Linked {
            size: match size {
                Some(s) => Some(path(s, true)?),
                None => None,
            },
            // MAT starts at `header`, else `voidLink`, else `first`, else the lead path's
            // first step.
            lead: obj("header")
                .or_else(|| obj("voidLink"))
                .or_else(|| obj("first"))
                .map(|f| (f, None))
                .or_else(|| path(lead, false))?,
        },
        Spec::Tree => Shape::Tree {
            size: num("size")?,
            root: obj("root")?,
        },
        Spec::SkipList(value) => Shape::SkipList {
            head: obj("head")?,
            key: "key",
            value,
        },
        Spec::Delegate(inner, via) => Shape::Delegate {
            inner: obj(inner)?,
            via,
        },
        // SetN: a set over its elements array, sized by the non-null slots.
        Spec::SetFrom(SmallSpec::Elements, _) => Shape::SetN {
            array: obj("elements")?,
        },
        Spec::SetFrom(s, collision) => Shape::SetFrom {
            inner: small(s)?,
            collision,
        },
        Spec::Small(s) => Shape::Small(small(s)?),
        Spec::EnumMap => Shape::EnumMap {
            size: num("size")?,
            values: obj("vals")?,
        },
        Spec::EnumSet => Shape::EnumSet {
            bits: field("elements").filter(|f| f.ty == BasicType::Long)?,
            universe: obj("universe")?,
        },
        Spec::NoContent => Shape::NoContent,
    })
}

/// The class names the table knows, with what each holds, in table order (repeated names are
/// JDK variants).
pub fn known_collections() -> impl Iterator<Item = (&'static str, CollectionKind)> {
    KNOWN.iter().map(|k| (k.name, k.kind))
}

impl Shape {
    /// The instance fields the rules read from the collection itself, and which of them refer
    /// to an object array (whose statistics the rules use).
    pub(crate) fn fields(&self) -> ([Option<FieldAt>; 4], [bool; 4]) {
        const NONE: [bool; 4] = [false; 4];
        const SECOND: [bool; 4] = [false, true, false, false];
        let one = |a: FieldAt| [Some(a), None, None, None];
        let two = |a: FieldAt, b: FieldAt| [Some(a), Some(b), None, None];
        match *self {
            Self::SizeArray { size, array } => ([size, Some(array), None, None], SECOND),
            Self::Circular {
                first,
                last,
                array,
                size,
            } => (
                [Some(first), Some(last), Some(array), size],
                [false, false, true, false],
            ),
            Self::SubList { size: a, .. }
            | Self::Tree { size: a, .. }
            | Self::Segments { segments: a }
            | Self::SkipList { head: a, .. }
            | Self::Delegate { inner: a, .. }
            | Self::SetFrom {
                inner: Small::Singleton(a),
                ..
            }
            | Self::Small(Small::Singleton(a)) => (one(a), NONE),
            Self::Hash {
                size: a,
                table: b,
                cells,
                ..
            } => ([Some(a), Some(b), cells, None], SECOND),
            Self::Identity { size: a, table: b }
            | Self::EnumMap { size: a, values: b }
            | Self::EnumSet {
                bits: a,
                universe: b,
            } => (two(a, b), SECOND),
            Self::SetFrom {
                inner:
                    Small::SingletonMap(a, b)
                    | Small::Pair(a, b)
                    | Small::Pair12(a, b)
                    | Small::Replicated { n: a, element: b },
                ..
            }
            | Self::Small(
                Small::SingletonMap(a, b)
                | Small::Pair(a, b)
                | Small::Pair12(a, b)
                | Small::Replicated { n: a, element: b },
            ) => (two(a, b), NONE),
            Self::Linked { size, .. } => ([size.map(|x| x.0), None, None, None], NONE),
            Self::SetN { array } => (one(array), [true, false, false, false]),
            Self::SetFrom {
                inner: Small::Empty { .. },
                ..
            }
            | Self::Small(Small::Empty { .. })
            | Self::NoContent => ([None; 4], NONE),
        }
    }
}
