package fixture;

/**
 * Third level of the hierarchy, plus static fields of every type (scenario item 9). The
 * statics are not final, so they are plain fields of the class mirror set by {@code <clinit>}.
 */
public class Leaf extends Middle implements Constants {
    public static boolean S_BOOLEAN = true;
    public static byte S_BYTE = -128;
    public static char S_CHAR = '\u0b9c';
    public static short S_SHORT = -32768;
    public static int S_INT = -2147483648;
    public static long S_LONG = 9223372036854775807L;
    public static float S_FLOAT = 1.25f;
    public static double S_DOUBLE = -1024.0625;
    public static Object S_REF = new Marker(4);
    public static String S_STRING = new String("static-string".toCharArray());
    public static Object S_NULL = null;

    public boolean zLeaf;
    public byte bLeaf;
    public char cLeaf;
    public short sLeaf;
    public int iLeaf;
    public long jLeaf;
    public float fLeaf;
    public double dLeaf;
    public Object refLeaf;
    public int shadow;

    public Leaf(int id) {
        super(id);
    }
}
