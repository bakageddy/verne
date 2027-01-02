<p align="center">
  <img src="packaging/verne.svg" alt="verne's icon: a little black sun with a face" width="128" height="128">
</p>

<h1 align="center">verne</h1>

<p align="center">A fast, low-memory analyzer for JVM heap dumps (HPROF), written in Rust.</p>

<p align="center">
  <a href="https://github.com/bakageddy/verne/actions/workflows/ci.yaml"><img src="https://github.com/bakageddy/verne/actions/workflows/ci.yaml/badge.svg?branch=main" alt="CI status"></a>
  <a href="https://github.com/bakageddy/verne/actions/workflows/release.yaml"><img src="https://github.com/bakageddy/verne/actions/workflows/release.yaml/badge.svg" alt="Release build status"></a>
  <a href="https://github.com/bakageddy/verne/releases/latest"><img src="https://img.shields.io/github/v/release/bakageddy/verne" alt="Latest release"></a>
  <a href="https://github.com/bakageddy/verne/releases"><img src="https://img.shields.io/github/downloads/bakageddy/verne/total" alt="Downloads"></a>
  <a href="https://github.com/bakageddy/verne/issues"><img src="https://img.shields.io/github/issues/bakageddy/verne" alt="Open issues"></a>
  <a href="https://github.com/bakageddy/verne/pulls"><img src="https://img.shields.io/github/issues-pr/bakageddy/verne" alt="Open pull requests"></a>
  <a href="#license"><img src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue" alt="License: MIT or Apache 2.0"></a>
  <img src="https://img.shields.io/badge/rust-1.100-orange" alt="Rust 1.100">
</p>

<p align="center">
  <a href="#status">Status</a> ·
  <a href="#speed">Speed</a> ·
  <a href="#build-and-try">Build and try</a> ·
  <a href="https://github.com/bakageddy/verne/releases/latest">Download</a> ·
  <a href="#development">Development</a> ·
  <a href="#roadmap">Roadmap</a>
</p>

verne answers the questions Eclipse MAT answers (what is on the heap, what keeps it alive, what
is leaking) in seconds instead of minutes. It is one engine with three faces: a command line
meant for scripts and AI agents, a desktop app, and the same app in a browser tab.

The name joins the Tamil *ver* and the Japanese *ne*. Both mean "root", as in GC roots.

> **This project is fully vibe-coded.** All of the code was written by AI coding agents, directed
> and reviewed through conversation, as an experiment to try out GPUI and HPROF parsing. Read it,
> and rely on it, with that in mind.

## Status

Early, and moving. What exists today:

- HPROF parsing, the object reference graph, the dominator tree and retained sizes.
- An on-disk index in two stages (the reference graph; then dominators and retained sizes on
  request), reused across runs and opened without reading it (`docs/index-format.md`).
- The commands `verne index`, `info`, `histogram`, `cache` and `config`.
- A leak report, `verne report` (suspects, accumulation points, paths to GC roots, threads).
- Queries about single objects and classes: `verne inspect` (fields, statics, array elements),
  `refs`, `path` (from a GC root), `dominators`, `instances` and `threads`.
- Queries about sets of objects (chosen by id, class, class loader or a file of ids):
  `histogram` of a set by class, superclass, loader or package, `retained` (the exact retained
  set and size), `immediate-dominators`; and whole-heap listings `roots`, `loaders`,
  `duplicate-classes`, `big-drops` and `top`, as Eclipse MAT defines them.
- JDK collections read as Eclipse MAT reads them (the same size, capacity and entries for
  each of its collection classes): `verne collection` (one collection's entries or elements,
  paged, each with a label such as a string's text or an enum's name), `collections-by-size`,
  `collection-fill`, `map-collisions`, and for arrays `arrays-by-size`, `array-fill` and
  `constant-arrays`; over the heap or a set.
- Strings: `verne duplicate-strings` (texts held by several strings, the most wasteful first),
  `find-strings <regex>`, `char-array-waste` (for dumps of JDK 6 to 7u5), and
  `system-properties`; `verne info` shows the JVM version and arguments.
- Two dumps of one program compared (`verne diff <older> <newer>`): the histograms' difference
  by class, superclass, loader or package (Eclipse MAT's "Compare Snapshots"), the class-grouped
  dominator tree matched by class-name path (`--dominators`), threads matched by name
  (`--threads`), and the leak report's growth section (`verne report <dump> --baseline <older>`,
  MAT's "Leak Suspects by Snapshot Comparison").
- SQL over the index for agents and scripts: `verne sql <dump> "<query>"` and `verne schema`
  (Apache DataFusion; the tables, functions and example queries are in `docs/sql-schema.md`).
  `--attach base=<older.hprof>` adds another dump's tables as `base.objects`, `base.classes`,
  ... and its functions as `base_class_name(id)`, `base_dominated(id)`, ..., for comparisons
  `verne diff` does not make. SQL also reads what objects hold: the tables `strings`,
  `collections` and `system_properties`, and functions for an object's fields, an array's
  elements, a collection's entries, a string's text and an object's label.
- Developer commands that run the pipeline and print timings and counts as JSON.
- A desktop app (GPUI): open a dump, watch it index, and browse it through a sidebar of views
  that open as tabs (described at the end of "Build and try").
- A web version: the app in a browser tab, served from this machine by `verne serve`, with
  the dump read and indexed by the tab itself ("In the browser" under "Build and try").
- Results identical to Eclipse MAT 1.17 on a 46-million-object dump: the same immediate
  dominator, retained size and class for every reachable object.

Not built yet: a file-backed mode for dumps much larger than memory, "copy as SQL" and a
settings screen in the app, and signed installers (see "Roadmap"). `docs/mat-parity.md`
compares the features with Eclipse MAT's, one by one.

Known limits:

- On Linux the desktop app keeps the memory its parallel queries free, in glibc's per-thread
  arenas: 588 MB of anonymous memory after every view on a 46-million-object dump, against
  191 MB with `MALLOC_ARENA_MAX=2` and 83 MB with `MALLOC_ARENA_MAX=1` (queries are not
  slower with either). `just app` sets `MALLOC_ARENA_MAX=2`; set it yourself when starting
  `verne-app` directly. The app does not yet do this on its own.
- `verne path --all` for a set of objects searches the whole heap from the GC roots: seconds
  on a large dump, tens of seconds on a busy machine.
- Cancelling an index build takes effect at the next stage boundary inside the dominator
  computation, which can be a few seconds on a large dump.
- macOS and Windows builds are compiled and linted in CI but have not been run.
- The web version holds the index in the tab's memory, which ends at 4 GiB, and works on one
  thread: a dump of more than 48 million objects is refused, and the 46-million-object dump
  above takes about 70 seconds to open in Firefox and 3.8 GiB of that memory. It keeps no
  index between visits, leaves out the comparison views, and stops a running SQL query only
  between the batches the query produces. A SQL query there has 256 MiB to work in and no disk
  to spill to: on that dump a join of `refs` with `objects` fails with "Resources exhausted",
  while scans, filters and aggregates over all its objects answer in about a second. It has
  been run in Firefox 162 on Linux only.

## Speed

Measured on one 2.7 GB dump (46.2 million objects, 134 million references) on a Ryzen 7 8840HS
laptop with 8 cores, using 8 threads, with the dump in the page cache.

| Step | verne | Eclipse MAT 1.17 |
|---|---|---|
| Reference graph (enough for the class histogram and references) | 0.8 s | |
| Full analysis (dominators and retained sizes) | 4.2 to 4.4 s | 70 s |

Peak memory for the full analysis is 3.1 GB, with everything held in RAM. MAT was configured
with a 16 GB heap.

The web version opens the same dump, full analysis included, in about 70 s: it works on one
thread, in WebAssembly, inside the tab's 4 GiB (Firefox 162).

## Build and try

Each release on GitHub carries packages built there: the CLI and the desktop app as `.deb`
(a set built on Ubuntu 24.04 and a set built on 26.04),
`.rpm`, a macOS archive (Apple silicon) and a Windows `.zip`, the app also as a macOS `.dmg`
and, with the CLI, a Windows installer (`-setup.exe`), and the web version for Linux
(`verne` with `serve` and its site). None is signed, so macOS and Windows ask before the first
start. With Nix, `nix run github:bakageddy/verne` runs the CLI, `.#verne-app` the desktop app
on Linux, and `nix develop` gives the toolchain.

To build it yourself you need [rustup](https://rustup.rs) and [just](https://github.com/casey/just). The Rust version
is pinned in `rust-toolchain.toml`.

```
cargo build --release
./target/release/verne index /path/to/dump.hprof           # the reference graph
./target/release/verne index --full /path/to/dump.hprof    # plus dominators and retained sizes
./target/release/verne histogram /path/to/dump.hprof --limit 20 --sort retained
./target/release/verne sql /path/to/dump.hprof "SELECT class_name(class_id), count(*) FROM objects GROUP BY 1 ORDER BY 2 DESC LIMIT 10"
```

`verne index` builds what is missing of the dump's index and reuses what exists, so a second
run does nothing. `verne histogram` counts every object with the graph stage only, and reachable
objects with their classes' retained sizes once the full stage exists (a lower bound per class,
Eclipse MAT's minimum retained size). `verne info` shows the header, counts and index state
without building anything; `verne cache ls|rm|gc` manages the stored indexes and `verne config
path|show` the settings. Results are a table on a terminal and JSON otherwise (`--format`);
`verne --help` lists the exit codes. Indexes go under `--index-dir`, else `VERNE_INDEX_DIR`,
else `index_dir` in the config file, else the OS cache directory, never next to the dump. Every
command's JSON is documented in `docs/cli-json.md`.

Dumps are memory-mapped and parsed where they lie (the wasm build reads them positionally).
For a dump on a network file system, `--no-mmap` on any command that reads a dump (`index`,
`info`, `histogram`, the `debug` commands), or `mmap = false` in the config file, reads it with
positional reads instead. verne takes no lock on the dump: if another program truncates it while
verne reads it, verne says so and exits with code 3 (as when it changes in any other way).

An index build keeps large scratch arrays while it runs. `--storage memory|file|auto` (on the
CLI and on `verne-app`), or `storage` in the config file, says where: in memory, or file-backed
in scratch files of the dump's index folder. File-backed needs little memory and is slower.
`auto`, the default, indexes a dump file over 2 GiB file-backed and a smaller one in memory.
The index is the same either way.

```
./target/release/verne debug index /path/to/dump.hprof
```

`debug index` runs the whole pipeline and prints one JSON object: per-stage timings, memory,
object and edge counts, and the unreachable objects by class.

```
./target/release/verne report /path/to/dump.hprof [--threshold 10] [--detailed-threads 5]
```

`verne report` answers "which object is leaking, or which thread holds this much memory",
building the full stage of the index if it is missing. It lists the suspects (objects, threads,
or classes whose instances together retain at least the threshold share of the heap), where each
one's memory accumulates and what it is made of, the shortest path from a GC root that keeps it
alive (with the thread and stack frame when a thread holds it; like Eclipse MAT, not through the
referents of weak, soft and phantom references), every thread with its retained size and the
objects its frames hold, and the top consumers, under a one-paragraph verdict. Its JSON is
documented in `docs/report-json.md`.

```
./target/release/verne inspect /path/to/dump.hprof 0x7f0012345678   # or an object id
./target/release/verne refs /path/to/dump.hprof 12345 --in
./target/release/verne path /path/to/dump.hprof 12345 [--all] [--include-weak]
./target/release/verne dominators /path/to/dump.hprof [12345] [--depth 2] [--group-by package]
./target/release/verne instances /path/to/dump.hprof java.util.HashMap [--subclasses]
./target/release/verne threads /path/to/dump.hprof [main]
./target/release/verne histogram /path/to/dump.hprof --group-by package --filter '^com\.'
./target/release/verne retained /path/to/dump.hprof --class java.util.HashMap [--subclasses]
./target/release/verne immediate-dominators /path/to/dump.hprof --class java.lang.String
./target/release/verne roots /path/to/dump.hprof [--kind java_frame]
./target/release/verne loaders /path/to/dump.hprof
./target/release/verne big-drops /path/to/dump.hprof
./target/release/verne top /path/to/dump.hprof
./target/release/verne collections-by-size /path/to/dump.hprof [--class java.util.HashMap]
./target/release/verne collection /path/to/dump.hprof 0x7f0012345678 [--offset 25]
./target/release/verne duplicate-strings /path/to/dump.hprof [--limit 50]
./target/release/verne find-strings /path/to/dump.hprof 'jdbc:.*' [--whole]
./target/release/verne system-properties /path/to/dump.hprof
./target/release/verne diff /path/to/older.hprof /path/to/newer.hprof [--group-by package] [--full]
./target/release/verne diff /path/to/older.hprof /path/to/newer.hprof --dominators --depth 2
./target/release/verne diff /path/to/older.hprof /path/to/newer.hprof --threads
./target/release/verne report /path/to/newer.hprof --baseline /path/to/older.hprof
```

`diff` compares two dumps of one program, the older one first. Objects cannot be matched
between dumps (the collector moves them), so rows are matched by name: class names (same-named
classes of several loaders are one row, as in MAT's delta histogram), packages, the path of
class names in the class-grouped dominator tree, thread names. Differences are the newer dump's
figures minus the older one's, largest growth first; unchanged groups are left out unless
`--all`. With the full stage of both dumps the histograms count reachable objects and add
retained lower bounds; `--dominators`, `--threads` and `report --baseline` need it (`--full`
builds what is missing of both).

The set commands take `--object <id|0xADDR>`, `--class <name>` (with `--subclasses`), `--loader
<id|0xADDR>` and `--ids-from <file|->` (one id or address per line), repeatable; the set is their
union. A group's retained size in `histogram` is a lower bound (what the group's objects that no
other object of the group dominates retain, MAT's minimum retained size); `retained` computes
the precise size of a set. `path --exclude class:field,...` leaves out more references.

The object queries take an object id (as the other commands print them) or an address. `inspect`
shows an object's class chain, sizes, immediate dominator and fields (with the declaring class;
references with their target; strings as text), an array's first elements, or a class's statics
and loader. `refs` pages through outgoing or incoming references, named by field or index.
`path` finds the shortest path from a GC root, or with `--all` the merged tree of them. The ones
that need retained sizes or incoming references exit with code 5 when the full stage is missing,
unless `--full` is given to build it.

Two smaller developer commands exist: `verne debug graph` stops after the reference graph, and
`verne debug scan` stops after the first pass over the file.

The desktop app is `verne-app`: `just app` opens the start screen (with a file dialog),
`just app /path/to/dump.hprof` opens a dump directly. It needs the GUI libraries of the
platform and a GPU that GPUI can use (Vulkan on Linux). If no frame appears within 8 seconds it
says why and, when `VK_ICD_FILENAMES` is set, restarts once without it.

The theme button in the top bar opens a menu of colour themes: Verne (the default, which follows
the system's light or dark appearance), Gruvbox, GitHub, Everforest, One, Rosé Pine and Classic.
A pick applies at once and is remembered as `theme = "<id>"` in the config file (`verne config`
shows it; `theme = "system"` or no key follows the system). Text is set in the bundled IBM Plex
Sans; figures and addresses in the bundled Geist Mono.

The app's views are listed in a sidebar (overview, leak report, system properties, histogram,
dominator tree, top consumers, big drops, unreachable objects, collections, arrays, duplicate
strings, find strings, waste in char arrays, threads, GC roots, class loaders, duplicate
classes) and open as tabs; the dominator tree names, for each object, the member of its parent
that holds it (a field, an array index) when the parent refers to it directly; the collections and arrays views switch between MAT's groupings
(by size, fill ratio, map collisions; by size, fill ratio, constant values); a row's menu
(right click, the Menu key or Shift+F10) opens more for its class or object: its instances,
retained set, immediate dominators, its place in the dominator tree, its paths from the GC
roots. The object panel under a view offers the same actions as buttons.
The SQL view (sidebar group Query) runs a query with the engine of `verne sql` (Ctrl+Enter),
streams its rows into a table that sorts by its headers, keeps at most 100,000 rows (10,000 by
default), and opens a row with an `id` column in the object panel; Cancel stops the query, and
a side list of the tables, functions and example queries inserts them into the editor.
The start screen lists the dumps opened before (from the index folder) and takes a dropped
`.hprof` file. The object panel shows a collection's members in a Contents tab. The
menu's "Compare with another dump" opens a baseline (an earlier dump) with its own progress in
the top bar; while it is open the sidebar lists the histogram, dominator tree and thread
differences. The menu also switches sizes between exact bytes and binary units. Keys:

| Keys | Where | What |
|---|---|---|
| Ctrl+O | anywhere | Open a heap dump |
| Ctrl+K | main window | Go to an object id, a `0x` address or a class (part of its name) |
| Alt+Left, Alt+Right | main window | Back and forward, across tabs and the objects shown |
| Ctrl+W, middle click | main window | Close the tab |
| Ctrl+Tab, Ctrl+Shift+Tab | main window | Next and previous tab |
| Ctrl+1 to Ctrl+9 | main window | Open the sidebar's views, in order |
| Ctrl+B, Ctrl+0 | main window | Fold the sidebar; move the focus to it (then Up, Down, Enter) |
| Ctrl+F | main window | Focus the view's filter |
| F6 | main window | Move the focus between the view and the object panel |
| Ctrl+J | main window | Show or hide the object panel |
| Alt+O, Alt+I, Alt+P, Alt+F | main window | The object panel's outgoing and incoming references, paths from GC roots, fields |
| Up, Down, Page Up, Page Down, Home, End | tables | Move the selection |
| Left, Right | trees | Collapse (or go to the parent row), expand |
| Enter, double click | tables | The row's default action (list instances for a class, open the object otherwise); Space toggles a tree row |
| Ctrl+Enter | tables | Open the row's object in the object panel |
| Ctrl+I, Ctrl+D | tables | List the instances of the row's class; show the row's object in the dominator tree |
| Ctrl+C, Ctrl+Shift+C | tables | Copy the cell; copy the row as text |
| Menu, Shift+F10, right click | tables | The row's actions |
| Touchpad, Shift+wheel, the bar at the bottom | tables | Scroll sideways a table wider than its view |

Heap dumps contain whatever was in the process's memory, including secrets. verne only reads
them, and `.gitignore` excludes dump and index files.

### In the browser

The app also runs in a browser tab. The page is served from this machine and the tab reads the
dump itself: nothing is uploaded, and the server answers only on 127.0.0.1. When it serves a
dump, everything is under a random token in the address; without one the page is at `/`.

Each release also publishes the page at <https://bakageddy.github.io/verne/>, with nothing to
install: there you pick a dump from your own machine, and it stays on it.

```
just web-build        # the site, into target/web/site
cargo build --release -p verne-cli --features web
./target/release/verne serve /path/to/dump.hprof --site target/web/site
```

`just web-build` needs the `wasm32-unknown-unknown` target, `wasm-bindgen-cli` 0.2.132 and
node. `verne serve` prints the page's address. The page indexes the served dump in a Web
Worker and shows the desktop app's views, SQL included. Without a dump
(`verne serve --site target/web/site`) the page starts with "Open heap dump...", which reads a
file picked in the browser. `--port` chooses the port (7878 by default); the site folder is
`--site`, else `VERNE_WEB_DIR`, else `web` next to the executable. The built site is about
185 MB (28 MB compressed), most of it the SQL engine.

Three things of the desktop app are missing there: the list of dumps opened before, "Compare
with another dump" with its comparison views, and the remembered theme (a pick lasts until the
page is closed). The other limits are under "Known limits" above.

## Repository layout

| Path | What it is |
|---|---|
| `crates/verne-hprof` | HPROF parser over byte slices. No I/O, no dependencies, no unsafe code, no panics on malformed input. |
| `crates/verne-store` | Storage: dump sources, huge-page arrays, index folders and their mapped arrays, prefetch hints, CPU topology. The only crate allowed to use `unsafe`. |
| `crates/verne-graph` | Graph kernels on plain slices: DFS, Semi-NCA dominators, retained sizes, dominator order, transpose. |
| `crates/verne-index` | The indexing pipeline: scan, address index, class table, reference graph, the full index, and its on-disk form. |
| `crates/verne-engine` | Analyses over borrowed views of an index: the leak report, and per-object queries (decoding objects from the dump, references, paths, dominators, instances). |
| `crates/verne-sql` | SQL over an index (Apache DataFusion): tables whose columns point into the index's mappings, table and scalar functions, the schema document. |
| `crates/verne-cli` | The `verne` binary (`verne sql` and `verne schema` behind the default `sql` feature; `verne serve` behind the `web` feature, off by default). |
| `crates/verne-app` | The `verne-app` desktop app (GPUI), which also builds for wasm32 as the browser app: a registry of views shown as tabs (histogram, dominator tree, leak report, top consumers, GC roots and more) over row-index table and lazy tree-table widgets. `src/remote` is the protocol between the browser's page and its Web Worker, `web/` the page and the worker script. Not built by `just ci`. |
| `fixtures/` | Java programs that produce small heap dumps with known contents, under nine JVM configurations. |
| `fuzz/` | Fuzz targets for the parser and the index build (cargo-fuzz, a workspace of its own). |
| `tools/mat-check` | Compares verne's results with Eclipse MAT's own index files for the same dump. |
| `tools/web` | The browser checks behind `just web-selftest` and `just web-shot`: a WebDriver BiDi driver for Firefox and the two scripts. |
| `spikes/` | Throwaway experiments behind design decisions (GPUI table, DataFusion). Results are in `docs/spikes.md`. |

## Development

```
just ci          # format check, clippy with warnings as errors, tests, wasm32 build (no SQL)
just sql-check   # clippy and tests of verne-sql and of the CLI with SQL (builds DataFusion)
just fixtures    # generate the fixture dumps (needs JDK 21)
cargo test -p verne-index --release --test fixtures -- --ignored
cargo test -p verne-engine --release --test fixtures -- --ignored
cargo test -p verne-engine --release --test query_fixtures -- --ignored
just sql-fixtures   # the fixture questions through SQL
just mat-check /path/to/dump.hprof   # needs MAT's index files next to the dump
just app-check   # clippy and tests of the desktop app (needs the GUI libraries)
just app-selfcheck /path/to/dump.hprof   # scripted app run with layout and data checks, JSON out
just app-selfcheck-private /path/to/dump.hprof   # the same on a private X display (Xvfb)
just app-selfcheck-private-compare /path/to/baseline.hprof /path/to/dump.hprof   # with the comparison views
just app-shots   # the screenshot tour of the fixtures, both themes, into target/shots
just serve-check   # clippy and tests of `verne serve` (the CLI's `web` feature)
just web-check     # clippy of the app for wasm32, with SQL
just web-build     # the browser site, into target/web/site
just web-selftest /path/to/dump.hprof   # the site's worker and protocol in headless Firefox, JSON out
just web-shot out.png /path/to/dump.hprof   # the browser app drawn by Firefox on a private X display
```

`VERNE_APP_STARTUP_MARKS=1 verne-app dump.hprof` prints the start-up milestones once the first
view is being drawn.

CI runs `just ci` on Ubuntu, Fedora, Windows and macOS.

## Design notes

- **Same object model as MAT.** Every object's first reference is its class, objects held only
  by a stack frame belong to their thread, and unreachable objects are reported separately. This
  is what makes the numbers comparable.
- **Stable ids.** Objects are numbered in file order and never renumbered. Dominator order is
  stored as a separate permutation.
- **Staged index.** The default index stops at the reference graph, which is enough for
  histograms, instances, fields and references. Dominators, retained sizes and the leak report
  are built on request, as a second stage stored next to the first.
- **One interface, two homes for the data.** A view asks for pages of formatted rows through
  one handle. On the desktop that handle reads the index in the process; in the browser it
  sends messages to a Web Worker that holds the index.
- **Borrow, do not copy.** Parsed records borrow from the input, and stages hand each other
  slices.
- **Untrusted input.** A malformed dump produces an error, never a panic.

## Roadmap

Done: the on-disk staged index, the commands, SQL over the index, the comparison of two dumps,
the desktop app's views with a SQL view, sorting by every table's headers and colour themes,
and the web version. Next:

1. Desktop app: "copy as SQL", a settings screen, and less memory held after the collection
   and string views.
2. A file-backed mode with a memory budget, for dumps much larger than memory (the 20 GB
   class).
3. macOS and Windows: run the builds, which so far are only compiled and linted.
4. Signed macOS and Windows builds, and installers; the release's packages are unsigned.

Later: a compressed reference graph, for a smaller index. `docs/mat-parity.md` lists the
Eclipse MAT features not covered yet.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in
this project by you, as defined in the Apache-2.0 license, shall be dual licensed as above,
without any additional terms or conditions.

The app bundles two fonts under the SIL Open Font License 1.1: IBM Plex Sans
([crates/verne-app/assets/fonts/ibm-plex-sans/OFL.txt](crates/verne-app/assets/fonts/ibm-plex-sans/OFL.txt))
and Geist Mono
([crates/verne-app/assets/fonts/geist-mono/OFL.txt](crates/verne-app/assets/fonts/geist-mono/OFL.txt)).
