package fixturegen;

import static fixturegen.Json.arr;
import static fixturegen.Json.obj;

import com.sun.management.HotSpotDiagnosticMXBean;
import java.lang.management.GarbageCollectorMXBean;
import java.lang.management.ManagementFactory;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;

/**
 * Writes {@code <scenario>-<variant>.expected.json}. Runs in the fixture JVM after the dump is
 * written, and derives everything from {@link Spec} and the dump mode, never from the heap.
 * The format is described in fixtures/README.md.
 */
public final class ExpectedWriter {
    private ExpectedWriter() {}

    public static final String FORMAT = "verne-fixture-expected/1";
    private static final String APP = "app";
    private static final String PLUGIN = "plugin";
    private static final String R = "fixture.Roots.";

    public static void write(Path out, Path dump, String variant, boolean live,
            boolean softCleared, List<String> flags, Path versionFile) throws Exception {
        // With no collection before the dump (epsilon, live=false) everything ever allocated
        // is in the file. With live=true the dump follows a full GC: garbage is gone, and weak
        // and phantom referents with no strong path are cleared.
        boolean collected = live;
        // Shenandoah clears all soft references on any requested GC, including the dump's.
        boolean softOnlyPresent = !(collected && softCleared);

        Map<String, Object> root = obj();
        root.put("format", FORMAT);
        root.put("scenario", Spec.SCENARIO);
        root.put("variant", variant);
        root.put("dump_file", dump.getFileName().toString());
        root.put("jvm", jvm(flags, versionFile));
        root.put("dump", obj(
                "live", live,
                "garbage_in_dump", !collected,
                "weak_and_phantom_only_referents_in_dump", !collected,
                "soft_only_referent_in_dump", softOnlyPresent,
                "notes", arr(
                        "Counts and relations only; byte sizes depend on JVM flags.",
                        "Dominators follow MAT: a virtual root points at every GC root, every"
                                + " reference field (including Reference.referent) is an edge,"
                                + " instances point at their class, classes at their super class,"
                                + " loader and static fields. Unreachable objects are excluded.",
                        "instances_in_dump counts instances of exactly that class (not"
                                + " subclasses; for an array class, its arrays), reachable or"
                                + " not; reachable_instances counts"
                                + " those reachable from GC roots.")));
        root.put("selectors", obj(
                "by_id", "{\"class\": C, \"id\": N}: the instance of class C whose int field"
                        + " 'id' is N",
                "by_id_range", "{\"class\": C, \"id_range\": [A, B], \"id_step\": S}: every"
                        + " instance of C with id = A, A + S, ... <= B (S defaults to 1)",
                "by_static", "{\"static\": \"pkg.Class.FIELD\"}: the object that static field"
                        + " refers to",
                "idom_kinds", obj(
                        "object", "an instance, by class and id; id_offset N means the"
                                + " instance whose id is (own id + N)",
                        "class", "the java.lang.Class object of that class",
                        "static", "the object the named static field refers to",
                        "root", "the virtual root (the object is a GC root, or it is reachable"
                                + " from two GC roots with no common dominator)"),
                "thread_roots", "as in MAT, a Java-frame, JNI-local, native-stack or"
                        + " thread-block root is modelled as an edge from its thread object, not"
                        + " from the virtual root; objects held only by a thread's stack are"
                        + " therefore dominated by that thread's object"));
        root.put("loaders", obj(
                APP, obj("class", "jdk.internal.loader.ClassLoaders$AppClassLoader"),
                PLUGIN, obj("class", "java.net.URLClassLoader",
                        "name", Spec.PLUGIN_LOADER_NAME)));
        root.put("classes", classes(collected, softOnlyPresent));
        root.put("roots", roots(collected, softOnlyPresent));
        root.put("dominators", dominators(collected, softOnlyPresent));
        root.put("threads", threads());
        root.put("statics", statics());
        root.put("instances", instances());
        root.put("garbage", obj(
                "class", "fixture.Garbage",
                "cycle", obj("id_range", arr(0, Spec.GARBAGE_CYCLE - 1),
                        "next", "id + 1, and the last points back to id 0"),
                "single", obj("id_range", arr(Spec.GARBAGE_CYCLE,
                        Spec.GARBAGE_CYCLE + Spec.GARBAGE_SINGLE - 1), "next", null),
                "in_dump", collected ? 0 : Spec.GARBAGE_CYCLE + Spec.GARBAGE_SINGLE,
                "reachable", 0));

        Files.writeString(out, Json.write(root), StandardCharsets.UTF_8);
    }

    private static Map<String, Object> jvm(List<String> flags, Path versionFile) throws Exception {
        HotSpotDiagnosticMXBean hs =
                ManagementFactory.getPlatformMXBean(HotSpotDiagnosticMXBean.class);
        List<Object> gcs = new ArrayList<>();
        for (GarbageCollectorMXBean gc : ManagementFactory.getGarbageCollectorMXBeans()) {
            gcs.add(gc.getName());
        }
        return obj(
                "flags", new ArrayList<Object>(flags),
                "input_arguments",
                new ArrayList<Object>(ManagementFactory.getRuntimeMXBean().getInputArguments()),
                "java_version_output",
                Files.readString(versionFile, StandardCharsets.UTF_8).strip(),
                "java_vm_name", System.getProperty("java.vm.name"),
                "java_vm_version", System.getProperty("java.vm.version"),
                "os_arch", System.getProperty("os.arch"),
                "gc_beans", gcs,
                "UseCompressedOops", Boolean.parseBoolean(
                        hs.getVMOption("UseCompressedOops").getValue()),
                "UseCompressedClassPointers", Boolean.parseBoolean(
                        hs.getVMOption("UseCompressedClassPointers").getValue()),
                "ObjectAlignmentInBytes", Integer.parseInt(
                        hs.getVMOption("ObjectAlignmentInBytes").getValue()));
    }

    // ---- classes ---------------------------------------------------------------------------

    /** Items in the list: Spec.ITEMS plus the grow variant's extra ones (system property). */
    static int items() {
        return Spec.ITEMS + Integer.getInteger("fixture.extraItems", 0);
    }

    private static Map<String, Object> classes(boolean collected, boolean softOnly) {
        Map<String, Object> m = obj();
        cls(m, "fixture.Main", 0);
        cls(m, "fixture.Roots", 0);
        cls(m, "fixture.Builders", 0);
        cls(m, "fixture.Item", items());
        cls(m, "fixture.DList", 1);
        cls(m, "fixture.DNode", Spec.DNODES);
        cls(m, "fixture.Value", Spec.MAP_ENTRIES);
        cls(m, "fixture.DomNode", Spec.DOM_NODES);
        cls(m, "fixture.ChainNode", Spec.CHAIN);
        cls(m, "fixture.RefTarget", (collected ? 3 : 5) + (softOnly ? 1 : 0));
        cls(m, "fixture.WorkerThread", Spec.WORKERS);
        cls(m, "fixture.Local", 8);
        cls(m, "fixture.Monitor", 1);
        cls(m, "fixture.ArrayElem", Spec.SPARSE / 2);
        cls(m, "fixture.Base", 1);
        cls(m, "fixture.Middle", 1);
        cls(m, "fixture.Leaf", 1);
        cls(m, "fixture.Constants", 0);
        cls(m, "fixture.Marker", 5);
        int garbage = collected ? 0 : Spec.GARBAGE_CYCLE + Spec.GARBAGE_SINGLE;
        m.put("fixture.Garbage", obj("classes", 1, "instances_in_dump", garbage,
                "reachable_instances", 0, "loader", APP));
        m.put("fixture.DupName", obj("classes", 2, "instances_in_dump", 2,
                "reachable_instances", 2,
                "per_loader", obj(APP, obj("instances", 1, "ids", arr(Spec.DUP_APP_ID),
                                "instance_fields", arr("id")),
                        PLUGIN, obj("instances", 1, "ids", arr(Spec.DUP_PLUGIN_ID),
                                "instance_fields", arr("id", "pluginOnly")))));
        m.put("fixture.WorkerThread[]", obj("classes", 1, "instances_in_dump", 1,
                "reachable_instances", 1,
                "note", "the array of workers held by a local variable of fixture.Main.main"));
        m.put("fixture.plugin.PluginObject", obj("classes", 1, "instances_in_dump", 1,
                "reachable_instances", 1, "loader", PLUGIN));
        return m;
    }

    private static void cls(Map<String, Object> m, String name, int n) {
        m.put(name, obj("classes", 1, "instances_in_dump", n, "reachable_instances", n,
                "loader", APP));
    }

    // ---- roots -----------------------------------------------------------------------------

    private static Map<String, Object> roots(boolean collected, boolean softOnly) {
        Map<String, Object> m = obj();
        Map<String, Object> rootsClass = idomClass("fixture.Roots");

        m.put(R + "ITEMS", obj("item", 1, "class", "java.util.LinkedList", "size", items(),
                "element", obj("class", "fixture.Item", "id_range", arr(0, items() - 1),
                        "order", "list index == id",
                        "data", "byte[" + Spec.ITEM_BYTES + "], every byte == (byte) id"),
                "idom", rootsClass,
                "retained_objects", 1 + 3 * items(),
                "retained_by_class", obj("java.util.LinkedList", 1,
                        "java.util.LinkedList$Node", items(), "fixture.Item", items(),
                        "byte[]", items())));

        m.put(R + "DLIST", obj("item", 2, "class", "fixture.DList", "id", Spec.DLIST_ID,
                "nodes", Spec.DNODES,
                "head", obj("class", "fixture.DNode", "id", 0),
                "tail", obj("class", "fixture.DNode", "id", Spec.DNODES - 1),
                "links", "node i: prev = i - 1, next = i + 1 (null at the ends)",
                "idom", rootsClass,
                "retained_objects", 1 + Spec.DNODES,
                "retained_by_class", obj("fixture.DList", 1, "fixture.DNode", Spec.DNODES)));

        m.put(R + "MAP", obj("item", 3, "class", "java.util.HashMap", "size", Spec.MAP_ENTRIES,
                "table_length", Spec.MAP_TABLE_LENGTH,
                "entries", "key \"key-<i>\" (no padding) -> fixture.Value id i, payload i * 31,"
                        + " for 0 <= i < " + Spec.MAP_ENTRIES,
                "idom", rootsClass,
                "retained_objects", 2 + 4 * Spec.MAP_ENTRIES,
                "retained_by_class", obj("java.util.HashMap", 1, "java.util.HashMap$Node[]", 1,
                        "java.util.HashMap$Node", Spec.MAP_ENTRIES,
                        "java.lang.String", Spec.MAP_ENTRIES, "byte[]", Spec.MAP_ENTRIES,
                        "fixture.Value", Spec.MAP_ENTRIES)));

        m.put(R + "SHARED_OWNER", shape(4, Spec.SHARED_OWNER, 5, rootsClass));
        m.put(R + "DIAMOND_TOP", shape(4, Spec.DIAMOND_TOP, 5, rootsClass));
        m.put(R + "CHAIN_HEAD", obj("item", 4, "class", "fixture.ChainNode", "id", 0,
                "chain_length", Spec.CHAIN, "links", "node i: next = i + 1 (null at the end)",
                "idom", rootsClass,
                "retained_objects", Spec.CHAIN,
                "retained_by_class", obj("fixture.ChainNode", Spec.CHAIN)));
        m.put(R + "CYCLE1_ENTRY", shape(4, Spec.CYCLE1_A, 3, rootsClass));
        m.put(R + "CYCLE2_ENTRY", shape(4, Spec.CYCLE2_A, 1, idomRoot()));

        m.put(R + "REF_QUEUE", obj("item", 5, "class", "java.lang.ref.ReferenceQueue"));
        ref(m, "WEAK_STRONG", "java.lang.ref.WeakReference", Spec.REF_WEAK_STRONG, true, true);
        ref(m, "WEAK_ONLY", "java.lang.ref.WeakReference", Spec.REF_WEAK_ONLY, false,
                !collected);
        ref(m, "SOFT_STRONG", "java.lang.ref.SoftReference", Spec.REF_SOFT_STRONG, true, true);
        ref(m, "SOFT_ONLY", "java.lang.ref.SoftReference", Spec.REF_SOFT_ONLY, false, softOnly);
        ref(m, "PHANTOM_STRONG", "java.lang.ref.PhantomReference", Spec.REF_PHANTOM_STRONG,
                true, true);
        ref(m, "PHANTOM_ONLY", "java.lang.ref.PhantomReference", Spec.REF_PHANTOM_ONLY, false,
                !collected);
        m.put(R + "REF_STRONG_HOLDER", obj("item", 5, "class", "java.lang.Object[]",
                "length", 3,
                "elements", arr(target(Spec.REF_WEAK_STRONG), target(Spec.REF_SOFT_STRONG),
                        target(Spec.REF_PHANTOM_STRONG)),
                "idom", rootsClass, "retained_objects", 1));

        m.put(R + "STARTED", obj("item", 6, "class", "java.util.concurrent.CountDownLatch",
                "count", 0));
        m.put(R + "RELEASE", obj("item", 6, "class", "java.util.concurrent.CountDownLatch",
                "count", 1));

        m.put(R + "LONGS", prim("long[]", Spec.LONGS, "element i == i", null,
                arr(0, 1, 2), arr(Spec.LONGS - 1)));
        m.put(R + "SPARSE", obj("item", 7, "class", "java.lang.Object[]",
                "length", Spec.SPARSE, "non_null", Spec.SPARSE / 2,
                "elements", "even index i: fixture.ArrayElem id i; odd index: null",
                "idom", rootsClass, "retained_objects", 1 + Spec.SPARSE / 2,
                "retained_by_class", obj("java.lang.Object[]", 1,
                        "fixture.ArrayElem", Spec.SPARSE / 2)));
        m.put(R + "EMPTY_INTS", prim("int[]", 0, null, arr(), null, null));
        m.put(R + "EMPTY_OBJECTS", obj("item", 7, "class", "java.lang.Object[]", "length", 0,
                "idom", rootsClass, "retained_objects", 1));
        List<Object> rows = new ArrayList<>();
        for (int r = 0; r < Spec.GRID_ROWS; r++) {
            List<Object> row = new ArrayList<>();
            for (int c = 0; c < Spec.GRID_COLS; c++) row.add(r * 10 + c);
            rows.add(row);
        }
        m.put(R + "GRID", obj("item", 7, "class", "int[][]", "length", Spec.GRID_ROWS,
                "row_class", "int[]", "row_length", Spec.GRID_COLS, "values", rows,
                "idom", rootsClass, "retained_objects", 1 + Spec.GRID_ROWS,
                "retained_by_class", obj("int[][]", 1, "int[]", Spec.GRID_ROWS)));
        List<Object> z = new ArrayList<>();
        for (int i = 0; i < Spec.LEN_BOOLEANS; i++) z.add((i & 1) == 1);
        m.put(R + "BOOLEANS", prim("boolean[]", Spec.LEN_BOOLEANS, "element i == (i is odd)",
                z, null, null));
        m.put(R + "BYTES", prim("byte[]", Spec.LEN_BYTES, "element i == i", seq(Spec.LEN_BYTES),
                null, null));
        List<Object> chars = new ArrayList<>();
        for (int i = 0; i < Spec.LEN_CHARS; i++) chars.add(String.valueOf((char) ('A' + i)));
        m.put(R + "CHARS", prim("char[]", Spec.LEN_CHARS, "element i == 'A' + i", chars,
                null, null));
        m.put(R + "SHORTS", prim("short[]", Spec.LEN_SHORTS, "element i == i",
                seq(Spec.LEN_SHORTS), null, null));
        m.put(R + "INTS", prim("int[]", Spec.LEN_INTS, "element i == i", seq(Spec.LEN_INTS),
                null, null));
        m.put(R + "LONGS_SMALL", prim("long[]", Spec.LEN_LONGS, "element i == i",
                seq(Spec.LEN_LONGS), null, null));
        List<Object> fs = new ArrayList<>();
        for (int i = 0; i < Spec.LEN_FLOATS; i++) fs.add((double) i);
        m.put(R + "FLOATS", prim("float[]", Spec.LEN_FLOATS, "element i == i", fs, null, null));
        List<Object> ds = new ArrayList<>();
        for (int i = 0; i < Spec.LEN_DOUBLES; i++) ds.add((double) i);
        m.put(R + "DOUBLES", prim("double[]", Spec.LEN_DOUBLES, "element i == i", ds,
                null, null));

        m.put(R + "SAME_STRINGS", obj("item", 8, "class", "java.lang.String[]",
                "length", Spec.SAME_STRINGS, "every_element", Spec.SAME_CONTENT,
                "distinct_string_objects", Spec.SAME_STRINGS,
                "distinct_value_arrays", Spec.SAME_STRINGS,
                "idom", rootsClass, "retained_objects", 1 + 2 * Spec.SAME_STRINGS,
                "retained_by_class", obj("java.lang.String[]", 1,
                        "java.lang.String", Spec.SAME_STRINGS, "byte[]", Spec.SAME_STRINGS)));
        str(m, "LATIN1", Spec.LATIN1, "LATIN1", true);
        str(m, "UTF16", Spec.UTF16, "UTF16", true);
        str(m, "SUPPLEMENTARY", Spec.SUPPLEMENTARY, "UTF16", true);
        str(m, "EMPTY_STRING", "", "LATIN1", false);

        m.put(R + "BASE", obj("item", 9, "class", "fixture.Base", "id", Spec.BASE_ID,
                "fields", "all default values", "idom", rootsClass, "retained_objects", 1));
        m.put(R + "MIDDLE", obj("item", 9, "class", "fixture.Middle", "id", Spec.MIDDLE_ID,
                "fields", "all default values", "idom", rootsClass, "retained_objects", 1));
        m.put(R + "LEAF", obj("item", 9, "class", "fixture.Leaf", "id", Spec.LEAF_ID,
                "fields", "see instances", "idom", rootsClass, "retained_objects", 4,
                "retained_by_class", obj("fixture.Leaf", 1, "fixture.Marker", 3)));

        m.put(R + "DUP_APP", obj("item", 10, "class", "fixture.DupName", "loader", APP,
                "id", Spec.DUP_APP_ID, "idom", rootsClass, "retained_objects", 1));
        m.put(R + "PLUGIN", obj("item", 10, "class", "fixture.plugin.PluginObject",
                "loader", PLUGIN, "id", Spec.PLUGIN_OBJECT_ID,
                "dup", obj("class", "fixture.DupName", "loader", PLUGIN,
                        "id", Spec.DUP_PLUGIN_ID),
                "idom", rootsClass));
        m.put(R + "SINK", obj("item", 11, "value", null));
        return m;
    }

    private static Map<String, Object> shape(int item, int id, int retained, Object idom) {
        return obj("item", item, "class", "fixture.DomNode", "id", id, "idom", idom,
                "retained_objects", retained, "retained_by_class",
                obj("fixture.DomNode", retained));
    }

    @SuppressWarnings("unchecked")
    private static void ref(Map<String, Object> m, String field, String cls, int targetId,
            boolean strong, boolean present) {
        m.put(R + field, obj("item", 5, "class", cls,
                "referent", present ? target(targetId) : null,
                "target_id", targetId,
                "target_strongly_held_elsewhere", strong,
                "target_in_dump", present));
        if (present) {
            ((Map<String, Object>) m.get(R + field)).put("idom", idomClass("fixture.Roots"));
        } else {
            ((Map<String, Object>) m.get(R + field)).put("note", "cleared by the GC that"
                    + " precedes the dump; the reference can still be on the JVM's pending list"
                    + " (linked through Reference.discovered from a JNI global root), so its"
                    + " dominator is not fixed");
        }
    }

    private static Map<String, Object> target(int id) {
        return obj("class", "fixture.RefTarget", "id", id);
    }

    private static Map<String, Object> prim(String cls, int length, String rule,
            List<Object> values, List<Object> first, List<Object> last) {
        Map<String, Object> o = obj("item", 7, "class", cls, "length", length);
        if (rule != null) o.put("values_rule", rule);
        if (values != null) o.put("values", values);
        if (first != null) o.put("first", first);
        if (last != null) o.put("last", last);
        o.put("idom", idomClass("fixture.Roots"));
        o.put("retained_objects", 1);
        return o;
    }

    private static List<Object> seq(int n) {
        List<Object> l = new ArrayList<>();
        for (int i = 0; i < n; i++) l.add(i);
        return l;
    }

    private static void str(Map<String, Object> m, String field, String value, String coder,
            boolean ownArray) {
        Map<String, Object> o = obj("item", 8, "class", "java.lang.String", "value", value,
                "length_utf16", value.length(),
                "code_points", value.codePointCount(0, value.length()),
                "coder", coder,
                "idom", idomClass("fixture.Roots"));
        if (ownArray) {
            o.put("retained_objects", 2);
            o.put("retained_by_class", obj("java.lang.String", 1, "byte[]", 1));
        } else {
            o.put("note", "value array is shared with the \"\" literal; retained size not fixed");
        }
        m.put(R + field, o);
    }

    // ---- dominators ------------------------------------------------------------------------

    private static List<Object> dominators(boolean collected, boolean softOnly) {
        List<Object> l = new ArrayList<>();
        String d = "fixture.DomNode";
        dom(l, "shared.owner", d, Spec.SHARED_OWNER, idomClass("fixture.Roots"), 5);
        dom(l, "shared.middle", d, Spec.SHARED_MIDDLE, idomObj(d, Spec.SHARED_OWNER), 2);
        dom(l, "shared.holder1", d, Spec.SHARED_HOLDER1, idomObj(d, Spec.SHARED_MIDDLE), 1);
        dom(l, "shared.holder2", d, Spec.SHARED_HOLDER2, idomObj(d, Spec.SHARED_OWNER), 1);
        dom(l, "shared.object", d, Spec.SHARED_OBJECT, idomObj(d, Spec.SHARED_OWNER), 1);
        dom(l, "diamond.top", d, Spec.DIAMOND_TOP, idomClass("fixture.Roots"), 5);
        dom(l, "diamond.left", d, Spec.DIAMOND_LEFT, idomObj(d, Spec.DIAMOND_TOP), 1);
        dom(l, "diamond.right", d, Spec.DIAMOND_RIGHT, idomObj(d, Spec.DIAMOND_TOP), 1);
        dom(l, "diamond.bottom", d, Spec.DIAMOND_BOTTOM, idomObj(d, Spec.DIAMOND_TOP), 2);
        dom(l, "diamond.tail", d, Spec.DIAMOND_TAIL, idomObj(d, Spec.DIAMOND_BOTTOM), 1);
        dom(l, "cycle1.a", d, Spec.CYCLE1_A, idomClass("fixture.Roots"), 3);
        dom(l, "cycle1.b", d, Spec.CYCLE1_B, idomObj(d, Spec.CYCLE1_A), 2);
        dom(l, "cycle1.c", d, Spec.CYCLE1_C, idomObj(d, Spec.CYCLE1_B), 1);
        dom(l, "cycle2.a (also held by fixture.Roots.CYCLE2_ENTRY)", d, Spec.CYCLE2_A, idomRoot(), 1);
        dom(l, "cycle2.b (also held by a local of worker 1)", d, Spec.CYCLE2_B, idomRoot(), 2);
        dom(l, "cycle2.c", d, Spec.CYCLE2_C, idomObj(d, Spec.CYCLE2_B), 1);

        String c = "fixture.ChainNode";
        dom(l, "chain.head", c, 0, idomClass("fixture.Roots"), Spec.CHAIN);
        l.add(obj("name", "chain.rest", "select", obj("class", c,
                        "id_range", arr(1, Spec.CHAIN - 1)),
                "idom", obj("kind", "object", "class", c, "id_offset", -1),
                "retained_objects_rule", Spec.CHAIN + " - id"));
        dom(l, "chain.middle", c, Spec.CHAIN / 2, idomObj(c, Spec.CHAIN / 2 - 1),
                Spec.CHAIN - Spec.CHAIN / 2);
        dom(l, "chain.last", c, Spec.CHAIN - 1, idomObj(c, Spec.CHAIN - 2), 1);

        l.add(obj("name", "dlist.nodes", "select", obj("class", "fixture.DNode",
                        "id_range", arr(0, Spec.DNODES - 1)),
                "idom", idomObj("fixture.DList", Spec.DLIST_ID), "retained_objects", 1));
        l.add(obj("name", "sparse.elements", "select", obj("class", "fixture.ArrayElem",
                        "id_range", arr(0, Spec.SPARSE - 2), "id_step", 2),
                "idom", idomStatic(R + "SPARSE"), "retained_objects", 1));

        String t = "fixture.RefTarget";
        dom(l, "ref.weak_strong", t, Spec.REF_WEAK_STRONG, idomClass("fixture.Roots"), 1);
        dom(l, "ref.soft_strong", t, Spec.REF_SOFT_STRONG, idomClass("fixture.Roots"), 1);
        dom(l, "ref.phantom_strong", t, Spec.REF_PHANTOM_STRONG, idomClass("fixture.Roots"), 1);
        if (softOnly) {
            dom(l, "ref.soft_only", t, Spec.REF_SOFT_ONLY, idomStatic(R + "SOFT_ONLY"), 1);
        }
        if (!collected) {
            dom(l, "ref.weak_only", t, Spec.REF_WEAK_ONLY, idomStatic(R + "WEAK_ONLY"), 1);
            dom(l, "ref.phantom_only", t, Spec.REF_PHANTOM_ONLY, idomStatic(R + "PHANTOM_ONLY"),
                    1);
        }

        String mk = "fixture.Marker";
        dom(l, "marker.refBase", mk, 1, idomObj("fixture.Leaf", Spec.LEAF_ID), 1);
        dom(l, "marker.refMiddle", mk, 2, idomObj("fixture.Leaf", Spec.LEAF_ID), 1);
        dom(l, "marker.refLeaf", mk, 3, idomObj("fixture.Leaf", Spec.LEAF_ID), 1);
        dom(l, "marker.Leaf.S_REF", mk, 4, idomClass("fixture.Leaf"), 1);
        dom(l, "marker.Constants.MARKER", mk, 5, idomClass("fixture.Constants"), 1);

        for (int id : new int[] {11, 12, 13, 21, 22, 31, 32, 33}) {
            dom(l, "local." + id, "fixture.Local", id,
                    idomObj("fixture.WorkerThread", id / 10), 1);
        }
        dom(l, "monitor", "fixture.Monitor", Spec.MONITOR_ID, idomObj("fixture.WorkerThread", 2), 1);
        dom(l, "dup.plugin", "fixture.DupName", Spec.DUP_PLUGIN_ID, idomStatic(R + "PLUGIN"), 1);
        return l;
    }

    private static void dom(List<Object> l, String name, String cls, int id, Object idom,
            int retained) {
        l.add(obj("name", name, "select", obj("class", cls, "id", id), "idom", idom,
                "retained_objects", retained));
    }

    private static Map<String, Object> idomObj(String cls, int id) {
        return obj("kind", "object", "class", cls, "id", id);
    }

    private static Map<String, Object> idomClass(String cls) {
        return obj("kind", "class", "class", cls);
    }

    private static Map<String, Object> idomStatic(String field) {
        return obj("kind", "static", "field", field);
    }

    private static Map<String, Object> idomRoot() {
        return obj("kind", "root");
    }

    // ---- threads ---------------------------------------------------------------------------

    private static List<Object> threads() {
        String w = "fixture.WorkerThread";
        String run = w + ".run";
        List<Object> l = new ArrayList<>();
        l.add(thread(1, null, arr(
                frame(w + ".park"),
                frame(w + ".inner1", self(1), local(12), local(13),
                        obj("class", "fixture.DomNode", "id", Spec.CYCLE2_B)),
                frame(w + ".outer1", self(1), local(11)),
                frame(run, self(1)))));
        l.add(thread(2, obj("class", "fixture.Monitor", "id", Spec.MONITOR_ID,
                        "frame", w + ".outer2"), arr(
                frame(w + ".park"),
                frame(w + ".outer2", self(2), local(21), local(22),
                        obj("class", "fixture.Monitor", "id", Spec.MONITOR_ID)),
                frame(run, self(2)))));
        l.add(thread(3, null, arr(
                frame(w + ".park"),
                frame(w + ".outer3", self(3), local(31), local(32), local(33)),
                frame(run, self(3)))));
        return l;
    }

    private static Map<String, Object> thread(int id, Object monitor, List<Object> frames) {
        Map<String, Object> t = obj("name", Spec.WORKER_NAME_PREFIX + id,
                "class", "fixture.WorkerThread", "id", id, "daemon", true,
                "state", "WAITING (CountDownLatch.await on fixture.Roots.RELEASE)");
        t.put("holds_monitor", monitor);
        t.put("fixture_frames_top_down", frames);
        t.put("note", "frames of fixture.* methods, innermost first; JDK frames"
                + " (CountDownLatch.await and below) sit above park. 'objects' is the exact set"
                + " of fixture.* objects that are Java-frame roots of that frame (this,"
                + " arguments, locals, and the synchronized lock slot). HPROF has no record of"
                + " held monitors; holds_monitor is for reference.");
        return t;
    }

    private static Map<String, Object> frame(String method, Object... objects) {
        return obj("method", method, "objects", arr(objects));
    }

    private static Map<String, Object> self(int id) {
        return obj("class", "fixture.WorkerThread", "id", id);
    }

    private static Map<String, Object> local(int id) {
        return obj("class", "fixture.Local", "id", id);
    }

    // ---- statics and instance fields -------------------------------------------------------

    private static Map<String, Object> statics() {
        return obj(
                "fixture.Leaf", obj(
                        "S_BOOLEAN", val("boolean", true),
                        "S_BYTE", val("byte", -128),
                        "S_CHAR", ch('\u0b9c'),
                        "S_SHORT", val("short", -32768),
                        "S_INT", val("int", -2147483648),
                        "S_LONG", val("long", 9223372036854775807L),
                        "S_FLOAT", fl(1.25f),
                        "S_DOUBLE", db(-1024.0625),
                        "S_REF", val("object", obj("class", "fixture.Marker", "id", 4)),
                        "S_STRING", val("object", obj("class", "java.lang.String",
                                "string", "static-string")),
                        "S_NULL", val("object", null)),
                "fixture.Constants", obj(
                        "ANSWER", val("int", 42),
                        "BIG", val("long", 1L << 40),
                        "NAME", val("object", obj("class", "java.lang.String",
                                "string", "verne")),
                        "MARKER", val("object", obj("class", "fixture.Marker", "id", 5))),
                "note", "HotSpot also writes a synthetic static '<resolved_references>'"
                        + " (Object[] of resolved constant-pool strings) for most classes;"
                        + " only the fields listed here are asserted.");
    }

    private static List<Object> instances() {
        List<Object> f = new ArrayList<>();
        String b = "fixture.Base";
        String m = "fixture.Middle";
        String l = "fixture.Leaf";
        f.add(field(b, "id", val("int", Spec.LEAF_ID)));
        f.add(field(b, "zBase", val("boolean", true)));
        f.add(field(b, "bBase", val("byte", -12)));
        f.add(field(b, "cBase", ch('\u0416')));
        f.add(field(b, "sBase", val("short", -1234)));
        f.add(field(b, "iBase", val("int", 123456789)));
        f.add(field(b, "jBase", val("long", -1234567890123L)));
        f.add(field(b, "fBase", fl(3.5f)));
        f.add(field(b, "dBase", db(-2.25)));
        f.add(field(b, "refBase", val("object", obj("class", "fixture.Marker", "id", 1))));
        f.add(field(b, "shadow", val("int", 10)));
        f.add(field(m, "zMiddle", val("boolean", false)));
        f.add(field(m, "bMiddle", val("byte", 127)));
        f.add(field(m, "cMiddle", ch('z')));
        f.add(field(m, "sMiddle", val("short", 32767)));
        f.add(field(m, "iMiddle", val("int", -1)));
        f.add(field(m, "jMiddle", val("long", 1L << 62)));
        f.add(field(m, "fMiddle", fl(-0.5f)));
        f.add(field(m, "dMiddle", db(1e-3)));
        f.add(field(m, "refMiddle", val("object", obj("class", "fixture.Marker", "id", 2))));
        f.add(field(m, "shadow", val("int", 20)));
        f.add(field(l, "zLeaf", val("boolean", true)));
        f.add(field(l, "bLeaf", val("byte", 0)));
        f.add(field(l, "cLeaf", ch('\u3042')));
        f.add(field(l, "sLeaf", val("short", 7)));
        f.add(field(l, "iLeaf", val("int", 2147483647)));
        f.add(field(l, "jLeaf", val("long", -9223372036854775808L)));
        f.add(field(l, "fLeaf", fl(6.75f)));
        f.add(field(l, "dLeaf", db(1.0e100)));
        f.add(field(l, "refLeaf", val("object", obj("class", "fixture.Marker", "id", 3))));
        f.add(field(l, "shadow", val("int", 30)));
        return arr(obj("select", obj("static", R + "LEAF"), "class", l,
                "note", "HPROF lists a class's own fields first, then each super class's;"
                        + " 'shadow' is declared at all three levels",
                "fields", f));
    }

    private static Map<String, Object> field(String declaredIn, String name,
            Map<String, Object> v) {
        Map<String, Object> o = obj("declared_in", declaredIn, "name", name);
        o.putAll(v);
        return o;
    }

    private static Map<String, Object> val(String type, Object value) {
        return obj("type", type, "value", value);
    }

    private static Map<String, Object> ch(char c) {
        return obj("type", "char", "value", String.valueOf(c), "code", (int) c);
    }

    private static Map<String, Object> fl(float f) {
        return obj("type", "float", "value", (double) f,
                "bits", String.format("0x%08x", Float.floatToRawIntBits(f)));
    }

    private static Map<String, Object> db(double d) {
        return obj("type", "double", "value", d,
                "bits", String.format("0x%016x", Double.doubleToRawLongBits(d)));
    }
}
