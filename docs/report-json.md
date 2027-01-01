# Leak report JSON (`verne-report/1`)

`verne report <dump> --format json` prints one JSON object, described here. The structure
is stable within a `format` version: fields are only added with a new version. The tables are
read by a test (`json_matches_the_documented_structure` in `crates/verne-engine`), which fails
when the output and this file disagree, so they are exact: every field listed is always present
(`null` where the type says so), and there are no others.

Conventions:

- Sizes are bytes, counts are objects, both integers. Shares (`*_percent`, `percent`) are
  numbers from 0 to 100.
- Object ids are verne's: class objects first (id = class index), then instances and arrays in
  file order. They are stable for a dump and can be passed to later commands.
- The **reachable heap** is what the GC roots keep alive. Unreachable objects are counted in
  `summary` and appear nowhere else.
- Retained size follows Eclipse MAT: the bytes that would be freed if the object were gone
  (the shallow sizes of the objects it dominates).
- Lists are sorted largest first unless stated.

Types: `integer`, `number`, `string`, `boolean`; `string ("a", "b")` is one of those strings;
a capitalised name is one of the object types below; `array of T`; `T or null`; `T or
absent` is a field that is either `T` or not there at all.

### `Report`

The top level.

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-report/1") | Version of this structure. |
| `verdict` | string | One paragraph in plain words: the most likely leak, how much it holds, where it accumulates and what keeps it alive; or that no single retainer reaches the threshold, with the largest few. |
| `options` | Options | The settings the report was made with. |
| `threshold_bytes` | integer | `threshold_percent` of the reachable heap, rounded up: the smallest retained size that is a suspect. |
| `summary` | Summary | Counts for the whole dump. |
| `suspects` | array of Suspect | What holds at least the threshold, largest first. Empty when nothing does. |
| `threads` | array of Thread | Every thread object, largest retained size first. |
| `top_classes` | array of ClassRetained | The classes whose instances retain most (instances inside another instance of the same class not counted again). |
| `top_objects` | array of Object | The objects dominated only by the virtual root that retain most. |
| `comparison` | Comparison or absent | Only with `--baseline <older.hprof>`: what grew since that dump. Without a baseline the key is absent and the report is unchanged. |

### `Options`

| Field | Type | Meaning |
|---|---|---|
| `threshold_percent` | number | A suspect retains at least this share of the reachable heap. |
| `accumulation_ratio` | number | The descent to an accumulation point continues while the largest child keeps at least this fraction of its parent's retained size. |
| `thread_details` | integer | Threads listed with their stack (the largest ones; thread suspects always are). |
| `top` | integer | Rows in `top_classes` and `top_objects`. |
| `holds_rows` | integer | Classes listed in `Accumulation.holds`. |
| `chain_rows` | integer | Most objects in `Accumulation.chain`. |
| `min_run` | integer | Same-class hops that make a linked run. |
| `path_search_limit` | integer | Objects the search for a path to a GC root may visit (by default what `verne path` allows). |
| `max_suspects` | integer | Most suspects reported. |

### `Summary`

| Field | Type | Meaning |
|---|---|---|
| `objects` | integer | Objects in the dump, reachable or not (plus MAT's synthetic system class loader). |
| `reachable_objects` | integer | Objects the GC roots keep alive. |
| `reachable_bytes` | integer | Their shallow bytes: the reachable heap. |
| `unreachable_objects` | integer | Objects no GC root reaches (garbage at dump time). |
| `unreachable_bytes` | integer | Their shallow bytes. |
| `classes` | integer | Classes, including array classes and MAT-style placeholders. |
| `top_level_objects` | integer | Objects dominated only by the virtual root. |
| `threads` | integer | Thread objects (`ROOT_THREAD_OBJECT` roots). |
| `gc_roots` | array of RootCount | Root records by kind, in kind order; kinds without records left out. |

### `RootCount`

| Field | Type | Meaning |
|---|---|---|
| `kind` | string ("unknown", "jni_global", "jni_local", "java_frame", "native_stack", "sticky_class", "thread_block", "monitor_used", "thread_object", "interned_string", "finalizing", "debugger", "reference_cleanup", "vm_internal", "jni_monitor", "unreachable") | The HPROF root kind. |
| `roots` | integer | Records the virtual root points at. |
| `thread_local` | integer | Records attributed to their thread instead: as in MAT, Java-frame, JNI-local, native-stack and thread-block roots of a known thread are references from the thread object. |

### `Object`

| Field | Type | Meaning |
|---|---|---|
| `id` | integer | The object id. |
| `class` | string | Its class (`java.lang.Class` for class objects). |
| `kind` | string ("instance", "array", "class", "class_loader", "thread") | `class`: a class object; `class_loader`: an instance of a `java.lang.ClassLoader` subclass; `thread`: a thread object. |
| `describes` | string or null | For class objects, the class it is. |
| `shallow_bytes` | integer | Its own size. |
| `retained_bytes` | integer | What it keeps alive alone, itself included. |
| `retained_objects` | integer | The objects in that retained set. |
| `retained_percent` | number | `retained_bytes` as a share of the reachable heap. |

### `Suspect`

| Field | Type | Meaning |
|---|---|---|
| `kind` | string ("object", "thread", "class_group") | `object`: one object dominated only by the virtual root; `thread`: the same, a thread object; `class_group`: the instances of one class together, none of which alone reaches the threshold. |
| `retained_bytes` | integer | What the suspect keeps alive. Suspects never overlap: a group counts no instance inside a single-object suspect or inside an instance of a larger group. |
| `retained_percent` | number | As a share of the reachable heap. |
| `object` | Object or null | The object (kinds `object` and `thread`). |
| `thread_name` | string or null | The thread's name (kind `thread`), if it could be read. |
| `group` | Group or null | The class (kind `class_group`). |
| `accumulation` | Accumulation | Where the memory accumulates. For a group, below its largest instance. |
| `kept_alive_by` | KeptAlive | What keeps it alive. For a group, its largest instance. |

### `Group`

| Field | Type | Meaning |
|---|---|---|
| `class` | string | The class. |
| `class_id` | integer | Its class index (two classes can share a name). |
| `instances` | integer | Instances counted: outside the single-object suspects, not dominated by another instance of the class, and not dominated by an instance of a larger group's class. |
| `largest` | Object | The instance that retains most. |

### `Accumulation`

From the suspect, the dominator tree is followed through the child that retains most, as long as
that child keeps at least `accumulation_ratio` of its parent's retained size. Where that stops
the memory fans out: the accumulation point. If the way down runs through at least `min_run`
objects of one class, each dominating the next, and the memory drains along them (the last
keeps less than `accumulation_ratio` of the first), the memory is spread along a linked list;
its first object is then the point and `linked_run` describes the list.

| Field | Type | Meaning |
|---|---|---|
| `point` | Object | The accumulation point (the suspect itself when it fans out at once). |
| `depth` | integer | Hops from the suspect down to the point. |
| `chain` | array of ChainLink | The way down, collapsed: the suspect, the largest objects (by shallow size) in between, and the point, in path order. |
| `linked_run` | LinkedRun or null | Set when the point heads a linked list. |
| `holds` | array of ClassShare | The point's retained set by class, most shallow bytes first. |
| `holds_rest` | Rest | The classes of the retained set not listed in `holds`. |

### `ChainLink`

| Field | Type | Meaning |
|---|---|---|
| `depth` | integer | Hops below the suspect. Gaps between consecutive links are hops left out. |
| `object` | Object | The object at that depth. |

### `LinkedRun`

| Field | Type | Meaning |
|---|---|---|
| `class` | string | The class of the list's nodes. |
| `objects` | integer | Nodes on the way down (each dominating the next). |

### `ClassShare`

| Field | Type | Meaning |
|---|---|---|
| `class` | string | The class. |
| `class_id` | integer | Its class index. |
| `objects` | integer | Its instances in the retained set. |
| `shallow_bytes` | integer | Their shallow bytes. |
| `percent` | number | As a share of the point's retained size. |

### `Rest`

| Field | Type | Meaning |
|---|---|---|
| `classes` | integer | Classes not listed. |
| `objects` | integer | Their objects. |
| `shallow_bytes` | integer | Their bytes. |

### `KeptAlive`

| Field | Type | Meaning |
|---|---|---|
| `status` | string ("found", "search_limit", "not_found") | Whether a path was found (`search_limit`: the search stopped after `path_search_limit` objects). |
| `root_kinds` | array of string | The root kinds of the path's first object. |
| `path` | array of Object | A shortest path through references: the GC root first, the suspect last. Just the suspect when it is a root itself; empty when not found. |
| `thread` | ThreadHold or null | When the path starts at a thread object: how the thread holds the next object. |
| `class_loader` | Object or null | When the suspect is a class object: its class loader. |

### `ThreadHold`

| Field | Type | Meaning |
|---|---|---|
| `thread` | integer | The thread object's id. |
| `name` | string or null | Its name, if it could be read. |
| `frame` | Frame or null | The stack frame whose local variable holds the next object; `null` when a field of the thread object holds it or the root record names no frame. |
| `root_kind` | string or null | The root record's kind (`java_frame`, `jni_local`, ...); `null` for a field. |

### `Frame`

| Field | Type | Meaning |
|---|---|---|
| `depth` | integer | Frame number in the thread's stack, 0 = innermost. |
| `class` | string | The method's class. |
| `method` | string | The method's name. |
| `source` | string or null | The source file. |
| `line` | integer | As in HPROF: above 0 a line number, 0 none, -1 unknown, -2 compiled method, -3 native method. |

### `Thread`

| Field | Type | Meaning |
|---|---|---|
| `object` | Object | The thread object. |
| `name` | string or null | Its name, if it could be read. |
| `is_suspect` | boolean | Whether it retains at least the threshold. |
| `detailed` | boolean | Whether `frames` and `other_locals` are filled in (the largest `thread_details` threads and every suspect). |
| `frames` | array of FrameLocals | Its stack, innermost first, with what each frame holds. |
| `other_locals` | array of Local | Objects held by root records that name no frame of the stack (JNI locals, native stack, ...). |

### `FrameLocals`

| Field | Type | Meaning |
|---|---|---|
| `frame` | Frame | The frame. |
| `objects` | array of Local | The objects its local variables hold, largest retained size first. The thread object itself is left out. |

### `Local`

| Field | Type | Meaning |
|---|---|---|
| `object` | Object | The object. |
| `root_kind` | string | The root record's kind. |
| `dominated_by_thread` | boolean | Whether the thread retains it (otherwise something else keeps it alive too). |

### `ClassRetained`

| Field | Type | Meaning |
|---|---|---|
| `class` | string | The class. |
| `class_id` | integer | Its class index. |
| `instances` | integer | Instances not dominated by another instance of the class. |
| `retained_bytes` | integer | What they retain together. |
| `retained_percent` | number | As a share of the reachable heap. |

## Comparison with a baseline

`verne report <dump> --baseline <older.hprof>` adds the field `comparison`, as Eclipse MAT's
"Leak Suspects by Snapshot Comparison" (`leakhunter2`). Objects cannot be matched between two
dumps, so the comparison is by class name: the class histograms' retained lower bounds, and the
dominator tree grouped by class, matched by the path of class names from the top (hidden
classes without the address in their name). A class or top-level node is listed when its
retained size grew by more than `threshold_percent` (the report's `--threshold`) of the
**baseline**'s reachable heap, as MAT measures the growth. Both dumps get the full stage.

### `Comparison`

| Field | Type | Meaning |
|---|---|---|
| `baseline` | string | The older dump's path, as given. |
| `options` | ComparisonOptions | The settings. |
| `baseline_reachable_bytes` | integer | The baseline's reachable heap. |
| `current_reachable_bytes` | integer | This dump's. |
| `reachable_delta` | integer | This dump's minus the baseline's. |
| `threshold_bytes` | integer | `threshold_percent` of the baseline's reachable heap, rounded up. |
| `classes` | array of DiffRow | Classes whose retained lower bound grew by more than the threshold, largest growth first (same-named classes of several loaders are one row). |
| `dominators` | array of GrownNode | Top-level class-grouped dominator-tree nodes that grew by more than the threshold, largest first. |

### `ComparisonOptions`

| Field | Type | Meaning |
|---|---|---|
| `threshold_percent` | number | Growth listed, as a share of the baseline's reachable heap. |
| `growth_ratio` | number | The descent to where a node's growth accumulates continues while the child node that grew most keeps at least this fraction of the growth (MAT's 0.7). |
| `max_depth` | integer | Levels the descent goes at most. |
| `max_rows` | integer | Most classes and most nodes listed. |

### `GrownNode`

| Field | Type | Meaning |
|---|---|---|
| `node` | DomDiffNode | The top-level node that grew. |
| `path` | array of string | Class names from the node down to where the growth accumulates. The descent takes the node's largest object in each dump as the same object while that object carries at least `growth_ratio` of the node's growth, and steps into the child node that grew most while it keeps that share. |
| `point_growth` | integer | The growth the object reached carries (its retained size minus that of the largest object at the same path in the baseline), or the node's growth when no single object carries it. |
| `fans_out_into` | string or null | The class of the child node that took the growth but over many objects, none carrying it alone: the growth spreads there. |
| `accumulation` | Accumulation or null | The accumulation point, in this dump, of the object reached (as for a suspect); `null` when the node is not in this dump. |

## Rows of two-dump comparisons

The rows of `verne diff` (`docs/cli-json.md`), which the comparison above uses too. Differences
are the newer dump's figure minus the baseline's.

### `DiffRow`

One group of two dumps' histograms (a class, a superclass, a class loader's class, a package).

| Field | Type | Meaning |
|---|---|---|
| `label` | string | The group's name (`""` for the default package). |
| `baseline` | DiffSide or null | The group in the baseline; `null` when it is not there (a new group). |
| `current` | DiffSide or null | The group in the newer dump; `null` when it is gone. |
| `objects_delta` | integer | Objects: newer minus baseline (a missing side counts 0). |
| `shallow_delta` | integer | Shallow bytes: newer minus baseline. |
| `retained_delta` | integer or null | Retained lower bound: newer minus baseline; `null` without retained sizes. |
| `shallow_growth_percent` | number or null | `shallow_delta` as a share of the baseline's shallow bytes; `null` when the baseline has none. |

### `DiffSide`

| Field | Type | Meaning |
|---|---|---|
| `definitions` | integer | Classes (or loaders) of this name added up: above 1 for a class several loaders define, whose definitions are one row, as in MAT's delta histogram. |
| `objects` | integer | Objects counted. |
| `shallow_bytes` | integer | Their shallow sizes. |
| `retained_bytes` | integer or null | The definitions' retained lower bounds added up (Eclipse MAT's minimum retained size); `null` without retained sizes. |

### `DomDiffNode`

A node of the class-grouped dominator tree compared between two dumps: the objects of one
class among the children of the parent node's objects (at the first level, the top-level
objects), matched by the path of class names.

| Field | Type | Meaning |
|---|---|---|
| `parent` | integer or null | Index of the parent node in the list; `null` at the first level. |
| `depth` | integer | 1 at the first level. |
| `label` | string | The class name. |
| `baseline` | DomSide or null | The node in the baseline; `null` when it is new. |
| `current` | DomSide or null | The node in the newer dump; `null` when it is gone. |
| `retained_delta` | integer | Retained bytes: newer minus baseline (a missing side counts 0). |
| `objects_delta` | integer | Objects: newer minus baseline. |

### `DomSide`

| Field | Type | Meaning |
|---|---|---|
| `objects` | integer | Objects of the node. |
| `shallow_bytes` | integer | Their shallow sizes. |
| `retained_bytes` | integer | Their retained sizes added up (siblings in the dominator tree retain disjoint sets). |
| `retained_percent` | number | Of that dump's reachable heap. |
| `largest` | integer | The id, in that dump, of the node's object that retains most. |
