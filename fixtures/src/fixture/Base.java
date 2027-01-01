package fixture;

/** Top of the three-level hierarchy (scenario item 9). One field of every type per level. */
public class Base {
    public final int id;
    public boolean zBase;
    public byte bBase;
    public char cBase;
    public short sBase;
    public int iBase;
    public long jBase;
    public float fBase;
    public double dBase;
    public Object refBase;
    /** Declared at every level with a different value: tests field shadowing. */
    public int shadow;

    public Base(int id) {
        this.id = id;
    }
}
