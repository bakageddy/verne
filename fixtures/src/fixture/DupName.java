package fixture;

/**
 * App-loader copy. A class with the same name and a different layout is loaded by the plugin
 * class loader (see fixtures/plugin/fixture/DupName.java).
 */
public final class DupName {
    public final int id;

    public DupName(int id) {
        this.id = id;
    }
}
