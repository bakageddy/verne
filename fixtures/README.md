# Fixture heap dumps

Java 21 programs that build an object graph with exactly known contents, dump their own heap,
and write an `expected.json` describing what they built. The Rust tests compare parser, graph,
dominator tree and retained-set results against these files.

```
just fixtures                      # all variants, then check every dump
just fixtures --variants=g1,zgc    # a subset
just fixtures --no-check           # skip the Java-side check
just fixtures --scenarios=collections  # only the collections scenario
```

The recipe runs `java fixtures/Generate.java` from the repo root (single-file launcher, no
build tool). It takes about 10 to 40 seconds for all variants, depending on machine load.
Output goes to `target/fixtures/`:

| File | Content |
|---|---|
| `graph-<variant>.hprof` | the dump (about 30 MB each) |
| `graph-<variant>.expected.json` | what the dump must contain |
| `fixtures.json` | manifest: variants produced, skipped or failed, flags, dump sizes |
| `work/graph-<variant>.log`, `.check.log`, `.version.txt` | JVM output, checker output, `java -version` |
| `classes/{app,plugin,check}` | compiled classes |

Counts and relations in `expected.json` are identical on every run and across variants, except
where a variant says otherwise (see "Variants"). Byte sizes are never asserted: they depend on
JVM flags and are checked against MAT separately.

## Layout

| Path | What |
|---|---|
| `Generate.java` | driver: compiles, launches one JVM per variant, then the checker |
| `src/fixture/` | the scenario. `Main` builds the graph (`Builders`), parks the workers, calls `HotSpotDiagnosticMXBean.dumpHeap` |
| `src/fixturegen/` | `Spec` (all sizes and ids), `ExpectedWriter` (writes expected.json after the dump), `Json` |
| `plugin/` | classes for the second class loader; compiled separately and **not** on the app class path |
| `check/fixturecheck/` | independent checker: its own HPROF reader, MAT-style graph, Semi-NCA dominators |

All scenario classes are in package `fixture` (and `fixture.plugin`). Every fixture class has an
`int id` field, so a test names an object as (class, id). No lambdas or indy string concatenation
are used, so no hidden classes with `fixture.*` names appear.

## Scenario `graph`

Every structure hangs off its own static field of `fixture.Roots`.

| # | Root(s) | Content |
|---|---|---|
| 2 | `ITEMS` | `java.util.LinkedList` of 10,000 `fixture.Item` (id = index, `byte[64]` filled with `(byte) id`) |
| 3 | `DLIST` | `fixture.DList` id 1 with `head` and `tail` of 100,000 `fixture.DNode` (ids 0..99999, prev/next). Every DNode's idom is the DList |
| 4 | `MAP` | `HashMap<String, fixture.Value>`, 50,000 entries, key `"key-<i>"`, Value id i, payload i*31; table length 131,072 |
| 5 | `SHARED_OWNER` | DomNode 101 -> 102 -> 103 -> 105 and 101 -> 104 -> 105: 105 is shared by two holders, idom 101 |
| 5 | `DIAMOND_TOP` | 201 -> 202, 203 -> 204 -> 205 |
| 5 | `CHAIN_HEAD` | 10,000 `fixture.ChainNode`, ids 0..9999; idom(i) = i - 1 |
| 5 | `CYCLE1_ENTRY` | 301 -> 302 -> 303 -> 301 entered only at 301 |
| 5 | `CYCLE2_ENTRY` | 401 -> 402 -> 403 -> 401; 401 held by this static, 402 by a local variable of worker 1, so 401 and 402 are dominated by the virtual root |
| 6 | `WEAK_STRONG`, `SOFT_STRONG`, `PHANTOM_STRONG` | references to RefTarget 1, 3, 5, which `REF_STRONG_HOLDER` (Object[3]) also holds |
| 6 | `WEAK_ONLY`, `SOFT_ONLY`, `PHANTOM_ONLY` | references to RefTarget 2, 4, 6, held only through the reference |
| 7 | (threads) | `fixture-worker-1..3` (`fixture.WorkerThread`, daemon) parked on `RELEASE` (CountDownLatch). Locals: worker 1 `outer1` [Local 11], `inner1` [Local 12, 13, DomNode 402]; worker 2 `outer2` [Local 21, 22, Monitor 1, inside `synchronized (monitor)`]; worker 3 `outer3` [Local 31, 32, 33] |
| 8 | `LONGS` | `long[1_000_000]`, element i = i |
| 8 | `SPARSE` | `Object[100_000]`, even slot i holds `fixture.ArrayElem` id i, odd slots null |
| 8 | `EMPTY_INTS`, `EMPTY_OBJECTS`, `GRID` | `int[0]`, `Object[0]`, `int[3][5]` (value r*10+c) |
| 8 | `BOOLEANS` .. `DOUBLES` | one array per primitive type, lengths 3, 5, 7, 11, 13, 17, 19, 23; element i = i (booleans: i odd; chars: 'A'+i) |
| 9 | `SAME_STRINGS` | `String[1000]`, 1,000 distinct String objects with 1,000 distinct value arrays, all `"verne-same-content"` |
| 9 | `LATIN1`, `UTF16`, `SUPPLEMENTARY`, `EMPTY_STRING` | `"Grüße aus Köln, ½ café"` (LATIN1 coder), Tamil + Japanese (UTF16 coder), a string with U+1F600, `""` |
| 10 | `BASE`, `MIDDLE`, `LEAF` | `Base` <- `Middle` <- `Leaf`: each level declares all eight primitive types, an Object field and `int shadow` (shadowed at every level). `Leaf` has static fields of every type; interface `fixture.Constants` has `ANSWER`, `BIG`, `NAME` and a non-constant `MARKER` |
| 11 | `DUP_APP`, `PLUGIN` | `fixture.plugin.PluginObject` id 1 from URLClassLoader `"fixture-plugin"` (parent: platform loader). **Two classes named `fixture.DupName`**: app loader (id 1, fields `id`) and plugin loader (id 2, fields `id`, `pluginOnly`) |
| 12 | (none) | 1,000 `fixture.Garbage` in an unreachable ring (ids 0..999) and 1,000 single ones (ids 1000..1999) |

## Scenario `collections`

`collfixture.Main` builds 108 structures, each in one slot of the static `Object[]
collfixture.Roots.ALL`, dumps its heap (live), then writes
`collections-<variant>.expected.json` (format `verne-fixture-collections/1`), reading every
structure back by reflection (so sizes, capacities and table slots are the JVM's, not
assumed). It runs on `g1` and `nocoops` only: nothing in it depends on the collector. It has
no separate checker.

| Slots | Content |
|---|---|
| 0-20 | lists and queues: `ArrayList` (empty with default and zero capacity, 1, 10, 11, 100, 100 trimmed, with nulls), `LinkedList` with nulls, `Vector`, `Stack`, `LinkedList` (empty, 3, 50), `ArrayDeque` (empty, 5, wrapped), `PriorityQueue`, `CopyOnWriteArrayList` (empty, 4), `Arrays.asList` |
| 21-40 | maps: `HashMap` (empty with no table yet, capacity 64, cleared, 1, 12 and 13 around the resize, a null key, 20 keys in 4 buckets, 100 in 10 tree bins), `LinkedHashMap` (insertion and access order), `Hashtable`, `Properties` (over a `ConcurrentHashMap`), `ConcurrentHashMap` (empty, 20, 100 in 10 tree bins), `TreeMap` (empty, 25), `IdentityHashMap`, `WeakHashMap` |
| 41-46 | sets: `HashSet`, `LinkedHashSet`, `TreeSet`, `CopyOnWriteArraySet`, `ConcurrentHashMap.newKeySet()` |
| 47-57 | immutables: `List.of` and `Set.of` of 0, 1, 2 and 5 elements, `Map.of` of 0, 1 and 3 entries |
| 58-62 | `Collections.unmodifiable*`, `synchronized*` and `checked*` wrappers |
| 63-68 | object arrays of known length and non-null slots |
| 69-78 | primitive arrays, some with one value throughout |
| 79-83 | strings: 20 sharing one value array, 30 equal texts with their own arrays, UTF-16 ones, 3 of 300 characters, 12 for a regular expression search |
| 84-106 | objects with a class-specific label: `StringBuilder`, `StringBuffer`, boxed primitives, atomics, an enum constant, a `Class`, a `Thread`, a `ThreadGroup`, a `URL`, a `File`, `StackTraceElement`s, `char[]` and `byte[]` |
| 107 | a `ConcurrentHashMap` that 8 threads fill with 40,000 keys and empty down to 800 at once, so that part of its count is likely in counter cells (`counter_cells` in `expected.json` says whether it is) |

`Colliding` keys (`collfixture.Colliding`, an `id` and a chosen hash) make the collisions
exact. The system property `verne.fixture.property` is set before the dump; `expected.json`
lists every system property (`system_properties`).

## Variants

All variants add `-Xmx256m -Xms64m`. One more, `g1-grow`, is built only when named
(`just fixtures --out=target/fixtures-pair --variants=g1,g1-grow`): g1 with 5,000 more items in
`ITEMS` (ids 10000 to 14999, property `fixture.extraItems`), the newer dump of a pair with a
known difference for the comparison tests (`crates/verne-engine/tests/compare_fixtures.rs`).

| Variant | Flags | `dumpHeap(live)` | Notes |
|---|---|---|---|
| `g1` | `-XX:+UseG1GC` | true | |
| `serial` | `-XX:+UseSerialGC` | true | |
| `parallel` | `-XX:+UseParallelGC` | true | |
| `nocoops` | G1, `-XX:-UseCompressedOops` | true | 8-byte references in the heap (HPROF ids are 8 bytes in every variant) |
| `align16` | G1, `-XX:ObjectAlignmentInBytes=16` | true | |
| `zgc` | `-XX:+UseZGC -XX:-ZGenerational` | true | very different address layout |
| `zgc-gen` | `-XX:+UseZGC -XX:+ZGenerational` | true | generational ZGC (JDK 21 has both modes) |
| `shenandoah` | `-XX:+UseShenandoahGC` | true | Shenandoah clears **all** soft references on a requested GC, so RefTarget 4 is gone too |
| `epsilon` | `-XX:+UnlockExperimentalVMOptions -XX:+UseEpsilonGC` | false | no collector: garbage and weak/phantom-only referents are in the file |

Why `live = true` for every collecting GC: the dump is then preceded by a full collection, so
its content is deterministic. With `live = false` under a real collector, how much garbage is
still in the heap depends on when the last GC ran. Consequences, recorded in each file's
`dump` section:

- live variants: no `fixture.Garbage`; `WEAK_ONLY` and `PHANTOM_ONLY` have a null referent and
  RefTargets 2 and 6 are gone; `SOFT_ONLY` keeps RefTarget 4 (except `shenandoah`).
- `epsilon`: all 2,000 Garbage objects are in the file and unreachable; all six RefTargets are
  present.

`expected.json` records `jvm.flags`, `jvm.input_arguments` and `jvm.java_version_output`.
A variant whose flags the JVM rejects is reported as `skipped` in `fixtures.json`.

## `expected.json`

Top-level keys:

| Key | Content |
|---|---|
| `format`, `scenario`, `variant`, `dump_file` | identification (`verne-fixture-expected/1`) |
| `jvm` | flags, `java -version` output, GC beans, `UseCompressedOops`, `ObjectAlignmentInBytes` |
| `dump` | `live`, `garbage_in_dump`, `weak_and_phantom_only_referents_in_dump`, `soft_only_referent_in_dump` |
| `selectors` | how objects are named (below) |
| `loaders` | `app` and `plugin` loader, by loader class (and `ClassLoader.name`) |
| `classes` | every `fixture.*` class in the dump (exact set): `classes` (number of classes with that name), `instances_in_dump`, `reachable_instances`, `loader`, or `per_loader` for `fixture.DupName` |
| `roots` | keyed `fixture.Roots.<FIELD>`: `class`, `id`, `length`, `size`, `values`, string `value` and `coder`, `referent`, `idom`, `retained_objects`, `retained_by_class` |
| `dominators` | list of `{name, select, idom, retained_objects}` |
| `threads` | per worker: name, class, id, daemon, and `fixture_frames_top_down`: each `fixture.*` frame's method and the exact set of `fixture.*` objects that are Java-frame roots of that frame |
| `statics` | `fixture.Leaf` and `fixture.Constants`: each field's `type` and `value` (floats and doubles also as `bits`, chars also as `code`) |
| `instances` | every field of the `Leaf` instance, with the class that declares it |
| `garbage` | ring and single id ranges, `in_dump`, `reachable` (always 0) |

Selectors: `{"class": C, "id": N}`, `{"class": C, "id_range": [A, B], "id_step": S}`,
`{"static": "fixture.Roots.FIELD"}`. An `idom` is one of
`{"kind": "object", "class": C, "id": N}` (or `"id_offset": -1`, relative to the selected
object's id), `{"kind": "class", "class": C}` (the `java.lang.Class` object),
`{"kind": "static", "field": F}` or `{"kind": "root"}` (the virtual root).

## Graph semantics (MAT's, checked against MAT 1.17)

- A virtual root points at every GC root. Edges: every reference field (including
  `Reference.referent`), instance -> its class, array -> its array class, class -> super class,
  class loader and static reference fields.
- Java-frame roots are edges **from their thread object**, not from the virtual root (checked
  against MAT). The checker treats JNI-local, native-stack and thread-block roots the same way;
  that part is not checked against MAT, because these dumps contain only Java-frame roots and
  one JNI-local root. So `fixture.Local` and `fixture.Monitor` are dominated by
  their `fixture.WorkerThread`, and objects referenced from a static and from a stack (cycle 2)
  are dominated by the virtual root.
- Objects referenced only from a `fixture.Roots` static are dominated by the `fixture.Roots`
  class object.
- Unreachable objects are excluded from dominators and retained sets.

## Things the Rust side should know (found while building these)

- HotSpot writes a synthetic static field `<resolved_references>` (an `Object[]` of resolved
  constant-pool entries, such as interned string literals) for most classes.
- A `String` with the UTF16 coder stores its `byte[]` in the JVM's native byte order
  (little-endian on x86_64 and aarch64), unlike the big-endian HPROF arrays around it.
- `fixture.WorkerThread[]` (the array in `Main.main`'s frame) is a `fixture.*` class too, so
  array classes must be expected in class listings.
- References cleared by the dump's GC can still be on the JVM's reference pending list: a JNI
  global root points at the head, and the list is linked through `Reference.discovered`. Their
  dominators are therefore not fixed, and `expected.json` makes no dominator claim for cleared
  references.
- Two loaded classes share the name `fixture.DupName`, with different field layouts: key
  classes by class id, not by name.
- MAT reports one object more than the HPROF file contains (422,142 against 422,141 for `g1`).
  Its unreachable count matched exactly (2,389 for `g1`, 111,554 for `epsilon`).

## Checker

`check/fixturecheck/HprofCheck.java` checks each dump against its `expected.json` with its own
HPROF reader and Semi-NCA dominators (about 320,000 assertions per dump, around 2 seconds).
It also walks each structure (list order and ids, map entries, prev/next links, array slots,
the garbage ring). It does not share code with the Rust engine: it is a second opinion, and
the generator fails if a dump does not match its expectations.
