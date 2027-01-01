package fixture;

/** Unreachable object (scenario item 11). Ids 0..999 form a ring; 1000..1999 are single. */
public final class Garbage {
    public final int id;
    public Garbage next;

    public Garbage(int id) {
        this.id = id;
    }
}
