package fixture;

import java.lang.ref.PhantomReference;
import java.lang.ref.ReferenceQueue;
import java.lang.ref.SoftReference;
import java.lang.ref.WeakReference;
import java.util.HashMap;
import java.util.LinkedList;
import java.util.concurrent.CountDownLatch;

/**
 * Every structure of the scenario hangs off one static field here, so tests can find it by
 * name ({@code fixture.Roots.<FIELD>}). Nothing else refers to these objects unless the
 * scenario says so.
 */
public final class Roots {
    private Roots() {}

    // 1
    public static LinkedList<Item> ITEMS;
    // 2
    public static DList DLIST;
    // 3
    public static HashMap<String, Value> MAP;
    // 4
    public static DomNode SHARED_OWNER;
    public static DomNode DIAMOND_TOP;
    public static ChainNode CHAIN_HEAD;
    public static DomNode CYCLE1_ENTRY;
    /** Node 401; node 402 of the same cycle is held by a local variable of worker 1. */
    public static DomNode CYCLE2_ENTRY;
    // 5
    public static ReferenceQueue<Object> REF_QUEUE;
    public static WeakReference<RefTarget> WEAK_STRONG;
    public static WeakReference<RefTarget> WEAK_ONLY;
    public static SoftReference<RefTarget> SOFT_STRONG;
    public static SoftReference<RefTarget> SOFT_ONLY;
    public static PhantomReference<RefTarget> PHANTOM_STRONG;
    public static PhantomReference<RefTarget> PHANTOM_ONLY;
    /** Strong references to RefTargets 1, 3 and 5. */
    public static Object[] REF_STRONG_HOLDER;
    // 6
    public static CountDownLatch STARTED;
    public static CountDownLatch RELEASE;
    // 7
    public static long[] LONGS;
    public static Object[] SPARSE;
    public static int[] EMPTY_INTS;
    public static Object[] EMPTY_OBJECTS;
    public static int[][] GRID;
    public static boolean[] BOOLEANS;
    public static byte[] BYTES;
    public static char[] CHARS;
    public static short[] SHORTS;
    public static int[] INTS;
    public static long[] LONGS_SMALL;
    public static float[] FLOATS;
    public static double[] DOUBLES;
    // 8
    public static String[] SAME_STRINGS;
    public static String LATIN1;
    public static String UTF16;
    public static String SUPPLEMENTARY;
    public static String EMPTY_STRING;
    // 9
    public static Base BASE;
    public static Middle MIDDLE;
    public static Leaf LEAF;
    // 10
    public static DupName DUP_APP;
    public static Object PLUGIN;
    // 11: used while building garbage so the JIT cannot elide it; null at dump time.
    public static Object SINK;
}
