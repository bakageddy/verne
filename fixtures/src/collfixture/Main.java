package collfixture;

import com.sun.management.HotSpotDiagnosticMXBean;
import java.io.File;
import java.lang.management.ManagementFactory;
import java.net.URI;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.HashMap;
import java.util.HashSet;
import java.util.Hashtable;
import java.util.IdentityHashMap;
import java.util.LinkedHashMap;
import java.util.LinkedHashSet;
import java.util.LinkedList;
import java.util.List;
import java.util.Map;
import java.util.PriorityQueue;
import java.util.Properties;
import java.util.Set;
import java.util.Stack;
import java.util.TreeMap;
import java.util.TreeSet;
import java.util.Vector;
import java.util.WeakHashMap;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.CopyOnWriteArraySet;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicLong;

/**
 * The {@code collections} scenario: JDK collections of known sizes, capacities and contents,
 * strings with known duplicates, object arrays with known fill, primitive arrays with
 * constant content, and objects with a class-specific label. Dumps its own heap (live), then
 * describes every structure, read back by reflection from the objects themselves.
 *
 * <pre>
 * java --add-opens ... -cp classes/app collfixture.Main DUMP EXPECTED VARIANT VERSION_FILE [FLAGS...]
 * </pre>
 */
public final class Main {
    private Main() {}

    /** Name and structure, in slot order. */
    static final List<String> NAMES = new ArrayList<>();
    static final List<Object> ALL = new ArrayList<>();

    /** A new string with this text (never the interned literal). */
    static String s(String prefix, int i) {
        return new StringBuilder().append(prefix).append(i).toString();
    }

    static String s(String text) {
        return new String(text.toCharArray());
    }

    static void add(String name, Object o) {
        NAMES.add(name);
        ALL.add(o);
    }

    static <C extends java.util.Collection<Object>> C fill(C c, int n) {
        for (int i = 0; i < n; i++) {
            c.add(s("e", i));
        }
        return c;
    }

    static <M extends Map<Object, Object>> M fillMap(M m, int n) {
        for (int i = 0; i < n; i++) {
            m.put(s("k", i), s("v", i));
        }
        return m;
    }

    static <M extends Map<Object, Object>> M collide(M m, int n, int buckets) {
        for (int i = 0; i < n; i++) {
            m.put(new Colliding(i, i % buckets), s("v", i));
        }
        return m;
    }

    public static void main(String[] args) throws Exception {
        if (args.length < 4) {
            throw new IllegalArgumentException(
                    "usage: collfixture.Main DUMP EXPECTED VARIANT VERSION_FILE [FLAGS...]");
        }
        Path dump = Path.of(args[0]);
        Path expected = Path.of(args[1]);
        String variant = args[2];
        Path versionFile = Path.of(args[3]);
        List<String> flags = Arrays.asList(args).subList(4, args.length);

        build();
        Roots.ALL = ALL.toArray();
        System.setProperty("verne.fixture.property", s("verne-property-value"));

        Files.deleteIfExists(dump);
        HotSpotDiagnosticMXBean bean =
                ManagementFactory.getPlatformMXBean(HotSpotDiagnosticMXBean.class);
        bean.dumpHeap(dump.toString(), true);

        Expected.write(expected, dump, variant, flags, versionFile, NAMES, Roots.ALL);
    }

    @SuppressWarnings({"unchecked", "rawtypes"})
    static void build() throws Exception {
        // Lists.
        add("ArrayList default, empty", new ArrayList<>());
        add("ArrayList(0), empty", new ArrayList<>(0));
        add("ArrayList 1", fill(new ArrayList<>(), 1));
        add("ArrayList 10", fill(new ArrayList<>(), 10));
        add("ArrayList 11", fill(new ArrayList<>(), 11));
        add("ArrayList 100", fill(new ArrayList<>(), 100));
        ArrayList<Object> trimmed = fill(new ArrayList<>(), 100);
        trimmed.trimToSize();
        add("ArrayList 100 trimmed", trimmed);
        ArrayList<Object> nulls = new ArrayList<>();
        nulls.add(s("e", 0));
        nulls.add(null);
        nulls.add(s("e", 2));
        nulls.add(null);
        nulls.add(s("e", 4));
        add("ArrayList with nulls", nulls);
        add("LinkedList with nulls", new LinkedList<>(nulls));
        add("Vector 5", fill(new Vector<>(), 5));
        add("Stack 3", fill(new Stack<>(), 3));
        add("LinkedList empty", new LinkedList<>());
        add("LinkedList 3", fill(new LinkedList<>(), 3));
        add("LinkedList 50", fill(new LinkedList<>(), 50));
        add("ArrayDeque empty", new ArrayDeque<>());
        add("ArrayDeque 5", fill(new ArrayDeque<>(), 5));
        ArrayDeque<Object> wrap = fill(new ArrayDeque<>(), 10);
        for (int i = 0; i < 8; i++) {
            wrap.poll();
        }
        for (int i = 10; i < 20; i++) {
            wrap.add(s("e", i));
        }
        add("ArrayDeque wrapped", wrap);
        add("PriorityQueue 7", fill(new PriorityQueue<>(), 7));
        add("CopyOnWriteArrayList empty", new CopyOnWriteArrayList<>());
        add("CopyOnWriteArrayList 4", fill(new CopyOnWriteArrayList<>(), 4));
        add("Arrays.asList 3", Arrays.asList(s("e", 0), s("e", 1), s("e", 2)));

        // Maps.
        add("HashMap default, empty", new HashMap<>());
        add("HashMap(64), empty", new HashMap<>(64));
        HashMap<Object, Object> cleared = fillMap(new HashMap<>(), 20);
        cleared.clear();
        add("HashMap cleared", cleared);
        add("HashMap 1", fillMap(new HashMap<>(), 1));
        add("HashMap 12", fillMap(new HashMap<>(), 12));
        add("HashMap 13", fillMap(new HashMap<>(), 13));
        HashMap<Object, Object> nullKey = new HashMap<>();
        nullKey.put(null, s("v", 0));
        nullKey.put(s("k", 1), null);
        add("HashMap null key and value", nullKey);
        add("HashMap 20 in 4 buckets", collide(new HashMap<>(), 20, 4));
        add("HashMap 100 in 10 tree bins", collide(new HashMap<>(), 100, 10));
        add("LinkedHashMap 5", fillMap(new LinkedHashMap<>(), 5));
        add("LinkedHashMap access order 3", fillMap(new LinkedHashMap<>(16, 0.75f, true), 3));
        add("Hashtable 5", fillMap(new Hashtable<>(), 5));
        Properties props = new Properties();
        for (int i = 0; i < 4; i++) {
            props.setProperty(s("p", i), s("q", i));
        }
        add("Properties 4", props);
        add("ConcurrentHashMap empty", new ConcurrentHashMap<>());
        add("ConcurrentHashMap 20", fillMap(new ConcurrentHashMap<>(), 20));
        add("ConcurrentHashMap 100 in 10 tree bins",
                collide(new ConcurrentHashMap<>(), 100, 10));
        add("TreeMap empty", new TreeMap<>());
        add("TreeMap 25", fillMap(new TreeMap<>(), 25));
        add("IdentityHashMap 6", fillMap(new IdentityHashMap<>(), 6));
        WeakHashMap<Object, Object> weak = new WeakHashMap<>();
        Roots.WEAK_KEYS = new Object[4];
        for (int i = 0; i < 4; i++) {
            Roots.WEAK_KEYS[i] = s("k", i);
            weak.put(Roots.WEAK_KEYS[i], s("v", i));
        }
        add("WeakHashMap 4", weak);

        // Sets.
        add("HashSet empty", new HashSet<>());
        add("HashSet 7", fill(new HashSet<>(), 7));
        add("LinkedHashSet 3", fill(new LinkedHashSet<>(), 3));
        add("TreeSet 9", fill(new TreeSet<>(), 9));
        add("CopyOnWriteArraySet 3", fill(new CopyOnWriteArraySet<>(), 3));
        add("ConcurrentHashMap.newKeySet 4", fill(ConcurrentHashMap.newKeySet(), 4));

        // Immutable collections (JDK 9+).
        add("List.of()", List.of());
        add("List.of(1)", List.of(s("e", 0)));
        add("List.of(2)", List.of(s("e", 0), s("e", 1)));
        add("List.of(5)", List.of(s("e", 0), s("e", 1), s("e", 2), s("e", 3), s("e", 4)));
        add("Set.of()", Set.of());
        add("Set.of(1)", Set.of(s("e", 0)));
        add("Set.of(2)", Set.of(s("e", 0), s("e", 1)));
        add("Set.of(5)", Set.of(s("e", 0), s("e", 1), s("e", 2), s("e", 3), s("e", 4)));
        add("Map.of()", Map.of());
        add("Map.of(1)", Map.of(s("k", 0), s("v", 0)));
        add("Map.of(3)", Map.of(s("k", 0), s("v", 0), s("k", 1), s("v", 1), s("k", 2),
                s("v", 2)));

        // Wrappers.
        add("unmodifiableList of ArrayList 10",
                Collections.unmodifiableList(fill(new ArrayList<>(), 10)));
        add("unmodifiableMap of HashMap 12",
                Collections.unmodifiableMap(fillMap(new HashMap<>(), 12)));
        add("unmodifiableSet of HashSet 7",
                Collections.unmodifiableSet(fill(new HashSet<>(), 7)));
        add("synchronizedMap of HashMap 3",
                Collections.synchronizedMap(fillMap(new HashMap<>(), 3)));
        add("synchronizedList of ArrayList 2",
                Collections.synchronizedList(fill(new ArrayList<>(), 2)));

        // Object arrays with known fill.
        add("Object[10] empty", new Object[10]);
        Object[] three = new Object[10];
        three[0] = s("e", 0);
        three[4] = s("e", 4);
        three[9] = s("e", 9);
        add("Object[10] 3 set", three);
        Object[] full = new Object[10];
        for (int i = 0; i < full.length; i++) {
            full[i] = s("e", i);
        }
        add("Object[10] full", full);
        Object[] oneOfThree = new Object[3];
        oneOfThree[1] = s("e", 1);
        add("Object[3] 1 set", oneOfThree);
        add("Object[0]", new Object[0]);
        String[] half = new String[8];
        for (int i = 0; i < half.length; i += 2) {
            half[i] = s("e", i);
        }
        add("String[8] half", half);

        // Primitive arrays.
        int[] sevens = new int[100];
        Arrays.fill(sevens, 7);
        add("int[100] all 7", sevens);
        add("byte[64] all 0", new byte[64]);
        long[] minus = new long[3];
        Arrays.fill(minus, -1L);
        add("long[3] all -1", minus);
        char[] xs = new char[10];
        Arrays.fill(xs, 'x');
        add("char[10] all x", xs);
        boolean[] trues = new boolean[5];
        Arrays.fill(trues, true);
        add("boolean[5] all true", trues);
        double[] halves = new double[4];
        Arrays.fill(halves, 2.5);
        add("double[4] all 2.5", halves);
        add("int[1]", new int[] {5});
        add("int[0]", new int[0]);
        int[] vary = new int[10];
        for (int i = 0; i < vary.length; i++) {
            vary[i] = i;
        }
        add("int[10] 0 to 9", vary);
        short[] almost = new short[6];
        Arrays.fill(almost, (short) 3);
        almost[5] = 4;
        add("short[6] not constant", almost);

        // Strings with known duplicates.
        String shared = s("verne-dup-shared");
        String[] sharing = new String[20];
        sharing[0] = shared;
        for (int i = 1; i < sharing.length; i++) {
            sharing[i] = new String(shared);
        }
        add("20 strings, one array", sharing);
        String[] distinct = new String[30];
        for (int i = 0; i < distinct.length; i++) {
            distinct[i] = s("verne-dup-distinct");
        }
        add("30 strings, 30 arrays", distinct);
        String[] utf16 = new String[5];
        for (int i = 0; i < utf16.length; i++) {
            utf16[i] = s("verne-dup-\u0b86\u65e5");
        }
        add("5 UTF-16 strings", utf16);
        StringBuilder longText = new StringBuilder("verne-long-");
        while (longText.length() < 300) {
            longText.append('x');
        }
        String[] longs = new String[3];
        for (int i = 0; i < longs.length; i++) {
            longs[i] = s(longText.toString());
        }
        add("3 long strings", longs);
        String[] find = new String[12];
        for (int i = 0; i < find.length; i++) {
            find[i] = s("verne-find-", i + 1);
        }
        add("12 strings to find", find);

        // Objects with a class-specific label.
        StringBuilder sb = new StringBuilder(64);
        sb.append(s("verne-builder"));
        add("StringBuilder", sb);
        add("StringBuffer", new StringBuffer(s("verne-buffer")));
        add("Integer", Integer.valueOf(123456));
        add("Long", Long.valueOf(1234567890123L));
        add("Short", Short.valueOf((short) -1234));
        add("Byte", Byte.valueOf((byte) 7));
        add("Character", Character.valueOf('Z'));
        add("Boolean", Boolean.TRUE);
        add("Float", Float.valueOf(1.5f));
        add("Double", Double.valueOf(2.25));
        add("AtomicInteger", new AtomicInteger(42));
        add("AtomicLong", new AtomicLong(-7));
        add("AtomicBoolean", new AtomicBoolean(true));
        add("enum constant", Color.GREEN);
        add("class", Colliding.class);
        add("Thread", new Thread(null, null, s("verne-label-thread")));
        add("ThreadGroup", new ThreadGroup(s("verne-group")));
        add("URL", new URI(s("https://example.org:8080/dir/file.txt?q=1#frag")).toURL());
        add("File", new File(s("/tmp/verne/file.txt")));
        add("StackTraceElement", new StackTraceElement(s("com.example.Cls"), s("run"),
                s("Cls.java"), 42));
        add("StackTraceElement native", new StackTraceElement(s("com.example.Cls"),
                s("nat"), null, -2));
        add("char[] label", s("verne-char-label").toCharArray());
        add("byte[] label", s("verne-byte-label").getBytes(java.nio.charset.StandardCharsets.ISO_8859_1));
        // Last, so the slots above keep their numbers.
        add("ConcurrentHashMap contended", contended());
    }

    /**
     * A {@code ConcurrentHashMap} that 8 threads fill and then mostly empty at once, so that
     * its count is likely split between {@code baseCount} and counter cells (some of them
     * negative). Whether cells appeared is recorded in {@code expected.json}
     * ({@code counter_cells}); the size recorded is {@code size()} either way.
     */
    static ConcurrentHashMap<Object, Object> contended() throws InterruptedException {
        ConcurrentHashMap<Object, Object> m = new ConcurrentHashMap<>();
        int threads = 8;
        int each = 5000;
        java.util.concurrent.CyclicBarrier start = new java.util.concurrent.CyclicBarrier(threads);
        Thread[] ts = new Thread[threads];
        for (int t = 0; t < threads; t++) {
            int base = t * each;
            ts[t] = new Thread(() -> {
                try {
                    start.await();
                } catch (Exception e) {
                    throw new IllegalStateException(e);
                }
                for (int i = 0; i < each; i++) {
                    m.put(base + i, Boolean.TRUE);
                }
                // Keep one key in 50.
                for (int i = 0; i < each; i++) {
                    if (i % 50 != 0) {
                        m.remove(base + i);
                    }
                }
            });
            ts[t].start();
        }
        for (Thread t : ts) {
            t.join();
        }
        return m;
    }
}
