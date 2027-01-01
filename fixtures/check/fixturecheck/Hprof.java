package fixturecheck;

import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.TreeMap;

/**
 * Independent, deliberately simple HPROF reader used only to check the fixtures. Loads the
 * whole file, indexes every heap object and builds the object graph with MAT's edge rules.
 * Node 0 is the virtual root; objects are nodes 1..n.
 */
final class Hprof {
    static final int INSTANCE = 1, OBJ_ARRAY = 2, PRIM_ARRAY = 3, CLASS = 4;

    static final class ClassInfo {
        long id;
        String name; // Java display name, e.g. "java.lang.String", "int[]"
        long superId, loaderId;
        int instanceSize;
        String[] fieldNames;
        byte[] fieldTypes;
        final Map<String, Object[]> statics = new TreeMap<>(); // name -> {type, value}
        final List<String> staticOrder = new ArrayList<>();
    }

    static final class Root {
        final int type;
        final long obj;
        final int threadSerial, frame;

        Root(int type, long obj, int threadSerial, int frame) {
            this.type = type;
            this.obj = obj;
            this.threadSerial = threadSerial;
            this.frame = frame;
        }
    }

    static final class Frame {
        String method, className;
    }

    static final class ThreadObj {
        long obj;
        int serial, traceSerial;
    }

    final byte[] b;
    int idSize;
    final Map<Long, String> utf8 = new HashMap<>();
    final Map<Integer, Long> classBySerial = new HashMap<>();
    final Map<Long, String> loadClassName = new HashMap<>(); // raw names
    final Map<Long, ClassInfo> classes = new HashMap<>();
    final Map<Long, Frame> frames = new HashMap<>();
    final Map<Integer, long[]> traces = new HashMap<>();
    final List<Root> roots = new ArrayList<>();
    final List<ThreadObj> threads = new ArrayList<>();
    final Map<Integer, Integer> rootTypeCounts = new TreeMap<>();
    final Map<Integer, Integer> recordTagCounts = new TreeMap<>();

    // Object table (index = node; 0 unused).
    int n;
    long[] ids = new long[1 << 16];
    int[] offs = new int[1 << 16];
    byte[] kinds = new byte[1 << 16];
    LongIntMap index;
    final Map<Byte, Long> primArrayClass = new HashMap<>();

    // Graph (CSR).
    int[] succStart, succ;

    Hprof(Path p) throws IOException {
        b = Files.readAllBytes(p);
        parse();
        buildGraph();
    }

    // ---- primitive reads (HPROF is big-endian) ----------------------------------------------

    int u1(int o) {
        return b[o] & 0xff;
    }

    int u2(int o) {
        return ((b[o] & 0xff) << 8) | (b[o + 1] & 0xff);
    }

    int i4(int o) {
        return ((b[o] & 0xff) << 24) | ((b[o + 1] & 0xff) << 16) | ((b[o + 2] & 0xff) << 8)
                | (b[o + 3] & 0xff);
    }

    long i8(int o) {
        return ((long) i4(o) << 32) | (i4(o + 4) & 0xffffffffL);
    }

    long id(int o) {
        return idSize == 8 ? i8(o) : (i4(o) & 0xffffffffL);
    }

    int size(int type) {
        switch (type) {
            case 2: return idSize;
            case 4: case 8: return 1;
            case 5: case 9: return 2;
            case 6: case 10: return 4;
            case 7: case 11: return 8;
            default: throw new IllegalStateException("bad basic type " + type);
        }
    }

    Object value(int type, int o) {
        switch (type) {
            case 2: return id(o);
            case 4: return b[o] != 0;
            case 5: return (char) u2(o);
            case 6: return Float.intBitsToFloat(i4(o));
            case 7: return Double.longBitsToDouble(i8(o));
            case 8: return b[o];
            case 9: return (short) u2(o);
            case 10: return i4(o);
            case 11: return i8(o);
            default: throw new IllegalStateException("bad basic type " + type);
        }
    }

    static String typeName(int type) {
        switch (type) {
            case 2: return "object";
            case 4: return "boolean";
            case 5: return "char";
            case 6: return "float";
            case 7: return "double";
            case 8: return "byte";
            case 9: return "short";
            case 10: return "int";
            case 11: return "long";
            default: return "?" + type;
        }
    }

    static String displayName(String raw) {
        int dims = 0;
        while (dims < raw.length() && raw.charAt(dims) == '[') dims++;
        String base;
        if (dims == 0) {
            base = raw;
        } else {
            String e = raw.substring(dims);
            switch (e) {
                case "Z": base = "boolean"; break;
                case "B": base = "byte"; break;
                case "C": base = "char"; break;
                case "S": base = "short"; break;
                case "I": base = "int"; break;
                case "J": base = "long"; break;
                case "F": base = "float"; break;
                case "D": base = "double"; break;
                default: base = e.startsWith("L") && e.endsWith(";")
                        ? e.substring(1, e.length() - 1) : e;
            }
        }
        StringBuilder sb = new StringBuilder(base.replace('/', '.'));
        for (int i = 0; i < dims; i++) sb.append("[]");
        return sb.toString();
    }

    static String primArrayRawName(int type) {
        switch (type) {
            case 4: return "[Z";
            case 5: return "[C";
            case 6: return "[F";
            case 7: return "[D";
            case 8: return "[B";
            case 9: return "[S";
            case 10: return "[I";
            case 11: return "[J";
            default: throw new IllegalStateException("bad prim array type " + type);
        }
    }

    // ---- parsing ----------------------------------------------------------------------------

    private void add(long id, int off, int kind) {
        if (++n == ids.length) {
            ids = java.util.Arrays.copyOf(ids, n * 2);
            offs = java.util.Arrays.copyOf(offs, n * 2);
            kinds = java.util.Arrays.copyOf(kinds, n * 2);
        }
        ids[n] = id;
        offs[n] = off;
        kinds[n] = (byte) kind;
    }

    private void parse() {
        int p = 0;
        while (b[p] != 0) p++;
        String magic = new String(b, 0, p, StandardCharsets.US_ASCII);
        if (!magic.startsWith("JAVA PROFILE")) throw new IllegalStateException("not HPROF");
        p++;
        idSize = i4(p);
        p += 4 + 8;
        while (p < b.length) {
            int tag = u1(p);
            int len = i4(p + 5);
            int body = p + 9;
            recordTagCounts.merge(tag, 1, Integer::sum);
            switch (tag) {
                case 0x01:
                    utf8.put(id(body), new String(b, body + idSize, len - idSize,
                            StandardCharsets.UTF_8));
                    break;
                case 0x02: {
                    int serial = i4(body);
                    long cid = id(body + 4);
                    long nameId = id(body + 8 + idSize);
                    classBySerial.put(serial, cid);
                    loadClassName.put(cid, utf8.get(nameId));
                    break;
                }
                case 0x04: {
                    Frame f = new Frame();
                    long fid = id(body);
                    f.method = utf8.get(id(body + idSize));
                    int classSerial = i4(body + 4 * idSize);
                    Long cid = classBySerial.get(classSerial);
                    f.className = cid == null ? "?" : displayName(loadClassName.get(cid));
                    frames.put(fid, f);
                    break;
                }
                case 0x05: {
                    int serial = i4(body);
                    int nf = i4(body + 8);
                    long[] fr = new long[nf];
                    for (int i = 0; i < nf; i++) fr[i] = id(body + 12 + i * idSize);
                    traces.put(serial, fr);
                    break;
                }
                case 0x0c:
                case 0x1c:
                    heapSegment(body, body + len);
                    break;
                default:
                    break;
            }
            p = body + len;
        }
        index = new LongIntMap(n * 2 + 16);
        for (int i = 1; i <= n; i++) {
            if (index.put(ids[i], i) != -1) throw new IllegalStateException("duplicate id");
        }
        for (ClassInfo c : classes.values()) {
            String raw = loadClassName.get(c.id);
            c.name = raw == null ? "?unnamed@" + Long.toHexString(c.id) : displayName(raw);
        }
        for (Map.Entry<Long, String> e : loadClassName.entrySet()) {
            for (int t = 4; t <= 11; t++) {
                if (e.getValue().equals(primArrayRawName(t))) primArrayClass.put((byte) t, e.getKey());
            }
        }
    }

    private void heapSegment(int p, int end) {
        while (p < end) {
            int sub = u1(p);
            int start = p;
            p++;
            switch (sub) {
                case 0xff: root(sub, id(p), -1, -1); p += idSize; break;
                case 0x01: root(sub, id(p), -1, -1); p += 2 * idSize; break;
                case 0x02: root(sub, id(p), i4(p + idSize), i4(p + idSize + 4)); p += idSize + 8; break;
                case 0x03: root(sub, id(p), i4(p + idSize), i4(p + idSize + 4)); p += idSize + 8; break;
                case 0x04: root(sub, id(p), i4(p + idSize), -1); p += idSize + 4; break;
                case 0x05: root(sub, id(p), -1, -1); p += idSize; break;
                case 0x06: root(sub, id(p), i4(p + idSize), -1); p += idSize + 4; break;
                case 0x07: root(sub, id(p), -1, -1); p += idSize; break;
                case 0x08: {
                    ThreadObj t = new ThreadObj();
                    t.obj = id(p);
                    t.serial = i4(p + idSize);
                    t.traceSerial = i4(p + idSize + 4);
                    threads.add(t);
                    root(sub, t.obj, t.serial, -1);
                    p += idSize + 8;
                    break;
                }
                case 0x20: p = classDump(start, p); break;
                case 0x21: {
                    add(id(p), start, INSTANCE);
                    int len = i4(p + 4 + 2 * idSize);
                    p += 2 * idSize + 8 + len;
                    break;
                }
                case 0x22: {
                    add(id(p), start, OBJ_ARRAY);
                    int len = i4(p + idSize + 4);
                    p += 2 * idSize + 8 + len * idSize;
                    break;
                }
                case 0x23: {
                    add(id(p), start, PRIM_ARRAY);
                    int len = i4(p + idSize + 4);
                    int type = u1(p + idSize + 8);
                    p += idSize + 9 + len * size(type);
                    break;
                }
                default:
                    throw new IllegalStateException("unknown heap sub-record 0x"
                            + Integer.toHexString(sub) + " at " + start);
            }
        }
    }

    private void root(int type, long obj, int thread, int frame) {
        roots.add(new Root(type, obj, thread, frame));
        rootTypeCounts.merge(type, 1, Integer::sum);
    }

    private int classDump(int start, int p) {
        ClassInfo c = new ClassInfo();
        c.id = id(p);
        p += idSize + 4;
        c.superId = id(p);
        c.loaderId = id(p + idSize);
        p += 6 * idSize;
        c.instanceSize = i4(p);
        p += 4;
        int cp = u2(p);
        p += 2;
        for (int i = 0; i < cp; i++) {
            int t = u1(p + 2);
            p += 3 + size(t);
        }
        int ns = u2(p);
        p += 2;
        for (int i = 0; i < ns; i++) {
            String name = utf8.get(id(p));
            int t = u1(p + idSize);
            c.statics.put(name, new Object[] {t, value(t, p + idSize + 1)});
            c.staticOrder.add(name);
            p += idSize + 1 + size(t);
        }
        int nf = u2(p);
        p += 2;
        c.fieldNames = new String[nf];
        c.fieldTypes = new byte[nf];
        for (int i = 0; i < nf; i++) {
            c.fieldNames[i] = utf8.get(id(p));
            c.fieldTypes[i] = b[p + idSize];
            p += idSize + 1;
        }
        classes.put(c.id, c);
        add(c.id, start, CLASS);
        return p;
    }

    // ---- object access -----------------------------------------------------------------------

    int node(long id) {
        return id == 0 ? -1 : index.get(id);
    }

    /** Class id of an instance or object array; the array class for primitive arrays. */
    long classOf(int node) {
        int o = offs[node] + 1;
        switch (kinds[node]) {
            case INSTANCE: return id(o + idSize + 4);
            case OBJ_ARRAY: return id(o + idSize + 8);
            case PRIM_ARRAY: {
                Long c = primArrayClass.get(b[o + idSize + 8]);
                return c == null ? 0 : c;
            }
            default: return 0;
        }
    }

    String className(int node) {
        if (kinds[node] == CLASS) return "java.lang.Class";
        if (kinds[node] == PRIM_ARRAY) {
            return displayName(primArrayRawName(u1(offs[node] + 1 + idSize + 8)));
        }
        ClassInfo c = classes.get(classOf(node));
        return c == null ? "?" : c.name;
    }

    int arrayLength(int node) {
        return i4(offs[node] + 1 + idSize + 4);
    }

    int primArrayType(int node) {
        return u1(offs[node] + 1 + idSize + 8);
    }

    Object primElement(int node, int i) {
        int t = primArrayType(node);
        return value(t, offs[node] + 1 + idSize + 9 + i * size(t));
    }

    long objElement(int node, int i) {
        return id(offs[node] + 1 + 2 * idSize + 8 + i * idSize);
    }

    int primDataOffset(int node) {
        return offs[node] + 1 + idSize + 9;
    }

    /**
     * Instance field value. {@code declaredIn} null means the first field with that name found
     * walking from the object's class upwards. Returns null if absent (never for null refs:
     * those are Long 0).
     */
    Object field(int node, String declaredIn, String name) {
        if (node <= 0 || kinds[node] != INSTANCE) return null;
        int o = offs[node] + 1 + 2 * idSize + 8;
        long cid = classOf(node);
        while (cid != 0) {
            ClassInfo c = classes.get(cid);
            if (c == null) return null;
            for (int i = 0; i < c.fieldNames.length; i++) {
                if (c.fieldNames[i].equals(name) && (declaredIn == null || declaredIn.equals(c.name))) {
                    return value(c.fieldTypes[i], o);
                }
                o += size(c.fieldTypes[i]);
            }
            cid = c.superId;
        }
        return null;
    }

    /** Reference field as a node (-1 when null or the target is not in the dump). */
    int ref(int node, String name) {
        Object v = field(node, null, name);
        return v instanceof Long l ? node(l) : -1;
    }

    /** The int field "id" of a fixture object, or null. */
    Integer idField(int node) {
        Object v = field(node, null, "id");
        return v instanceof Integer i ? i : null;
    }

    /** Decoded java.lang.String, or null if node is not a String. */
    String string(int node) {
        if (node <= 0 || !"java.lang.String".equals(className(node))) return null;
        int v = ref(node, "value");
        if (v <= 0) return null;
        Object coder = field(node, null, "coder");
        int len = arrayLength(v);
        int o = primDataOffset(v);
        if (coder instanceof Byte c && c == 1) {
            // UTF-16 in the JVM's native byte order (little-endian on x86_64 and aarch64).
            char[] cs = new char[len / 2];
            for (int i = 0; i < cs.length; i++) {
                cs[i] = (char) ((b[o + 2 * i] & 0xff) | ((b[o + 2 * i + 1] & 0xff) << 8));
            }
            return new String(cs);
        }
        return new String(b, o, len, StandardCharsets.ISO_8859_1);
    }

    // ---- graph -------------------------------------------------------------------------------

    private void buildGraph() {
        IntList edges = new IntList(n * 3);
        succStart = new int[n + 2];
        succStart[0] = 0;
        // MAT: roots that belong to a thread (Java frame, JNI local, native stack, thread
        // block) become edges from that thread's object when it is in the dump; every other
        // root is an edge from the virtual root.
        Map<Integer, Integer> threadNode = new HashMap<>();
        for (ThreadObj t : threads) {
            int tn = node(t.obj);
            if (tn > 0) threadNode.put(t.serial, tn);
        }
        Map<Integer, IntList> threadLocals = new HashMap<>();
        for (Root r : roots) {
            int t = node(r.obj);
            if (t <= 0) continue;
            boolean threadScoped = r.type == 0x02 || r.type == 0x03 || r.type == 0x04 || r.type == 0x06;
            Integer owner = threadScoped ? threadNode.get(r.threadSerial) : null;
            if (owner != null) threadLocals.computeIfAbsent(owner, k -> new IntList(8)).add(t);
            else edges.add(t);
        }
        for (int v = 1; v <= n; v++) {
            succStart[v] = edges.size;
            IntList locals = threadLocals.get(v);
            if (locals != null) for (int k = 0; k < locals.size; k++) edges.add(locals.a[k]);
            int o = offs[v] + 1;
            switch (kinds[v]) {
                case INSTANCE: {
                    long cid = classOf(v);
                    edge(edges, cid);
                    int fo = o + 2 * idSize + 8;
                    while (cid != 0) {
                        ClassInfo c = classes.get(cid);
                        if (c == null) break;
                        for (int i = 0; i < c.fieldTypes.length; i++) {
                            if (c.fieldTypes[i] == 2) edge(edges, id(fo));
                            fo += size(c.fieldTypes[i]);
                        }
                        cid = c.superId;
                    }
                    break;
                }
                case OBJ_ARRAY: {
                    edge(edges, classOf(v));
                    int len = arrayLength(v);
                    for (int i = 0; i < len; i++) edge(edges, objElement(v, i));
                    break;
                }
                case PRIM_ARRAY:
                    edge(edges, classOf(v));
                    break;
                case CLASS: {
                    ClassInfo c = classes.get(ids[v]);
                    edge(edges, c.superId);
                    edge(edges, c.loaderId);
                    for (Object[] s : c.statics.values()) {
                        if ((Integer) s[0] == 2) edge(edges, (Long) s[1]);
                    }
                    break;
                }
                default:
                    break;
            }
        }
        succStart[n + 1] = edges.size;
        succ = edges.toArray();
    }

    private void edge(IntList edges, long target) {
        int t = node(target);
        if (t > 0) edges.add(t);
    }

    static final class IntList {
        int[] a;
        int size;

        IntList(int cap) {
            a = new int[Math.max(cap, 16)];
        }

        void add(int v) {
            if (size == a.length) a = java.util.Arrays.copyOf(a, size * 2);
            a[size++] = v;
        }

        int[] toArray() {
            return java.util.Arrays.copyOf(a, size);
        }
    }

    /** Open-addressing long -> int map; key 0 is reserved (HPROF never uses object id 0). */
    static final class LongIntMap {
        final long[] keys;
        final int[] vals;
        final int mask;

        LongIntMap(int expected) {
            int cap = Integer.highestOneBit(Math.max(16, expected) * 2);
            keys = new long[cap];
            vals = new int[cap];
            mask = cap - 1;
        }

        private int slot(long k) {
            long h = k * 0x9E3779B97F4A7C15L;
            return (int) (h ^ (h >>> 32)) & mask;
        }

        int put(long k, int v) {
            int i = slot(k);
            while (keys[i] != 0) {
                if (keys[i] == k) {
                    int old = vals[i];
                    vals[i] = v;
                    return old;
                }
                i = (i + 1) & mask;
            }
            keys[i] = k;
            vals[i] = v;
            return -1;
        }

        int get(long k) {
            int i = slot(k);
            while (keys[i] != 0) {
                if (keys[i] == k) return vals[i];
                i = (i + 1) & mask;
            }
            return -1;
        }
    }
}
