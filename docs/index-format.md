# Index format

An index is one folder per dump under the index root (`--index-dir`, else `VERNE_INDEX_DIR`,
else `index_dir` in the config file, else `indexes` in the OS cache directory). The folder is
named after the dump's fingerprint (32 hex digits; see `verne_store::Fingerprint`).

| File | Meaning |
| --- | --- |
| `meta.json` | Written last, atomically (temporary file, then rename). Lists every array with its element type and length, the stage (`graph` or `full`), the dump's path, length, modification time and fingerprint, and an `indexer` section (below). An index folder without it is incomplete and is removed by the next writer or `verne cache ls`. |
| `lock` | Held (advisory file lock) by the one process writing the folder. |
| `last-used` | Touched when the index is opened; `verne cache gc` evicts least recently used first. |
| `<name>.bin` | One array: raw little-endian elements, nothing else. Its length must be `len * size(type)`; opening checks every file's length and nothing else. |

`meta.json` carries the format version (`verne_store::INDEX_FORMAT_VERSION`, now 2); the
version is also hashed into the folder name, so a build never opens an index of another version:
it indexes the dump again into a new folder (the old one is removed by `verne cache gc`, or
reported as unreadable by `verne cache ls`).

Object ids are the order of objects in the dump (raw ids, `u32`); they never change. The full
stage only adds arrays, so a graph-stage index becomes a full one without touching its files.

## Graph stage

Built from the dump by `verne index`. Enough for the histogram, instances, fields and
references.

| Name | Type | Length | Meaning |
| --- | --- | --- | --- |
| `out.low` | u32 | objects + 1 | Outbound offsets, low 32 bits: the edges of object `i` are `out.targets[start(i)..start(i+1)]` where `start(i) = out.base[i >> 16] + out.low[i]`. |
| `out.base` | u64 | objects / 65536 + 1 | Outbound offsets, the base of each block of 65536 objects. |
| `out.targets` | u32 | outbound edges | Target object of each reference, object by object in field order. The first edge of an instance or array is its class object. |
| `shallow` | u32 | objects | Shallow size in bytes; `u32::MAX` means the size is in the overflow table. |
| `obj.checkpoints` | u64 | instances and arrays / 64, rounded up | File offset of the sub-record of every 64th instance or array (`verne_index::CHECKPOINT`), counted in id order from the first object after the class objects: entry `k` is the object with id `classes + 64 k`. Finding any object walks at most 64 object records from the entry before it. |
| `addr.keys` | u64 | chunks | Address index: the key (address >> chunk shift) of each chunk that holds an object. |
| `addr.dir` | u32 | keys span or 0 | Address index: direct table from key to chunk (empty when the keys are too sparse; then keys are binary searched). |
| `addr.bits` | u64 | chunks x words per chunk | Address index: one bit per possible object start in each chunk. |
| `addr.rank` | u64 | 2 x (words / 8 + 1) | Address index: pairs of (rank before the block, chunk) for every 8 words, so an address maps to its object id in constant time. |
| `addr.file-index` | u32 | objects or 0 | Address rank to object id, when objects are not in address order in the dump (empty when they are). |
| `addr.rank-of-file` | u32 | objects or 0 | Object id to address rank (the inverse of the above; empty when not needed). |
| `class.addr` | u64 | classes | Address of each class object, by class index. |
| `class.map-keys` | u64 | power of two | Open-addressing table from class address to class index: keys (0 = empty slot). |
| `class.map-values` | u32 | same | The class index of each key. |
| `hist` | u64 | 2 x classes | Per class: objects and shallow bytes over all objects, unreachable ones included. |
| `str.ids` | u64 | strings | String table: the ids of the dump's UTF-8 records, sorted. |
| `str.spans` | u64 | 2 x strings | String table: (start, length) of each string in `str.bytes`. |
| `str.bytes` | u8 | total string bytes | String table: the strings' bytes, as in the dump. |
| `tables` | u8 | blob | The small tables, one versioned blob (below). |

## Full stage

Added by `verne index --full`, from the graph stage's arrays (the dump is not read again).

| Name | Type | Length | Meaning |
| --- | --- | --- | --- |
| `idom` | u32 | objects | Immediate dominator of each object: an object id, `VIRTUAL_ROOT` (dominated only by the virtual root above the GC roots) or `NONE` (unreachable); both constants are in `verne_graph`. |
| `retained` | u64 | objects | Retained size in bytes (0 for unreachable objects). |
| `subtree` | u32 | objects | Number of objects in the object's dominator subtree, itself included (0 if unreachable). |
| `dom.pos` | u32 | objects | Position of the object in `dom.order` (`NONE` if unreachable). |
| `dom.order` | u32 | reachable objects | Reachable objects in dominator-tree preorder, children by retained size descending, then id: the subtree of `o` is `dom.order[dom.pos[o]..dom.pos[o] + subtree[o]]`. |
| `in.low` | u32 | objects + 1 | Inbound offsets, low 32 bits (as `out.low`). |
| `in.base` | u64 | objects / 65536 + 1 | Inbound offsets, block bases. |
| `in.sources` | u32 | inbound edges | Source object of each reference into each object, from reachable objects only (references from unreachable objects are left out). |
| `hist.reachable` | u64 | 2 x classes | Per class: objects and shallow bytes over reachable objects only (as Eclipse MAT). |
| `class.retained` | u64 | classes | Per class: retained bytes of its instances that no other instance of the class dominates (MAT's class retained size). |
| `full.tables` | u8 | blob | The full stage's small tables (below). |

## The table blobs

`tables` and `full.tables` hold what is small and structured: encoding it as raw arrays would
take dozens of files for a few megabytes. Each blob starts with the magic `VRNT`, a kind (`u32`:
1 graph, 2 full) and a version (`u32`, `TABLES_VERSION` in `verne_index::disk`); a blob of
another version is rebuilt, not read. Then fields follow in a fixed order, little-endian,
lengths as `u64` checked against the bytes left, strings as length and UTF-8 bytes. Decoding
runs once per process, on first use (about 6 MB, 25,425 classes and 200,000 fields on the
2.7 GB dump).

`tables` (graph stage): the dump header; object count; heap layout (segments and units); the
counts of pass 1 and pass 2; the class table (name, addresses, super class, loader, instance
size, field declarations, static values, shallow sizes, reference offsets); GC roots (kind,
object, thread, frame) and thread-local edges; the units and their first objects; unresolved
references per class; the shallow-size overflow table (object, size); `LOAD CLASS` records;
stack frames and stack traces; `START THREAD` records; the address index's scalars (chunk
shift, length, directory base, whether address 0 is a class); string duplicates.

`full.tables` (full stage): reachable objects and bytes, unreachable objects and bytes, and
the unreachable objects summed by class (class, objects, shallow bytes).

## `meta.json` indexer section

Shown by `verne info` and `verne index` without mapping any array: the tables version, the
`verne` version that built the index, the dump header, and per stage its counts (objects,
classes, edges, roots, strings, reachable and unreachable objects and bytes), where its scratch
arrays were (`storage`, see "Writing") and timings.

## Writing

Every output column is mapped from its file from the start (`PlacementPolicy::Auto`); kernels
write into the mapping, and nothing is held twice. Small arrays and the blobs are written in one
`write` each. Measured on the 2.7 GB dump (46 million objects, 8 threads, a machine under load
from other work, so times are noisy):

| Run | Built in RAM, written at the end | File-backed from the start |
| --- | --- | --- |
| Graph stage, write step | 0.66 to 0.71 s | under 0.11 s |
| Full stage on a graph stage, write step | 0.55 to 0.62 s | 0.00 to 0.11 s |
| Both stages from the dump, write step | 0.95 to 2.25 s | 0.14 to 0.29 s |

The kernels writing into file mappings were not measurably slower. `--placement ram|file`
(hidden) on `verne index` selects either for measurements.

The stages' scratch arrays, those freed before a stage ends, are in memory or, file-backed
(`--storage`, see the README), in files `<name>.scratch` of the index folder, so that the system
can write their pages out instead of the build needing their memory. These files are not listed
in `meta.json`; each is removed as its array is freed, and one left by a killed build is removed
by the next writer of the folder, as any unlisted file is. Each stage's summary in `meta.json`
records `storage`, `"memory"` or `"file"`, how that stage was built (`"memory"` when an index
written before the field has none). On Linux the space of every array file, output or scratch,
is reserved when it is created, so a full disk is reported as an error naming the file and the
bytes rather than as a fault while a kernel writes into the mapping.

If the dump's length or modification time at the end of a build differ from those when it was
opened, the folder is deleted and `verne index` exits with code 3.

## Sizes

On the 2.7 GB dump: the graph stage takes about 0.98 GB (outbound targets 536 MB, offsets and
shallow sizes 185 MB each, the address index 31 MB, strings 35 MB, tables 6 MB); the full stage
adds about 1.83 GB (retained sizes 370 MB, inbound sources 536 MB, and five `u32` arrays of
185 MB).
