//! The schema as data: every table, column, function and example query, with its meaning.
//!
//! The tables build their Arrow schemas from these lists, `verne schema` prints them
//! ([`markdown`], [`json`]), and `docs/sql-schema.md` is [`markdown`]'s output (a test checks
//! that it is up to date). So the documentation cannot drift from what the engine serves.

use std::fmt::Write as _;

use datafusion::arrow::datatypes::DataType;
use serde_json::{Value as Json, json};

/// One column.
#[derive(Debug)]
pub struct ColumnDoc {
    pub name: &'static str,
    pub ty: DataType,
    pub nullable: bool,
    /// Only with the full stage (`verne index --full`, or `verne sql --full`).
    pub full: bool,
    pub doc: &'static str,
}

/// One table.
#[derive(Debug)]
pub struct TableDoc {
    pub name: &'static str,
    /// The whole table needs the full stage.
    pub full: bool,
    pub doc: &'static str,
    pub columns: &'static [ColumnDoc],
}

/// One function.
#[derive(Debug)]
pub struct FunctionDoc {
    pub name: &'static str,
    /// `name(arg TYPE, ...) -> TYPE` or `-> rows of ...`.
    pub signature: &'static str,
    pub table: bool,
    pub full: bool,
    pub doc: &'static str,
    /// The columns of a table function's rows (empty for scalar functions and for the
    /// object lists, whose columns are `ord` and those of `objects`).
    pub columns: &'static [ColumnDoc],
}

/// One example query.
#[derive(Debug)]
pub struct Example {
    pub question: &'static str,
    pub sql: &'static str,
    /// Needs the full stage.
    pub full: bool,
}

const fn col(name: &'static str, ty: DataType, doc: &'static str) -> ColumnDoc {
    ColumnDoc {
        name,
        ty,
        nullable: false,
        full: false,
        doc,
    }
}

const fn null(name: &'static str, ty: DataType, doc: &'static str) -> ColumnDoc {
    ColumnDoc {
        name,
        ty,
        nullable: true,
        full: false,
        doc,
    }
}

const fn fcol(name: &'static str, ty: DataType, doc: &'static str) -> ColumnDoc {
    ColumnDoc {
        name,
        ty,
        nullable: false,
        full: true,
        doc,
    }
}

const fn fnull(name: &'static str, ty: DataType, doc: &'static str) -> ColumnDoc {
    ColumnDoc {
        name,
        ty,
        nullable: true,
        full: true,
        doc,
    }
}

use DataType::{Boolean, Float64, Int32, Int64, UInt32, UInt64, Utf8};

/// Columns of `objects`, `all_objects` and (after `ord`) the object-list functions.
pub(crate) static OBJECT_COLUMNS: &[ColumnDoc] = &[
    col(
        "id",
        UInt32,
        "Object id: the object's position in the dump (file order). Stable across runs and \
         stages. Class objects are ids 0 to classes - 1, so a class's id is also its class id.",
    ),
    col(
        "address",
        UInt64,
        "Address of the object in the dump (0 for the synthetic system class loader). \
         hex_address(address) formats it.",
    ),
    col(
        "class_id",
        UInt32,
        "Id of the object's class (join classes on classes.id, or class_name(class_id)). \
         Class objects have java.lang.Class.",
    ),
    col(
        "shallow_size",
        UInt64,
        "Shallow size in bytes, as Eclipse MAT computes it.",
    ),
    col(
        "outbound_refs",
        UInt64,
        "Number of outbound references, the class reference included (rows of refs with \
         src_id = id).",
    ),
    fcol(
        "reachable",
        Boolean,
        "Reachable from the GC roots. Always true in objects; false for the unreachable \
         objects all_objects adds.",
    ),
    fcol(
        "retained_size",
        UInt64,
        "Retained size in bytes: what would be freed with this object (0 if unreachable).",
    ),
    fcol(
        "retained_objects",
        UInt32,
        "Objects in the retained set, the object itself included (0 if unreachable). \
         dominated(id) lists them.",
    ),
    fnull(
        "dominator_id",
        UInt32,
        "Immediate dominator. NULL for top-level objects (dominated only by the virtual root \
         above the GC roots) and for unreachable objects.",
    ),
    fnull(
        "dom_pos",
        UInt32,
        "Position in the dominator tree's preorder (children by retained size, largest \
         first). The retained set of X is every object whose dom_pos is in \
         [X.dom_pos, X.dom_pos + X.retained_objects). NULL if unreachable.",
    ),
    fcol(
        "inbound_refs",
        UInt64,
        "Number of references into this object from reachable objects (rows of refs with \
         dst_id = id).",
    ),
];

/// The first column of every object-list function.
pub(crate) static ORD_COLUMN: ColumnDoc = col(
    "ord",
    UInt64,
    "Position in the function's list, from 0 (its order is given with each function).",
);

static REF_COLUMNS: &[ColumnDoc] = &[
    col("src_id", UInt32, "The referring object."),
    col(
        "dst_id",
        UInt32,
        "The referred object. The first reference of every object is its class.",
    ),
];

static CLASS_COLUMNS: &[ColumnDoc] = &[
    col(
        "id",
        UInt32,
        "Class id: the id of the class object (objects.class_id refers to it).",
    ),
    col(
        "name",
        Utf8,
        "Java name: java.lang.String, int[], java.util.HashMap$Node[]. Classes of the same \
         name loaded by different class loaders are separate rows.",
    ),
    col("address", UInt64, "Address of the class object."),
    null(
        "superclass_id",
        UInt32,
        "Superclass id; NULL when the dump records none (java.lang.Object, for one).",
    ),
    null(
        "loader_id",
        UInt32,
        "Object id of the class loader (the synthetic system class loader, address 0, for the \
         bootstrap loader); NULL if unknown.",
    ),
    col(
        "instance_size",
        UInt32,
        "Shallow size of one instance (MAT's); for array classes the size of one reference \
         element.",
    ),
    col("is_array", Boolean, "An array class."),
    col(
        "placeholder",
        Boolean,
        "Made up by verne (as MAT does) for a class the dump references but does not describe.",
    ),
    col(
        "declared_fields",
        UInt32,
        "Instance fields this class declares (rows of instance_fields).",
    ),
    col(
        "static_fields",
        UInt32,
        "Static fields of this class (rows of static_fields).",
    ),
    col(
        "instances",
        UInt64,
        "Instances of exactly this class in the dump, unreachable ones included.",
    ),
    col("shallow_bytes", UInt64, "Shallow bytes of those instances."),
    fcol(
        "reachable_instances",
        UInt64,
        "Reachable instances (what verne histogram and Eclipse MAT count).",
    ),
    fcol(
        "reachable_shallow_bytes",
        UInt64,
        "Shallow bytes of the reachable instances.",
    ),
    fcol(
        "retained_bytes",
        UInt64,
        "A lower bound of what the class's instances retain together (MAT's minimum retained \
         size): the retained bytes of the instances that no other instance of the class \
         dominates. Objects kept alive only by several instances together are not counted; \
         the exact figure is a query over the dominator tree.",
    ),
];

static ROOT_COLUMNS: &[ColumnDoc] = &[
    col("object_id", UInt32, "The object the root record names."),
    col(
        "kind",
        Utf8,
        "Root kind: java_frame, jni_local, jni_global, native_stack, sticky_class, \
         thread_block, monitor_used, thread_object, interned_string, finalizing, debugger, \
         reference_cleanup, vm_internal, jni_monitor, unknown.",
    ),
    null(
        "thread_id",
        UInt32,
        "Object id of the thread the record belongs to (thread-scoped kinds), if known.",
    ),
    null(
        "frame_depth",
        UInt32,
        "Stack frame of that thread (0 = innermost), if recorded.",
    ),
    col(
        "via_thread",
        Boolean,
        "true: as in MAT, the record is modelled as a reference from thread_id to object_id \
         (a local variable), not as a GC root; such objects are dominated by their thread. \
         false: a GC root (the virtual root points at object_id).",
    ),
];

static THREAD_COLUMNS: &[ColumnDoc] = &[
    col(
        "thread_id",
        UInt32,
        "Object id of the java.lang.Thread (a thread_object root).",
    ),
    col("serial", UInt32, "Thread serial number in the dump."),
    null(
        "name",
        Utf8,
        "Thread name: from the dump's START_THREAD record, else (HotSpot heap dumps write no \
         names there) the thread object's java.lang.Thread.name field; NULL when neither can \
         be read.",
    ),
    col(
        "frames",
        UInt32,
        "Depth of the thread's stack trace (rows of stack_frames).",
    ),
    col(
        "locals",
        UInt32,
        "Distinct objects its frames hold (rows of frame_locals).",
    ),
    fcol(
        "retained_size",
        UInt64,
        "Retained size of the thread object.",
    ),
    fcol(
        "retained_objects",
        UInt32,
        "Objects the thread object retains.",
    ),
];

static FRAME_COLUMNS: &[ColumnDoc] = &[
    col("thread_id", UInt32, "Object id of the thread."),
    col(
        "depth",
        UInt32,
        "Frame number, 0 = innermost (the frame executing).",
    ),
    col(
        "class_name",
        Utf8,
        "Declaring class of the method (java.util.concurrent.locks.LockSupport).",
    ),
    col("method", Utf8, "Method name."),
    col(
        "signature",
        Utf8,
        "Method descriptor, (Ljava/lang/Object;)V.",
    ),
    null("source_file", Utf8, "Source file, if the dump names one."),
    col(
        "line",
        Int32,
        "Line number if > 0; 0 no line information, -1 unknown, -2 compiled, -3 native.",
    ),
];

static LOCAL_COLUMNS: &[ColumnDoc] = &[
    col("thread_id", UInt32, "Object id of the thread."),
    null(
        "depth",
        UInt32,
        "Frame (join stack_frames on thread_id and depth); NULL when the record names no frame.",
    ),
    col(
        "object_id",
        UInt32,
        "The object held (a local variable, argument or lock).",
    ),
    col(
        "kind",
        Utf8,
        "Root record kind: java_frame, jni_local, native_stack, thread_block.",
    ),
];

/// `strings` and `strings(max_chars)`.
pub(crate) static STRING_COLUMNS: &[ColumnDoc] = &[
    col("id", UInt32, "The java.lang.String."),
    col(
        "array_id",
        UInt32,
        "The byte[] or char[] holding its characters (several strings can share one).",
    ),
    col(
        "length",
        UInt64,
        "Its length in characters (UTF-16 units, as String.length() counts them).",
    ),
    col(
        "value",
        Utf8,
        "Its text, cut at 1,024 characters (MAT's cut for labels, and what verne find-strings \
         matches against): a text is cut when length > 1024. strings(0) has whole texts, \
         strings(n) cuts at n. Reading it costs a decode per row: a query that does not \
         select it does not decode any.",
    ),
];

/// `collections`.
pub(crate) static COLLECTION_COLUMNS: &[ColumnDoc] = &[
    col(
        "id",
        UInt32,
        "The collection: an object of a collection class verne reads, or an object array.",
    ),
    col("class_id", UInt32, "Its class."),
    col(
        "layout",
        Utf8,
        "The JDK class whose layout it is read with: its own class or the ancestor it \
         extends (java.util.HashMap for a subclass of it); java.lang.Object[] for object \
         arrays, which MAT reads as collections of their non-null slots.",
    ),
    col("kind", Utf8, "list, set or map."),
    null(
        "size",
        Int64,
        "Elements or entries as MAT counts them (what verne collections-by-size groups by); \
         NULL when it cannot be told.",
    ),
    null(
        "capacity",
        Int64,
        "Slots of its backing array; NULL for collections without one (linked lists, say).",
    ),
    null(
        "fill_ratio",
        Float64,
        "size / capacity as MAT computes it (verne collection-fill buckets it: \
         ratio_bucket(fill_ratio, 5, 5) is its bucket there); NULL when it cannot be told.",
    ),
    null(
        "collision_ratio",
        Float64,
        "Maps only (and the key sets of maps, which MAT reads as maps): the share of entries \
         that do not have a bucket of their own, (entries - filled buckets) / entries (verne \
         map-collisions buckets it: ratio_bucket(collision_ratio, 1, 5)); 0 when it cannot be \
         told, as map-collisions counts it; NULL for lists, sets and arrays.",
    ),
    col(
        "shallow_size",
        UInt64,
        "Its shallow size (objects.shallow_size): what verne collections-by-size sums.",
    ),
];

static PROPERTY_COLUMNS: &[ColumnDoc] = &[
    null(
        "key",
        Utf8,
        "The property's key, cut at 1,024 characters; NULL when it is not a string.",
    ),
    null(
        "value",
        Utf8,
        "Its value, cut at 1,024 characters; NULL when it is null or not a string.",
    ),
];

/// `fields(id)`.
pub(crate) static FIELD_VALUE_COLUMNS: &[ColumnDoc] = &[
    col(
        "ord",
        UInt64,
        "Position: the inspector's order (the object's class's own fields first, then each \
         superclass's), from 0.",
    ),
    col(
        "declaring_class_id",
        UInt32,
        "The class that declares the field (the class itself for the statics of a class \
         object).",
    ),
    col("name", Utf8, "Field name."),
    col(
        "type",
        Utf8,
        "object, boolean, char, float, double, byte, short, int or long.",
    ),
    null(
        "object_id",
        UInt32,
        "For an object field: the object it refers to; NULL for null, for an address that is \
         not in the dump, and for primitive fields.",
    ),
    null(
        "value",
        Utf8,
        "For a primitive field: its value as text, as static_fields.value writes it; NULL for \
         object fields.",
    ),
];

/// `array_elements(id)`.
pub(crate) static ELEMENT_COLUMNS: &[ColumnDoc] = &[
    col("index", UInt64, "Element index, from 0."),
    null(
        "object_id",
        UInt32,
        "For an object array: the object the element refers to; NULL for null and for an \
         address that is not in the dump.",
    ),
    null(
        "value",
        Utf8,
        "For a primitive array: the element as text, as static_fields.value writes values; \
         NULL for object arrays.",
    ),
];

/// `collection_entries(id)`.
pub(crate) static ENTRY_COLUMNS: &[ColumnDoc] = &[
    col(
        "ord",
        UInt64,
        "Position in the order the collection stores its members (a hash map's table order, \
         a list's order), from 0.",
    ),
    null(
        "key_id",
        UInt32,
        "A map entry's key; NULL for a null key and for lists and sets.",
    ),
    null(
        "value_id",
        UInt32,
        "A map entry's value, or a list's or set's element; NULL for null (a list can hold \
         nulls).",
    ),
];

/// `duplicate_strings([min_count [, max_chars]])`.
pub(crate) static DUPLICATE_COLUMNS: &[ColumnDoc] = &[
    null(
        "value",
        Utf8,
        "The text, cut at max_chars characters (1,024 unless given; 0 for all); read only for \
         the rows the query asks for.",
    ),
    null("length", UInt64, "Its length in characters (UTF-16 units)."),
    col("strings", UInt64, "Strings holding this text."),
    col(
        "value_arrays",
        UInt64,
        "Distinct byte[] or char[] they use (fewer than strings when strings share arrays).",
    ),
    col(
        "shallow_bytes",
        UInt64,
        "Shallow bytes of those strings (the String objects).",
    ),
    col(
        "wasted_bytes",
        UInt64,
        "What one copy would save: every string but one and every distinct array but one.",
    ),
    col("example_id", UInt32, "One of the strings (the lowest id)."),
];

static UNREACHABLE_COLUMNS: &[ColumnDoc] = &[
    col("class_id", UInt32, "The class."),
    col("objects", UInt64, "Unreachable instances of it."),
    col("shallow_bytes", UInt64, "Their shallow bytes."),
];

static STATIC_COLUMNS: &[ColumnDoc] = &[
    col("class_id", UInt32, "The class declaring the static field."),
    col("name", Utf8, "Field name."),
    col(
        "type",
        Utf8,
        "object, boolean, char, float, double, byte, short, int or long.",
    ),
    null(
        "object_id",
        UInt32,
        "For an object field: the object it refers to; NULL for null and primitive fields.",
    ),
    null(
        "value",
        Utf8,
        "For a primitive field: its value as text (42, true, 1.25, a char as itself); NULL \
         for object fields.",
    ),
];

static FIELD_COLUMNS: &[ColumnDoc] = &[
    col(
        "class_id",
        UInt32,
        "The declaring class (superclasses declare their own rows).",
    ),
    col(
        "position",
        UInt32,
        "Order of declaration in the class dump, from 0.",
    ),
    col("name", Utf8, "Field name."),
    col(
        "type",
        Utf8,
        "object, boolean, char, float, double, byte, short, int or long.",
    ),
];

static SUMMARY_COLUMNS: &[ColumnDoc] = &[
    col("stage", Utf8, "graph or full: what the index holds."),
    col("dump_path", Utf8, "The dump the index was built from."),
    col("objects", UInt64, "Objects (rows of all_objects)."),
    col("classes", UInt64, "Classes (rows of classes)."),
    col("refs", UInt64, "Outbound references (rows of all_refs)."),
    col(
        "gc_roots",
        UInt64,
        "GC root records, thread-scoped ones included (rows of gc_roots).",
    ),
    col(
        "id_size",
        UInt32,
        "Identifier size of the dump, 4 or 8 bytes.",
    ),
    col(
        "timestamp_ms",
        UInt64,
        "When the dump was written, milliseconds since the Unix epoch.",
    ),
    fnull(
        "reachable_objects",
        UInt64,
        "Reachable objects (rows of objects).",
    ),
    fnull("reachable_bytes", UInt64, "Their shallow bytes."),
    fnull("unreachable_objects", UInt64, "Objects no GC root reaches."),
    fnull("unreachable_bytes", UInt64, "Their shallow bytes."),
];

/// Every table, in the order `verne schema` lists them.
pub static TABLES: &[TableDoc] = &[
    TableDoc {
        name: "objects",
        full: false,
        doc: "Every object of the heap, one row per object, in id order. With the full stage, \
              only objects reachable from the GC roots (as Eclipse MAT and verne histogram \
              count them); all_objects has the rest. With the graph stage only, every object \
              (reachability is not known yet). Filters on id (=, <, >, BETWEEN, IN) and \
              class_id (=) are applied by the scan itself, so lookups are fast.",
        columns: OBJECT_COLUMNS,
    },
    TableDoc {
        name: "all_objects",
        full: false,
        doc: "objects including the unreachable ones (reachable = false). The same as objects \
              with the graph stage only.",
        columns: OBJECT_COLUMNS,
    },
    TableDoc {
        name: "classes",
        full: false,
        doc: "One row per class.",
        columns: CLASS_COLUMNS,
    },
    TableDoc {
        name: "refs",
        full: false,
        doc: "References between objects, one row per reference (an object that refers to \
              another twice has two rows). src_id filters read only that object's references; \
              with the full stage, dst_id filters read only the references into that object. \
              With the full stage, only references from reachable objects (as objects); \
              all_refs has every one.",
        columns: REF_COLUMNS,
    },
    TableDoc {
        name: "all_refs",
        full: false,
        doc: "refs including references from unreachable objects. The same as refs with the \
              graph stage only. A dst_id filter here scans every reference.",
        columns: REF_COLUMNS,
    },
    TableDoc {
        name: "gc_roots",
        full: false,
        doc: "The dump's GC root records, resolved (records naming objects not in the dump are \
              dropped). An object can have several.",
        columns: ROOT_COLUMNS,
    },
    TableDoc {
        name: "threads",
        full: false,
        doc: "One row per thread object (thread_object root).",
        columns: THREAD_COLUMNS,
    },
    TableDoc {
        name: "stack_frames",
        full: false,
        doc: "The stack trace of every thread, one row per frame.",
        columns: FRAME_COLUMNS,
    },
    TableDoc {
        name: "frame_locals",
        full: false,
        doc: "The objects threads' stacks hold (java_frame and similar root records), one row \
              per thread, frame and object.",
        columns: LOCAL_COLUMNS,
    },
    TableDoc {
        name: "unreachable_classes",
        full: true,
        doc: "Unreachable objects summed by class (what the full stage leaves out of objects).",
        columns: UNREACHABLE_COLUMNS,
    },
    TableDoc {
        name: "static_fields",
        full: false,
        doc: "Static fields of every class with their values.",
        columns: STATIC_COLUMNS,
    },
    TableDoc {
        name: "instance_fields",
        full: false,
        doc: "The instance fields each class declares (names and types; values are not in the \
              index).",
        columns: FIELD_COLUMNS,
    },
    TableDoc {
        name: "strings",
        full: false,
        doc: "Every java.lang.String whose characters can be read, with its text (all three \
              layouts: JDK 9+ byte[] with a coder, JDK 7u6 to 8 char[], JDK 6 char[] slices). \
              With the full stage, reachable strings only (as objects). Read from the dump in \
              two passes over its records (seconds on a large dump; nothing is stored), in no \
              particular order; texts are decoded only when value is selected. For exact \
              duplicate counts use duplicate_strings(), which groups whole texts.",
        columns: STRING_COLUMNS,
    },
    TableDoc {
        name: "collections",
        full: false,
        doc: "Every collection verne can read (the JDK's lists, sets, maps and queues, and \
              object arrays) with Eclipse MAT's numbers for it: the rows behind verne \
              collections-by-size, collection-fill and map-collisions, to group by anything. \
              With the full stage, reachable ones only (as MAT). Read from the dump in passes \
              over its records (seconds on a large dump), in no particular order. \
              collection_entries(id) lists one collection's members.",
        columns: COLLECTION_COLUMNS,
    },
    TableDoc {
        name: "system_properties",
        full: false,
        doc: "The JVM's system properties (java.lang.System's props), as verne system-properties \
              lists them, sorted by key.",
        columns: PROPERTY_COLUMNS,
    },
    TableDoc {
        name: "summary",
        full: false,
        doc: "One row: the dump and index totals.",
        columns: SUMMARY_COLUMNS,
    },
];

/// Every function.
pub static FUNCTIONS: &[FunctionDoc] = &[
    FunctionDoc {
        name: "referents",
        signature: "referents(id) -> ord, objects columns",
        table: true,
        full: false,
        doc: "The objects id refers to, in field order (ord 0 is its class); one row per \
              reference.",
        columns: &[],
    },
    FunctionDoc {
        name: "referrers",
        signature: "referrers(id) -> ord, objects columns",
        table: true,
        full: false,
        doc: "The objects that refer to id, ascending ids, one row per reference. With the full \
              stage, reachable referrers only and read from the inbound graph; with the graph \
              stage, every referrer, found by scanning all references (slower).",
        columns: &[],
    },
    FunctionDoc {
        name: "dominated",
        signature: "dominated(id) -> ord, objects columns",
        table: true,
        full: true,
        doc: "The retained set of id: everything that would be freed with it, itself first, in \
              dominator-tree preorder. sum(shallow_size) is its retained_size.",
        columns: &[],
    },
    FunctionDoc {
        name: "dominator_children",
        signature: "dominator_children(id) -> ord, objects columns",
        table: true,
        full: true,
        doc: "The objects id immediately dominates, largest retained size first.",
        columns: &[],
    },
    FunctionDoc {
        name: "path_to_root",
        signature: "path_to_root(id) -> ord, objects columns",
        table: true,
        full: true,
        doc: "A shortest path of references from a GC root to id, the one verne path prints: \
              ord 0 is the root (a thread object when a thread's stack holds the path), the \
              last row is id. As Eclipse MAT, it leaves out the referents of weak, soft and \
              phantom references and finalizer links when the dump can be read (always in \
              verne sql). No rows if id is unreachable.",
        columns: &[],
    },
    FunctionDoc {
        name: "instances_of",
        signature: "instances_of(class_name [, include_subclasses BOOLEAN]) -> objects columns",
        table: true,
        full: false,
        doc: "The objects (rows of objects) whose class has that exact name, or with \
              include_subclasses = true, that name or a subclass of it (the classes verne \
              instances counts).",
        columns: &[],
    },
    FunctionDoc {
        name: "class_name",
        signature: "class_name(class_id) -> VARCHAR",
        table: false,
        full: false,
        doc: "The name of a class id; NULL if it is not one.",
        columns: &[],
    },
    FunctionDoc {
        name: "object_class",
        signature: "object_class(id) -> INT UNSIGNED",
        table: false,
        full: false,
        doc: "The class id of an object id (objects.class_id without a join); NULL if no such \
              object.",
        columns: &[],
    },
    FunctionDoc {
        name: "address_to_id",
        signature: "address_to_id(address) -> INT UNSIGNED",
        table: false,
        full: false,
        doc: "The id of the object at an address (as MAT shows them, 0x7ff0012a8); NULL if no \
              object starts there. Write hex addresses as integers: address_to_id(0x7ff0012a8) \
              does not parse, use address_to_id(34342113960) or the hex string form \
              address_to_id('0x7ff0012a8').",
        columns: &[],
    },
    FunctionDoc {
        name: "id_to_address",
        signature: "id_to_address(id) -> BIGINT UNSIGNED",
        table: false,
        full: false,
        doc: "The address of an object id; NULL if no such object.",
        columns: &[],
    },
    FunctionDoc {
        name: "hex_address",
        signature: "hex_address(address) -> VARCHAR",
        table: false,
        full: false,
        doc: "An address as 0x followed by lowercase hex digits, as MAT writes it.",
        columns: &[],
    },
    FunctionDoc {
        name: "human_bytes",
        signature: "human_bytes(bytes) -> VARCHAR",
        table: false,
        full: false,
        doc: "A byte count with a binary unit: 512 B, 1.5 KiB, 2.7 GiB.",
        columns: &[],
    },
    FunctionDoc {
        name: "fields",
        signature: "fields(id) -> rows",
        table: true,
        full: false,
        doc: "The instance fields of one object with their values, in verne inspect's order; \
              for a class object, its static fields. No rows for arrays (array_elements) and \
              for the synthetic system class loader.",
        columns: FIELD_VALUE_COLUMNS,
    },
    FunctionDoc {
        name: "array_elements",
        signature: "array_elements(id) -> rows",
        table: true,
        full: false,
        doc: "The elements of an object or primitive array, in index order; a LIMIT reads only \
              that many. An error for an object that is not an array.",
        columns: ELEMENT_COLUMNS,
    },
    FunctionDoc {
        name: "collection_entries",
        signature: "collection_entries(id) -> rows",
        table: true,
        full: false,
        doc: "The members of one collection as verne collection lists them (a map's entries, \
              a list's or set's elements; an object array's non-null slots), walked one at a \
              time, so a LIMIT reads only that many. An error, as verne collection's, for an \
              object that is no collection verne reads.",
        columns: ENTRY_COLUMNS,
    },
    FunctionDoc {
        name: "duplicate_strings",
        signature: "duplicate_strings([min_count [, max_chars]]) -> rows",
        table: true,
        full: false,
        doc: "Texts held by at least min_count strings (2 unless given, and at least 2), \
              largest waste first: \
              verne duplicate-strings, every group. Whole texts are compared (by a 64-bit hash \
              of their characters and length). With the full stage, reachable strings only.",
        columns: DUPLICATE_COLUMNS,
    },
    FunctionDoc {
        name: "strings",
        signature: "strings(max_chars) -> rows of strings",
        table: true,
        full: false,
        doc: "The strings table with texts cut at max_chars characters instead of 1,024; 0 for \
              whole texts.",
        columns: &[],
    },
    FunctionDoc {
        name: "string_value",
        signature: "string_value(id [, max_chars]) -> VARCHAR",
        table: false,
        full: false,
        doc: "The text of a java.lang.String (every layout strings reads), cut at max_chars \
              characters (200 unless given, verne inspect's; 0 for all of it); NULL if id is \
              no string or its characters cannot be read.",
        columns: &[],
    },
    FunctionDoc {
        name: "label",
        signature: "label(id [, max_chars]) -> VARCHAR",
        table: false,
        full: false,
        doc: "What an object holds, in a few words (MAT's class specific name): a string's or \
              StringBuilder's text, the printable characters of a char[] or byte[], a boxed or \
              atomic value, an enum constant's, thread's or thread group's name, a URL, a \
              StackTraceElement, a File's path, the name a class object is. At most 1,024 \
              characters, characters outside ASCII written as \\uXXXX and ... after a cut \
              (MAT's); max_chars cuts it shorter. NULL when the class has no rule or the \
              fields are null.",
        columns: &[],
    },
    FunctionDoc {
        name: "field_ref",
        signature: "field_ref(id, path) -> INT UNSIGNED",
        table: false,
        full: false,
        doc: "The object a reference field holds. path is a field name, or names joined by dots \
              that follow references ('map.table'); the nearest declaration wins when a \
              subclass shadows a name; for a class object, a static field. NULL for null, a \
              missing field, a primitive field or an address that is not in the dump.",
        columns: &[],
    },
    FunctionDoc {
        name: "field_value",
        signature: "field_value(id, path) -> VARCHAR",
        table: false,
        full: false,
        doc: "A primitive field's value as text (path as for field_ref), written as \
              static_fields.value writes values; NULL for reference fields and missing fields.",
        columns: &[],
    },
    FunctionDoc {
        name: "field_long",
        signature: "field_long(id, path) -> BIGINT",
        table: false,
        full: false,
        doc: "An integral (byte, short, int, long), boolean (0 or 1) or char (its code) field as \
              a number, to compare without casts; NULL for other fields.",
        columns: &[],
    },
    FunctionDoc {
        name: "array_length",
        signature: "array_length(id) -> BIGINT UNSIGNED",
        table: false,
        full: false,
        doc: "The length of an array; NULL for other objects.",
        columns: &[],
    },
    FunctionDoc {
        name: "ratio_bucket",
        signature: "ratio_bucket(ratio, upper, segments) -> DOUBLE",
        table: false,
        full: false,
        doc: "Eclipse MAT's bucket of a ratio, as verne collection-fill (upper 5) and \
              map-collisions (upper 1) group them: 0 for ratios <= 0, the smallest upper - k / \
              segments that is at least the ratio, and 1.7976931348623157e308 above upper.",
        columns: &[],
    },
];

/// Example queries (each one is run by the tests).
pub static EXAMPLES: &[Example] = &[
    Example {
        question: "What is the dump, and which stage does the index have?",
        sql: "SELECT * FROM summary",
        full: false,
    },
    Example {
        question: "Which classes take the most memory (the class histogram)?",
        sql: "SELECT class_name(class_id) AS class, count(*) AS objects, \
              sum(shallow_size) AS shallow FROM objects GROUP BY class_id \
              ORDER BY shallow DESC LIMIT 20",
        full: false,
    },
    Example {
        question: "The same, from the stored per-class totals (instant)",
        sql: "SELECT name, instances, human_bytes(shallow_bytes) AS shallow FROM classes \
              ORDER BY shallow_bytes DESC LIMIT 20",
        full: false,
    },
    Example {
        question: "Which classes retain the most (at least; MAT's minimum retained size)?",
        sql: "SELECT name, reachable_instances, human_bytes(retained_bytes) AS retained \
              FROM classes ORDER BY retained_bytes DESC LIMIT 20",
        full: true,
    },
    Example {
        question: "Which objects retain the most memory?",
        sql: "SELECT id, class_name(class_id) AS class, hex_address(address) AS address, \
              retained_size FROM objects ORDER BY retained_size DESC LIMIT 20",
        full: true,
    },
    Example {
        question: "What keeps object 1234 alive?",
        sql: "SELECT ord, id, class_name(class_id) AS class, retained_size \
              FROM path_to_root(1234) ORDER BY ord",
        full: true,
    },
    Example {
        question: "Who refers to object 1234 directly, and which of them are GC roots?",
        sql: "SELECT r.src_id, class_name(o.class_id) AS class, g.kind FROM refs r \
              JOIN objects o ON o.id = r.src_id LEFT JOIN gc_roots g ON g.object_id = r.src_id \
              WHERE r.dst_id = 1234",
        full: false,
    },
    Example {
        question: "What is object 1234 made of: the class breakdown of its retained set",
        sql: "SELECT class_name(class_id) AS class, count(*) AS objects, \
              sum(shallow_size) AS bytes FROM dominated(1234) GROUP BY class_id \
              ORDER BY bytes DESC LIMIT 20",
        full: true,
    },
    Example {
        question: "The class breakdown of the largest retained set, in one query",
        sql: "WITH top AS (SELECT dom_pos, retained_objects FROM objects \
              ORDER BY retained_size DESC LIMIT 1) \
              SELECT class_name(o.class_id) AS class, count(*) AS objects, \
              sum(o.shallow_size) AS bytes FROM objects o, top \
              WHERE o.dom_pos >= top.dom_pos AND o.dom_pos < top.dom_pos + top.retained_objects \
              GROUP BY o.class_id ORDER BY bytes DESC LIMIT 20",
        full: true,
    },
    Example {
        question: "Which threads hold the most memory?",
        sql: "SELECT thread_id, name, frames, human_bytes(retained_size) AS retained \
              FROM threads ORDER BY retained_size DESC",
        full: true,
    },
    Example {
        question: "What does thread 1234 hold, frame by frame?",
        sql: "SELECT f.depth, f.class_name, f.method, f.line, l.object_id, \
              class_name(o.class_id) AS class, o.retained_size FROM stack_frames f \
              LEFT JOIN frame_locals l ON l.thread_id = f.thread_id AND l.depth = f.depth \
              LEFT JOIN objects o ON o.id = l.object_id WHERE f.thread_id = 1234 \
              ORDER BY f.depth, o.retained_size DESC",
        full: true,
    },
    Example {
        question: "What do the instances of one class refer to?",
        sql: "SELECT class_name(t.class_id) AS target, count(*) AS refs \
              FROM instances_of('java.util.HashMap') m JOIN refs r ON r.src_id = m.id \
              JOIN objects t ON t.id = r.dst_id GROUP BY t.class_id ORDER BY refs DESC",
        full: false,
    },
    Example {
        question: "Which objects are referred to most often?",
        sql: "SELECT id, class_name(class_id) AS class, inbound_refs FROM objects \
              ORDER BY inbound_refs DESC LIMIT 20",
        full: true,
    },
    Example {
        question: "Which classes have unreachable instances (garbage in the dump)?",
        sql: "SELECT class_name(class_id) AS class, objects, shallow_bytes \
              FROM unreachable_classes ORDER BY shallow_bytes DESC LIMIT 20",
        full: true,
    },
    Example {
        question: "Which class loaders loaded the most classes?",
        sql: "SELECT loader_id, class_name(object_class(loader_id)) AS loader_class, \
              count(*) AS classes FROM classes GROUP BY loader_id ORDER BY classes DESC",
        full: false,
    },
    Example {
        question: "Where is the object at address 0x7ff0012a8?",
        sql: "SELECT * FROM objects WHERE id = address_to_id('0x7ff0012a8')",
        full: false,
    },
    Example {
        question: "What does the map 1234 hold?",
        sql: "SELECT ord, key_id, label(key_id) AS key, value_id, label(value_id) AS value \
              FROM collection_entries(1234) ORDER BY ord",
        full: false,
    },
    Example {
        question: "Which are the largest strings, and how do they start?",
        sql: "SELECT id, length, string_value(id, 80) AS text FROM strings \
              ORDER BY length DESC LIMIT 10",
        full: false,
    },
    Example {
        question: "Which texts are held by the most copies, wasting the most memory?",
        sql: "SELECT value, strings, human_bytes(wasted_bytes) AS wasted \
              FROM duplicate_strings() LIMIT 20",
        full: false,
    },
    Example {
        question: "Which strings look like a property name, and who holds them?",
        sql: "SELECT s.id, s.value, class_name(o.class_id) AS holder FROM strings s \
              JOIN refs r ON r.dst_id = s.id JOIN objects o ON o.id = r.src_id \
              WHERE s.value LIKE 'java.%' LIMIT 50",
        full: false,
    },
    Example {
        question: "Which classes have the most empty collections, and what do they cost?",
        sql: "SELECT class_name(class_id) AS class, count(*) AS empty, \
              human_bytes(sum(shallow_size)) AS shallow FROM collections WHERE size = 0 \
              GROUP BY class_id ORDER BY sum(shallow_size) DESC LIMIT 20",
        full: false,
    },
    Example {
        question: "Which maps have many colliding entries?",
        sql: "SELECT id, class_name(class_id) AS class, size, capacity, collision_ratio \
              FROM collections WHERE kind = 'map' AND collision_ratio >= 0.5 \
              ORDER BY size DESC LIMIT 20",
        full: false,
    },
    Example {
        question: "How full are the collections, in verne collection-fill's buckets?",
        sql: "SELECT ratio_bucket(fill_ratio, 5, 5) AS fill, count(*) AS collections, \
              sum(shallow_size) AS shallow FROM collections WHERE fill_ratio IS NOT NULL \
              GROUP BY fill ORDER BY fill",
        full: false,
    },
    Example {
        question: "What fields does the top dominator have, and what do they hold? (Its id: \
                   SELECT id FROM objects ORDER BY retained_size DESC LIMIT 1.)",
        sql: "SELECT name, type, value, object_id, label(object_id) AS label \
              FROM fields(1234) ORDER BY ord",
        full: false,
    },
    Example {
        question: "Which ArrayLists are empty, going by their size field?",
        sql: "SELECT id, field_ref(id, 'elementData') AS array, \
              array_length(field_ref(id, 'elementData')) AS capacity \
              FROM instances_of('java.util.ArrayList') WHERE field_long(id, 'size') = 0",
        full: false,
    },
    Example {
        question: "What is the name of thread 1234?",
        sql: "SELECT thread_id, name FROM threads WHERE thread_id = 1234",
        full: false,
    },
    Example {
        question: "What are the JVM's system properties?",
        sql: "SELECT key, value FROM system_properties",
        full: false,
    },
];

/// How `verne sql --attach` works, before its examples.
pub const ATTACH_RULES: &str = "\
`verne sql <dump> --attach base=<older.hprof> \"<query>\"` attaches another dump (repeatable, \
each under its own name: lowercase letters, digits and `_`). Its index is built to the main \
dump's stage, and if either has the full stage both are used with it, so the two count the \
same objects. Its tables are in the schema of that name (`base.objects`, \
`base.classes`, ...) and the main dump's stay unqualified; its functions are prefixed with \
the name and `_` (`base_class_name(id)`, `base_dominated(id)`, `base_instances_of(...)`), \
since DataFusion cannot qualify a table function with a schema (their error messages use the \
plain name). Object ids are positions in \
each dump and mean nothing in the other: match rows across dumps by class name (as Eclipse \
MAT's delta histogram does), never by id or address. `verne diff` answers the usual \
comparisons without SQL.";

/// Example queries over two dumps, the older attached as `base` (each one is run by the
/// tests).
pub static ATTACH_EXAMPLES: &[Example] = &[
    Example {
        question: "Which classes grew most since the baseline, counting every object of the \
                   dumps? (Eclipse MAT's delta histogram and verne diff count reachable objects \
                   when both dumps have the full stage: use reachable_instances and \
                   reachable_shallow_bytes for that.)",
        sql: "WITH cur AS (SELECT name, sum(instances) AS n, sum(shallow_bytes) AS bytes \
              FROM classes GROUP BY name), \
              old AS (SELECT name, sum(instances) AS n, sum(shallow_bytes) AS bytes \
              FROM base.classes GROUP BY name) \
              SELECT coalesce(cur.name, old.name) AS class, \
              CAST(coalesce(cur.n, 0) AS BIGINT) - CAST(coalesce(old.n, 0) AS BIGINT) AS objects, \
              CAST(coalesce(cur.bytes, 0) AS BIGINT) - CAST(coalesce(old.bytes, 0) AS BIGINT) \
              AS shallow FROM cur FULL JOIN old ON cur.name = old.name \
              ORDER BY shallow DESC LIMIT 20",
        full: false,
    },
    Example {
        question: "Which classes retain more than in the baseline (at least)?",
        sql: "WITH cur AS (SELECT name, sum(retained_bytes) AS r FROM classes GROUP BY name), \
              old AS (SELECT name, sum(retained_bytes) AS r FROM base.classes GROUP BY name) \
              SELECT cur.name, CAST(cur.r AS BIGINT) - CAST(coalesce(old.r, 0) AS BIGINT) \
              AS retained_growth FROM cur LEFT JOIN old ON cur.name = old.name \
              ORDER BY retained_growth DESC LIMIT 20",
        full: true,
    },
    Example {
        question: "What did the baseline's object 1234 dominate, by class?",
        sql: "SELECT base_class_name(class_id) AS class, count(*) AS objects \
              FROM base_dominated(1234) GROUP BY class_id ORDER BY objects DESC",
        full: true,
    },
];

/// A table's documentation by name.
pub fn table(name: &str) -> Option<&'static TableDoc> {
    TABLES.iter().find(|t| t.name == name)
}

/// SQL name of an Arrow type, as `DataFusion` spells it in `information_schema`.
fn sql_type(ty: &DataType) -> &'static str {
    match ty {
        DataType::UInt32 => "INT UNSIGNED",
        DataType::UInt64 => "BIGINT UNSIGNED",
        DataType::Int32 => "INT",
        DataType::Int64 => "BIGINT",
        DataType::Boolean => "BOOLEAN",
        DataType::Utf8 => "VARCHAR",
        DataType::Float64 => "DOUBLE",
        _ => "OTHER",
    }
}

/// How the rules an agent needs up front read, before the tables.
const PREAMBLE: &str = "\
verne answers SQL over a heap dump's index: `verne sql <dump> \"<query>\"` (or the query from \
`--file`, or `-` for stdin). The dialect is Apache DataFusion's (PostgreSQL-like). Results are \
a table on a terminal and JSON otherwise (`--format table|json|ndjson|csv`); at most `--limit` \
rows (default 1000, 0 for no limit) are printed, and a cut result says so. Errors go to stderr \
(as JSON with `--format json`, with the valid names when a name is wrong).

Stages: the default index (the graph stage) has objects, classes, references, roots and \
threads. Dominators, retained sizes and reachability need the full stage: a query that uses \
them on a graph-stage index fails with exit code 5 and says so; `verne sql --full` builds the \
full stage first (seconds). Columns and functions marked *full* below need it.

Reachability (as Eclipse MAT): with the full stage, `objects` and `refs` hold only what is \
reachable from the GC roots, which is what `verne histogram` and MAT count; `all_objects` and \
`all_refs` add the unreachable objects and their references. With the graph stage only, \
reachability is unknown and the two forms are the same.

Ids: every object has a stable id (`INT UNSIGNED`, its position in the dump). Classes are \
objects too: a class's id is the id of its class object. Sizes and counts are unsigned \
integers, so subtracting a larger from a smaller one is an error; cast to BIGINT first.";

/// The schema as Markdown: what `verne schema` prints and `docs/sql-schema.md` holds.
pub fn markdown() -> String {
    let mut s = String::new();
    s.push_str("# SQL schema\n\n");
    s.push_str(
        "<!-- Generated by `verne schema --format table`; a test checks that it is current. -->\n\n",
    );
    s.push_str(PREAMBLE);
    s.push_str("\n\n## Tables\n");
    for t in TABLES {
        let _ = write!(
            s,
            "\n### {}{}\n\n{}\n\n",
            t.name,
            if t.full { " (full)" } else { "" },
            t.doc
        );
        s.push_str("| Column | Type | Null | Stage | Meaning |\n|---|---|---|---|---|\n");
        for c in t.columns {
            let _ = writeln!(
                s,
                "| {} | {} | {} | {} | {} |",
                c.name,
                sql_type(&c.ty),
                if c.nullable { "yes" } else { "no" },
                if c.full || t.full { "full" } else { "graph" },
                c.doc
            );
        }
    }
    s.push_str(
        "\n## Functions\n\nThe object-list table functions return `ord` (below) and then the \
         columns of `objects`; their argument is a constant. DataFusion's own functions \
         (count, sum, avg, min, max, array_agg, string and regex functions, round, ...) are \
         there too.\n\n",
    );
    let _ = writeln!(
        s,
        "`ord` ({}): {}\n",
        sql_type(&ORD_COLUMN.ty),
        ORD_COLUMN.doc
    );
    s.push_str("| Function | Kind | Stage | Meaning |\n|---|---|---|---|\n");
    for f in FUNCTIONS {
        let _ = writeln!(
            s,
            "| `{}` | {} | {} | {} |",
            f.signature,
            if f.table { "table" } else { "scalar" },
            if f.full { "full" } else { "graph" },
            f.doc
        );
    }
    for f in FUNCTIONS.iter().filter(|f| !f.columns.is_empty()) {
        let _ = write!(
            s,
            "\n### {}\n\n| Column | Type | Null | Meaning |\n|---|---|---|---|\n",
            f.signature
        );
        for c in f.columns {
            let _ = writeln!(
                s,
                "| {} | {} | {} | {} |",
                c.name,
                sql_type(&c.ty),
                if c.nullable { "yes" } else { "no" },
                c.doc
            );
        }
    }
    s.push_str("\n## Examples\n");
    for e in EXAMPLES {
        let _ = write!(
            s,
            "\n{}{}\n\n```sql\n{}\n```\n",
            e.question,
            if e.full { " (full)" } else { "" },
            e.sql
        );
    }
    s.push_str("\n## Two dumps\n\n");
    s.push_str(ATTACH_RULES);
    s.push('\n');
    for e in ATTACH_EXAMPLES {
        let _ = write!(
            s,
            "\n{}{}\n\n```sql\n{}\n```\n",
            e.question,
            if e.full { " (full)" } else { "" },
            e.sql
        );
    }
    s
}

/// The schema as JSON (`verne schema --format json`).
pub fn json() -> Json {
    json!({
        "format": "verne-schema/1",
        "rules": PREAMBLE,
        "tables": TABLES.iter().map(|t| json!({
            "name": t.name,
            "needs_full_stage": t.full,
            "description": t.doc,
            "columns": t.columns.iter().map(|c| json!({
                "name": c.name,
                "type": sql_type(&c.ty),
                "nullable": c.nullable,
                "needs_full_stage": c.full || t.full,
                "description": c.doc,
            })).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
        "list_column": {
            "name": ORD_COLUMN.name,
            "type": sql_type(&ORD_COLUMN.ty),
            "description": ORD_COLUMN.doc,
        },
        "functions": FUNCTIONS.iter().map(|f| json!({
            "name": f.name,
            "signature": f.signature,
            "kind": if f.table { "table" } else { "scalar" },
            "needs_full_stage": f.full,
            "description": f.doc,
        })).collect::<Vec<_>>(),
        "examples": EXAMPLES.iter().map(|e| json!({
            "question": e.question,
            "sql": e.sql,
            "needs_full_stage": e.full,
        })).collect::<Vec<_>>(),
        "attach": {
            "rules": ATTACH_RULES,
            "examples": ATTACH_EXAMPLES.iter().map(|e| json!({
                "question": e.question,
                "sql": e.sql,
                "needs_full_stage": e.full,
            })).collect::<Vec<_>>(),
        },
    })
}
