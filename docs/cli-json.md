# Command JSON

Every `verne` command prints one JSON object with `--format json` (the default when stdout is
not a terminal), described here. `verne report` prints the leak report, whose structure has its
own document, `docs/report-json.md`; the types `Object`, `Thread`, `FrameLocals`, `Local` and
`Frame` used below are defined there.

The structures are stable within a `format` version: fields may be added to it, but none is
removed, renamed or changes its type.
The tables are read by a test (`json_matches_cli_json_md` in `crates/verne-cli/tests/commands.rs`),
which fails when a command's output and this file disagree, so they are exact: every field
listed is always present (`null` where the type says so), and there are no others.

Conventions:

- Sizes are bytes, counts are objects, both integers. Shares (`*_percent`) are numbers from 0
  to 100.
- Object ids are verne's: class objects first (id = class index), then instances and arrays in
  file order, then MAT's synthetic system class loader. They are stable for a dump; every
  command that takes an object accepts its id, or its address written `0x...`.
- Addresses are integers in `address` fields and `0x` strings in `value` fields (see `Field`).
- Retained sizes, dominators and incoming references need the full stage of the index. Fields
  that need it are `null` with the graph stage only; commands that cannot answer without it
  exit with code 5 (or build it, given `--full`).
- Errors go to stderr as text, with the exit codes of `verne --help`; stdout is then empty.
  `verne sql` is the exception: with `--format json` or `ndjson` its errors are JSON on stderr
  (`SqlError`).

Types: `integer`, `number`, `string`, `boolean`; `scalar` is a number, boolean or string;
`any` is any JSON value; `T or absent` is a field that is either `T` or not there at all;
`string ("a", "b")` is one of those strings; a capitalised name is one of the object types
below (or of `docs/report-json.md`); `array of T`; `map of T` is an object whose keys are
names and whose values are `T`; `T or null`.

The query commands (`inspect`, `refs`, `path`, `dominators`, `instances`, `threads`, and the
set and listing commands below) start with the same three fields, `format`, `dump` (the path as given) and `stage` (`"graph"` or `"full"`,
the stage of the index used).

## Rows, limits and formats

Every command that lists rows follows one rule:

- `--limit N` shows at most `N` rows; each command keeps its own default (25 for most paged
  lists, all rows where the option has no default). `--limit 0` shows all of them.
- A paged command (`--offset N`) says how many rows there are in all and, in `more`, whether
  rows follow the ones shown; so does every command that cuts a list at `--limit`. The
  table below names the fields.
- `--format table|json|ndjson|csv` (default: `table` on a terminal, `json` otherwise). `json`
  is the document described here. `ndjson` prints the document's rows alone, one JSON object
  per line, exactly as they are in the document. `csv` prints a header line, then one line per
  row with the rows' scalar fields; the fields of nested objects are named with dots
  (`object.id`, `baseline.objects`), arrays are left out, `null` is an empty cell, and cells
  holding a comma, a quote or a line break are quoted. A field that is `null` in some rows and
  an object in others is the object's fields.
- Commands that print one document rather than rows (`inspect`, `info`, `index`, `report`,
  `top`, `cache rm`, `cache gc`, `config`) reject `ndjson` and `csv` with exit code 2.
  `verne sql` has the same four formats and its own writers (`Sql` below).

| Command | Rows (`ndjson`, `csv`) | Count of all rows | More rows |
|---|---|---|---|
| `histogram`, `retained` | `classes` | `matching_groups` | `more` |
| `refs` | `references` | `total` (referrers, with `--in`) | `more` |
| `path` | `steps`; with `--all`, `nodes` | `paths` (with `--all`); for a set, `reached` | `truncated` (with `--all`); for a set, `more` |
| `dominators` | `rows`; with `--group-by`, `groups` | `children` (first level, objects) | `more` |
| `instances` | `instances` | `total` | `more` |
| `threads` | `threads`; for one thread, `thread.frames` | | |
| `immediate-dominators` | `classes` | `matching_classes` | `more` |
| `roots` | `kinds`; with `--kind`, `objects` | `total` (with `--kind`) | `more` (with `--kind`) |
| `loaders`, `duplicate-classes` | `loaders`, `classes` | `total` | `more` |
| `big-drops` | `drops` | | |
| `diff` | `rows`; with `--dominators`, `nodes` | `matching_groups`; with `--threads`, `total` | `more` |
| `duplicate-strings` | `rows` | `groups` | `more` |
| `find-strings` | `page` | `matches` | `more` |
| `char-array-waste` | `rows` | `arrays` | `more` |
| `system-properties` | `entries` | | |
| `collection` | `members` | `size` where the collection has one | `more` |
| `collections-by-size`, `arrays-by-size`, `constant-arrays` | `rows` | `total` | `more` |
| `collection-fill`, `map-collisions`, `array-fill` | `rows` | | |
| `cache ls` | `indexes` | | |

## Queries

### `Inspect`

`verne inspect <dump> <object>`: one object in full.

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-inspect/1") | Version of this structure. |
| `dump` | string | The dump's path. |
| `stage` | string ("graph", "full") | The index stage used. |
| `object` | Brief | The object. |
| `class_id` | integer | The object's class (the id of its class object). |
| `class_chain` | array of string | Its class, then each superclass up to `java.lang.Object`. |
| `retained_objects` | integer or null | Objects it retains, itself included (full stage). |
| `dominator` | Dominator or null | Its immediate dominator (full stage). |
| `gc_roots` | array of string | Kinds of its GC root records; empty when it is not a root. |
| `thread_name` | string or null | For a thread object, its name. |
| `fields` | array of Field | An instance's fields in the dump's order: its class's own first, then each superclass's. A field name can appear more than once (shadowed fields). Empty for arrays and classes. |
| `array` | Array or null | For an array, its length and first elements. |
| `class` | ClassDetails or null | For a class object, the class. |

### `Brief`

An object in a list: what identifies it.

| Field | Type | Meaning |
|---|---|---|
| `id` | integer | The object id. |
| `address` | integer | Its address in the dump (0 for the synthetic system class loader). |
| `class` | string | Its class (`java.lang.Class` for class objects). |
| `kind` | string ("instance", "array", "class", "class_loader", "thread") | As in the report's `Object`. |
| `describes` | string or null | For class objects, the class it is. |
| `shallow_bytes` | integer | Its own size. |
| `retained_bytes` | integer or null | What it keeps alive alone (full stage; 0 when unreachable). |
| `string` | JavaString or null | For a `java.lang.String`, its text. |

### `JavaString`

| Field | Type | Meaning |
|---|---|---|
| `text` | string | The characters read, at most the command's `--chars`. |
| `length` | integer | The string's length in UTF-16 units. |
| `complete` | boolean | Whether `text` is the whole string. |

### `Field`

An instance field or a static field, with its value.

| Field | Type | Meaning |
|---|---|---|
| `declared_in` | string | The class that declares it. |
| `name` | string | Its name (empty for the fields of classes the dump does not describe). |
| `type` | string ("object", "boolean", "char", "float", "double", "byte", "short", "int", "long") | Its type. |
| `value` | scalar or null | A primitive's value: a number, a boolean, a one-character string for a `char` (`\uXXXX` for a lone surrogate), the strings `NaN`, `inf`, `-inf` for floats that are not finite. A reference's address as a `0x` string; `null` for a null reference. |
| `ref` | Brief or null | The object a reference refers to; `null` for primitives, null references and addresses that are no object of the dump. |

### `Element`

| Field | Type | Meaning |
|---|---|---|
| `index` | integer | Position in the array. |
| `value` | scalar or null | As `Field.value`. |
| `ref` | Brief or null | As `Field.ref`. |

### `Array`

| Field | Type | Meaning |
|---|---|---|
| `element_type` | string ("object", "boolean", "char", "float", "double", "byte", "short", "int", "long") | The element type. |
| `length` | integer | The array's length. |
| `elements` | array of Element | The first elements, at most the command's `--elements`. |

### `ClassDetails`

| Field | Type | Meaning |
|---|---|---|
| `name` | string | The class. |
| `superclass` | Brief or null | Its superclass's class object. |
| `class_loader` | Brief or null | Its loader (MAT's synthetic system class loader for the bootstrap loader). |
| `declared_instance_size` | integer | The instance size the JVM wrote. |
| `instance_shallow_bytes` | integer | The shallow size of one instance, as Eclipse MAT computes it. |
| `instances` | integer | Its instances in the dump, reachable or not. |
| `is_array` | boolean | Whether it is an array class. |
| `placeholder` | boolean | A class the dump refers to but does not describe (named `unknown-class-N`). |
| `statics` | array of Field | Its static fields, in the dump's order (HotSpot adds `<resolved_references>`). |
| `instance_fields` | array of FieldDecl | The instance fields it declares (not its superclasses'). |

### `FieldDecl`

| Field | Type | Meaning |
|---|---|---|
| `name` | string | The field's name. |
| `type` | string ("object", "boolean", "char", "float", "double", "byte", "short", "int", "long") | Its type. |

### `Dominator`

| Field | Type | Meaning |
|---|---|---|
| `kind` | string ("root", "object", "unreachable") | `root`: dominated only by the virtual root (the object is at the top of the dominator tree); `unreachable`: no GC root keeps it alive. |
| `object` | Brief or null | The dominator (kind `object`). |

### `Refs`

`verne refs <dump> <object> [--out | --in]`: a page of references.

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-refs/1") | Version of this structure. |
| `dump` | string | The dump's path. |
| `stage` | string ("graph", "full") | The index stage used. |
| `object` | Brief | The object. |
| `direction` | string ("outgoing", "incoming") | Which references. |
| `total` | integer | Outgoing: the object's references in the index (the class first; null fields and addresses that are no object are not references). Incoming: its distinct referrers, reachable ones only. |
| `offset` | integer | References (or referrers) skipped. |
| `references` | array of Reference | Outgoing: in the index's order, at most `--limit`. Incoming: every reference of at most `--limit` referrers, ascending by referrer id; a referrer holding the object in two fields appears twice. |
| `more` | boolean | Whether rows follow the ones shown (`--limit`, `--offset`). |

### `Reference`

| Field | Type | Meaning |
|---|---|---|
| `via` | Via | What holds the reference, in the referring object. |
| `object` | Brief | Outgoing: the object referred to. Incoming: the referrer. |

### `Via`

| Field | Type | Meaning |
|---|---|---|
| `kind` | string ("class", "superclass", "class_loader", "static", "field", "element", "thread_root") | `class`: every object's first reference, to its class; `superclass`, `class_loader`: of a class object; `static`: a static field of a class object; `field`: an instance field; `element`: an object array's element; `thread_root`: a GC root record of a thread (a stack frame's local variable, a JNI local, ...), which MAT counts as a reference of the thread object. |
| `name` | string or null | The field's name (kinds `static` and `field`). |
| `declared_in` | string or null | The class that declares the field (kind `field`). |
| `index` | integer or null | The element's index (kind `element`). |
| `root_kind` | string or null | The root record's kind (kind `thread_root`). |
| `frame` | integer or null | The frame number of that record in the thread's stack, if it has one (kind `thread_root`). |

### `Path`

`verne path <dump> <object>`: a shortest path from a GC root.

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-path/1") | Version of this structure. |
| `dump` | string | The dump's path. |
| `stage` | string ("full") | The index stage used. |
| `status` | string ("found", "search_limit", "not_found") | `not_found`: no path (unreachable, or only through excluded references); `search_limit`: the search stopped before it found one. |
| `excludes_weak_references` | boolean | Whether the referents of weak, soft and phantom references and `Finalizer.unfinalized` were left out (the default, as Eclipse MAT; `--include-weak` follows them). |
| `root_kinds` | array of string | Kinds of the GC root records of the first object. |
| `steps` | array of PathStep | The GC root first, the object last. |
| `thread` | PathThread or null | When the path starts at a thread object: how it holds the next object. |

### `PathStep`

| Field | Type | Meaning |
|---|---|---|
| `object` | Brief | An object on the path. |
| `via` | Via or null | How it refers to the next object; `null` for the last. |

### `PathThread`

| Field | Type | Meaning |
|---|---|---|
| `thread` | integer | The thread object's id. |
| `name` | string or null | The thread's name. |
| `root_kind` | string or null | The root record that holds the next object (`java_frame`, `jni_local`, ...); `null` when a field of the thread holds it. |
| `frame` | Frame or null | The stack frame whose local variable holds it. |

### `Paths`

`verne path <dump> <object> --all`: the merged shortest paths from every GC root that reaches
the object (at most `--limit` roots).

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-paths/1") | Version of this structure. |
| `dump` | string | The dump's path. |
| `stage` | string ("full") | The index stage used. |
| `status` | string ("found", "search_limit", "not_found") | As in `Path`. |
| `excludes_weak_references` | boolean | As in `Path`. |
| `paths` | integer | GC roots reached: the paths in the tree. |
| `truncated` | boolean | Whether the search stopped at a limit, so more roots may reach the object. |
| `nodes` | array of PathNode | The tree, in preorder: the object first, then each node's referrers. A node's path to its root is its chain of parents read backwards. |

### `PathNode`

| Field | Type | Meaning |
|---|---|---|
| `parent` | integer or null | Position in `nodes` of the node it refers to (one step nearer the object); `null` for the object. |
| `depth` | integer | Steps from the object. |
| `object` | Brief | The node's object. |
| `via` | Via or null | How it refers to its parent; `null` for the object. |
| `root_kinds` | array of string | Kinds of its GC root records: non-empty exactly at the ends of paths. |
| `thread` | PathThread or null | For a thread at the end of a path, how it holds the next object. |

### `SetPaths`

`verne path <dump> --all` with a set (`--object`, `--class`, `--loader`, `--ids-from`): the
shortest path from a GC root to each member, merged into one tree from the roots (Eclipse MAT's
"Merge Shortest Paths to GC Roots"). Each member's path is as long as the one `verne path` finds
for it alone; where several roots are as near, the one with the lowest object id is taken.

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-set-paths/1") | Version of this structure. |
| `dump` | string | The dump's path. |
| `stage` | string ("full") | The index stage used. |
| `set` | SetSummary | The set. |
| `status` | string ("found", "search_limit", "not_found") | `found` when at least one member has a path. |
| `excludes_weak_references` | boolean | As in `Path`. |
| `members` | integer | Members of the set. |
| `reached` | integer | Members with a path from a GC root. |
| `roots` | integer | GC roots at the top of the tree (all of them, listed or not). |
| `truncated` | boolean | Whether the search stopped at its limit with members left. |
| `more` | boolean | Whether nodes were left out: a node has more children than `--limit`, or the tree more nodes than `--nodes`. |
| `nodes` | array of SetPathNode | The tree in preorder: each root, then the objects it refers to on the way to members, most members first. |

### `SetPathNode`

| Field | Type | Meaning |
|---|---|---|
| `parent` | integer or null | Position in `nodes` of the node that refers to it (one step nearer a root); `null` for a root. |
| `depth` | integer | Steps from the root. |
| `object` | Brief | The node's object. |
| `via` | Via or null | How its parent refers to it; `null` for a root. |
| `root_kinds` | array of string | Kinds of its GC root records: non-empty exactly for the roots. |
| `thread` | PathThread or null | For a root that is a thread: its id and name (`root_kind` and `frame` null). |
| `frame` | Frame or null | When its parent is a thread holding it in a frame's local variable: that frame. |
| `member` | boolean | Whether it is a member of the set. |
| `members` | integer | Members whose path runs through it, itself included. |
| `members_shallow_bytes` | integer | Their shallow sizes added up. |
| `members_retained_bytes` | integer | Their retained sizes added up (a member another one retains counts in both). |

### `Dominators`

`verne dominators <dump> [<object>]`: the dominator tree.

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-dominators/1") | Version of this structure. |
| `dump` | string | The dump's path. |
| `stage` | string ("full") | The index stage used. |
| `root` | Object or null | The object whose subtree is listed; `null` for the top of the tree. |
| `grouping` | string ("none", "class", "class_loader", "package") | `--group-by`. |
| `children` | integer | Objects immediately below the starting point; with `--filter` or `--min-retained`, those kept (with a grouping, the objects of the first level's groups kept). |
| `rows` | array of DomRow | Without grouping: objects in preorder, at most `--limit` per parent, `--depth` levels, largest retained size first. Empty with a grouping. |
| `groups` | array of DomGroup | With a grouping: groups in preorder; a group's children are the groups of its objects' children. Empty without one. |
| `more` | boolean | Whether some parent listed has more children (or groups) than `--limit`. |
| `filter` | string or null | `--filter`: only rows whose class name (a group's name) matches it, anywhere in the name. A row left out is left out with the rows below it, and `--limit` counts the rows kept. |
| `min_retained` | integer | `--min-retained`: only rows retaining at least this many bytes (0: all). |

### `DomRow`

| Field | Type | Meaning |
|---|---|---|
| `parent` | integer or null | Position in `rows` of the object that dominates it; `null` at the first level. |
| `depth` | integer | 1 for the first level. |
| `object` | Object | The object. It has children when `retained_objects` is above 1. |

### `DomGroup`

| Field | Type | Meaning |
|---|---|---|
| `parent` | integer or null | Position in `groups` of the parent group; `null` at the first level. |
| `depth` | integer | 1 for the first level. |
| `label` | string | The class; the package (`""` for none); or the class of the loader object `key_id`. |
| `key_id` | integer or null | The class id, or the loader's object id; `null` for packages. |
| `objects` | integer | Objects in the group. |
| `shallow_bytes` | integer | Their shallow sizes added up. |
| `retained_bytes` | integer | Their retained sizes added up (siblings in the tree retain disjoint sets). |
| `retained_percent` | number | As a share of the reachable heap. |

### `Instances`

`verne instances <dump> <class>`: a page of a class's objects.

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-instances/1") | Version of this structure. |
| `dump` | string | The dump's path. |
| `stage` | string ("graph", "full") | The index stage used. |
| `objects_counted` | string ("reachable", "all") | With the full stage only reachable objects count (as the histogram and Eclipse MAT); with the graph stage all of them. |
| `order` | string ("retained", "id") | Largest retained size first (full stage), or file order. |
| `classes` | array of ClassCount | The classes of that name (several loaders may define one), with their subclasses given `--subclasses`, and whose name `--filter` matches; those with no objects counted are left out. Their figures are the whole classes'. |
| `total` | integer | Their objects (with `--min-retained`, those retaining that much). |
| `total_shallow_bytes` | integer | Those objects' shallow sizes added up. |
| `offset` | integer | Objects skipped. |
| `instances` | array of Brief | At most `--limit` objects. |
| `filter` | string or null | `--filter`: only the classes whose name matches it, anywhere in the name. |
| `min_retained` | integer | `--min-retained`: only objects retaining at least this many bytes (needs the full stage; 0: all). |
| `more` | boolean | Whether rows follow the ones shown (`--limit`, `--offset`). |

### `ClassCount`

| Field | Type | Meaning |
|---|---|---|
| `class_id` | integer | The class. |
| `class` | string | Its name. |
| `objects` | integer | Its objects counted, as `verne histogram` counts them. |
| `shallow_bytes` | integer | Their shallow sizes. |
| `retained_bytes` | integer or null | The class's retained size as the index stores it, as `verne histogram --sort retained` shows it (full stage): a lower bound, the sum over instances that no other instance of the class dominates (Eclipse MAT's minimum retained size). |

### `Threads`

`verne threads <dump>`: every thread.

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-threads/1") | Version of this structure. |
| `dump` | string | The dump's path. |
| `stage` | string ("full") | The index stage used. |
| `threads` | array of ThreadRow | Every thread object, largest retained size first, without frames (`detailed` false). |

### `OneThread`

`verne threads <dump> <thread>`: one thread with its stack.

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-thread/1") | Version of this structure. |
| `dump` | string | The dump's path. |
| `stage` | string ("full") | The index stage used. |
| `thread` | ThreadRow | The thread, `detailed`: its frames and what each holds. |

### `ThreadRow`

The report's `Thread` (docs/report-json.md), and what the thread object says of the thread.
Each of these is `null` when the dump's `java.lang.Thread` has no such field; `daemon`,
`priority` and `threadStatus` are read from the thread's `holder` (`Thread$FieldHolder`, JDK 19
and later) or the thread itself (before).

| Field | Type | Meaning |
|---|---|---|
| `object` | Object | As in `Thread`. |
| `name` | string or null | As in `Thread`. |
| `is_suspect` | boolean | As in `Thread`. |
| `detailed` | boolean | As in `Thread`. |
| `frames` | array of FrameLocals | As in `Thread`. |
| `other_locals` | array of Local | As in `Thread`. |
| `tid` | integer or null | `Thread.tid`, the id `Thread.getId()` returns. |
| `daemon` | boolean or null | Whether it is a daemon thread. |
| `priority` | integer or null | Its priority. |
| `state` | string ("NEW", "RUNNABLE", "BLOCKED", "WAITING", "TIMED_WAITING", "TERMINATED") or null | Its state when the dump was written, from `threadStatus` as the JDK reads it. |
| `context_class_loader` | ClassedRef or null | Its context class loader; `null` also when none is set. |

### `ClassedRef`

| Field | Type | Meaning |
|---|---|---|
| `id` | integer | The object's id. |
| `class` | string | Its class. |

## Two dumps

`verne diff <baseline> <dump>` compares two dumps of one program, the older one first. Objects
cannot be matched between dumps (the collector moves them), so rows are matched by name: class
names (the classes of one name defined by several loaders are one row, as in Eclipse MAT's
delta histogram; hidden classes without the address in their name), packages, loaders by their
class name, the path of class names in the class-grouped dominator tree, thread names. Every
difference is the newer dump's figure minus the baseline's. The documents start with `format`,
`baseline` and `dump` (the paths as given), `baseline_stage` and `stage`. The row types
`DiffRow`, `DiffSide`, `DomDiffNode` and `DomSide` are defined in `docs/report-json.md`, which
uses them too.

### `Diff`

`verne diff <baseline> <dump>`: the histograms' difference (Eclipse MAT's "Compare Snapshots").
With the full stage of both dumps, the reachable objects and the retained lower bounds; with
the graph stage of either, every object of both and no retained sizes. Unchanged groups are left
out unless `--all`.

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-diff/1") | Version of this structure. |
| `baseline` | string | The older dump's path. |
| `dump` | string | The newer dump's path. |
| `baseline_stage` | string ("graph", "full") | The baseline's index stage used. |
| `stage` | string ("graph", "full") | The newer dump's index stage used. |
| `objects_counted` | string ("all", "reachable") | `reachable` when both dumps have the full stage, else `all`. |
| `grouping` | string ("class", "superclass", "class_loader", "package") | `--group-by`. |
| `sort` | string ("shallow", "objects", "retained", "percent") | `--sort`: the difference in shallow bytes (default, MAT's), objects, retained bytes, or the growth in percent of the baseline's shallow bytes (new groups first). |
| `filter` | string or null | `--filter`. |
| `retained` | boolean | Whether the rows have retained sizes. |
| `baseline_totals` | DiffTotals | The baseline, before the filters. |
| `totals` | DiffTotals | The newer dump, before the filters. |
| `groups` | integer | Groups in either dump. |
| `matching_groups` | integer | Groups that pass the filters (`--filter`, `--min-objects`, `--min-shallow`, `--min-retained`, and without `--all` a change). |
| `rows` | array of DiffRow | The groups, largest growth first, at most `--limit`. |
| `more` | boolean | Whether rows follow the ones shown (`--limit`, `--offset`). |

### `DiffTotals`

| Field | Type | Meaning |
|---|---|---|
| `groups` | integer | Groups with objects (same-named classes counted once). |
| `objects` | integer | Objects counted. |
| `shallow_bytes` | integer | Their shallow sizes. |

### `DiffDominators`

`verne diff <baseline> <dump> --dominators [--depth N] [--limit N]`: the top of both dominator
trees grouped by class (as `verne dominators --group-by class`), matched by the path of class
names; per parent the `--limit` nodes that grew most, in preorder. Needs the full stage of both.

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-diff-dominators/1") | Version of this structure. |
| `baseline` | string | The older dump's path. |
| `dump` | string | The newer dump's path. |
| `baseline_stage` | string ("full") | The baseline's index stage used. |
| `stage` | string ("full") | The newer dump's index stage used. |
| `baseline_top_level` | integer | Top-level objects of the baseline. |
| `current_top_level` | integer | Of the newer dump. |
| `baseline_reachable_bytes` | integer | The baseline's reachable heap. |
| `current_reachable_bytes` | integer | The newer dump's. |
| `nodes` | array of DomDiffNode | In preorder; siblings largest growth in retained size first. |
| `more` | boolean | Whether some parent listed has more nodes than `--limit`. |

### `DiffThreads`

`verne diff <baseline> <dump> --threads`: the threads matched by name. Threads of one name are
one row (their count and retained sizes added up). Needs the full stage of both.

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-diff-threads/1") | Version of this structure. |
| `baseline` | string | The older dump's path. |
| `dump` | string | The newer dump's path. |
| `baseline_stage` | string ("full") | The baseline's index stage used. |
| `stage` | string ("full") | The newer dump's index stage used. |
| `baseline_threads` | integer | Thread objects in the baseline. |
| `current_threads` | integer | In the newer dump. |
| `matched` | integer | Names in both. |
| `new` | integer | Names only in the newer dump. |
| `gone` | integer | Names only in the baseline. |
| `rows` | array of ThreadDiffRow | Largest growth first, at most `--limit`. |
| `total` | integer | Rows before `--limit`. |
| `more` | boolean | Whether rows follow the ones shown (`--limit`, `--offset`). |

### `ThreadDiffRow`

| Field | Type | Meaning |
|---|---|---|
| `name` | string or null | The thread name; `null` for threads whose name could not be read (one row). |
| `presence` | string ("both", "new", "gone") | In both dumps, only the newer one, or only the baseline. |
| `baseline` | ThreadSide or null | In the baseline. |
| `current` | ThreadSide or null | In the newer dump. |
| `retained_delta` | integer | Retained bytes: newer minus baseline (a missing side counts 0). |

### `ThreadSide`

| Field | Type | Meaning |
|---|---|---|
| `threads` | integer | Thread objects of this name. |
| `retained_bytes` | integer | Their retained sizes added up. |
| `largest` | integer | The id, in that dump, of the one that retains most. |

## SQL

### `Sql`

`verne sql <dump> "<query>"` with `--format json`: the result of one query. The rows are
written as they are produced, so the document is complete only when the command succeeds.
With `--format ndjson` each row is one line (the objects of `rows`, nothing else). The
tables, columns and functions are in `docs/sql-schema.md` (`verne schema`).

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-sql/1") | Version of this structure. |
| `dump` | string | The dump's path. |
| `stage` | string ("graph", "full") | The index stage used. |
| `attached` | array of SqlAttached or absent | Only with `--attach`: the other dumps, in order. |
| `columns` | array of SqlColumn | The result's columns, in order. |
| `rows` | array of map of any | One object per row: column name to value, in column order. Integers are numbers, NULL is `null`, lists are arrays; other types (timestamps, decimals) are their text. |
| `row_count` | integer | Rows in `rows`. |
| `truncated` | boolean | Whether the result had more rows than `limit` (they were not printed). |
| `limit` | integer or null | The `--limit` applied; `null` with `--limit 0`. |

### `SqlAttached`

| Field | Type | Meaning |
|---|---|---|
| `name` | string | The schema its tables are in, and the prefix of its functions. |
| `dump` | string | Its path. |
| `stage` | string ("graph", "full") | Its index stage (the main dump's). |

### `SqlColumn`

| Field | Type | Meaning |
|---|---|---|
| `name` | string | The column's name. |
| `type` | string | Its SQL type, as `docs/sql-schema.md` writes it (`INT UNSIGNED`, `BIGINT UNSIGNED`, `VARCHAR`, ...). |

### `SqlError`

What `verne sql --format json` (or `ndjson`) prints on stderr when it fails.

| Field | Type | Meaning |
|---|---|---|
| `error` | SqlErrorBody | The error. |

### `SqlErrorBody`

| Field | Type | Meaning |
|---|---|---|
| `kind` | string ("sql", "needs_full", "timeout", "index", "io", "failure") | `sql`: the query is wrong (exit code 2; the message lists the valid names when a name is unknown). `needs_full`: it needs the full stage (exit code 5; run with `--full`). `timeout`: `--timeout` passed (exit code 1). The others are failures to read the dump or the index. |
| `message` | string | What went wrong, for a person or an agent. |
| `exit_code` | integer | The command's exit code. |

### `Schema`

`verne schema`: the tables, columns, functions and example queries of `verne sql`, the same
content as `docs/sql-schema.md` (which `--format table` prints).

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-schema/1") | Version of this structure. |
| `rules` | string | How ids, stages and reachability work in the tables (the document's preamble). |
| `tables` | array of SchemaTable | Every table. |
| `list_column` | SchemaListColumn | The column the table functions add to keep their rows' order. |
| `functions` | array of SchemaFunction | Every table and scalar function. |
| `examples` | array of SchemaExample | Example queries. |
| `attach` | SchemaAttach | How `verne sql --attach` queries two dumps. |

### `SchemaTable`

| Field | Type | Meaning |
|---|---|---|
| `name` | string | The table's name. |
| `needs_full_stage` | boolean | Whether the table needs the full stage. |
| `description` | string | What its rows are. |
| `columns` | array of SchemaColumn | Its columns, in order. |

### `SchemaColumn`

| Field | Type | Meaning |
|---|---|---|
| `name` | string | The column's name. |
| `type` | string | Its SQL type. |
| `nullable` | boolean | Whether it can be NULL. |
| `needs_full_stage` | boolean | Whether it needs the full stage (with the graph stage only, the column is absent). |
| `description` | string | What it holds. |

### `SchemaListColumn`

| Field | Type | Meaning |
|---|---|---|
| `name` | string | The column's name (`ord`). |
| `type` | string | Its SQL type. |
| `description` | string | What it holds. |

### `SchemaFunction`

| Field | Type | Meaning |
|---|---|---|
| `name` | string | The function's name. |
| `signature` | string | How it is called, with its result. |
| `kind` | string ("table", "scalar") | A table function (in `FROM`) or a scalar one. |
| `needs_full_stage` | boolean | Whether it needs the full stage. |
| `description` | string | What it does. |

### `SchemaExample`

| Field | Type | Meaning |
|---|---|---|
| `question` | string | The question the query answers. |
| `sql` | string | The query. |
| `needs_full_stage` | boolean | Whether it needs the full stage. |

### `SchemaAttach`

| Field | Type | Meaning |
|---|---|---|
| `rules` | string | How the attached dump's tables and functions are named, and how to match rows across dumps. |
| `examples` | array of SchemaExample | Example queries over two dumps, the older one attached as `base`. |

## Collections

The collection commands read the JDK's collections as Eclipse MAT 1.17 does (its "collection
extractors"; see the Collections section of `docs/mat-parity.md` for the classes known). An
object takes the layout of the first known class it is or extends; a known class whose fields
do not match any layout of the JDK that wrote the dump is counted in `unknown_layout`, not
read. Over the heap, every object array is read as a collection too (its non-null slots
against its length), as MAT does when given every object. With the graph stage only, every
collection in the dump is read, unreachable ones included (`reachable_only` is false); with
the full stage, those reachable from the GC roots.

Every one of these commands starts with the fields `format`, `dump`, `stage`, then:

| Field | Type | Meaning |
|---|---|---|
| `set` | SetSummary or null | The set, when selectors were given (its members with a layout, and its object arrays). |
| `reachable_only` | boolean | Whether only reachable objects were read (the full stage). |
| `collections` | integer | Collections and object arrays read. |
| `unknown_layout` | integer | Objects of a known collection class in a layout this dump's JDK does not match. |
| `skipped` | integer | Objects of a known class with nothing to read (MAT's catch-alls for unknown subclasses of `AbstractList`, `AbstractMap`, `AbstractSet` and `AbstractCollection`, and views of such). |

### `Collection`

`verne collection <dump> <object> [--offset N] [--limit N]`: one collection's contents, a
page at a time (MAT's "Hash Entries", "Extract List Values" and "Hash Set Values"): a map's
entries, a list's or a set's elements, in the order the collection stores them (a hash
map's table slots and chains, a tree's key order, a deque from its head). A set over a map
lists the map's keys, a view of a map's values the values. An object array reads as a list
of its non-null slots. Exits with code 1 when the object is no collection verne can read.

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-collection/1") | Version of this structure. |
| `dump` | string | The dump's path. |
| `stage` | string ("graph", "full") | The index stage used. |
| `collection` | Brief | The collection. |
| `layout` | string | The known class it is read as (itself or an ancestor; `java.lang.Object[]` for arrays). |
| `kind` | string ("list", "set", "map") | What it holds. |
| `size` | integer or null | Its size, as `collections-by-size` counts it. |
| `capacity` | integer or null | Its capacity, as `collection-fill` counts it. |
| `fill_ratio` | number or null | Size against capacity, as `collection-fill` buckets it. |
| `collision_ratio` | number or null | Maps: as `map-collisions` buckets it. |
| `offset` | integer | Members skipped before this page (`--offset`). |
| `members` | array of CollectionMember | At most `--limit` members (default 25). |
| `more` | boolean | Whether members follow this page. |

### `CollectionMember`

| Field | Type | Meaning |
|---|---|---|
| `key` | CollectionItem or null | A map entry's key; `null` for lists and sets. |
| `value` | CollectionItem | A map entry's value, or the element. |

### `CollectionItem`

| Field | Type | Meaning |
|---|---|---|
| `address` | integer | The member's address; 0 for null. |
| `object` | Brief or null | The object there; `null` for null and for addresses that are no object of the dump. |
| `label` | string or null | What the object holds, in a few words (see "Labels"); null when its class has no rule or the fields it needs are null. |

### Labels

A label says what an object holds, for the classes whose fields make that plain (MAT's
"class specific name"). A rule applies to the class it names and its subclasses:

- `String`, `StringBuilder`, `StringBuffer`, `char[]`: the first 1,024 characters, those
  outside ASCII 32 to 126 written `\uXXXX`, then `...` if cut. None for a `char[]` of zeros.
- `byte[]`: the first 1,024 bytes, those outside ASCII 32 to 126 written `.`, then `...` if
  cut. None when all are zero.
- `Byte`, `Short`, `Integer`, `Long`, `Float`, `Double`, `Character`, `Boolean`,
  `AtomicInteger`, `AtomicLong`: the value as Java prints it (`7`, `1.0E10`, `true`).
- `AtomicBoolean`: `true` or `false`.
- `Enum`, `Thread`, `ThreadGroup`: the label of their `name`.
- `java.io.File`: the label of its `path` (MAT has no rule for it).
- `java.net.URL`: `protocol:`, then `//authority`, the path, `?query` and `#ref`, those
  present.
- `StackTraceElement`: `class.method()`, then ` (file:line)`, ` (file)` or ` line`, as the
  file and a positive line number are present.
- A class object: the name of the class.

### `CollectionsBySize`

`verne collections-by-size <dump> [<selectors>]`: collections grouped by their number of
elements or entries (MAT's "Collections Grouped By Size"). Sizes are MAT's: the size field,
else the non-null slots of the backing array (`Arrays.asList`, `List.of`, `Set.of`), else the
elements counted (linked queues without a counter).

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-collections-by-size/1") | Version of this structure. |
| `dump` | string | The dump's path. |
| `stage` | string ("graph", "full") | The index stage used. |
| `set` | SetSummary or null | See above. |
| `reachable_only` | boolean | See above. |
| `collections` | integer | See above. |
| `unknown_layout` | integer | See above. |
| `skipped` | integer | See above. |
| `empty_objects` | integer | Collections of size 0. |
| `empty_shallow_bytes` | integer | Their shallow sizes. |
| `rows` | array of SizeRow | One per size, most shallow bytes first, then smaller sizes first; at most `--limit`. |
| `total` | integer | Rows before `--limit`. |
| `more` | boolean | Whether rows follow the ones shown (`--limit`, `--offset`). |

### `SizeRow`

| Field | Type | Meaning |
|---|---|---|
| `size` | integer | Elements or entries. |
| `objects` | integer | Collections of that size. |
| `shallow_bytes` | integer | Their shallow sizes (the collection objects only). |

### `CollectionFill`

`verne collection-fill <dump> [--segments N] [<selectors>]`: how full collections are (MAT's
"Collection Fill Ratio"): size against capacity, the length of the backing array (of a hash
map's table; half the table of an identity map). Linked lists, trees and `TreeSet` have no
capacity and are not bucketed; a hash map without a table counts as full, as in MAT. The
buckets are MAT's: `--segments` per unit (default 5) up to 5.

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-collection-fill/1") | Version of this structure. |
| `dump` | string | The dump's path. |
| `stage` | string ("graph", "full") | The index stage used. |
| `set` | SetSummary or null | See above. |
| `reachable_only` | boolean | See above. |
| `collections` | integer | See above. |
| `unknown_layout` | integer | See above. |
| `skipped` | integer | See above. |
| `bucketed` | integer | Collections with a fill ratio. |
| `segments` | integer | Buckets per unit. |
| `upper_bound` | number | The last bucket's bound (5 here, 1 for collisions); above it, the bucket `1.7976931348623157e308`. |
| `rows` | array of RatioRow | Buckets with collections, ascending. |

### `MapCollisions`

`verne map-collisions <dump> [--segments N] [<selectors>]`: how many entries of maps share a
table slot (MAT's "Map Collision Ratio"): (entries − occupied slots) / entries, 0 for an empty
map; for identity maps and `Map.of`, whose entries move to the next free slot, MAT's estimate
from runs of occupied slots. Only what MAT reads as maps (sets over maps included). Buckets
of `1 / --segments` (default 5) from 0 to 1.

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-map-collisions/1") | Version of this structure. |
| `dump` | string | The dump's path. |
| `stage` | string ("graph", "full") | The index stage used. |
| `set` | SetSummary or null | See above. |
| `reachable_only` | boolean | See above. |
| `collections` | integer | See above. |
| `unknown_layout` | integer | See above. |
| `skipped` | integer | See above. |
| `bucketed` | integer | Maps bucketed. |
| `segments` | integer | Buckets per unit. |
| `upper_bound` | number | 1. |
| `rows` | array of RatioRow | Buckets with maps, ascending. |

### `RatioRow`

A bucket holds the ratios at most its bound and above the bound before it; 0 is a bucket of
its own. Bounds are MAT's doubles (`0.3999999999999999`, computed as `upper − k / segments`);
the table prints them with at most five decimals, as MAT does.

| Field | Type | Meaning |
|---|---|---|
| `upper` | number | The bucket's bound. |
| `objects` | integer | Collections in the bucket. |
| `shallow_bytes` | integer | Their shallow sizes. |
| `wasted_bytes` | integer or null | Fill ratios: the empty part of the capacity in reference-sized slots, MAT's "Wasted Heap" (`capacity × reference size × (1 − fill)`, cut to an integer per collection); `null` for collisions. |

### `ArraysBySize`

`verne arrays-by-size <dump> [<selectors>]`: arrays, object and primitive, grouped by length
and the shallow size of one (MAT's "Arrays Grouped By Size"; arrays of one length differ in
size by element type).

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-arrays-by-size/1") | Version of this structure. |
| `dump` | string | The dump's path. |
| `stage` | string ("graph", "full") | The index stage used. |
| `set` | SetSummary or null | The set, when selectors were given (its arrays). |
| `reachable_only` | boolean | Whether only reachable arrays were read (the full stage). |
| `arrays` | integer | Arrays read. |
| `without_data` | integer | Always 0 here (see `ConstantArrays`). |
| `rows` | array of ArraySizeRow | Most shallow bytes first, then shorter first; at most `--limit`. |
| `total` | integer | Rows before `--limit`. |
| `more` | boolean | Whether rows follow the ones shown (`--limit`, `--offset`). |

### `ArraySizeRow`

| Field | Type | Meaning |
|---|---|---|
| `length` | integer | Elements. |
| `instance_bytes` | integer | The shallow size of one such array. |
| `objects` | integer | Arrays in the group. |
| `shallow_bytes` | integer | Their shallow sizes. |

### `ArrayFill`

`verne array-fill <dump> [--segments N] [<selectors>]`: how full object arrays are (MAT's
"Array Fill Ratio"): non-null slots against length, 1 for an empty array, in buckets of
`1 / --segments` (default 5) from 0 to 1. Only object arrays are read, over the heap and
over a set (MAT's query reads any collection it is given, as `collection-fill` does with a
bound of 1; given the arrays, the two agree).

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-array-fill/1") | Version of this structure. |
| `dump` | string | The dump's path. |
| `stage` | string ("graph", "full") | The index stage used. |
| `set` | SetSummary or null | The set, when selectors were given (its object arrays). |
| `reachable_only` | boolean | Whether only reachable arrays were read (the full stage). |
| `collections` | integer | Object arrays read. |
| `unknown_layout` | integer | Always 0 here. |
| `skipped` | integer | Always 0 here. |
| `bucketed` | integer | Object arrays bucketed (all of them). |
| `segments` | integer | Buckets per unit. |
| `upper_bound` | number | 1. |
| `rows` | array of RatioRow | Buckets with arrays, ascending. |

### `ConstantArrays`

`verne constant-arrays <dump> [<selectors>]`: primitive arrays of more than one element whose
elements all hold one value (MAT's "Primitive Arrays With a Constant Value"), grouped by
element type, length and value. Floating-point values compare by their bits. MAT 1.17's query
compares the elements with an object id instead of the first element and so finds none in
practice; this one does what its description says.

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-constant-arrays/1") | Version of this structure. |
| `dump` | string | The dump's path. |
| `stage` | string ("graph", "full") | The index stage used. |
| `set` | SetSummary or null | The set, when selectors were given (its primitive arrays). |
| `reachable_only` | boolean | Whether only reachable arrays were read (the full stage). |
| `arrays` | integer | Primitive arrays read. |
| `without_data` | integer | Arrays of more than one element the dump wrote without their elements (not judged). |
| `candidates` | integer | Primitive arrays of more than one element. |
| `rows` | array of ConstantRow | Most shallow bytes first; at most `--limit`. |
| `total` | integer | Rows before `--limit`. |
| `more` | boolean | Whether rows follow the ones shown (`--limit`, `--offset`). |

### `ConstantRow`

| Field | Type | Meaning |
|---|---|---|
| `element` | string | The element type (`int`, `byte`, `char`, ...). |
| `length` | integer | Elements. |
| `value` | scalar | The one value: a number, a boolean, a one-character string for `char`, a string for floats that are not finite. |
| `objects` | integer | Arrays in the group. |
| `shallow_bytes` | integer | Their shallow sizes. |

## Strings

The string commands read the text of every `java.lang.String` of the heap or of a set (its
strings) in two passes over records: the strings, then the arrays holding their characters.
They know the three layouts of `String`: `byte[] value` with `coder` (JDK 9 and later),
`char[] value` (JDK 7u6 to 8), and `char[] value` with `offset` and `count` (older JDKs). With
the graph stage only, every string in the dump is read, unreachable ones included; with the
full stage, the reachable ones.

### `DuplicateStrings`

`verne duplicate-strings <dump> [--min-count N] [--limit N] [--chars N] [<selectors>]`: texts
held by several strings, the most wasteful first (MAT's "Group By Value" on strings, whose
rows are the groups of at least one string). Texts are grouped by a 64-bit hash of their
characters and length: two different texts merge only if their hashes collide (about once
in 10^6 dumps of six million strings).

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-duplicate-strings/1") | Version of this structure. |
| `dump` | string | The dump's path. |
| `stage` | string ("graph", "full") | The index stage used. |
| `set` | SetSummary or null | The set, when selectors were given. |
| `reachable_only` | boolean | Whether only reachable strings were read (the full stage). |
| `layout` | string ("compact", "chars", "char_slices") | How the dump's strings hold their text (see above). |
| `strings` | integer | Strings read. |
| `unreadable` | integer | Strings whose characters could not be read (no array, or none in the dump). |
| `min_count` | integer | `--min-count` (default and least 2). |
| `groups` | integer | Texts held by at least `min_count` strings. |
| `duplicated_strings` | integer | Their strings. |
| `wasted_bytes` | integer | What one copy of each would save, added up. |
| `rows` | array of DuplicateRow | The first `--limit` (default 25) texts, most waste first. |
| `more` | boolean | Whether rows follow the ones shown (`--limit`, `--offset`). |

### `DuplicateRow`

| Field | Type | Meaning |
|---|---|---|
| `text` | string | The text, at most `--chars` characters (default 100). |
| `length` | integer | Its length in UTF-16 units. |
| `complete` | boolean | Whether `text` is all of it. |
| `strings` | integer | Strings with this text. |
| `shallow_bytes` | integer | Their shallow sizes (the `String` objects, as MAT's Shallow Heap). |
| `value_arrays` | integer | Distinct character arrays they use. |
| `wasted_bytes` | integer | Every string but one, and every distinct array but one. |
| `example` | integer | The id of one of the strings (the lowest). |

### `FindStrings`

`verne find-strings <dump> <regex> [--whole] [--offset N] [--limit N] [--chars N]
[<selectors>]`: strings whose text matches a regular expression (MAT's "Find Strings"), by
ascending object id, paged. The expression is matched against a string's first 1,024
characters, anywhere in them, or against all of them with `--whole` (MAT's way: Java's
`Matcher.matches` on the string's label, which is cut at 1,024 characters). A pattern with no
special characters is searched for as plain text.

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-find-strings/1") | Version of this structure. |
| `dump` | string | The dump's path. |
| `stage` | string ("graph", "full") | The index stage used. |
| `set` | SetSummary or null | The set, when selectors were given. |
| `reachable_only` | boolean | Whether only reachable strings were read (the full stage). |
| `pattern` | string | The expression as given. |
| `whole` | boolean | `--whole`. |
| `strings` | integer | Strings read. |
| `unreadable` | integer | Strings whose characters could not be read. |
| `matches` | integer | Strings that match. |
| `offset` | integer | Matches skipped (`--offset`). |
| `page` | array of Brief | At most `--limit` (default 25) matches, texts cut at `--chars` (default 200). |
| `more` | boolean | Whether rows follow the ones shown (`--limit`, `--offset`). |

### `CharArrayWaste`

`verne char-array-waste <dump> [--min-waste N] [--limit N] [<selectors>]`: `char[]`s that
strings use only part of (MAT's "Waste in Char Arrays"). Only strings of the oldest layout
(`char_slices`: `char[] value` with `offset` and `count`, JDK 6 to 7u5) share arrays and use
slices of them; for any other layout `applies` is false and nothing else is filled in. An
array is listed when it has at least `min_waste` characters, at least `min_waste` of them
in no string's slice, and (with the full stage) only strings refer to it, as MAT requires.

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-char-array-waste/1") | Version of this structure. |
| `dump` | string | The dump's path. |
| `stage` | string ("graph", "full") | The index stage used. |
| `set` | SetSummary or null | The set, when selectors were given (its strings are read). |
| `reachable_only` | boolean | Whether only reachable strings were read (the full stage). |
| `layout` | string ("compact", "chars", "char_slices") | How the dump's strings hold their text. |
| `applies` | boolean | Whether that layout can waste characters (`char_slices` only). |
| `min_waste` | integer | `--min-waste` (default 50, MAT's). |
| `referrers_checked` | boolean | Whether every referrer of a listed array was checked to be a string (the full stage); with the graph stage, referrers other than strings are not seen. |
| `arrays` | integer | Arrays listed. |
| `unused_chars` | integer | Their unused characters. |
| `wasted_bytes` | integer | The same in bytes (two a character). |
| `rows` | array of WastingArray | The first `--limit` (default 25) arrays, most waste first. |
| `more` | boolean | Whether rows follow the ones shown (`--limit`, `--offset`). |

### `WastingArray`

| Field | Type | Meaning |
|---|---|---|
| `array` | integer | The array's object id. |
| `length` | integer | Its length in characters. |
| `unused_chars` | integer | Characters in no string's slice. |
| `wasted_bytes` | integer | The same in bytes. |
| `strings` | integer | Strings that use it. |

### `SystemProperties`

`verne system-properties <dump>`: the JVM's system properties by key (MAT's "System
Properties"): the entries of the `Properties` in `java.lang.System`'s static `props` (or
`systemProperties` in old JDKs), read through the collection layouts (a `ConcurrentHashMap`
inside it from JDK 9, the `Hashtable` it extends before). Exit code 1 when there is none to
read.

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-system-properties/1") | Version of this structure. |
| `dump` | string | The dump's path. |
| `stage` | string ("graph", "full") | The index stage used. |
| `properties` | Brief | The `Properties` object. |
| `field` | string ("props", "systemProperties") | The static field of `java.lang.System` that holds it. |
| `layout` | string | The collection layout that read it. |
| `size` | integer or null | Its size as the collection records it. |
| `entries` | array of Property | Its entries by key; entries whose key is no string last. |

### `Property`

| Field | Type | Meaning |
|---|---|---|
| `key` | string or null | The key's text; null when the key is no string. |
| `value` | string or null | The value's text; null when it is null or no string. |
| `complete` | boolean | Whether both texts are whole (1,024 characters of each are read). |
| `key_address` | integer | The key's address (0: null). |
| `value_address` | integer | The value's address (0: null). |

## Index and settings

### `Index`

`verne index <dump>`.

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-index/1") | Version of this structure. |
| `dump` | string | The dump's path. |
| `index_dir` | string | The index folder. |
| `stage` | string ("graph", "full") | The stage the index has now. |
| `built` | array of string | The stages this run built; empty when the index was there. |
| `rebuilt_because` | string or null | Why an existing index was unusable and rebuilt. |
| `storage` | string ("memory", "file") | Where a build of this dump keeps its scratch arrays, as `--storage` or the config file resolved it for the dump's size; given whether or not something was built. |
| `counts` | IndexCounts | Counts from the index. |
| `timings` | map of number | Seconds per build step (keys `<step>_s`); empty when nothing was built. |
| `seconds` | number | Wall time of the command. |

### `IndexCounts`

| Field | Type | Meaning |
|---|---|---|
| `objects` | integer | Objects, with MAT's synthetic system class loader. |
| `classes` | integer | Classes. |
| `outbound_edges` | integer | References. |
| `gc_roots` | integer | GC root records the virtual root points at. |
| `thread_local_roots` | integer | Root records attributed to their thread. |
| `strings` | integer | `UTF8` records. |
| `reachable_objects` | integer or null | Full stage. |
| `reachable_bytes` | integer or null | Full stage. |
| `unreachable_objects` | integer or null | Full stage. |
| `unreachable_bytes` | integer or null | Full stage. |
| `inbound_edges` | integer or null | Full stage. |

### `Info`

`verne info <dump>`: builds nothing.

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-info/1") | Version of this structure. |
| `dump` | string | The dump's path. |
| `size_bytes` | integer | The dump's size. |
| `header` | InfoHeader | The dump's header. |
| `index` | InfoIndex | The index's state. |
| `jvm` | InfoJvm or null | What the heap says of the JVM, when there is a usable index (added after `verne-info/1` was first written; readers that do not know it can ignore it). |
| `counts` | InfoCounts or null | Counts, when there is a usable index. |

### `InfoHeader`

| Field | Type | Meaning |
|---|---|---|
| `format` | string | The HPROF version string. |
| `id_size` | integer | Identifier size, 4 or 8. |
| `timestamp_ms` | integer | When the dump was written, milliseconds since the Unix epoch. |
| `written` | string | The same as a UTC date and time (ISO 8601, `2026-11-22T23:56:02.028Z`). |

### `InfoIndex`

| Field | Type | Meaning |
|---|---|---|
| `state` | string ("none", "graph", "full", "unusable") | The index's stage, or why there is none. |
| `unusable_because` | string or null | For `unusable`, why. |
| `dir` | string | The index folder. |
| `bytes` | integer or null | Its size. |

### `InfoJvm`

From the system properties (see `SystemProperties`) and the management classes.

| Field | Type | Meaning |
|---|---|---|
| `java_version` | string or null | `java.version`. |
| `vm_name` | string or null | `java.vm.name`. |
| `vm_version` | string or null | `java.vm.version`. |
| `vendor` | string or null | `java.vendor`. |
| `command` | string or null | `sun.java.command`: the main class or jar and the program's arguments. |
| `arguments` | array of string or null | The JVM's own arguments (`-Xmx...`), as `RuntimeMXBean.getInputArguments` returns them; null when the heap does not hold them: JDKs that keep them (`sun.management.VMManagementImpl.vmArgs`) do so only once something asked, and JDK 21 does not keep them at all. |

### `InfoCounts`

| Field | Type | Meaning |
|---|---|---|
| `objects` | integer | As in `IndexCounts`. |
| `classes` | integer | |
| `outbound_edges` | integer | |
| `gc_roots` | integer | |
| `thread_local_roots` | integer | |
| `strings` | integer | |
| `reachable_objects` | integer or null | |
| `reachable_bytes` | integer or null | |
| `unreachable_objects` | integer or null | |
| `unreachable_bytes` | integer or null | |

### `Histogram`

`verne histogram <dump> [<selectors>]`: objects and bytes per class, superclass, class loader or
package, over the heap, a set of objects (the selectors of `SetSummary`) or the unreachable
objects (`--unreachable`).

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-histogram/2") | Version of this structure. |
| `dump` | string | The dump's path. |
| `stage` | string ("graph", "full") | The index stage used. |
| `objects_counted` | string ("all", "reachable", "set", "unreachable") | `all`: every object (graph stage); `reachable`: the objects reachable from the GC roots (full stage, as Eclipse MAT counts); `set`: the set's members, reachable or not; `unreachable`: the objects no GC root keeps alive. |
| `sort` | string ("shallow", "count", "retained") | `--sort`. |
| `grouping` | string ("class", "superclass", "class_loader", "package") | `--group-by`. With `superclass`, a class's row counts its own objects and its subclasses', so rows overlap. |
| `filter` | string or null | `--filter`: only groups whose name matches this regular expression (anywhere in the name). |
| `set` | SetSummary or null | The set counted, when selectors were given. |
| `totals` | HistogramTotals | Over every object counted, before the filters and `--limit`. |
| `matching_groups` | integer | Groups that pass `--filter`, `--min-objects` and `--min-retained` (the rows before `--limit`). |
| `classes` | array of HistogramClass | The groups, largest first, at most `--limit`. |
| `more` | boolean | Whether rows follow the ones shown (`--limit`, `--offset`). |

### `HistogramTotals`

| Field | Type | Meaning |
|---|---|---|
| `classes` | integer | Groups (classes by default) with objects counted. |
| `objects` | integer | Objects counted. |
| `shallow_bytes` | integer | Their shallow sizes. |
| `unreachable_objects` | integer or null | Full stage: the heap's unreachable objects. |
| `unreachable_bytes` | integer or null | Full stage: their bytes. |

### `HistogramClass`

| Field | Type | Meaning |
|---|---|---|
| `class` | string | The group's name: the class; the class loader's class; or the package (`""` for none). |
| `key_id` | integer or null | The class id (class and superclass groups) or the loader's object id; `null` for packages. |
| `parent_id` | integer or null | With `superclass`, the superclass's class id; otherwise `null`. |
| `objects` | integer | Its objects counted. |
| `shallow_bytes` | integer | Their shallow sizes. |
| `retained_bytes` | integer or null | The group's retained size (full stage): a lower bound, the sum over the group's reachable objects that no other object of the group dominates (Eclipse MAT's minimum retained size). For whole-heap classes it is stored; other groups and sets cost a pass. `null` with the graph stage, for superclass groups, for unreachable objects and with `--no-retained`. |

### `Retained`

`verne retained <dump> <selectors>`: the retained set of a set of objects, the objects that
would become unreachable if every member went (Eclipse MAT's "Show Retained Set" and precise
retained size), and the histogram of those objects, with the options of `verne histogram`.
Needs the full stage.

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-retained/1") | Version of this structure. |
| `dump` | string | The dump's path. |
| `stage` | string ("full") | The index stage used. |
| `set` | SetSummary | The set. |
| `retained_objects` | integer | Objects in the retained set: the reachable objects every path from a GC root to which enters the set (the set's reachable members among them). |
| `retained_bytes` | integer | Their shallow sizes added up: the set's precise retained size. |
| `lower_bound_bytes` | integer | The retained sizes of the members no other member dominates, added up (what `histogram` shows as a group's retained size); never more than `retained_bytes`. |
| `sort` | string ("shallow", "count", "retained") | `--sort`. |
| `grouping` | string ("class", "superclass", "class_loader", "package") | `--group-by`. |
| `filter` | string or null | `--filter`. |
| `matching_groups` | integer | Groups of the retained set that pass the filters. |
| `classes` | array of HistogramClass | The retained set's groups, at most `--limit`. |
| `more` | boolean | Whether rows follow the ones shown (`--limit`, `--offset`). |

### `ImmediateDominators`

`verne immediate-dominators <dump> <selectors>`: each member's immediate dominator, skipping up
the dominator tree while the dominator's class matches the skip pattern (Eclipse MAT's
"Immediate Dominators"), grouped by the dominator's class. Needs the full stage.

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-immediate-dominators/1") | Version of this structure. |
| `dump` | string | The dump's path. |
| `stage` | string ("full") | The index stage used. |
| `set` | SetSummary | The set. |
| `skip` | string or null | The skip pattern, matched against the whole class name (default `java\..*\|javax\..*\|com\.sun\..*\|sun\..*\|jdk\..*`, MAT's; class objects have class `java.lang.Class`); `null` with `--no-skip`. |
| `unreachable_members` | integer | Members not reachable from the GC roots: they have no dominator and are in no row. |
| `matching_classes` | integer | Rows before `--limit`. |
| `classes` | array of DominatorClass | By `dominated_shallow_bytes`, largest first. |
| `more` | boolean | Whether rows follow the ones shown (`--limit`, `--offset`). |

### `DominatorClass`

| Field | Type | Meaning |
|---|---|---|
| `class_id` | integer or null | The dominators' class; `null` for `<ROOT>`. |
| `class` | string | Its name, or `<ROOT>` for members whose dominator chain reaches the GC roots without a dominator that is not skipped. |
| `dominators` | integer | Distinct dominators of this class (0 for `<ROOT>`). |
| `dominators_shallow_bytes` | integer | Their shallow sizes. |
| `dominated` | integer | Members they dominate. |
| `dominated_shallow_bytes` | integer | The members' shallow sizes. |

### `Roots`

`verne roots <dump>`: the GC roots by kind, then class (Eclipse MAT's "GC Roots"). Thread-scoped
roots (Java frames, JNI locals, native stacks, thread blocks) count under their kinds too.

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-roots/1") | Version of this structure. |
| `dump` | string | The dump's path. |
| `stage` | string ("graph", "full") | The index stage used. |
| `records` | integer | Root records, thread-scoped ones included. |
| `objects` | integer | Distinct objects held by a root of any kind. |
| `missing_objects` | integer | Root records whose object is not in the dump (dropped). |
| `lost_thread_locals` | integer | Thread-scoped records whose thread object is not in the dump (dropped, as MAT). |
| `synthesized_sticky_classes` | integer | Sticky-class roots added because the dump had none. |
| `kinds` | array of RootKind | Most objects first. |

### `RootKind`

| Field | Type | Meaning |
|---|---|---|
| `kind` | string | The root kind (`sticky_class`, `jni_global`, `java_frame`, `thread_object`, ...). |
| `thread_scoped` | boolean | Whether its roots belong to a thread: `java_frame`, `jni_local`, `native_stack`, `thread_block` (a thread's frames and locals) and `thread_object` (the thread itself). `verne roots --kind` names each one's thread and frame. |
| `records` | integer | Root records of this kind. |
| `objects` | integer | Distinct objects they hold. |
| `shallow_bytes` | integer | Their shallow sizes. |
| `retained_bytes` | integer or null | Their retained sizes added up (an object another root of the row dominates counts twice); `null` with the graph stage. |
| `classes` | array of RootClass | By class, most objects first. |

### `RootClass`

| Field | Type | Meaning |
|---|---|---|
| `class_id` | integer | The class. |
| `class` | string | Its name. |
| `objects` | integer | Distinct objects of this class held by roots of the kind. |
| `shallow_bytes` | integer | Their shallow sizes. |
| `retained_bytes` | integer or null | Their retained sizes added up; `null` with the graph stage. |

### `RootObjects`

`verne roots <dump> --kind <kind>`: the objects of one kind, a page at a time.

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-root-objects/1") | Version of this structure. |
| `dump` | string | The dump's path. |
| `stage` | string ("graph", "full") | The index stage used. |
| `kind` | string | `--kind`. |
| `total` | integer | Distinct objects held by roots of the kind. |
| `offset` | integer | `--offset`. |
| `objects` | array of Brief | Largest retained size first with the full stage, ascending id otherwise. |
| `more` | boolean | Whether rows follow the ones shown (`--limit`, `--offset`). |
| `thread_scoped` | boolean | As in `RootKind`. |
| `thread_roots` | array of ThreadRoot | For a thread-scoped kind, the root records holding the objects of the page, in the order of `objects`, then of the dump; empty for other kinds. |

### `ThreadRoot`

| Field | Type | Meaning |
|---|---|---|
| `object` | integer | The object held (one of `objects`). |
| `thread` | integer or null | The thread object (for `thread_object`, the object itself); `null` when the record names a thread that is not in the dump. |
| `thread_name` | string or null | The thread's name. |
| `frame_depth` | integer or null | The frame number in the thread's stack (0 = innermost), for the records that have one (`java_frame`, `jni_local`). |
| `frame` | Frame or null | That frame, when the dump has the thread's stack trace. |

### `Loaders`

`verne loaders <dump>`: the class loaders (Eclipse MAT's "Class Loader Explorer"): the loaders of
every class (the bootstrap loader is the synthetic system class loader object, address 0, as
in MAT) and every instance of `java.lang.ClassLoader` and its subclasses. Most objects first.

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-loaders/1") | Version of this structure. |
| `dump` | string | The dump's path. |
| `stage` | string ("graph", "full") | The index stage used. |
| `total` | integer | Loaders. |
| `loaders` | array of Loader | At most `--limit`. |
| `more` | boolean | Whether rows follow the ones shown (`--limit`, `--offset`). |

### `Loader`

| Field | Type | Meaning |
|---|---|---|
| `loader` | Brief | The loader object (its `retained_bytes` the loader's retained size). |
| `name` | string or null | Its `name` field (JDK 9 and later), when set. |
| `parent` | integer or null | Its `parent` field's object id, when set. |
| `classes` | integer | Classes it defined. |
| `instances` | integer | Objects of those classes (reachable ones with the full stage, as `histogram`). |
| `instances_shallow_bytes` | integer | Their shallow sizes. |

### `DuplicateClasses`

`verne duplicate-classes <dump>`: class names defined by more than one class loader (Eclipse
MAT's "Duplicate Classes"), most definitions first.

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-duplicate-classes/1") | Version of this structure. |
| `dump` | string | The dump's path. |
| `stage` | string ("graph", "full") | The index stage used. |
| `total` | integer | Class names defined more than once. |
| `classes` | array of DuplicateClass | At most `--limit`. |
| `more` | boolean | Whether rows follow the ones shown (`--limit`, `--offset`). |

### `DuplicateClass`

| Field | Type | Meaning |
|---|---|---|
| `name` | string | The class name. |
| `definitions` | array of ClassDefinition | One per class, in class id order. |

### `ClassDefinition`

| Field | Type | Meaning |
|---|---|---|
| `class_id` | integer | The class. |
| `loader` | integer or null | The loader object that defined it. |
| `loader_class` | string | The loader's class. |
| `instances` | integer | Objects of this class (reachable ones with the full stage). |

### `BigDrops`

`verne big-drops <dump>`: accumulation points in the dominator tree (Eclipse MAT's "Big Drops in
Dominator Tree"): walking down from the root, a node whose retained size exceeds its largest
child's by more than the threshold is a drop, and its children above the threshold are walked,
their drops nested under it; otherwise the walk continues at the largest child. Leaves above
the threshold are listed too; nodes on the single path down from the root are not (as MAT).
Needs the full stage.

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-big-drops/1") | Version of this structure. |
| `dump` | string | The dump's path. |
| `stage` | string ("full") | The index stage used. |
| `threshold_percent` | integer | `--threshold` (default 1, MAT's). |
| `threshold_bytes` | integer | That share of the used heap. |
| `used_heap_bytes` | integer | The reachable objects' shallow sizes. |
| `skip` | string or null | The dominators' skip pattern (MAT's default: JDK classes); `null` with `--no-skip`. |
| `drops` | array of BigDrop | In walk order, a drop before those nested in it. |

### `BigDrop`

| Field | Type | Meaning |
|---|---|---|
| `object` | Brief | The accumulation point (its `retained_bytes` its retained size). |
| `children` | integer | Objects it dominates directly. |
| `dominator` | Brief or null | The first object, from the accumulation point itself up the dominator tree, whose technical name (`class @ 0xaddress`; `class name @ 0xaddress` for class objects) the skip pattern does not match (MAT's definition); `null` for the root. |
| `dominator_retained_bytes` | integer | The dominator's retained size (the used heap for the root). |
| `depth` | integer | Nesting, 0 for the outermost drops. |
| `parent` | integer or null | Index in `drops` of the drop this one is nested under. |

### `Top`

`verne top <dump> [<selectors>]`: the top consumers (Eclipse MAT's "Top Consumers"). The objects
considered are the top-level dominators, or for a set its members that no other member
dominates; they retain disjoint sets, so the sums below are exact. Needs the full stage.

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-top/1") | Version of this structure. |
| `dump` | string | The dump's path. |
| `stage` | string ("full") | The index stage used. |
| `set` | SetSummary or null | The set, when selectors were given. |
| `threshold_percent` | integer | `--threshold` (default 1, MAT's). |
| `threshold_bytes` | integer | That share of `total_retained_bytes`. |
| `objects` | integer | Objects considered. |
| `total_retained_bytes` | integer | What they retain: the used heap for the whole heap. |
| `biggest_objects` | array of Brief | Objects retaining more than the threshold, largest first. |
| `classes` | array of TopGroup | By class (class objects under `java.lang.Class`), groups retaining more than the threshold. |
| `class_loaders` | array of TopGroup | By loader: a class object under its loader, a class loader under itself, anything else under its class's loader; more than the threshold. |
| `packages` | array of TopPackage | The class names split at `.` as a tree (class objects by the class they are; the class itself the last level), nodes retaining at least the threshold, in preorder, largest first. |

### `TopGroup`

| Field | Type | Meaning |
|---|---|---|
| `key_id` | integer or null | The class, or the loader object. |
| `label` | string | The class name, or the loader's class name. |
| `objects` | integer | Objects in the group. |
| `shallow_bytes` | integer | Their shallow sizes. |
| `retained_bytes` | integer | Their retained sizes added up. |

### `TopPackage`

| Field | Type | Meaning |
|---|---|---|
| `name` | string | The name part: a package, or the class's own name at the last level. |
| `parent` | integer or null | Index in `packages` of the node above. |
| `depth` | integer | 0 at the top. |
| `objects` | integer | Objects below this node. |
| `retained_bytes` | integer | Their retained sizes added up. |

### `SetSummary`

The set of objects a command worked on: the union of its selectors, `--object <id|0xADDR>`,
`--class <name>` (with `--subclasses`; the reachable instances when the index has the full
stage, as the histogram counts them), `--loader <id|0xADDR>` (the instances of the classes
that loader defined) and `--ids-from <file|->` (one id or `0x` address per line).

| Field | Type | Meaning |
|---|---|---|
| `objects` | integer | Members. |
| `reachable_objects` | integer or null | Members reachable from the GC roots (full stage). |
| `shallow_bytes` | integer | The members' shallow sizes added up. |
| `selectors` | array of string | The selectors as given (`object 123`, `class java.util.HashMap (with subclasses)`, `loader 0x7f00`, `ids-from ids.txt`). |

### `CacheList`

`verne cache ls`.

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-cache-ls/1") | Version of this structure. |
| `root` | string | The index root. |
| `bytes` | integer | The indexes' size. |
| `indexes` | array of CacheIndex | Least recently used first. |

### `CacheIndex`

| Field | Type | Meaning |
|---|---|---|
| `name` | string | The folder name (what `verne cache rm` takes). |
| `dir` | string | The folder. |
| `state` | string ("complete", "unreadable") | Whether the index can be read. |
| `stage` | string or null | Its stage, if readable. |
| `dump` | string or null | The dump it was built from. |
| `unreadable_because` | string or null | Why it cannot be read. |
| `bytes` | integer | Its size. |
| `last_used_unix_ms` | integer | When a command last used it. |

### `CacheRemoved`

`verne cache rm`.

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-cache-rm/1") | Version of this structure. |
| `removed` | array of string | Folder names removed. |
| `missing` | array of string | Names given that are no index. |

### `CacheGc`

`verne cache gc`.

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-cache-gc/1") | Version of this structure. |
| `max_bytes` | integer | `--max-size`. |
| `removed` | array of CacheIndex | The indexes removed. |
| `skipped` | array of CacheSkipped | Indexes that could not be removed. |
| `bytes_left` | integer | What the root holds now. |

### `CacheSkipped`

| Field | Type | Meaning |
|---|---|---|
| `name` | string | The folder name. |
| `reason` | string | Why it was kept. |

### `ConfigPath`

`verne config path`.

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-config-path/1") | Version of this structure. |
| `path` | string or null | The config file's path (`null` when the OS has no config directory). |
| `exists` | boolean | Whether it exists. |

### `ConfigShow`

`verne config show`.

| Field | Type | Meaning |
|---|---|---|
| `format` | string ("verne-config-show/1") | Version of this structure. |
| `config_file` | string or null | The config file's path. |
| `index_dir` | string | The index root in effect. |
| `index_dir_from` | string ("--index-dir", "VERNE_INDEX_DIR", "config file", "default") | Where it comes from. |
| `threads` | integer | Worker threads in effect. |
| `threads_from` | string | Where that comes from. |
| `memory_budget_bytes` | integer | The memory budget for building indexes. |
| `storage` | string ("auto", "memory", "file") | Where index builds keep their scratch arrays (`"auto"`: file-backed for dumps over 2 GiB, in memory otherwise). |
| `storage_from` | string ("config file", "default") | Where that comes from. |
| `mmap` | boolean | Whether dumps are memory-mapped (`false` with `mmap = false`; `--no-mmap` overrides it per command). |
| `mmap_from` | string ("config file", "default") | Where that comes from. |
| `theme` | string | The desktop app's theme id (`"system"`: follow the system's appearance). The CLI does not use it. |
| `theme_from` | string ("config file", "default") | Where that comes from. |
