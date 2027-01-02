//! Indexing errors.

use verne_store::StoreError;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum IndexError {
    #[error(transparent)]
    Store(#[from] StoreError),
    /// Malformed dump. The error's offset is absolute within the file.
    #[error("malformed dump: {0}")]
    Hprof(#[from] verne_hprof::Error),
    /// A sub-record other than an instance or array that does not fit in the read window.
    #[error("sub-record at offset {offset} does not fit in the {window}-byte read window")]
    SubRecordTooLarge { offset: u64, window: u64 },
    /// Two objects with the same address.
    #[error("{count} object addresses occur more than once")]
    DuplicateAddresses { count: u64 },
    /// An instance or array names a class id that is another kind of object (MAT refuses these
    /// dumps too).
    #[error("class id 0x{address:x} is an object, not a class")]
    ClassIdIsNotAClass { address: u64 },
    #[error("class hierarchy of class 0x{address:x} has a cycle")]
    ClassCycle { address: u64 },
    /// The address index would take more than `max(file length, 64 MiB)` (see the `address`
    /// module): the objects are scattered over too many 1 MiB address ranges for the file's
    /// size. No real dump comes close.
    #[error(
        "the dump's objects lie in {chunks} or more separate 1 MiB address ranges, whose address \
         index would take {bytes} bytes, more than the limit of {cap} bytes (the file's size, at \
         least 64 MiB); the dump is damaged or made to exhaust memory"
    )]
    AddressIndexTooLarge { chunks: u64, bytes: u64, cap: u64 },
    /// The reference-field layouts of all classes, each with its whole superclass chain, would
    /// take more than `max(file length, 64 MiB)` (see `ClassTable`): a very deep hierarchy under
    /// classes with many reference fields. No real dump comes close.
    #[error(
        "the class hierarchy's reference-field layouts would take {bytes} bytes ({offsets} \
         offsets: every class repeats its superclasses' fields), more than the limit of {cap} \
         bytes (the file's size, at least 64 MiB); the dump is damaged or made to exhaust memory"
    )]
    ClassLayoutTooLarge { offsets: u64, bytes: u64, cap: u64 },
    /// More objects (or classes) than 32-bit object ids can number.
    #[error("too many objects for 32-bit object ids")]
    TooManyObjects,
    /// More objects than [`crate::FrontOptions::max_objects`] allows.
    #[error("the dump has {objects} objects, more than the limit of {max}")]
    ObjectLimit { objects: u64, max: u64 },
    /// A later pass saw different objects than pass 1: the file changed while indexing.
    #[error("the dump changed while it was being indexed")]
    DumpChanged,
    /// A graph kernel rejected its input (an internal bug or a graph too large for the format).
    #[error("graph kernels: {0}")]
    Graph(#[from] verne_graph::GraphError),
    #[error("cannot start thread pool: {0}")]
    ThreadPool(String),
    /// An index folder could not be read or written.
    #[cfg(not(target_family = "wasm"))]
    #[error(transparent)]
    Stored(#[from] verne_store::index::IndexError),
    /// The dump's length or modification time at the end of indexing differ from those at the
    /// start; the index was discarded.
    #[error(
        "the dump changed while it was being indexed ({before} at the start, {after} at the          end); the index was discarded"
    )]
    DumpModified { before: String, after: String },
    /// A stored index whose arrays do not fit together (damaged, or written by a bug).
    #[error("damaged index: {0}")]
    BadIndex(&'static str),
    /// The caller's [`crate::Cancel`] was set. A new index folder was deleted; an existing
    /// index keeps the stages it had.
    #[error("indexing was cancelled")]
    Cancelled,
    /// A broken internal invariant.
    #[error("internal error: {0}")]
    Internal(&'static str),
}
