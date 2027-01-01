package collfixture;

import static fixturegen.Json.arr;
import static fixturegen.Json.obj;

import java.lang.management.ManagementFactory;
import java.lang.reflect.Array;
import java.lang.reflect.Field;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collection;
import java.util.IdentityHashMap;
import java.util.List;
import java.util.Map;
import java.util.SortedMap;
import java.util.SortedSet;

/**
 * Writes {@code collections-<variant>.expected.json}: every structure of {@link Roots#ALL},
 * described from the live objects after the dump (sizes from the collections' own methods,
 * backing arrays and buckets by reflection, which needs the {@code --add-opens} flags the
 * generator passes). The format is in fixtures/README.md.
 */
final class Expected {
    private Expected() {}

    static final String FORMAT = "verne-fixture-collections/1";
    /** Elements and entries listed for collections at most this large. */
    static final int LISTED = 100;

    static void write(Path out, Path dump, String variant, List<String> flags, Path versionFile,
            List<String> names, Object[] all) throws Exception {
        Map<String, Object> root = obj();
        root.put("format", FORMAT);
        root.put("scenario", "collections");
        root.put("variant", variant);
        root.put("dump_file", dump.getFileName().toString());
        root.put("jvm", obj(
                "flags", new ArrayList<Object>(flags),
                "input_arguments",
                new ArrayList<Object>(ManagementFactory.getRuntimeMXBean().getInputArguments()),
                "java_version_output",
                Files.readString(versionFile, StandardCharsets.UTF_8).strip(),
                "java_version", System.getProperty("java.version"),
                "java_vm_version", System.getProperty("java.vm.version")));
        root.put("roots", obj("class", "collfixture.Roots", "field", "ALL",
                "note", "structures[i] is element i of the Object[] in collfixture.Roots.ALL"));
        List<Object> structures = new ArrayList<>();
        for (int i = 0; i < all.length; i++) {
            structures.add(describe(i, names.get(i), all[i]));
        }
        root.put("structures", structures);
        Map<String, Object> props = obj();
        for (String k : System.getProperties().stringPropertyNames()) {
            props.put(k, System.getProperty(k));
        }
        root.put("system_properties", obj("count", System.getProperties().size(),
                "known", obj("verne.fixture.property", "verne-property-value"),
                "all", props));
        Files.writeString(out, fixturegen.Json.write(root), StandardCharsets.UTF_8);
    }

    static Map<String, Object> describe(int slot, String name, Object o) throws Exception {
        Map<String, Object> m = obj("slot", slot, "name", name, "class", o.getClass().getName());
        if (o instanceof Collection<?> c) {
            m.put("kind", "collection");
            m.put("size", c.size());
            m.put("ordered", o instanceof List || o instanceof SortedSet);
            if (c.size() <= LISTED) {
                List<Object> e = new ArrayList<>();
                for (Object x : c) {
                    e.add(value(x));
                }
                m.put("elements", e);
            }
            backing(m, o);
        } else if (o instanceof Map<?, ?> map) {
            m.put("kind", "map");
            m.put("size", map.size());
            m.put("ordered", o instanceof SortedMap || o.getClass() == java.util.HashMap.class);
            if (o.getClass() == java.util.concurrent.ConcurrentHashMap.class) {
                // Whether part of the count is in counter cells (threads contended on it).
                m.put("counter_cells", get(o, java.util.concurrent.ConcurrentHashMap.class,
                        "counterCells") != null);
            }
            if (map.size() <= LISTED) {
                List<Object> e = new ArrayList<>();
                for (Map.Entry<?, ?> x : map.entrySet()) {
                    e.add(arr(value(x.getKey()), value(x.getValue())));
                }
                m.put("entries", e);
            }
            backing(m, o);
        } else if (o instanceof String[] strings && !Arrays.asList(strings).contains(null)) {
            m.put("kind", "strings");
            m.put("length", strings.length);
            Map<Object, Object> arrays = new IdentityHashMap<>();
            for (String s : strings) {
                arrays.put(get(s, String.class, "value"), Boolean.TRUE);
            }
            boolean same = true;
            for (String s : strings) {
                same &= s.equals(strings[0]);
            }
            m.put("same_text", same);
            if (same) {
                m.put("text", strings[0]);
                m.put("coder", ((Number) get(strings[0], String.class, "coder")).intValue());
            } else {
                List<Object> t = new ArrayList<>();
                for (String s : strings) {
                    t.add(s);
                }
                m.put("texts", t);
            }
            m.put("distinct_value_arrays", arrays.size());
            objectArray(m, strings);
        } else if (o.getClass().isArray()) {
            m.put("kind", "array");
            if (o instanceof Object[] a) {
                objectArray(m, a);
            } else {
                int n = Array.getLength(o);
                m.put("length", n);
                boolean constant = n > 0;
                for (int i = 1; i < n; i++) {
                    constant &= Array.get(o, i).equals(Array.get(o, 0));
                }
                m.put("constant", constant);
                m.put("first", n > 0 ? String.valueOf(Array.get(o, 0)) : null);
                if (o instanceof char[] chars) {
                    m.put("text", new String(chars));
                } else if (o instanceof byte[] bytes) {
                    m.put("text", new String(bytes, StandardCharsets.ISO_8859_1));
                }
            }
        } else {
            m.put("kind", "label");
            m.put("text", label(o));
        }
        return m;
    }

    static void objectArray(Map<String, Object> m, Object[] a) {
        int set = 0;
        for (Object x : a) {
            if (x != null) set++;
        }
        m.put("length", a.length);
        m.put("non_null", set);
    }

    /** What an element or key is: a string's text, a number, a Colliding by id, or null. */
    static Object value(Object x) {
        if (x == null || x instanceof String || x instanceof Integer) {
            return x;
        }
        if (x instanceof Colliding c) {
            return obj("class", "collfixture.Colliding", "id", c.id);
        }
        throw new IllegalStateException("unexpected element " + x.getClass());
    }

    static String label(Object o) {
        if (o instanceof Enum<?> e) return e.name();
        if (o instanceof Class<?> c) return c.getName();
        if (o instanceof Thread t) return t.getName();
        if (o instanceof ThreadGroup g) return g.getName();
        if (o instanceof java.io.File f) return f.getPath();
        return o.toString();
    }

    /**
     * The backing array's length ({@code backing_length}, null when the field is null) and,
     * for hash tables, the occupied slots ({@code buckets_used}). Wrappers and sets describe
     * what they wrap.
     */
    static void backing(Map<String, Object> m, Object o) throws Exception {
        String c = o.getClass().getName();
        Object inner = switch (c) {
            case "java.util.HashSet", "java.util.LinkedHashSet" ->
                    get(o, java.util.HashSet.class, "map");
            case "java.util.concurrent.ConcurrentHashMap$KeySetView" ->
                    get(o, Class.forName("java.util.concurrent.ConcurrentHashMap$CollectionView"), "map");
            case "java.util.concurrent.CopyOnWriteArraySet" ->
                    get(o, java.util.concurrent.CopyOnWriteArraySet.class, "al");
            case "java.util.Properties" -> get(o, java.util.Properties.class, "map");
            case "java.util.Collections$UnmodifiableRandomAccessList",
                    "java.util.Collections$UnmodifiableList",
                    "java.util.Collections$UnmodifiableSet" ->
                    get(o, Class.forName("java.util.Collections$UnmodifiableCollection"), "c");
            case "java.util.Collections$SynchronizedRandomAccessList",
                    "java.util.Collections$SynchronizedList" ->
                    get(o, Class.forName("java.util.Collections$SynchronizedCollection"), "c");
            case "java.util.Collections$UnmodifiableMap" ->
                    get(o, Class.forName(c), "m");
            case "java.util.Collections$SynchronizedMap" -> get(o, Class.forName(c), "m");
            default -> null;
        };
        if (inner != null) {
            m.put("wraps", inner.getClass().getName());
            backing(m, inner);
            return;
        }
        Object table = switch (c) {
            case "java.util.ArrayList" -> get(o, java.util.ArrayList.class, "elementData");
            case "java.util.Vector", "java.util.Stack" ->
                    get(o, java.util.Vector.class, "elementData");
            case "java.util.ArrayDeque" -> get(o, java.util.ArrayDeque.class, "elements");
            case "java.util.PriorityQueue" -> get(o, java.util.PriorityQueue.class, "queue");
            case "java.util.concurrent.CopyOnWriteArrayList" ->
                    get(o, java.util.concurrent.CopyOnWriteArrayList.class, "array");
            case "java.util.Arrays$ArrayList" -> get(o, Class.forName(c), "a");
            case "java.util.HashMap", "java.util.LinkedHashMap" ->
                    get(o, java.util.HashMap.class, "table");
            case "java.util.Hashtable" -> get(o, java.util.Hashtable.class, "table");
            case "java.util.concurrent.ConcurrentHashMap" ->
                    get(o, java.util.concurrent.ConcurrentHashMap.class, "table");
            case "java.util.IdentityHashMap" -> get(o, java.util.IdentityHashMap.class, "table");
            case "java.util.WeakHashMap" -> get(o, java.util.WeakHashMap.class, "table");
            case "java.util.ImmutableCollections$ListN" -> get(o, Class.forName(c), "elements");
            case "java.util.ImmutableCollections$SetN" -> get(o, Class.forName(c), "elements");
            case "java.util.ImmutableCollections$MapN" -> get(o, Class.forName(c), "table");
            default -> "none";
        };
        if ("none".equals(table)) {
            return;
        }
        m.put("backing_length", table == null ? null : Array.getLength(table));
        boolean hashed = c.contains("Hash") || c.endsWith("Hashtable") || c.endsWith("SetN")
                || c.endsWith("MapN");
        if (hashed && table != null) {
            int used = 0;
            int n = Array.getLength(table);
            // IdentityHashMap and MapN keep keys and values in alternate slots.
            int step = c.endsWith("IdentityHashMap") || c.endsWith("MapN") ? 2 : 1;
            for (int i = 0; i < n; i += step) {
                if (Array.get(table, i) != null) used++;
            }
            m.put("buckets_used", used);
        }
    }

    static Object get(Object o, Class<?> declaring, String field) throws Exception {
        Field f = declaring.getDeclaredField(field);
        f.setAccessible(true);
        return f.get(o);
    }
}
