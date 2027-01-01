package fixture;

/** Node of the hand-written doubly-linked list (scenario item 2). */
public final class DNode {
    public final int id;
    public DNode prev;
    public DNode next;

    public DNode(int id) {
        this.id = id;
    }
}
