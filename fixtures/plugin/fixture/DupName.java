package fixture;

/**
 * Plugin-loader copy of fixture.DupName. Same name as the app-loader class, different layout
 * (one extra field), so a class must be identified by its id, not its name.
 */
public final class DupName {
    public final int id;
    public final long pluginOnly;

    public DupName(int id) {
        this.id = id;
        this.pluginOnly = -id;
    }
}
