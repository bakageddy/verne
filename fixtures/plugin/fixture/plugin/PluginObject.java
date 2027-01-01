package fixture.plugin;

import fixture.DupName;

/**
 * Loaded by the "fixture-plugin" URLClassLoader (scenario item 10). This directory is compiled
 * separately and is not on the application class path.
 */
public final class PluginObject {
    public final int id;
    public final DupName dup;

    public PluginObject(int id, int dupId) {
        this.id = id;
        this.dup = new DupName(dupId);
    }
}
