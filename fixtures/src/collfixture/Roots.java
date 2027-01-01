package collfixture;

/**
 * Every structure of the {@code collections} scenario hangs off one slot of {@link #ALL}, in
 * the order {@code expected.json} lists them ({@code structures[i].slot == i}).
 */
public final class Roots {
    private Roots() {}

    /** The structures, by slot. */
    public static Object[] ALL;
    /** Keys of the WeakHashMap, held strongly so the dump keeps its entries. */
    public static Object[] WEAK_KEYS;
}
