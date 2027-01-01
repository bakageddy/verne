package fixturegen;

/**
 * Sizes and ids shared by the graph builder ({@code fixture.Builders}) and the expectation
 * writer. All compile-time constants, so the fixture classes inline them and never load this
 * class before the dump is written.
 */
public final class Spec {
    private Spec() {}

    public static final String SCENARIO = "graph";

    // 1. LinkedList of Items.
    public static final int ITEMS = 10_000;
    public static final int ITEM_BYTES = 64;

    // 2. Hand-written doubly-linked list.
    public static final int DLIST_ID = 1;
    public static final int DNODES = 100_000;

    // 3. HashMap<String, Value>.
    public static final int MAP_ENTRIES = 50_000;
    /** HashMap table length after 50,000 puts with the default capacity and load factor. */
    public static final int MAP_TABLE_LENGTH = 131_072;

    // 4. Dominator shapes (fixture.DomNode ids).
    public static final int SHARED_OWNER = 101;
    public static final int SHARED_MIDDLE = 102;
    public static final int SHARED_HOLDER1 = 103;
    public static final int SHARED_HOLDER2 = 104;
    public static final int SHARED_OBJECT = 105;
    public static final int DIAMOND_TOP = 201;
    public static final int DIAMOND_LEFT = 202;
    public static final int DIAMOND_RIGHT = 203;
    public static final int DIAMOND_BOTTOM = 204;
    public static final int DIAMOND_TAIL = 205;
    public static final int CYCLE1_A = 301;
    public static final int CYCLE1_B = 302;
    public static final int CYCLE1_C = 303;
    public static final int CYCLE2_A = 401;
    public static final int CYCLE2_B = 402;
    public static final int CYCLE2_C = 403;
    public static final int DOM_NODES = 16;
    public static final int CHAIN = 10_000;

    // 5. Reference targets (fixture.RefTarget ids).
    public static final int REF_WEAK_STRONG = 1;
    public static final int REF_WEAK_ONLY = 2;
    public static final int REF_SOFT_STRONG = 3;
    public static final int REF_SOFT_ONLY = 4;
    public static final int REF_PHANTOM_STRONG = 5;
    public static final int REF_PHANTOM_ONLY = 6;

    // 6. Threads.
    public static final int WORKERS = 3;
    public static final String WORKER_NAME_PREFIX = "fixture-worker-";
    public static final int MONITOR_ID = 1;

    // 7. Arrays.
    public static final int LONGS = 1_000_000;
    public static final int SPARSE = 100_000;
    public static final int GRID_ROWS = 3;
    public static final int GRID_COLS = 5;
    public static final int LEN_BOOLEANS = 3;
    public static final int LEN_BYTES = 5;
    public static final int LEN_CHARS = 7;
    public static final int LEN_SHORTS = 11;
    public static final int LEN_INTS = 13;
    public static final int LEN_LONGS = 17;
    public static final int LEN_FLOATS = 19;
    public static final int LEN_DOUBLES = 23;

    // 8. Strings.
    public static final int SAME_STRINGS = 1_000;
    public static final String SAME_CONTENT = "verne-same-content";
    public static final String LATIN1 = "Gr\u00fc\u00dfe aus K\u00f6ln, \u00bd caf\u00e9";
    /** Tamil and Japanese: forces the UTF-16 coder. */
    public static final String UTF16 = "\u0bb5\u0ba3\u0b95\u0bcd\u0b95\u0bae\u0bcd \u3053\u3093\u306b\u3061\u306f";
    /** Contains a surrogate pair (U+1F600). */
    public static final String SUPPLEMENTARY = "smile \ud83d\ude00 end";

    // 9. Hierarchy.
    public static final int BASE_ID = 1;
    public static final int MIDDLE_ID = 2;
    public static final int LEAF_ID = 3;

    // 10. Second class loader.
    public static final String PLUGIN_LOADER_NAME = "fixture-plugin";
    public static final int PLUGIN_OBJECT_ID = 1;
    public static final int DUP_APP_ID = 1;
    public static final int DUP_PLUGIN_ID = 2;

    // 11. Garbage.
    public static final int GARBAGE_CYCLE = 1_000;
    public static final int GARBAGE_SINGLE = 1_000;
}
