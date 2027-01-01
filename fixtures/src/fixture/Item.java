package fixture;

/** Element of {@code Roots.ITEMS} (scenario item 1). */
public final class Item {
    public final int id;
    public final byte[] data;

    public Item(int id, int size) {
        this.id = id;
        this.data = new byte[size];
        java.util.Arrays.fill(this.data, (byte) id);
    }
}
