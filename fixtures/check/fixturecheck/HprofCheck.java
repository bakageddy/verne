package fixturecheck;

import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Objects;
import java.util.Set;
import java.util.TreeMap;
import java.util.TreeSet;

/**
 * Checks one fixture dump against its expectation file with an independent HPROF reader and
 * dominator computation. Prints one line per failed assertion and a summary; exit status 1 if
 * anything failed.
 *
 * <pre>java -Xmx2g -cp classes/check fixturecheck.HprofCheck DUMP EXPECTED</pre>
 */
public final class HprofCheck {
    private final Hprof h;
    private final Dominators d;
    private final Map<String, Object> exp;
    private int passed, failed;
    private final Map<String, Integer> byClassAndId = new HashMap<>();
    private final Set<String> duplicateKeys = new HashSet<>();

    private HprofCheck(Hprof h, Dominators d, Map<String, Object> exp) {
        this.h = h;
        this.d = d;
        this.exp = exp;
        for (int v = 1; v <= h.n; v++) {
            if (h.kinds[v] != Hprof.INSTANCE) continue;
            String cn = h.className(v);
            if (!cn.startsWith("fixture.")) continue;
            Integer id = h.idField(v);
            if (id == null) continue;
            String k = cn + "#" + id;
            if (byClassAndId.put(k, v) != null) duplicateKeys.add(k);
        }
    }

    @SuppressWarnings("unchecked")
    public static void main(String[] args) throws Exception {
        if (args.length != 2) {
            System.err.println("usage: fixturecheck.HprofCheck DUMP EXPECTED");
            System.exit(2);
        }
        long t0 = System.nanoTime();
        Hprof h = new Hprof(Path.of(args[0]));
        Dominators d = new Dominators(h);
        Map<String, Object> exp = (Map<String, Object>) JsonIn.parse(
                Files.readString(Path.of(args[1]), StandardCharsets.UTF_8));
        HprofCheck c = new HprofCheck(h, d, exp);
        c.facts();
        c.run();
        System.out.printf("check %s: %d passed, %d failed (%.1f s)%n", Path.of(args[0]).getFileName(),
                c.passed, c.failed, (System.nanoTime() - t0) / 1e9);
        System.exit(c.failed == 0 ? 0 : 1);
    }

    private void ok(boolean cond, String what) {
        if (cond) {
            passed++;
        } else {
            failed++;
            System.out.println("FAIL " + what);
        }
    }

    private void eq(Object expected, Object actual, String what) {
        boolean same = Objects.equals(norm(expected), norm(actual));
        if (same) {
            passed++;
        } else {
            failed++;
            System.out.println("FAIL " + what + ": expected " + expected + ", got " + actual);
        }
    }

    private static Object norm(Object o) {
        if (o instanceof Integer || o instanceof Short || o instanceof Byte) {
            return ((Number) o).longValue();
        }
        if (o instanceof Character c) return (long) c;
        return o;
    }

    private void facts() {
        int unreachable = h.n - d.reachable;
        Map<String, Integer> rt = new TreeMap<>();
        h.rootTypeCounts.forEach((k, v) -> rt.put(rootName(k), v));
        boolean rr = false;
        for (Hprof.ClassInfo c : h.classes.values()) rr |= c.statics.containsKey("<resolved_references>");
        System.out.printf("facts: id_size=%d objects=%d classes=%d reachable=%d unreachable=%d"
                        + " roots=%s resolved_references_static=%b%n",
                h.idSize, h.n, h.classes.size(), d.reachable, unreachable, rt, rr);
    }

    private static String rootName(int t) {
        switch (t) {
            case 0xff: return "unknown";
            case 0x01: return "jni_global";
            case 0x02: return "jni_local";
            case 0x03: return "java_frame";
            case 0x04: return "native_stack";
            case 0x05: return "sticky_class";
            case 0x06: return "thread_block";
            case 0x07: return "monitor_used";
            case 0x08: return "thread_obj";
            default: return "0x" + Integer.toHexString(t);
        }
    }

    @SuppressWarnings("unchecked")
    private static Map<String, Object> m(Object o) {
        return (Map<String, Object>) o;
    }

    @SuppressWarnings("unchecked")
    private static List<Object> l(Object o) {
        return (List<Object>) o;
    }

    private static int i(Object o) {
        return ((Number) o).intValue();
    }

    private void run() {
        ok(duplicateKeys.isEmpty(), "fixture (class, id) pairs are unique: duplicates " + duplicateKeys);
        checkClasses();
        checkRoots();
        checkDominators();
        checkThreads();
        checkStatics();
        checkInstances();
        checkGarbage();
    }

    // ---- lookups -------------------------------------------------------------------------------

    private List<Hprof.ClassInfo> classesNamed(String name) {
        List<Hprof.ClassInfo> l = new ArrayList<>();
        for (Hprof.ClassInfo c : h.classes.values()) if (c.name.equals(name)) l.add(c);
        return l;
    }

    private Hprof.ClassInfo uniqueClass(String name) {
        List<Hprof.ClassInfo> l = classesNamed(name);
        return l.size() == 1 ? l.get(0) : null;
    }

    /** Node referenced by static "pkg.Class.FIELD": 0 if null, -1 if missing. */
    private int staticRef(String qualified) {
        int dot = qualified.lastIndexOf('.');
        Hprof.ClassInfo c = uniqueClass(qualified.substring(0, dot));
        if (c == null) return -1;
        Object[] s = c.statics.get(qualified.substring(dot + 1));
        if (s == null || (Integer) s[0] != 2) return -1;
        long id = (Long) s[1];
        return id == 0 ? 0 : h.node(id);
    }

    private int byId(String cls, int id) {
        Integer v = byClassAndId.get(cls + "#" + id);
        return v == null ? -1 : v;
    }

    private List<Integer> select(Map<String, Object> sel, String what) {
        List<Integer> out = new ArrayList<>();
        if (sel.containsKey("static")) {
            int v = staticRef((String) sel.get("static"));
            ok(v > 0, what + ": static " + sel.get("static") + " resolves to an object");
            if (v > 0) out.add(v);
        } else if (sel.containsKey("id")) {
            int v = byId((String) sel.get("class"), i(sel.get("id")));
            ok(v > 0, what + ": " + sel.get("class") + " id " + sel.get("id") + " is in the dump");
            if (v > 0) out.add(v);
        } else {
            List<Object> r = l(sel.get("id_range"));
            int step = sel.containsKey("id_step") ? i(sel.get("id_step")) : 1;
            int missing = 0;
            for (int id = i(r.get(0)); id <= i(r.get(1)); id += step) {
                int v = byId((String) sel.get("class"), id);
                if (v > 0) out.add(v); else missing++;
            }
            ok(missing == 0, what + ": " + missing + " ids of the range are missing");
        }
        return out;
    }

    private String describe(int v) {
        if (v == 0) return "<virtual root>";
        if (v < 0) return "<none>";
        String cn = h.className(v);
        if (h.kinds[v] == Hprof.CLASS) return "class " + h.classes.get(h.ids[v]).name;
        Integer id = cn.startsWith("fixture.") ? h.idField(v) : null;
        return cn + (id != null ? " id " + id : "") + " @0x" + Long.toHexString(h.ids[v]);
    }

    private String loaderKey(long loaderId) {
        int ln = h.node(loaderId);
        if (ln <= 0) return loaderId == 0 ? "bootstrap" : "?";
        Map<String, Object> loaders = m(exp.get("loaders"));
        for (Map.Entry<String, Object> e : loaders.entrySet()) {
            Map<String, Object> spec = m(e.getValue());
            if (!spec.get("class").equals(h.className(ln))) continue;
            if (spec.containsKey("name")
                    && !spec.get("name").equals(h.string(h.ref(ln, "name")))) continue;
            return e.getKey();
        }
        return h.className(ln);
    }

    // ---- sections ------------------------------------------------------------------------------

    private void checkClasses() {
        Map<String, Object> classes = m(exp.get("classes"));
        Set<String> inDump = new TreeSet<>();
        for (Hprof.ClassInfo c : h.classes.values()) {
            if (c.name.startsWith("fixture.")) inDump.add(c.name);
        }
        eq(new TreeSet<>(classes.keySet()), inDump, "set of fixture.* classes");
        Map<Long, int[]> counts = new HashMap<>(); // class id -> {in dump, reachable}
        for (int v = 1; v <= h.n; v++) {
            if (h.kinds[v] != Hprof.INSTANCE && h.kinds[v] != Hprof.OBJ_ARRAY) continue;
            int[] c = counts.computeIfAbsent(h.classOf(v), k -> new int[2]);
            c[0]++;
            if (d.idom[v] >= 0) c[1]++;
        }
        for (Map.Entry<String, Object> e : classes.entrySet()) {
            String name = e.getKey();
            Map<String, Object> spec = m(e.getValue());
            List<Hprof.ClassInfo> cs = classesNamed(name);
            eq(spec.get("classes"), cs.size(), name + " class count");
            int inD = 0, reach = 0;
            for (Hprof.ClassInfo c : cs) {
                int[] k = counts.getOrDefault(c.id, new int[2]);
                inD += k[0];
                reach += k[1];
            }
            eq(spec.get("instances_in_dump"), inD, name + " instances in dump");
            eq(spec.get("reachable_instances"), reach, name + " reachable instances");
            if (spec.containsKey("loader")) {
                for (Hprof.ClassInfo c : cs) {
                    eq(spec.get("loader"), loaderKey(c.loaderId), name + " loader");
                }
            }
            if (spec.containsKey("per_loader")) {
                for (Map.Entry<String, Object> pl : m(spec.get("per_loader")).entrySet()) {
                    Hprof.ClassInfo match = null;
                    for (Hprof.ClassInfo c : cs) if (loaderKey(c.loaderId).equals(pl.getKey())) match = c;
                    ok(match != null, name + " has a class in loader " + pl.getKey());
                    if (match == null) continue;
                    Map<String, Object> ps = m(pl.getValue());
                    eq(ps.get("instances"), counts.getOrDefault(match.id, new int[2])[0],
                            name + " instances in loader " + pl.getKey());
                    eq(ps.get("instance_fields"), List.of(match.fieldNames),
                            name + " declared fields in loader " + pl.getKey());
                    List<Object> ids = new ArrayList<>();
                    for (int v = 1; v <= h.n; v++) {
                        if (h.kinds[v] == Hprof.INSTANCE && h.classOf(v) == match.id) {
                            ids.add((long) h.idField(v));
                        }
                    }
                    eq(ps.get("ids"), ids, name + " ids in loader " + pl.getKey());
                }
            }
        }
    }

    private void checkRoots() {
        for (Map.Entry<String, Object> e : m(exp.get("roots")).entrySet()) {
            String field = e.getKey();
            Map<String, Object> spec = m(e.getValue());
            int v = staticRef(field);
            if (spec.containsKey("value") && spec.get("value") == null) {
                eq(0, v, field + " is null");
                continue;
            }
            ok(v > 0, field + " refers to an object in the dump");
            if (v <= 0) continue;
            String cn = h.className(v);
            eq(spec.get("class"), cn, field + " class");
            if (spec.containsKey("id")) eq(spec.get("id"), h.idField(v), field + " id");
            if (spec.containsKey("loader")) {
                eq(spec.get("loader"), loaderKey(h.classes.get(h.classOf(v)).loaderId),
                        field + " loader");
            }
            if (spec.containsKey("length")) eq(spec.get("length"), h.arrayLength(v), field + " length");
            if (spec.containsKey("size")) eq(spec.get("size"), h.field(v, null, "size"), field + " size");
            if (spec.containsKey("count")) {
                int sync = h.ref(v, "sync");
                eq(spec.get("count"), h.field(sync, null, "state"), field + " latch count");
            }
            if (spec.containsKey("target_id")) checkReference(field, spec, v);
            if (spec.containsKey("values") && h.kinds[v] == Hprof.PRIM_ARRAY) {
                eq(spec.get("values"), primValues(v, 0, h.arrayLength(v)), field + " values");
            }
            if (spec.containsKey("first")) {
                eq(spec.get("first"), primValues(v, 0, l(spec.get("first")).size()), field + " first");
            }
            if (spec.containsKey("last")) {
                int len = h.arrayLength(v);
                int k = l(spec.get("last")).size();
                eq(spec.get("last"), primValues(v, len - k, len), field + " last");
            }
            if (spec.containsKey("values_rule") && h.kinds[v] == Hprof.PRIM_ARRAY
                    && spec.get("values_rule").equals("element i == i")) {
                int bad = 0;
                for (int k = 0; k < h.arrayLength(v); k++) {
                    if (((Number) h.primElement(v, k)).doubleValue() != k) bad++;
                }
                eq(0, bad, field + " elements that break 'element i == i'");
            }
            if (cn.equals("java.lang.String") && spec.containsKey("value")) {
                eq(spec.get("value"), h.string(v), field + " string value");
                Object coder = h.field(v, null, "coder");
                eq(spec.get("coder"), ((Byte) coder) == 0 ? "LATIN1" : "UTF16", field + " coder");
            }
            checkIdom(field, spec, v);
            structure(field, spec, v);
        }
    }

    private void checkReference(String field, Map<String, Object> spec, int v) {
        Object ref = h.field(v, "java.lang.ref.Reference", "referent");
        long rid = ref instanceof Long x ? x : -1;
        int target = byId("fixture.RefTarget", i(spec.get("target_id")));
        boolean present = Boolean.TRUE.equals(spec.get("target_in_dump"));
        eq(present, target > 0, field + " target in dump");
        if (spec.get("referent") == null) {
            eq(0L, rid, field + " referent is null");
        } else {
            ok(target > 0 && rid == h.ids[target], field + " referent is RefTarget "
                    + spec.get("target_id") + " (got " + describe(h.node(rid)) + ")");
        }
    }

    private List<Object> primValues(int v, int from, int to) {
        List<Object> out = new ArrayList<>();
        for (int k = from; k < to; k++) {
            Object e = h.primElement(v, k);
            if (e instanceof Character c) out.add(String.valueOf(c));
            else if (e instanceof Float f) out.add((double) f);
            else if (e instanceof Number n && !(e instanceof Double)) out.add(n.longValue());
            else out.add(e);
        }
        return out;
    }

    /** Scenario-specific structural walks, keyed by root field. */
    private void structure(String field, Map<String, Object> spec, int v) {
        String f = field.substring("fixture.Roots.".length());
        switch (f) {
            case "ITEMS": {
                int node = h.ref(v, "first");
                int k = 0, bad = 0;
                while (node > 0) {
                    int item = h.ref(node, "item");
                    Integer id = h.idField(item);
                    int data = h.ref(item, "data");
                    if (id == null || id != k || data <= 0 || h.arrayLength(data) != 64) bad++;
                    else {
                        for (int j = 0; j < 64; j++) if ((Byte) h.primElement(data, j) != (byte) k) { bad++; break; }
                    }
                    k++;
                    node = h.ref(node, "next");
                }
                eq(spec.get("size"), k, field + " walked length");
                eq(0, bad, field + " items with wrong id or data");
                break;
            }
            case "DLIST": {
                eq(m(spec.get("head")).get("id"), h.idField(h.ref(v, "head")), field + " head id");
                eq(m(spec.get("tail")).get("id"), h.idField(h.ref(v, "tail")), field + " tail id");
                int node = h.ref(v, "head"), prev = -1, k = 0, bad = 0;
                while (node > 0) {
                    Integer id = h.idField(node);
                    if (id == null || id != k || h.ref(node, "prev") != prev) bad++;
                    prev = node;
                    node = h.ref(node, "next");
                    k++;
                }
                eq(spec.get("nodes"), k, field + " walked length");
                eq(0, bad, field + " nodes with wrong id or prev link");
                ok(prev == h.ref(v, "tail"), field + " walk ends at tail");
                break;
            }
            case "CHAIN_HEAD": {
                int node = v, k = 0, bad = 0;
                while (node > 0) {
                    if (h.idField(node) != k) bad++;
                    node = h.ref(node, "next");
                    k++;
                }
                eq(spec.get("chain_length"), k, field + " walked length");
                eq(0, bad, field + " nodes with wrong id");
                break;
            }
            case "MAP": {
                int table = h.ref(v, "table");
                eq(spec.get("table_length"), h.arrayLength(table), field + " table length");
                Set<Integer> seen = new HashSet<>();
                int bad = 0, treeNodes = 0;
                for (int k = 0; k < h.arrayLength(table); k++) {
                    int node = h.node(h.objElement(table, k));
                    while (node > 0) {
                        if (!h.className(node).equals("java.util.HashMap$Node")) treeNodes++;
                        String key = h.string(h.ref(node, "key"));
                        int val = h.ref(node, "value");
                        Integer id = h.idField(val);
                        if (key == null || id == null || !key.equals("key-" + id)
                                || !Objects.equals(h.field(val, null, "payload"), id * 31L)
                                || !seen.add(id)) bad++;
                        node = h.ref(node, "next");
                    }
                }
                eq(spec.get("size"), seen.size(), field + " distinct entries walked");
                eq(0, bad, field + " bad entries");
                eq(0, treeNodes, field + " non-plain nodes (treeified bins)");
                break;
            }
            case "SPARSE": {
                int bad = 0, nonNull = 0;
                for (int k = 0; k < h.arrayLength(v); k++) {
                    int e = h.node(h.objElement(v, k));
                    if (e > 0) nonNull++;
                    if ((k % 2 == 0) ? (e <= 0 || h.idField(e) != k) : e > 0) bad++;
                }
                eq(spec.get("non_null"), nonNull, field + " non-null slots");
                eq(0, bad, field + " slots breaking the even/odd rule");
                break;
            }
            case "GRID": {
                List<Object> rows = new ArrayList<>();
                for (int k = 0; k < h.arrayLength(v); k++) {
                    int row = h.node(h.objElement(v, k));
                    eq(spec.get("row_class"), h.className(row), field + " row class");
                    rows.add(primValues(row, 0, h.arrayLength(row)));
                }
                eq(spec.get("values"), rows, field + " values");
                break;
            }
            case "REF_STRONG_HOLDER": {
                List<Object> got = new ArrayList<>();
                for (int k = 0; k < h.arrayLength(v); k++) {
                    int e = h.node(h.objElement(v, k));
                    got.add(Map.of("class", h.className(e), "id", (long) h.idField(e)));
                }
                List<Object> want = new ArrayList<>();
                for (Object o : l(spec.get("elements"))) {
                    Map<String, Object> mm = m(o);
                    want.add(Map.of("class", mm.get("class"), "id", mm.get("id")));
                }
                eq(want, got, field + " elements");
                break;
            }
            case "SAME_STRINGS": {
                Set<Long> strings = new HashSet<>(), arrays = new HashSet<>();
                int bad = 0;
                for (int k = 0; k < h.arrayLength(v); k++) {
                    int s = h.node(h.objElement(v, k));
                    if (!spec.get("every_element").equals(h.string(s))) bad++;
                    strings.add(h.ids[s]);
                    arrays.add(h.ids[h.ref(s, "value")]);
                }
                eq(0, bad, field + " elements with other content");
                eq(spec.get("distinct_string_objects"), strings.size(), field + " distinct strings");
                eq(spec.get("distinct_value_arrays"), arrays.size(), field + " distinct value arrays");
                break;
            }
            case "PLUGIN": {
                Map<String, Object> dup = m(spec.get("dup"));
                int dv = h.ref(v, "dup");
                eq(dup.get("class"), h.className(dv), field + ".dup class");
                eq(dup.get("id"), h.idField(dv), field + ".dup id");
                eq(dup.get("loader"), loaderKey(h.classes.get(h.classOf(dv)).loaderId),
                        field + ".dup loader");
                break;
            }
            default:
                break;
        }
    }

    private void checkIdom(String what, Map<String, Object> spec, int v) {
        if (spec.containsKey("idom")) {
            Map<String, Object> t = m(spec.get("idom"));
            int want;
            switch ((String) t.get("kind")) {
                case "root": want = 0; break;
                case "class": {
                    Hprof.ClassInfo c = uniqueClass((String) t.get("class"));
                    want = c == null ? -2 : h.node(c.id);
                    break;
                }
                case "static": want = staticRef((String) t.get("field")); break;
                default: {
                    int id = t.containsKey("id") ? i(t.get("id")) : h.idField(v) + i(t.get("id_offset"));
                    want = byId((String) t.get("class"), id);
                }
            }
            ok(want != -1 && d.idom[v] == want, what + " idom: expected " + t + " = "
                    + describe(want) + ", got " + describe(d.idom[v]));
        }
        if (spec.containsKey("retained_objects")) {
            eq(spec.get("retained_objects"), d.retained[v], what + " retained objects");
        }
        if (spec.containsKey("retained_objects_rule")) {
            String rule = (String) spec.get("retained_objects_rule"); // "N - id"
            int nn = Integer.parseInt(rule.substring(0, rule.indexOf(' ')));
            eq(nn - h.idField(v), d.retained[v], what + " retained objects (" + rule + ")");
        }
        if (spec.containsKey("retained_by_class")) {
            Map<String, Long> got = new TreeMap<>();
            int[] stack = new int[d.retained[v] + 1];
            int sp = 0;
            stack[sp++] = v;
            while (sp > 0) {
                int x = stack[--sp];
                got.merge(h.className(x), 1L, Long::sum);
                for (int k = d.childStart[x]; k < d.childStart[x + 1]; k++) stack[sp++] = d.children[k];
            }
            Map<String, Long> want = new TreeMap<>();
            m(spec.get("retained_by_class")).forEach((k, x) -> want.put(k, ((Number) x).longValue()));
            eq(want, got, what + " retained set by class");
        }
    }

    private void checkDominators() {
        for (Object o : l(exp.get("dominators"))) {
            Map<String, Object> spec = m(o);
            String name = "dominator " + spec.get("name");
            List<Integer> nodes = select(m(spec.get("select")), name);
            // Check every selected node but report at most a few failures per entry.
            int before = failed;
            for (int v : nodes) {
                if (failed - before >= 3) {
                    failed++;
                    System.out.println("FAIL " + name + ": further failures suppressed");
                    break;
                }
                checkIdom(name + " [" + describe(v) + "]", spec, v);
            }
        }
    }

    private void checkThreads() {
        Map<String, Hprof.ThreadObj> byName = new HashMap<>();
        for (Hprof.ThreadObj t : h.threads) {
            String name = h.string(h.ref(h.node(t.obj), "name"));
            if (name != null) byName.put(name, t);
        }
        for (Object o : l(exp.get("threads"))) {
            Map<String, Object> spec = m(o);
            String name = (String) spec.get("name");
            Hprof.ThreadObj t = byName.get(name);
            ok(t != null, "thread " + name + " present");
            if (t == null) continue;
            int tv = h.node(t.obj);
            eq(spec.get("class"), h.className(tv), "thread " + name + " class");
            eq(spec.get("id"), h.idField(tv), "thread " + name + " id");
            eq(spec.get("daemon"), h.field(h.ref(tv, "holder"), null, "daemon"), "thread " + name + " daemon");
            long[] trace = h.traces.get(t.traceSerial);
            ok(trace != null, "thread " + name + " has a stack trace");
            if (trace == null) continue;
            List<Object> wantMethods = new ArrayList<>();
            List<Object> wantObjects = new ArrayList<>();
            for (Object f : l(spec.get("fixture_frames_top_down"))) {
                wantMethods.add(m(f).get("method"));
                Set<String> s = new TreeSet<>();
                for (Object x : l(m(f).get("objects"))) s.add(m(x).get("class") + "#" + m(x).get("id"));
                wantObjects.add(s);
            }
            List<Object> gotMethods = new ArrayList<>();
            List<Object> gotObjects = new ArrayList<>();
            for (int k = 0; k < trace.length; k++) {
                Hprof.Frame f = h.frames.get(trace[k]);
                if (f == null || !f.className.startsWith("fixture.")) continue;
                gotMethods.add(f.className + "." + f.method);
                Set<String> s = new TreeSet<>();
                for (Hprof.Root r : h.roots) {
                    if (r.type != 0x03 || r.threadSerial != t.serial || r.frame != k) continue;
                    int x = h.node(r.obj);
                    if (x > 0 && h.className(x).startsWith("fixture.")) s.add(h.className(x) + "#" + h.idField(x));
                }
                gotObjects.add(s);
            }
            eq(wantMethods, gotMethods, "thread " + name + " fixture frames");
            eq(wantObjects, gotObjects, "thread " + name + " fixture objects per frame");
        }
    }

    private void checkStatics() {
        for (Map.Entry<String, Object> e : m(exp.get("statics")).entrySet()) {
            if (!(e.getValue() instanceof Map)) continue;
            Hprof.ClassInfo c = uniqueClass(e.getKey());
            ok(c != null, "class " + e.getKey() + " is unique");
            if (c == null) continue;
            for (Map.Entry<String, Object> f : m(e.getValue()).entrySet()) {
                String what = "static " + e.getKey() + "." + f.getKey();
                Object[] s = c.statics.get(f.getKey());
                ok(s != null, what + " present");
                if (s == null) continue;
                checkValue(what, m(f.getValue()), (Integer) s[0], s[1]);
            }
        }
    }

    private void checkValue(String what, Map<String, Object> spec, int type, Object v) {
        eq(spec.get("type"), Hprof.typeName(type), what + " type");
        switch ((String) spec.get("type")) {
            case "char": eq(spec.get("code"), (long) (Character) v, what); break;
            case "float":
                eq(spec.get("bits"), String.format("0x%08x", Float.floatToRawIntBits((Float) v)), what);
                break;
            case "double":
                eq(spec.get("bits"), String.format("0x%016x", Double.doubleToRawLongBits((Double) v)), what);
                break;
            case "object": {
                Object want = spec.get("value");
                long id = (Long) v;
                if (want == null) {
                    eq(0L, id, what + " is null");
                    break;
                }
                Map<String, Object> w = m(want);
                int x = h.node(id);
                ok(x > 0, what + " target in dump");
                if (x <= 0) break;
                eq(w.get("class"), h.className(x), what + " target class");
                if (w.containsKey("id")) eq(w.get("id"), h.idField(x), what + " target id");
                if (w.containsKey("string")) eq(w.get("string"), h.string(x), what + " target string");
                break;
            }
            default: eq(spec.get("value"), v, what);
        }
    }

    private void checkInstances() {
        for (Object o : l(exp.get("instances"))) {
            Map<String, Object> spec = m(o);
            List<Integer> nodes = select(m(spec.get("select")), "instance");
            if (nodes.isEmpty()) continue;
            int v = nodes.get(0);
            eq(spec.get("class"), h.className(v), "instance class");
            for (Object fo : l(spec.get("fields"))) {
                Map<String, Object> f = m(fo);
                String dn = (String) f.get("declared_in");
                String what = "field " + dn + "." + f.get("name");
                Object val = h.field(v, dn, (String) f.get("name"));
                ok(val != null, what + " present");
                if (val == null) continue;
                checkValue(what, f, typeOfField(dn, (String) f.get("name")), val);
            }
        }
    }

    private int typeOfField(String cls, String name) {
        Hprof.ClassInfo c = uniqueClass(cls);
        for (int k = 0; k < c.fieldNames.length; k++) if (c.fieldNames[k].equals(name)) return c.fieldTypes[k];
        return -1;
    }

    private void checkGarbage() {
        Map<String, Object> g = m(exp.get("garbage"));
        int inDump = i(g.get("in_dump"));
        if (inDump == 0) return;
        int ring = i(l(m(g.get("cycle")).get("id_range")).get(1)) + 1;
        int bad = 0;
        for (int id = 0; id < inDump; id++) {
            int v = byId("fixture.Garbage", id);
            if (v <= 0) {
                bad++;
                continue;
            }
            int next = h.ref(v, "next");
            if (id < ring ? h.idField(next) != (id + 1) % ring : next > 0) bad++;
        }
        eq(0, bad, "garbage objects breaking the ring/single shape");
    }
}
