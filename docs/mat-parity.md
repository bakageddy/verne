# Parity with Eclipse MAT 1.17

This file lists what Eclipse Memory Analyzer (MAT) 1.17 offers and where verne stands on each
item, so that later work can be planned against one inventory. It was compiled from the MAT
1.17.0 installation: the query registry (the `org.eclipse.mat.report.query` extensions in the
`plugin.xml` of the `api`, `report` and `hprof` plugins, with the `@CommandName` and `@Category`
annotations of each query class and the names in the `annotations.properties` files), the report
definitions, the name resolvers and heap dump providers, the UI plugin's views, menus and
preferences, and the bundled help. Descriptions are verne's own summaries, not MAT's text.

Summary: 154 MAT features listed; 59 done, 40 partly, 42 not yet, 13 out of scope.

Every query in MAT's registry (63: 60 in the `api` plugin, 2 in `report`, 1 in `hprof`) appears
exactly once, in the section of its query browser category. Queries MAT hides from the query
browser (category `__hidden__`) are in their own section, because the views, context menus and
reports run them. Three registered queries have no `@CommandName`; MAT then uses the lower-cased
class name, shown here in brackets (for example `[simplecomparison]`).

Columns:

- `MAT name`: as MAT shows it, with the command name for queries.
- `Category`: the menu path in MAT (query browser category, view, menu or preference page).
- `What it answers`: one line.
- `Needs`: what verne needs to answer it: `graph stage`, `full stage`, `object fields` (decoding
  object field values from the dump), `two dumps` (of one program, compared), or what verne does
  not index or have yet.
- `verne today`: `done`, `partly`, `not yet` or `out of scope`.
- `Notes`: the verne command or app view that covers it, or what is missing.

verne's commands referred to below: `index`, `info`, `cache`, `config`, `histogram`, `diff`,
`report`, `inspect`, `refs`, `path`, `dominators`, `instances`, `threads`, `sql`, `schema`, and
the set and listing commands `retained`, `immediate-dominators`, `roots`, `loaders`,
`duplicate-classes`, `big-drops`, `top` (sets of objects are chosen with `--object`, `--class`,
`--loader` and `--ids-from`), the collection commands `collection`, `collections-by-size`,
`collection-fill`, `map-collisions`, `arrays-by-size`, `array-fill`, `constant-arrays`, and the
string commands `duplicate-strings`, `find-strings`, `char-array-waste`, `system-properties`.
The desktop app (`verne-app`) has a view for most of them, named below by their titles
(Overview, Leak report, Histogram, Dominator tree, Threads, GC roots, Collections, ...), an
object panel under the views (references, paths from GC roots, fields), a SQL view, and, with a
baseline dump open, the Histogram difference, Dominator tree difference and Thread difference
views. The same app runs in a browser tab (`verne serve`), without the comparison views.
`verne sql` answers SQL (Apache DataFusion's dialect) over the index's tables, in place of OQL;
see the OQL section.

## Queries: Java Basics

| MAT name | Category | What it answers | Needs | verne today | Notes |
|---|---|---|---|---|---|
| Class Loader Explorer `[classloaderexplorerquery]` | Java Basics | Which class loaders exist, their parents, the classes each defined and how many instances those have. | graph stage, class loader names | done | `loaders`: each loader with its parent and name fields, classes defined, their objects and shallow bytes, and the loader's retained size; the app's Class loaders view. |
| Customized Retained Set `customized_retained_set` | Java Basics | What a set of objects keeps alive when references through chosen fields or objects are ignored. | full stage, exclude lists, retained set of sets | not yet | |
| Duplicate Classes `duplicate_classes` | Java Basics | Which class names are loaded by more than one class loader, and by which. | graph stage, class loader names | done | `duplicate-classes`: each name with every definition's loader and object count; the app's Duplicate classes view. |
| Find Strings `find_strings` | Java Basics | Which `String` objects have text matching a regular expression, optionally within a set. | object fields, string contents index | done | `find-strings`: a regular expression anywhere in a string's first 1,024 characters, or (`--whole`) MAT's way, the whole text; over the heap or a set; paged by object id. The app's Find strings view. |
| GC Roots `gc_roots` | Java Basics | All GC roots grouped by root kind and then by class, with the objects. | graph stage | done | `roots`: by kind then class with records, objects, shallow and retained sizes; `--kind` lists one kind's objects; the app's GC roots view. |
| Group By Value `group_by_value` | Java Basics | Objects of a set grouped by their text label or a field value, with counts and sizes (finds duplicate strings). | object fields, name resolvers | done | `duplicate-strings` and the app's Duplicate strings view: strings grouped by text with counts, shallow sizes and the bytes one copy would save, largest waste first; over the heap or a set. Other classes and field values in SQL: `GROUP BY label(id)` or `field_value(id, path)`. |
| Show As Histogram `histogram` | Java Basics | Class histogram of any object set, grouped by class, superclass, class loader or package. | graph stage, full stage for retained | done | `histogram` with the set selectors (`--object`, `--class`, `--loader`, `--ids-from`) and `--group-by class|superclass|loader|package`; the app's Histogram regroups the whole heap the same ways, and its Retained set view is the histogram of a set's retained set. |
| OQL `oql` | Java Basics | Results of an Object Query Language statement. | OQL engine | partly | `verne sql` and the app's SQL view: SQL instead of OQL syntax, over index columns, field values, strings and collections. See the OQL section. |
| Open In Dominator Tree `show_dominator_tree` | Java Basics | The dominator subtree of chosen objects, optionally grouped by class, loader or package. | full stage | partly | `dominators <object>` for one object, and in the app a row's "show in the dominator tree" (Ctrl+D); no object sets. |
| Select Objects by Field `select_objects_by_field` | Java Basics | The distinct objects reached from a set through a (nested) field path. | object fields | done | In SQL: `field_ref(id, 'a.b')` follows a dotted field path, so `SELECT DISTINCT field_ref(id, path)` over a set lists the objects reached. |
| Simple Comparison `[simplecomparison]` | Java Basics | The difference between one query's results on this dump and on a baseline dump. | two dumps | partly | `verne diff` compares the histogram (by class, superclass, loader or package), the class-grouped dominator tree (`--dominators`) and the threads (`--threads`); any other query can be compared in SQL over both dumps (`verne sql --attach`), joined by name. The app's comparison views do the same three. No generic "run this query on both and diff" command. |
| System Properties `system_properties` | Java Basics | The JVM system properties at dump time, read from the properties object. | object fields | done | `system-properties` and the app's System properties view, by key; `info` shows the JVM version, command and arguments. |
| Thread Details `thread_details` | Java Basics | A report per chosen thread: attributes, stack and thread-specific extras from resolvers. | graph stage, object fields | partly | `threads <thread>` and the app's Threads view; no state, priority, daemon or context loader, no resolver extras. |
| Thread Overview and Stacks `thread_overview` | Java Basics | Every thread with name, class, retained size, attributes, and expandable stack with frame locals. | graph stage, full stage | partly | `threads` lists name, class, retained; `threads <thread>` shows frames and locals; the app's Threads view. Missing columns: state, priority, daemon, context class loader, max locals retained. |
| Unreachable Objects Histogram `unreachable_objects` | Java Basics | Per-class counts and sizes of the objects no GC root keeps alive. | full stage | done | `histogram --unreachable` and the app's Unreachable objects view. |
| Waste in Char Arrays `waste_in_char_arrays` | Java Basics | Strings whose backing char array is much longer than the text they use. | object fields | done | `char-array-waste`: only strings with `offset` and `count` (JDK 6 to 7u5) can waste; for other layouts it says so. The app's Waste in char arrays view. |
| Finalizer Overview `finalizer_overview` | Java Basics | Objects waiting for finalization, the one being finalized, and the finalizer thread with its locals. | object fields, full stage | not yet | |

## Queries: Java Basics > References

| MAT name | Category | What it answers | Needs | verne today | Notes |
|---|---|---|---|---|---|
| References Statistics... `references_statistics` | Java Basics > References | For reference objects of a chosen kind: histogram of referents, what only the referents keep alive, and referents also held strongly. | object fields, full stage | not yet | |
| Weak References Statistics `weak_references_statistics` | Java Basics > References | The same statistics for weak references. | object fields, full stage | not yet | |
| Soft References Statistics `soft_references_statistics` | Java Basics > References | The same statistics for soft references (what a GC under memory pressure could free). | object fields, full stage | not yet | |
| Phantom References Statistics `phantom_references_statistics` | Java Basics > References | The same statistics for phantom references. | object fields, full stage | not yet | |
| Finalizer References Statistics `finalizer_references_statistics` | Java Basics > References | The same statistics for finalizer references. | object fields, full stage | not yet | |

## Queries: Java Collections

| MAT name | Category | What it answers | Needs | verne today | Notes |
|---|---|---|---|---|---|
| Array Fill Ratio `array_fill_ratio` | Java Collections | Distribution of how full object arrays are (share of non-null slots). | object fields | done | `array-fill`: object arrays, as MAT's query given `.*\[\]`; the app's Arrays view. |
| Arrays Grouped By Size `arrays_grouped_by_size` | Java Collections | Distribution of arrays by length, with counts and sizes per bucket. | graph stage | done | `arrays-by-size` and the app's Arrays view. |
| Collection Fill Ratio `collection_fill_ratio` | Java Collections | Distribution of how full known collections are (size versus capacity). | object fields, collection layouts | done | `collection-fill`, with the bytes the empty slots take; the app's Collections view. |
| Collections Grouped By Size `collections_grouped_by_size` | Java Collections | Distribution of known collections by element count. | object fields, collection layouts | done | `collections-by-size`, empty collections called out; the app's Collections view. |
| Extract List Values `extract_list_values` | Java Collections | The elements of one `ArrayList`, `LinkedList` or `Vector`. | object fields, collection layouts | done | `collection <object>`, paged, for any list layout verne knows; the app's object panel, Contents tab. |
| Hash Entries `hash_entries` | Java Collections | The key and value pairs of hash maps and hash tables. | object fields, collection layouts | done | `collection <object>`, paged, for any map layout verne knows; the app's object panel, Contents tab. |
| Extract Hash Set Values `hash_set_values` | Java Collections | The elements of one hash set. | object fields, collection layouts | done | `collection <object>`, paged, for any set layout verne knows; the app's object panel, Contents tab. |
| Map Collision Ratio `map_collision_ratio` | Java Collections | Distribution of hash collision ratios of map-like collections. | object fields, collection layouts | done | `map-collisions` and the app's Collections view. |
| Primitive Arrays With a Constant Value `primitive_arrays_with_a_constant_value` | Java Collections | Primitive arrays whose elements all have the same value (wasted space). | object fields | done | `constant-arrays`. MAT 1.17 finds none (it compares the elements with an object id); verne lists the arrays whose elements are all equal, grouped by type, length and value. The app's Arrays view. |

## Queries: Leak Identification

| MAT name | Category | What it answers | Needs | verne today | Notes |
|---|---|---|---|---|---|
| Big Drops in Dominator Tree `big_drops_in_dominator_tree` | Leak Identification | Dominator tree nodes whose retained size is much larger than any child's (accumulation points). | full stage | done | `big-drops` with MAT's defaults (1% threshold, JDK skip pattern for the dominator column); the app's Big drops view. |
| Compare Snapshots Leak Report `comparison_report` | Leak Identification | A report comparing two dumps: growth-based suspects plus an overview comparison. | two dumps, full stage | partly | `verne report <dump> --baseline <older>`: the usual report plus what grew (classes and dominator tree nodes above the threshold, with where the growth accumulates). The overview comparison (system properties, the histogram and thread tables side by side) is not in the report; `verne diff` and `verne diff --threads` give the histogram and thread parts. |
| Component Report `component_report` | Leak Identification | For a set of objects (a component): size, top consumers, duplicate strings, empty or sparse collections, soft/weak references, finalizers, maps. | full stage, object fields, collection layouts | not yet | |
| Top Components Report `component_report_top` | Leak Identification | A component report for each class loader above a share of the heap. | full stage, class loader names, object fields | not yet | |
| Find Leaks `leakhunter` | Leak Identification | Leak suspects (single objects and class groups above a threshold), their accumulation points, paths to GC roots and involved threads. | full stage, object fields | done | `report` and the app's leak report. No HTML, no custom exclude list or skip pattern option. |
| Find Leaks between Snapshots `leakhunter2` | Leak Identification | Leak suspects from the growth of dominator tree nodes against a baseline dump. | two dumps, full stage | done | `verne report --baseline` (default threshold 10% of the baseline heap, `--threshold`). Same suspect and accumulation point as MAT on a fixture pair; hidden classes are matched without the address in their name, which MAT does not do. |
| Reference Leaks `reference_leak` | Leak Identification | Referents of weak/soft references that are also held strongly by the reference object's own graph, so they are never freed. | full stage, object fields | not yet | |
| Top Consumers `top_consumers_html` | Leak Identification | Biggest objects, and biggest classes, class loaders and packages by retained size, for the heap or a set. | full stage | done | `top`, for the heap or a set (selectors): biggest objects, classes, class loaders and the package tree above the threshold. Text tables, no HTML; the app's Top consumers view. |

## Queries: Eclipse

| MAT name | Category | What it answers | Needs | verne today | Notes |
|---|---|---|---|---|---|
| Equinox Bundle Explorer `bundle_registry` | Eclipse | The OSGi bundles of an Equinox runtime with state, dependencies, extensions and services. | object fields | out of scope | Eclipse/OSGi specific. |
| Leaking Bundles `leaking_bundles` | Eclipse | Bundle class loaders kept alive after their bundle was stopped or replaced. | object fields, class loader names | out of scope | Eclipse/OSGi specific. |

## Queries: object context menu, top level

These have no category, so MAT puts them at the top of the context menu of any object or row.

| MAT name | Category | What it answers | Needs | verne today | Notes |
|---|---|---|---|---|---|
| Path To GC Roots `path2gc` | Context menu > Path To GC Roots (8 exclude variants, plus custom excludes) | Why one object is alive: the paths from GC roots to it, shortest first, more on request. | full stage | partly | `path <object>`: shortest path with root kind, thread and frame; MAT's default excludes (weak, soft, phantom referents, the finalizer queue), `--include-weak`, and custom `--exclude class:field,...` entries; the app's object panel, Paths from GC roots tab. No further paths, no other named exclude variants. |
| Merge Shortest Paths to GC Roots `merge_shortest_paths` | Context menu > Merge Shortest Paths to GC Roots (8 exclude variants, plus custom excludes) | The shortest paths of a set of objects merged into one tree, optionally grouped by class, in either direction. | full stage | partly | `path <object> --all` for one object; no object sets, no grouping, no reversed view. |
| Immediate Dominators `immediate_dominators` | Context menu | For a set of objects, the classes of the objects that dominate them, aggregated, optionally skipping JDK classes. | full stage | done | `immediate-dominators <selectors>`, skipping JDK classes by default (`--skip`, `--no-skip`); the app's Immediate dominators view. |
| Show Retained Set `show_retained_set` | Context menu | The histogram of all objects a set keeps alive. | full stage, retained set of sets | done | `retained <selectors>`: the retained set's histogram (with the histogram's options) and its precise size; the app's Retained set view. |
| Compare Tables and Trees `[comparetablesquery]` | Compare Basket > Compare (4 variants) | Row-by-row differences of two or more result tables or trees, from one dump or several, with set operations. | two dumps | partly | `verne sql --attach` puts the tables of several dumps in one query, so differences, ratios and set operations (JOIN, EXCEPT, INTERSECT, UNION) are written in SQL; there is no command that takes two result tables and compares them, and trees are compared only as `verne diff --dominators` does. |

## Queries MAT hides from the query browser

MAT runs these from its views, context menus, toolbar and reports.

| MAT name | Category | What it answers | Needs | verne today | Notes |
|---|---|---|---|---|---|
| Dominator Tree `dominator_tree` | Toolbar, Overview pane | The whole dominator tree, biggest first, optionally grouped by class, class loader or package. | full stage | done | `dominators` (depth, grouping) and the app's dominator tree. |
| List Objects `list_objects` | Context menu > List objects > with outgoing / incoming references | A set of objects as a tree expandable along outgoing or incoming references. | graph stage, full stage for incoming | partly | `refs <object> --out / --in` for one object, one level, paged; the app's object panel expands one object's outgoing and incoming references as trees. No multi-object tree. |
| Show objects by class `class_references` | Context menu > Show objects by class > by outgoing / incoming references | Like List Objects, but referenced objects grouped by class per level. | graph stage, full stage for incoming | not yet | |
| Heap Dump Overview `heap_dump_overview` | Overview pane, overview report | Dump facts: size, object/class/loader/root counts, format, identifier size, date, JVM info. | graph stage, object fields | done | `info` (with the JVM version, command and arguments when the heap holds them) and the app's Overview, which has sections on the dump, its index and the JVM. |
| Top Consumers `top_consumers` | Overview pane | Text-table version of Top Consumers. | full stage | done | `top` and the app's Top consumers view. |
| Biggest Objects Pie Chart `pie_biggest_objects` | Overview pane | A pie chart of the largest top-level dominators. | full stage | done | The app's Overview: a pie of the biggest objects by retained size (the top of the dominator tree); `dominators` for the data. |
| Find Leaks `find_leaks` | Leak suspects internals | The suspect search behind the leak report, as a table. | full stage | done | Part of `report`. |
| Find Leaks by Snapshot Comparison `find_leaks2` | Comparison report internals | The suspect search against a baseline dump. | two dumps, full stage | done | The engine's `compare_suspects`, behind `verne report --baseline`. |
| Compare Snapshots `delta_histogram` | Histogram toolbar > compare, comparison reports | The difference between two dumps' class histograms. | two dumps, graph stage | done | `verne diff`: same-named classes matched as MAT does (summed over loaders), also by superclass, loader or package, with retained lower bounds at the full stage. Same numbers as MAT on a fixture pair. The app's Histogram difference view. |
| Thread Stacks `thread_stack` | Thread overview, reports | The stack traces of chosen threads as text. | graph stage | done | `threads <thread>` and the app's Threads view. |
| Finalizer In Processing `finalizer_in_processing` | Finalizer Overview part | The object the finalizer thread is finalizing now. | object fields | not yet | |
| Finalizer Queue `finalizer_queue` | Finalizer Overview part | The objects queued for finalization. | object fields | not yet | |
| Finalizer Thread Locals `finalizer_thread_locals` | Finalizer Overview part | The objects held by the finalizer thread's stack. | graph stage | not yet | `threads <finalizer thread>` shows them. |
| Finalizer Thread `finalizer_thread` | Finalizer Overview part | The finalizer thread object(s). | graph stage | not yet | |
| Run registered report `default_report` | Batch mode, Run Report menu | Runs a report by its id (suspects, overview, ...). | reports | not yet | `report` is verne's one fixed report. |
| Run report definition `create_report` | Batch mode, Run Report... menu | Runs a report from a user-supplied XML definition. | reports | not yet | |
| Export Snapshot `export_hprof` | Batch mode, Export menu | Writes the dump as a new HPROF file, optionally gzipped, redacted or with obfuscated names. | graph stage, object fields, HPROF writer | not yet | |

## Reports

MAT's registered reports, runnable from the toolbar, the getting started wizard and batch mode.

| MAT name | Category | What it answers | Needs | verne today | Notes |
|---|---|---|---|---|---|
| Leak Suspects `org.eclipse.mat.api:suspects` | Run Report | System overview plus the leak suspects, as zipped HTML. | full stage, object fields | partly | `report` (table or JSON): suspects, accumulation points, paths, threads, top consumers; no system properties or histogram section, no HTML. |
| Heap Dump Overview `org.eclipse.mat.api:overview` | Run Report | Dump details, system properties, thread overview, top consumers and class histogram. | full stage, object fields | partly | Pieces exist as `info`, `threads`, `histogram`, `report`; no combined report, no system properties. |
| Top Components `org.eclipse.mat.api:top_components` | Run Report | A component report for each class loader above 1% of the heap. | full stage, class loader names, object fields | not yet | |
| Compare Snapshots `org.eclipse.mat.api:compare` | Batch only | A histogram comparison of two dumps. | two dumps, graph stage | done | `verne diff --format json` (or table). |
| Leak Suspects by Snapshot Comparison `org.eclipse.mat.api:suspects2` | Batch only | Growth-based suspects plus an overview comparison. | two dumps, full stage | partly | `verne report --baseline`; without the overview comparison (see `comparison_report`). |
| Heap Dump Overview comparison `org.eclipse.mat.api:overview2` | Batch only | The overview report run on two dumps side by side. | two dumps | partly | `verne diff` (histogram) and `verne diff --threads` (threads matched by name); no system properties or overview comparison. |
| Single Query `org.eclipse.mat.api:query` | Batch only | Runs one command line query and writes its result as a report. | reports | partly | Each verne command already runs one query from the command line; output is table or JSON, not HTML. |
| Export HPROF `org.eclipse.mat.hprof:export` | Batch only | Runs Export Snapshot from the command line (redact, map file, compress). | HPROF writer | not yet | |

## Views and UI features

The queries behind these views are listed above; these rows are the view-level features.

| MAT name | Category | What it answers | Needs | verne today | Notes |
|---|---|---|---|---|---|
| Overview pane | Heap editor tab | First page of a dump: details, biggest objects chart, links to the main actions and reports. | graph stage, full stage | done | The app's Overview: the heap's figures, a pie of the biggest objects, links to the views to go on with, and the dump, index and JVM facts; `info`. |
| Histogram: group by class loader / superclass / package | Histogram toolbar | The histogram regrouped by loader, superclass or package. | graph stage, class loader names | done | `histogram --group-by loader|superclass|package` and the app's Histogram. |
| Histogram: retained size column | Histogram toolbar > Calculate retained size | Retained size per class (the objects all its instances keep alive together), as a quick lower bound or precisely. | full stage | partly | `histogram` with the full stage, and the app's histogram, show the lower bound (MAT's minimum retained size, its default `>=` figure), for any grouping and set; the precise size of a set is `retained` (the app's Retained set view). |
| Histogram: list instances of a row | Histogram context menu > List objects | The instances of a class, expandable. | graph stage | done | `instances <class>` (with subclasses, largest first, paged) and the app's Instances view (Enter or Ctrl+I on a class row). |
| Filter row (regex and numeric ranges) | All tables and trees | Only rows whose columns match a regex or a numeric condition. | none | partly | `histogram --filter <regex> --min-objects --min-retained`; not yet on `dominators` or `instances`. In the app, the view's filter (Ctrl+F), a substring or regex in the Histogram; no numeric ranges there. |
| Quick search on typing | All tables and trees | Highlights rows matching the typed text. | none | not yet | App only. |
| Sort by any column | All tables and trees | Reorders rows. | none | done | The app sorts every table by its headers. On the command line `histogram` sorts by count, shallow or retained, other commands have a fixed order, and `verne sql` has ORDER BY. |
| Calculate totals | Tree context menu | Sums of the visible rows of a tree level. | none | not yet | |
| Show as Histogram | Result context menu | Turns any object list result into a class histogram. | graph stage | partly | Any list of ids or addresses can be piped into `histogram --ids-from -`; no command writes such lists directly yet. |
| Inspector view | Window > Inspector | Selected object's class, loader, sizes, GC root status, fields, statics, class hierarchy and value. | graph stage, object fields | done | `inspect`, and the app's object panel (class, address, sizes, GC root, fields, references). |
| Find object by address | Toolbar / menu | Opens the object at a given address. | graph stage | done | `inspect`, `refs`, `path` accept `0x` addresses; the app's go-to box (Ctrl+K) takes an id, an address or a class. |
| Copy > Address / Class Name / Value | Object context menu | Copies an object's address, class name or label to the clipboard. | none | partly | The app's row menu: "Copy address", "Copy class name", "Copy cell" (Ctrl+C) and "Copy row as text"; the object panel copies the address. No action copies an object's label on its own. |
| Copy > OQL Query | Object context menu | Copies an OQL statement that selects the chosen objects. | OQL engine | not yet | Its SQL counterpart, "copy as SQL", is not built yet. |
| Save Value To File | Object context menu | Writes a string's or primitive array's contents to a file. | object fields | not yet | `inspect` shows the first elements only. |
| OQL studio | Toolbar > OQL | Editor to type and run OQL with syntax colors, content assist, and results as tables. | OQL engine | partly | The app's SQL view, with SQL for OQL: an editor (Ctrl+Enter runs), a side list of the tables, functions and example queries that inserts them, results streamed into a sortable table, Cancel. No syntax colors or content assist. `verne sql` and `verne schema` on the command line. |
| Thread overview view | Toolbar > thread overview | Thread table with expandable stacks and locals. | graph stage, full stage | partly | `threads` and the app's Threads view (stacks and what each frame holds); not MAT's state, priority, daemon and context loader columns. |
| Dominator tree view | Toolbar | Lazy tree of the whole heap by retained size, with grouping. | full stage | done | `dominators` and the app's Dominator tree. |
| Leak suspects in the UI | Getting started wizard, toolbar | The leak suspects report opened inside the tool. | full stage | done | The app's leak report. |
| Compare Basket | Window > Compare Basket | Collects result tables from one or more dumps and compares them. | two dumps, desktop app | not yet | No basket of result tables. The app's "Compare with another dump" gives three fixed comparisons (Histogram difference, Dominator tree difference, Thread difference); from the command line, `verne sql --attach` and `verne diff` compare. |
| Histogram: compare to another heap dump | Histogram toolbar | Class histogram differences against another open dump. | two dumps, graph stage | done | The app's Histogram difference view, after "Compare with another dump" (not in the browser build); `verne diff` on the command line. |
| Heap Dump History | Window > Heap Dump History | Recently opened dumps; reopen, delete index files or the dump. | none | partly | The app's start screen lists the dumps opened before and reopens them; `cache ls`, `cache rm`, `cache gc` manage indexes. Deleting an index or a dump from the app: not yet. |
| Heap Dump Details | Window > Heap Dump Details | Short facts about the current dump. | graph stage | done | `info`, the app's Overview. |
| Navigation History | Window > Navigation History | Tree of the queries run in this session, to revisit results. | none | partly | The app's Back and Forward (Alt+Left, Alt+Right) walk the tabs and objects shown; no tree of the session to pick from. |
| Notes | Window > Notes | Free text notes kept with a dump. | none | not yet | App only. |
| Query Browser and search | Toolbar, Ctrl+Q | Browse and search all queries by name and description, run with arguments. | none | partly | `verne --help` lists the commands; the app's sidebar lists its views. No search by description. |
| Query history | Ctrl+H | Rerun previous queries. | none | not yet | |
| Icon Assist | Help menu | Explains the icons used in result trees. | none | out of scope | MAT GUI help aid. |
| Export to HTML / CSV / TXT | Result toolbar | Saves the current table or tree. | none | partly | Every command prints a table (text) or JSON, `verne sql` also CSV; the app copies a row, or the leak report, as text. No HTML, no saving from the app. |
| Open Source File | Class context menu | Opens the Java source of a class in the Eclipse IDE. | IDE | out of scope | Needs an IDE workspace. |
| Acquire Heap Dump (HotSpot jmap / jcmd) | File > Acquire Heap Dump | Lists local JVMs and triggers an HPROF dump, then opens it. | JVM attach | not yet | |
| Acquire Heap Dump (IBM Attach API providers) | File > Acquire Heap Dump | Triggers IBM/OpenJ9 dumps through the attach API, directly or via a helper JVM. | JVM attach | out of scope | IBM dump formats. |
| Memory Analyzer Diagnostics | Help menu | Dumps MAT's own threads or heap. | none | out of scope | Self-diagnostics of the MAT process. |
| Open a Sample Heap Dump | Help / cheat sheets | Opens a bundled example dump. | none | out of scope | Tutorial content. |
| Getting started wizard | After opening a dump | Offers the leak suspects, components or resume choice. | none | partly | The app opens the Overview, whose links lead on; the Leak report is a view in the sidebar. |

## Object labels (name resolvers)

MAT shows a short label next to each object ("class specific name"); labels also drive Group By
Value, Find Strings and the reports. Resolvers registered in the `api` plugin unless noted.

| MAT name | Category | What it answers | Needs | verne today | Notes |
|---|---|---|---|---|---|
| String label | Name resolver | The text of a `String`. | object fields | done | `inspect` and labels of strings. |
| StringBuilder / StringBuffer label | Name resolver | The text held by a string builder. | object fields | done | Labels (`Labeler`), shown in `collection`; not yet in the other commands' briefs. |
| Thread label | Name resolver | A thread's name. | object fields | done | `threads`, `inspect`. |
| ThreadGroup label | Name resolver | A thread group's name. | object fields | done | Labels, shown in `collection`. |
| Boxed values, LongAdder, DoubleAdder | Name resolver | The numeric value. | object fields | partly | Labels of the boxed types, `AtomicInteger`, `AtomicLong`, `AtomicBoolean`; not `LongAdder` or `DoubleAdder`. |
| char[] and byte[] label | Name resolver | The array's contents as text. | object fields | done | Labels, shown in `collection`; `inspect` shows first elements. |
| URL / URI label | Name resolver | The URL or URI text. | object fields | partly | Labels of `URL`; not `URI`. |
| Reflection labels (Field, Method, Constructor, MemberName, Module) | Name resolver | The member or module being described. | object fields | not yet | |
| Class type and StackTraceElement labels | Name resolver | Type name; class, method, file and line. | object fields | done | Labels, shown in `collection`. |
| Enum label | Name resolver | The constant's name. | object fields | done | Labels, shown in `collection`. |
| Locale labels (JDK, sun, ICU) | Name resolver | The locale tag. | object fields | not yet | |
| BigInteger / BigDecimal labels | Name resolver | The number. | object fields | not yet | |
| Network labels (InetAddress, Inet6Address, InetSocketAddress, their holders, SocketChannel) | Name resolver | Host, address and port. | object fields | not yet | |
| External data label | Name resolver | A short description of an externally held buffer object. | object fields | not yet | |
| Stack frame label | Name resolver | Method and line of a stack frame pseudo-object. | stack frames as objects | not yet | verne shows frames in `threads`, not as objects. |
| Jetty and WildFly class loader labels | Name resolver | The web application or module a loader belongs to. | object fields, class loader names | not yet | |
| Jetty request resolver | Request resolver | The HTTP request a thread was serving, in thread details. | object fields | not yet | |
| Eclipse / Equinox class loader and SWT labels | Name resolver | Bundle name of a loader; RGB, Point, Rectangle values; OSGi version. | object fields | out of scope | Eclipse specific. |
| JRuby script and stack resolvers (`jruby.resolver` plugin) | Request resolver | The Ruby script and Ruby-level stack of a JRuby thread. | object fields | out of scope | JRuby specific. |
| DTFJ thread details resolver (`dtfj` plugin) | Thread resolver | Native thread details from IBM system dumps. | DTFJ | out of scope | IBM dumps only. |
| Collection extractors | Collection extractor provider | How to read size, capacity and entries of JDK collections; used by the collection queries. | object fields, collection layouts | done | The JDK's collections (`verne_engine::known_collections`), in MAT's order; IBM, MAT-internal, Eclipse and SAP extractors: not yet. MAT's quirks are kept: a size field of type `long` is cut to 32 bits, and an `ArrayDeque` whose tail is 0 reads as empty. Three deliberate differences: `ImmutableCollections$Map1` is a one-entry map (MAT: no content, so it is missing from MAT's collection queries), and a `ConcurrentHashMap`'s size is `baseCount` plus its counter cells, at least 0, as `size()` gives it (MAT reads `baseCount` alone, which is wrong once threads contended on the map: a map emptied that way can show 95 entries and a collision ratio of 1 with an empty table); and a `LinkedList`'s null elements are members (address 0), as the array-backed lists' null slots are, so it lists exactly `size` members (MAT's list leaves them out; the concurrent linked queues still skip null items, which their unlinked nodes hold). |

## OQL

MAT's OQL is a SQL-like language over heap objects. verne has no OQL; `verne sql` answers SQL
over tables of the index (objects, classes, references, GC roots, threads, frames, statics;
`docs/sql-schema.md`) with table functions for graph navigation, and functions that read an
object's fields, an array's elements and a collection's entries.

| MAT name | Category | What it answers | Needs | verne today | Notes |
|---|---|---|---|---|---|
| SELECT with columns, DISTINCT, AS RETAINED SET, OBJECTS | OQL | Which objects or values to return, optionally their retained set. | OQL engine | partly | `verne sql`: SELECT, DISTINCT; a retained set is `dominated(id)` (or a `dom_pos` range). No OBJECTS view (results are tables). |
| FROM class name, regex, INSTANCEOF, addresses, object ids, subqueries | OQL | Which objects to start from. | OQL engine | partly | `verne sql`: `instances_of(name, include_subclasses)`, a regex on `classes.name` joined to `objects`, `address_to_id('0x...')`, ids, subqueries. |
| WHERE with comparisons, LIKE, IN, logical operators | OQL | Which objects to keep. | OQL engine, object fields | done | `verne sql`, on index columns (ids, classes, sizes, reachability, dominators) and on field values (`field_value`, `field_long`, `field_ref`, `string_value`). |
| UNION | OQL | Concatenates query results. | OQL engine | done | `verne sql` (UNION, UNION ALL). |
| Property accessors (fields, bean properties, `@` attributes such as sizes, ids, class, GC root info) | OQL | Values of objects in expressions. | OQL engine, object fields | partly | `verne sql`: the `@` attributes are columns (`shallow_size`, `retained_size`, `id`, `address`, `class_id`, `gc_roots`); static field values are in `static_fields`; instance fields through `field_ref(id, path)`, `field_value(id, path)` and `fields(id)`. Bean properties: not yet. |
| Array and collection access, subarrays | OQL | Elements of arrays and collections in expressions. | OQL engine, object fields, collection layouts | partly | `verne sql`: `array_elements(id)`, `collection_entries(id)` and `array_length(id)`, for one object per call (table functions); a subarray is a WHERE on `index`. No element access inside an expression. |
| Built-in functions (text of object, dominators, referrers, referees, class of, dominator of, and others) | OQL | Graph navigation and conversions in expressions. | OQL engine, full stage | done | `verne sql`: `dominated`, `dominator_children`, `referrers`, `referents`, `path_to_root`, `object_class`, `class_name`, `dominator_id`; the text of an object is `label(id)` or `string_value(id)`. |
| Results as object list, table, or histogram | OQL | How to view the result. | OQL engine | partly | `verne sql`: tables (and JSON, NDJSON, CSV); a histogram is a GROUP BY; the app's SQL view opens a row with an `id` column in the object panel. No object list tree. |

## Retained sizes

| MAT name | Category | What it answers | Needs | verne today | Notes |
|---|---|---|---|---|---|
| Retained size per object | Concept, every result | Bytes freed if the object were gone. | full stage | done | Matches MAT 1.17 exactly on a 46M-object dump. |
| Calculate Precise Retained Size (rows, groups, object sets) | Result context menu | Exact combined retained size of all objects in a row or group. | full stage, retained set of sets | partly | `retained <selectors>` gives the precise size of any set (a row is `--class`), and the app's Retained set view from a row's menu; not as a column of other results. |
| Calculate Minimum Retained Size (quick approx.) | Result context menu | A fast lower bound of a group's retained size. | full stage | done | Stored per class in the full stage (the sum over instances no other instance of the class dominates) and shown by `histogram` and the app's Histogram; for package, loader and superclass groups and any set, `histogram` computes the same lower bound. |
| Retained object count | Concept | How many objects an object keeps alive. | full stage | done | Stored per object in the full stage. |

## Preferences and parse options that change results

| MAT name | Category | What it answers | Needs | verne today | Notes |
|---|---|---|---|---|---|
| Keep unreachable objects (`-keep_unreachable_objects`) | Preferences > Memory Analyzer; batch | Analyses unreachable objects as if they were alive instead of dropping them. | full stage | not yet | The graph-stage histogram counts all objects, but dominators and reports are for reachable objects only. |
| Bytes display (B, KB, MB, GB, smart) | Preferences > Memory Analyzer | Units of sizes in results. | none | partly | The app's menu switches sizes between exact bytes and binary units; the command line prints one fixed format. No choice of one unit. |
| Expanded entries in tables and trees | Preferences > Memory Analyzer | How many rows appear before "more". | none | partly | `--limit` and paging options. |
| Discard objects (ratio, pattern, offset, seed) | Preferences > Memory Analyzer / HPROF; batch | Drops a sample of objects so a huge dump fits in memory. | none | out of scope | verne has no object-count limit that needs sampling. |
| HPROF parser strictness (strict, warning, permissive) | Preferences > HPROF Parser | What to do when the file breaks the format. | none | not yet | verne has one fixed behavior. |
| HPROF additional class references | Preferences > HPROF Parser | Adds extra references from class objects (for example to constant pool objects). | graph stage | not yet | |
| Stack frames as pseudo-objects, methods as pseudo-classes | Preferences > HPROF Parser | Models frames and methods as heap objects so they appear in paths and dominators. | graph stage | not yet | verne attributes locals to threads and frames without pseudo-objects. |
| Snapshot identifier (`-snapshot_identifier`) | Batch; open dialog | Which heap dump to use when a file holds several. | graph stage | not yet | |
| Hide getting started wizard, welcome screen, query help | Preferences > Memory Analyzer | GUI behavior. | none | out of scope | MAT GUI only. |
| DTFJ parser preferences | Preferences > IBM DTFJ | Options of the IBM dump parser. | DTFJ | out of scope | IBM dumps only. |

## Batch mode (`ParseHeapDump.sh`)

| MAT name | Category | What it answers | Needs | verne today | Notes |
|---|---|---|---|---|---|
| Parse a dump and keep the index files | Batch | Builds the index once so later opens are fast. | graph stage, full stage | done | `index` (`--full`), reused by every command; `cache` manages the files. |
| Run reports while parsing (suspects, overview, top components) | Batch | Writes report archives without a GUI. | full stage | partly | `report` runs the leak report; no overview or top components report. |
| Report output formats (HTML zip, CSV, text) and options (`-format`, `-limit`, ...) | Batch | Chooses renderer and trimming of report tables. | none | partly | Table or JSON output, limits per command; no HTML or CSV. |
| Two-dump reports (`-snapshot2`, `-baseline`) | Batch | Comparison reports from the command line. | two dumps | partly | `verne diff <baseline> <dump>` and `verne report <dump> --baseline <older>`; see the rows of `compare`, `suspects2` and `overview2`. |
| Single query report (`-command=...`) | Batch | One query's result as a report. | none | partly | See Single Query report. |
| Export with redaction (`-redact`, `-map`, compress) | Batch | A shareable HPROF copy with sensitive data removed or names obfuscated. | HPROF writer | not yet | |

## Out of scope

| Item | Reason |
|---|---|
| IBM system dumps, PHD, javacores through DTFJ (`dtfj`, `ibmdumps` plugins), DTFJ thread resolver and preferences | verne reads HPROF only. |
| IBM/OpenJ9 dump acquisition providers | They produce IBM formats verne does not read. |
| Equinox Bundle Explorer, Leaking Bundles, Eclipse/Equinox/SWT name resolvers | Eclipse/OSGi runtime specific; a small audience. |
| JRuby resolvers | JRuby specific. |
| Open Source File | Needs an Eclipse IDE workspace. |
| Discard options | A workaround for MAT's memory and object-count limits, which verne does not share. |
| Memory Analyzer Diagnostics, sample dumps, Icon Assist, welcome/wizard/help-popup preferences | Features of the MAT application itself, not of dump analysis. |

## Defaults worth matching

- Path To GC Roots and Merge Shortest Paths (`path2gc`, `merge_shortest_paths`), when run
  without a menu variant, exclude these fields: `java.lang.ref.WeakReference:referent`,
  `java.lang.ref.SoftReference:referent`, `java.lang.ref.PhantomReference:referent`,
  `java.lang.ref.Finalizer:unfinalized`, `java.lang.Runtime:<Unfinalized>`. A class name in an
  exclude is a regular expression and matches subclasses; with no field names all of the class's
  references are excluded. An edge is skipped only when every reference from the referrer to the
  next object goes through excluded fields. Class objects are checked too, against their static
  fields, so `Finalizer.unfinalized` (static) is excluded when the referrer is the `Finalizer`
  class object. The menu variants use other lists (for example "exclude all phantom/weak/soft etc.
  references" uses `java.lang.ref.Reference:referent`, which also covers final references).
- Leak suspects (`leakhunter`, `find_leaks`) exclude `java.lang.ref.Reference:referent`,
  `java.lang.ref.Finalizer:unfinalized` and `java.lang.Runtime:<Unfinalized>` when finding paths,
  use a 10% threshold (`find_leaks`: 20%), and skip `java.*`, `javax.*`, `com.sun.*`, `sun.*`,
  `jdk.*` classes when describing a suspect.
