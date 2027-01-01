package fixture;

import fixturegen.Spec;
import java.lang.ref.PhantomReference;
import java.lang.ref.ReferenceQueue;
import java.lang.ref.SoftReference;
import java.lang.ref.WeakReference;
import java.net.URL;
import java.net.URLClassLoader;
import java.nio.file.Path;
import java.util.HashMap;
import java.util.LinkedList;

/**
 * Builds the scenario graph. Every method returns nothing (or only what a caller must hold), so
 * no builder frame keeps graph objects alive: the dump must see them only through the named
 * roots.
 */
public final class Builders {
    private Builders() {}

    public static void buildAll(Path pluginClasses) throws Exception {
        linkedList();
        doublyLinkedList();
        hashMap();
        sharedObject();
        diamond();
        chain();
        cycleFromOneRoot();
        references();
        arrays();
        strings();
        hierarchy();
        secondLoader(pluginClasses);
    }

    // 1
    private static void linkedList() {
        LinkedList<Item> list = new LinkedList<>();
        // The grow variant adds items (the same shape, later ids) to compare two dumps.
        int items = Spec.ITEMS + Integer.getInteger("fixture.extraItems", 0);
        for (int i = 0; i < items; i++) {
            list.add(new Item(i, Spec.ITEM_BYTES));
        }
        Roots.ITEMS = list;
    }

    // 2
    private static void doublyLinkedList() {
        DList holder = new DList(Spec.DLIST_ID);
        DNode prev = null;
        for (int i = 0; i < Spec.DNODES; i++) {
            DNode n = new DNode(i);
            if (prev == null) {
                holder.head = n;
            } else {
                prev.next = n;
                n.prev = prev;
            }
            prev = n;
        }
        holder.tail = prev;
        holder.size = Spec.DNODES;
        Roots.DLIST = holder;
    }

    // 3
    private static void hashMap() {
        HashMap<String, Value> map = new HashMap<>();
        for (int i = 0; i < Spec.MAP_ENTRIES; i++) {
            map.put("key-" + i, new Value(i, i * 31L));
        }
        Roots.MAP = map;
    }

    // 4: owner -> middle -> holder1 -> shared; owner -> holder2 -> shared.
    private static void sharedObject() {
        DomNode owner = new DomNode(Spec.SHARED_OWNER);
        DomNode middle = new DomNode(Spec.SHARED_MIDDLE);
        DomNode h1 = new DomNode(Spec.SHARED_HOLDER1);
        DomNode h2 = new DomNode(Spec.SHARED_HOLDER2);
        DomNode shared = new DomNode(Spec.SHARED_OBJECT);
        owner.a = middle;
        owner.b = h2;
        middle.a = h1;
        h1.a = shared;
        h2.a = shared;
        Roots.SHARED_OWNER = owner;
    }

    // 4: top -> left, right; left -> bottom; right -> bottom; bottom -> tail.
    private static void diamond() {
        DomNode top = new DomNode(Spec.DIAMOND_TOP);
        DomNode left = new DomNode(Spec.DIAMOND_LEFT);
        DomNode right = new DomNode(Spec.DIAMOND_RIGHT);
        DomNode bottom = new DomNode(Spec.DIAMOND_BOTTOM);
        DomNode tail = new DomNode(Spec.DIAMOND_TAIL);
        top.a = left;
        top.b = right;
        left.a = bottom;
        right.a = bottom;
        bottom.a = tail;
        Roots.DIAMOND_TOP = top;
    }

    // 4: 0 -> 1 -> ... -> 9999.
    private static void chain() {
        ChainNode head = new ChainNode(0);
        ChainNode cur = head;
        for (int i = 1; i < Spec.CHAIN; i++) {
            ChainNode n = new ChainNode(i);
            cur.next = n;
            cur = n;
        }
        Roots.CHAIN_HEAD = head;
    }

    // 4: root -> a -> b -> c -> a.
    private static void cycleFromOneRoot() {
        DomNode a = new DomNode(Spec.CYCLE1_A);
        DomNode b = new DomNode(Spec.CYCLE1_B);
        DomNode c = new DomNode(Spec.CYCLE1_C);
        a.a = b;
        b.a = c;
        c.a = a;
        Roots.CYCLE1_ENTRY = a;
    }

    /**
     * 4: a -> b -> c -> a, with a held by {@code Roots.CYCLE2_ENTRY} and b returned to worker 1,
     * which keeps it in a local variable. Called on the worker thread.
     */
    static DomNode cycleEnteredFromTwoRoots() {
        DomNode a = new DomNode(Spec.CYCLE2_A);
        DomNode b = new DomNode(Spec.CYCLE2_B);
        DomNode c = new DomNode(Spec.CYCLE2_C);
        a.a = b;
        b.a = c;
        c.a = a;
        Roots.CYCLE2_ENTRY = a;
        return b;
    }

    // 5
    private static void references() {
        ReferenceQueue<Object> queue = new ReferenceQueue<>();
        RefTarget weakStrong = new RefTarget(Spec.REF_WEAK_STRONG);
        RefTarget softStrong = new RefTarget(Spec.REF_SOFT_STRONG);
        RefTarget phantomStrong = new RefTarget(Spec.REF_PHANTOM_STRONG);
        Roots.REF_QUEUE = queue;
        Roots.WEAK_STRONG = new WeakReference<>(weakStrong);
        Roots.WEAK_ONLY = new WeakReference<>(new RefTarget(Spec.REF_WEAK_ONLY));
        Roots.SOFT_STRONG = new SoftReference<>(softStrong);
        Roots.SOFT_ONLY = new SoftReference<>(new RefTarget(Spec.REF_SOFT_ONLY));
        Roots.PHANTOM_STRONG = new PhantomReference<>(phantomStrong, queue);
        Roots.PHANTOM_ONLY = new PhantomReference<>(new RefTarget(Spec.REF_PHANTOM_ONLY), queue);
        Roots.REF_STRONG_HOLDER = new Object[] {weakStrong, softStrong, phantomStrong};
    }

    // 7
    private static void arrays() {
        long[] longs = new long[Spec.LONGS];
        for (int i = 0; i < longs.length; i++) {
            longs[i] = i;
        }
        Roots.LONGS = longs;

        Object[] sparse = new Object[Spec.SPARSE];
        for (int i = 0; i < sparse.length; i += 2) {
            sparse[i] = new ArrayElem(i);
        }
        Roots.SPARSE = sparse;

        Roots.EMPTY_INTS = new int[0];
        Roots.EMPTY_OBJECTS = new Object[0];

        int[][] grid = new int[Spec.GRID_ROWS][Spec.GRID_COLS];
        for (int r = 0; r < Spec.GRID_ROWS; r++) {
            for (int c = 0; c < Spec.GRID_COLS; c++) {
                grid[r][c] = r * 10 + c;
            }
        }
        Roots.GRID = grid;

        // Element i holds i (booleans: i is odd).
        boolean[] z = new boolean[Spec.LEN_BOOLEANS];
        byte[] b = new byte[Spec.LEN_BYTES];
        char[] c = new char[Spec.LEN_CHARS];
        short[] s = new short[Spec.LEN_SHORTS];
        int[] in = new int[Spec.LEN_INTS];
        long[] j = new long[Spec.LEN_LONGS];
        float[] f = new float[Spec.LEN_FLOATS];
        double[] d = new double[Spec.LEN_DOUBLES];
        for (int i = 0; i < z.length; i++) z[i] = (i & 1) == 1;
        for (int i = 0; i < b.length; i++) b[i] = (byte) i;
        for (int i = 0; i < c.length; i++) c[i] = (char) ('A' + i);
        for (int i = 0; i < s.length; i++) s[i] = (short) i;
        for (int i = 0; i < in.length; i++) in[i] = i;
        for (int i = 0; i < j.length; i++) j[i] = i;
        for (int i = 0; i < f.length; i++) f[i] = i;
        for (int i = 0; i < d.length; i++) d[i] = i;
        Roots.BOOLEANS = z;
        Roots.BYTES = b;
        Roots.CHARS = c;
        Roots.SHORTS = s;
        Roots.INTS = in;
        Roots.LONGS_SMALL = j;
        Roots.FLOATS = f;
        Roots.DOUBLES = d;
    }

    // 8: new String(char[]) copies, so no value array is shared and nothing is interned.
    private static void strings() {
        char[] same = Spec.SAME_CONTENT.toCharArray();
        String[] strings = new String[Spec.SAME_STRINGS];
        for (int i = 0; i < strings.length; i++) {
            strings[i] = new String(same);
        }
        Roots.SAME_STRINGS = strings;
        Roots.LATIN1 = new String(Spec.LATIN1.toCharArray());
        Roots.UTF16 = new String(Spec.UTF16.toCharArray());
        Roots.SUPPLEMENTARY = new String(Spec.SUPPLEMENTARY.toCharArray());
        Roots.EMPTY_STRING = new String(new char[0]);
    }

    // 9
    private static void hierarchy() {
        Roots.BASE = new Base(Spec.BASE_ID);
        Roots.MIDDLE = new Middle(Spec.MIDDLE_ID);
        Leaf l = new Leaf(Spec.LEAF_ID);
        l.zBase = true;
        l.bBase = -12;
        l.cBase = '\u0416';
        l.sBase = -1234;
        l.iBase = 123456789;
        l.jBase = -1234567890123L;
        l.fBase = 3.5f;
        l.dBase = -2.25;
        l.refBase = new Marker(1);
        ((Base) l).shadow = 10;
        l.zMiddle = false;
        l.bMiddle = 127;
        l.cMiddle = 'z';
        l.sMiddle = 32767;
        l.iMiddle = -1;
        l.jMiddle = 1L << 62;
        l.fMiddle = -0.5f;
        l.dMiddle = 1e-3;
        l.refMiddle = new Marker(2);
        ((Middle) l).shadow = 20;
        l.zLeaf = true;
        l.bLeaf = 0;
        l.cLeaf = '\u3042';
        l.sLeaf = 7;
        l.iLeaf = 2147483647;
        l.jLeaf = -9223372036854775808L;
        l.fLeaf = 6.75f;
        l.dLeaf = 1.0e100;
        l.refLeaf = new Marker(3);
        l.shadow = 30;
        Roots.LEAF = l;
        Constants.init();
    }

    // 10: parent is the platform loader, so the plugin loader cannot see the app classpath and
    // defines its own fixture.DupName.
    private static void secondLoader(Path pluginClasses) throws Exception {
        Roots.DUP_APP = new DupName(Spec.DUP_APP_ID);
        URLClassLoader loader = new URLClassLoader(
                Spec.PLUGIN_LOADER_NAME,
                new URL[] {pluginClasses.toUri().toURL()},
                ClassLoader.getPlatformClassLoader());
        Class<?> cls = Class.forName("fixture.plugin.PluginObject", true, loader);
        Roots.PLUGIN = cls.getConstructor(int.class, int.class)
                .newInstance(Spec.PLUGIN_OBJECT_ID, Spec.DUP_PLUGIN_ID);
    }

    // 11: nothing refers to these after this method returns.
    public static void makeGarbage() {
        Garbage first = new Garbage(0);
        Garbage prev = first;
        for (int i = 1; i < Spec.GARBAGE_CYCLE; i++) {
            Garbage g = new Garbage(i);
            prev.next = g;
            prev = g;
        }
        prev.next = first;
        Roots.SINK = first;
        for (int i = 0; i < Spec.GARBAGE_SINGLE; i++) {
            Roots.SINK = new Garbage(Spec.GARBAGE_CYCLE + i);
        }
        Roots.SINK = null;
    }
}
