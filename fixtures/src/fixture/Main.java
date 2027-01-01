package fixture;

import com.sun.management.HotSpotDiagnosticMXBean;
import fixturegen.Spec;
import java.lang.management.ManagementFactory;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Arrays;
import java.util.List;

/**
 * Builds the scenario, parks the workers, dumps its own heap, then writes the expectation file.
 *
 * <pre>
 * java [variant flags] -cp classes/app fixture.Main DUMP EXPECTED VARIANT LIVE PLUGIN_DIR
 *      VERSION_FILE SOFT_REFS_CLEARED [variant flags...]
 * </pre>
 *
 * The trailing arguments repeat the variant flags so they can be recorded verbatim.
 */
public final class Main {
    private Main() {}

    public static void main(String[] args) throws Exception {
        if (args.length < 7) {
            throw new IllegalArgumentException(
                    "usage: fixture.Main DUMP EXPECTED VARIANT LIVE PLUGIN_DIR VERSION_FILE"
                            + " SOFT_REFS_CLEARED [FLAGS...]");
        }
        Path dump = Path.of(args[0]);
        Path expected = Path.of(args[1]);
        String variant = args[2];
        boolean live = Boolean.parseBoolean(args[3]);
        Path pluginClasses = Path.of(args[4]);
        Path versionFile = Path.of(args[5]);
        // Whether this collector clears every SoftReference on the GC that precedes a live dump.
        boolean softCleared = Boolean.parseBoolean(args[6]);
        List<String> flags = Arrays.asList(args).subList(7, args.length);

        Roots.STARTED = new java.util.concurrent.CountDownLatch(Spec.WORKERS);
        Roots.RELEASE = new java.util.concurrent.CountDownLatch(1);
        Builders.buildAll(pluginClasses);
        Builders.makeGarbage();

        WorkerThread[] workers = new WorkerThread[Spec.WORKERS];
        for (int i = 0; i < workers.length; i++) {
            workers[i] = new WorkerThread(i + 1);
            workers[i].start();
        }
        Roots.STARTED.await();
        for (WorkerThread w : workers) {
            while (w.getState() != Thread.State.WAITING) {
                Thread.sleep(5);
            }
        }

        Files.deleteIfExists(dump);
        HotSpotDiagnosticMXBean bean =
                ManagementFactory.getPlatformMXBean(HotSpotDiagnosticMXBean.class);
        bean.dumpHeap(dump.toString(), live);

        fixturegen.ExpectedWriter.write(expected, dump, variant, live, softCleared, flags,
                versionFile);

        Roots.RELEASE.countDown();
        for (WorkerThread w : workers) {
            w.join();
        }
    }
}
