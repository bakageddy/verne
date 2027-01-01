import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.TimeUnit;
import java.util.stream.Stream;
import javax.tools.JavaCompiler;
import javax.tools.ToolProvider;

/**
 * Builds the fixture heap dumps. Run from the repository root with the single-file launcher:
 *
 * <pre>
 * java fixtures/Generate.java [--out=target/fixtures] [--variants=g1,zgc] [--jobs=4] [--no-check]
 *      [--scenarios=graph,collections]
 *
 * The opt-in variant g1-grow (only with --variants) is g1 with 5,000 more list items.
 * </pre>
 *
 * Compiles fixtures/src (the scenarios), fixtures/plugin (classes for the second class loader)
 * and fixtures/check (the independent checker) into OUT/classes, then for every variant
 * launches one JVM that builds the graph and dumps its own heap, and one JVM that checks the
 * dump against its expectation file; then, for the variants of the collections scenario, one
 * JVM that builds the collections and dumps its heap (that scenario has no separate checker:
 * its expectation file is read back from the live objects). Writes OUT/fixtures.json listing
 * what was produced.
 */
public final class Generate {
    /** softCleared: the collector clears every SoftReference on the GC before a live dump. */
    record Variant(String name, boolean live, boolean softCleared, List<String> flags) {}

    static final String SCENARIO = "graph";
    /** JDK collections, strings and arrays of known content (collfixture.Main). */
    static final String COLLECTIONS = "collections";
    /** The collections scenario's variants: its content does not depend on the collector. */
    static final List<String> COLLECTION_VARIANTS = List.of("g1", "nocoops");
    /** The collections scenario reads JDK internals back by reflection. */
    static final List<String> OPENS = List.of("--add-opens=java.base/java.util=ALL-UNNAMED",
            "--add-opens=java.base/java.util.concurrent=ALL-UNNAMED",
            "--add-opens=java.base/java.lang=ALL-UNNAMED");
    static final List<String> COMMON = List.of("-Xmx256m", "-Xms64m");

    /** Live dumps everywhere except Epsilon, which never collects (see fixtures/README.md). */
    /**
     * Built only when named in --variants: g1 with 5,000 more items in Roots.ITEMS (ids 10000
     * to 14999), the newer dump of a known pair with graph-g1 (the baseline).
     */
    static final List<Variant> OPT_IN = List.of(
            new Variant("g1-grow", true, false, List.of("-XX:+UseG1GC", "-Dfixture.extraItems=5000")));

    static final List<Variant> VARIANTS = List.of(
            new Variant("g1", true, false, List.of("-XX:+UseG1GC")),
            new Variant("serial", true, false, List.of("-XX:+UseSerialGC")),
            new Variant("parallel", true, false, List.of("-XX:+UseParallelGC")),
            new Variant("nocoops", true, false, List.of("-XX:+UseG1GC", "-XX:-UseCompressedOops")),
            new Variant("align16", true, false, List.of("-XX:+UseG1GC", "-XX:ObjectAlignmentInBytes=16")),
            new Variant("zgc", true, false, List.of("-XX:+UseZGC", "-XX:-ZGenerational")),
            new Variant("zgc-gen", true, false, List.of("-XX:+UseZGC", "-XX:+ZGenerational")),
            new Variant("shenandoah", true, true, List.of("-XX:+UseShenandoahGC")),
            new Variant("epsilon", false, false, List.of("-XX:+UnlockExperimentalVMOptions",
                    "-XX:+UseEpsilonGC")));

    public static void main(String[] args) throws Exception {
        Path root = Path.of("").toAbsolutePath();
        Path out = root.resolve("target/fixtures");
        List<String> only = null;
        int jobs = Math.max(1, Math.min(4, Runtime.getRuntime().availableProcessors() / 2));
        boolean check = true;
        List<String> scenarios = List.of(SCENARIO, COLLECTIONS);
        for (String a : args) {
            if (a.startsWith("--out=")) out = root.resolve(a.substring(6));
            else if (a.startsWith("--variants=")) only = List.of(a.substring(11).split(","));
            else if (a.startsWith("--jobs=")) jobs = Integer.parseInt(a.substring(7));
            else if (a.equals("--no-check")) check = false;
            else if (a.startsWith("--scenarios=")) scenarios = List.of(a.substring(12).split(","));
            else throw new IllegalArgumentException("unknown argument " + a);
        }
        Path fixtures = root.resolve("fixtures");
        if (!Files.isDirectory(fixtures.resolve("src/fixture"))) {
            throw new IllegalStateException("run from the repository root (no fixtures/src here)");
        }
        long t0 = System.nanoTime();
        Path classes = out.resolve("classes");
        Path app = classes.resolve("app");
        Path plugin = classes.resolve("plugin");
        Path checker = classes.resolve("check");
        Path work = out.resolve("work");
        Files.createDirectories(work);
        compile(fixtures.resolve("src"), app);
        compile(fixtures.resolve("plugin"), plugin);
        compile(fixtures.resolve("check"), checker);
        System.out.printf("compiled in %.1f s%n", (System.nanoTime() - t0) / 1e9);

        String java = Path.of(System.getProperty("java.home"), "bin", "java").toString();
        List<Variant> todo = new ArrayList<>();
        for (Variant v : VARIANTS) if (only == null || only.contains(v.name())) todo.add(v);
        for (Variant v : OPT_IN) if (only != null && only.contains(v.name())) todo.add(v);
        if (only != null && todo.size() != only.size()) {
            throw new IllegalArgumentException("unknown variant in " + only);
        }

        ExecutorService pool = Executors.newFixedThreadPool(jobs);
        final Path outDir = out;
        final boolean doCheck = check;
        List<Future<Map<String, Object>>> results = new ArrayList<>();
        for (String sc : scenarios) {
            if (!sc.equals(SCENARIO) && !sc.equals(COLLECTIONS)) {
                throw new IllegalArgumentException("unknown scenario " + sc);
            }
        }
        for (Variant v : todo) {
            if (scenarios.contains(SCENARIO)) {
                results.add(pool.submit(() -> runVariant(java, v, outDir, app, plugin, checker, work, doCheck)));
            }
            if (scenarios.contains(COLLECTIONS) && COLLECTION_VARIANTS.contains(v.name())) {
                results.add(pool.submit(() -> runCollections(java, v, outDir, app, work)));
            }
        }
        pool.shutdown();
        List<Map<String, Object>> rows = new ArrayList<>();
        for (Future<Map<String, Object>> f : results) rows.add(f.get());

        System.out.println();
        System.out.printf("%-11s %-11s %-8s %-6s %10s %8s  %s%n", "scenario", "variant", "status", "live", "dump MB", "time s", "detail");
        boolean failed = false;
        for (Map<String, Object> r : rows) {
            System.out.printf("%-11s %-11s %-8s %-6s %10s %8s  %s%n", r.getOrDefault("scenario", SCENARIO), r.get("variant"), r.get("status"),
                    r.getOrDefault("live", ""), r.containsKey("dump_bytes")
                            ? String.format("%.1f", ((Long) r.get("dump_bytes")) / 1e6) : "",
                    r.containsKey("seconds") ? String.format("%.1f", (Double) r.get("seconds")) : "",
                    r.getOrDefault("detail", ""));
            failed |= r.get("status").equals("failed");
        }
        writeManifest(out, rows);
        System.out.printf("total %.1f s; manifest %s%n", (System.nanoTime() - t0) / 1e9,
                root.relativize(out.resolve("fixtures.json")));
        if (failed) System.exit(1);
    }

    static void compile(Path src, Path dest) throws IOException {
        List<String> files;
        try (Stream<Path> s = Files.walk(src)) {
            files = s.filter(p -> p.toString().endsWith(".java")).map(Path::toString).sorted().toList();
        }
        deleteTree(dest);
        Files.createDirectories(dest);
        JavaCompiler javac = ToolProvider.getSystemJavaCompiler();
        List<String> opts = new ArrayList<>(List.of("--release", "21", "-g", "-encoding", "UTF-8",
                // Plain StringBuilder concatenation: no invokedynamic bootstrap noise in the heap.
                "-XDstringConcat=inline", "-d", dest.toString(), "-sourcepath", src.toString()));
        opts.addAll(files);
        int rc = javac.run(null, null, null, opts.toArray(new String[0]));
        if (rc != 0) throw new IllegalStateException("javac failed for " + src);
    }

    static Map<String, Object> runVariant(String java, Variant v, Path out, Path app, Path plugin,
            Path checker, Path work, boolean check) throws Exception {
        long t0 = System.nanoTime();
        Map<String, Object> r = new LinkedHashMap<>();
        r.put("variant", v.name());
        String base = SCENARIO + "-" + v.name();
        Path dump = out.resolve(base + ".hprof");
        Path expected = out.resolve(base + ".expected.json");
        Path log = work.resolve(base + ".log");
        // Remove this variant's previous outputs, including MAT index files next to the dump.
        try (Stream<Path> s = Files.list(out)) {
            for (Path p : s.toList()) {
                String n = p.getFileName().toString();
                if (Files.isRegularFile(p) && (n.startsWith(base + ".") || n.startsWith(base + "_"))) {
                    Files.delete(p);
                }
            }
        }

        List<String> flags = new ArrayList<>(COMMON);
        flags.addAll(v.flags());

        List<String> versionCmd = new ArrayList<>(List.of(java));
        versionCmd.addAll(flags);
        versionCmd.add("-version");
        Path versionFile = work.resolve(base + ".version.txt");
        int rc = exec(versionCmd, versionFile, 60);
        if (rc != 0) {
            r.put("status", "skipped");
            r.put("detail", "JVM rejected the flags: "
                    + Files.readString(versionFile).strip().lines().findFirst().orElse(""));
            return r;
        }

        List<String> cmd = new ArrayList<>(List.of(java));
        cmd.addAll(flags);
        cmd.addAll(List.of("-cp", app.toString(), "fixture.Main", dump.toString(),
                expected.toString(), v.name(), Boolean.toString(v.live()), plugin.toString(),
                versionFile.toString(), Boolean.toString(v.softCleared())));
        cmd.addAll(flags);
        rc = exec(cmd, log, 300);
        r.put("live", v.live());
        if (rc != 0 || !Files.exists(dump) || !Files.exists(expected)) {
            r.put("status", "failed");
            r.put("detail", "fixture JVM exit " + rc + ", see " + log);
            return r;
        }
        r.put("dump", dump.getFileName().toString());
        r.put("expected", expected.getFileName().toString());
        r.put("dump_bytes", Files.size(dump));
        r.put("flags", flags);
        if (check) {
            Path checkLog = work.resolve(base + ".check.log");
            rc = exec(List.of(java, "-Xmx3g", "-cp", checker.toString(), "fixturecheck.HprofCheck",
                    dump.toString(), expected.toString()), checkLog, 300);
            List<String> lines = Files.readAllLines(checkLog);
            String summary = lines.isEmpty() ? "" : lines.get(lines.size() - 1);
            r.put("status", rc == 0 ? "ok" : "failed");
            r.put("detail", rc == 0 ? summary : summary + ", see " + checkLog);
        } else {
            r.put("status", "unchecked");
        }
        r.put("seconds", (System.nanoTime() - t0) / 1e9);
        return r;
    }

    /** One dump of the collections scenario (live, no separate checker). */
    static Map<String, Object> runCollections(String java, Variant v, Path out, Path app,
            Path work) throws Exception {
        long t0 = System.nanoTime();
        Map<String, Object> r = new LinkedHashMap<>();
        r.put("scenario", COLLECTIONS);
        r.put("variant", v.name());
        String base = COLLECTIONS + "-" + v.name();
        Path dump = out.resolve(base + ".hprof");
        Path expected = out.resolve(base + ".expected.json");
        Path log = work.resolve(base + ".log");
        try (Stream<Path> s = Files.list(out)) {
            for (Path p : s.toList()) {
                String n = p.getFileName().toString();
                if (Files.isRegularFile(p) && (n.startsWith(base + ".") || n.startsWith(base + "_"))) {
                    Files.delete(p);
                }
            }
        }
        List<String> flags = new ArrayList<>(COMMON);
        flags.addAll(v.flags());
        List<String> versionCmd = new ArrayList<>(List.of(java));
        versionCmd.addAll(flags);
        versionCmd.add("-version");
        Path versionFile = work.resolve(base + ".version.txt");
        if (exec(versionCmd, versionFile, 60) != 0) {
            r.put("status", "skipped");
            r.put("detail", "JVM rejected the flags");
            return r;
        }
        List<String> cmd = new ArrayList<>(List.of(java));
        cmd.addAll(flags);
        cmd.addAll(OPENS);
        cmd.addAll(List.of("-cp", app.toString(), "collfixture.Main", dump.toString(),
                expected.toString(), v.name(), versionFile.toString()));
        cmd.addAll(flags);
        int rc = exec(cmd, log, 300);
        r.put("live", true);
        if (rc != 0 || !Files.exists(dump) || !Files.exists(expected)) {
            r.put("status", "failed");
            r.put("detail", "fixture JVM exit " + rc + ", see " + log);
            return r;
        }
        r.put("dump", dump.getFileName().toString());
        r.put("expected", expected.getFileName().toString());
        r.put("dump_bytes", Files.size(dump));
        r.put("flags", flags);
        r.put("status", "ok");
        r.put("detail", "no separate checker");
        r.put("seconds", (System.nanoTime() - t0) / 1e9);
        return r;
    }

    static int exec(List<String> cmd, Path log, int timeoutSeconds) throws Exception {
        Process p = new ProcessBuilder(cmd).redirectErrorStream(true)
                .redirectOutput(log.toFile()).start();
        if (!p.waitFor(timeoutSeconds, TimeUnit.SECONDS)) {
            p.destroyForcibly();
            return -1;
        }
        return p.exitValue();
    }

    static void writeManifest(Path out, List<Map<String, Object>> rows) throws IOException {
        StringBuilder sb = new StringBuilder("{\n  \"scenario\": \"" + SCENARIO + "\",\n  \"variants\": [\n");
        for (int i = 0; i < rows.size(); i++) {
            Map<String, Object> r = rows.get(i);
            sb.append("    {");
            int k = 0;
            for (Map.Entry<String, Object> e : r.entrySet()) {
                if (e.getKey().equals("seconds")) continue;
                if (k++ > 0) sb.append(", ");
                sb.append('"').append(e.getKey()).append("\": ").append(json(e.getValue()));
            }
            sb.append(i + 1 < rows.size() ? "},\n" : "}\n");
        }
        sb.append("  ]\n}\n");
        Files.writeString(out.resolve("fixtures.json"), sb.toString(), StandardCharsets.UTF_8);
    }

    static String json(Object v) {
        if (v instanceof String s) {
            return '"' + s.replace("\\", "\\\\").replace("\"", "\\\"") + '"';
        }
        if (v instanceof List<?> l) {
            List<String> parts = new ArrayList<>();
            for (Object o : l) parts.add(json(o));
            return "[" + String.join(", ", parts) + "]";
        }
        return String.valueOf(v);
    }

    static void deleteTree(Path p) throws IOException {
        if (!Files.exists(p)) return;
        try (Stream<Path> s = Files.walk(p)) {
            for (Path x : s.sorted((a, b) -> b.getNameCount() - a.getNameCount()).toList()) {
                Files.delete(x);
            }
        }
    }
}
