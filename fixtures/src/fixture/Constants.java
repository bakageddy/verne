package fixture;

/** Interface constants (scenario item 9). */
public interface Constants {
    int ANSWER = 42;
    long BIG = 1L << 40;
    String NAME = "verne";
    /** Not a compile-time constant: assigned when the interface is initialised. */
    Marker MARKER = new Marker(5);

    /** Calling this initialises the interface. */
    static void init() {}
}
