package fixture;

/** Link of the 10,000-deep chain (scenario item 4). */
public final class ChainNode {
    public final int id;
    public ChainNode next;

    public ChainNode(int id) {
        this.id = id;
    }
}
