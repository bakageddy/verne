package fixture;

/** Holder of the doubly-linked list: the immediate dominator of every DNode. */
public final class DList {
    public final int id;
    public DNode head;
    public DNode tail;
    public int size;

    public DList(int id) {
        this.id = id;
    }
}
