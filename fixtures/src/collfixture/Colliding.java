package collfixture;

/**
 * A map key whose hash code is chosen, to build known collisions. Comparable, so a bin of
 * colliding keys can become a red-black tree (HashMap, ConcurrentHashMap).
 */
public final class Colliding implements Comparable<Colliding> {
    public final int id;
    public final int hash;

    public Colliding(int id, int hash) {
        this.id = id;
        this.hash = hash;
    }

    @Override
    public int hashCode() {
        return hash;
    }

    @Override
    public boolean equals(Object o) {
        return o instanceof Colliding c && c.id == id;
    }

    @Override
    public int compareTo(Colliding o) {
        return Integer.compare(id, o.id);
    }

    @Override
    public String toString() {
        return "c" + id;
    }
}
