//! `verne`: heap dump analysis from the command line.
//!
//! Rules for this crate:
//! - Never interactive. Results go to stdout, diagnostics to stderr, exit codes are stable.
//! - This is the only crate that prints; all output goes through one output module.

mod cmd;
mod debug_graph;
mod debug_index;
mod debug_objects;
mod debug_queries;
mod debug_scan;
mod output;
mod rss;

use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, CommandFactory as _, FromArgMatches as _, Parser, Subcommand};
use verne_store::config::StorageMode;

use crate::cmd::{Common, Context, Shape};
use crate::output::OutputFormat;

#[derive(Debug, Parser)]
#[command(
    name = "verne",
    version,
    about = "Heap dump analysis for people and agents",
    after_help = cmd::EXIT_CODES_HELP
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

/// The commands of `verne --help`, by topic. Every command is in exactly one group.
const GROUPS: &[(&str, &[&str])] = &[
    (
        "Overview",
        &[
            "index",
            "info",
            "report",
            "top",
            "histogram",
            "system-properties",
        ],
    ),
    (
        "Objects",
        &["inspect", "refs", "path", "instances", "roots"],
    ),
    (
        "Dominators",
        &[
            "dominators",
            "retained",
            "immediate-dominators",
            "big-drops",
        ],
    ),
    ("Threads", &["threads"]),
    ("Classes and loaders", &["loaders", "duplicate-classes"]),
    (
        "Collections and arrays",
        &[
            "collection",
            "collections-by-size",
            "collection-fill",
            "map-collisions",
            "arrays-by-size",
            "array-fill",
            "constant-arrays",
        ],
    ),
    (
        "Strings",
        &["duplicate-strings", "find-strings", "char-array-waste"],
    ),
    ("Two dumps", &["diff"]),
    ("SQL", &["sql", "schema"]),
    ("Browser", &["serve"]),
    ("Housekeeping", &["cache", "config", "debug", "help"]),
];

/// The command line, with the top-level help listing the commands by topic.
fn command_line() -> clap::Command {
    let mut c = Cli::command();
    c.build();
    let width = c
        .get_subcommands()
        .map(|s| s.get_name().len())
        .max()
        .unwrap_or(0);
    let mut list = String::new();
    for (topic, names) in GROUPS {
        let mut lines = String::new();
        for name in *names {
            if let Some(s) = c.find_subcommand(name) {
                let about = s.get_about().map_or_else(String::new, ToString::to_string);
                let _ = writeln!(lines, "  {name:<width$}  {about}");
            }
        }
        if !lines.is_empty() {
            let _ = writeln!(list, "{topic}:\n{lines}");
        }
    }
    c.help_template(format!(
        "{{about-with-newline}}\n{{usage-heading}} {{usage}}\n\n{list}Options:\n{{options}}{{after-help}}"
    ))
}

/// Options of every stable command.
#[derive(Debug, Args)]
struct CommonArgs {
    #[arg(
        long,
        global = true,
        value_name = "DIR",
        help = "Root folder of the indexes (default: VERNE_INDEX_DIR, else the config file, \
                else the OS cache directory)"
    )]
    index_dir: Option<PathBuf>,
    /// Output format (default: table on a terminal, json otherwise); ndjson and csv print the
    /// rows of the commands that list rows.
    #[arg(long, global = true, value_enum)]
    format: Option<OutputFormat>,
    #[arg(long, global = true, value_name = "auto|memory|file", help = cmd::STORAGE_HELP)]
    storage: Option<StorageMode>,
}

impl CommonArgs {
    fn context(&self, shape: Shape) -> anyhow::Result<Context> {
        Context::new(Common {
            index_dir: self.index_dir.as_deref(),
            format: self.format,
            storage: self.storage,
        })?
        .check(shape)
    }
}

/// How a command that reads a dump reads it.
#[derive(Debug, Args)]
struct ReadArgs {
    /// Read the dump with positional reads instead of mapping it (for dumps on network file
    /// systems; `mmap = false` in the config file does the same).
    #[arg(long)]
    no_mmap: bool,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Build a dump's index (the graph stage; --full for dominators too).
    ///
    /// Build a dump's index: the graph stage, or with --full also dominators and retained
    /// sizes. What exists is reused; a second run does nothing.
    #[command(after_help = cmd::EXIT_CODES_HELP)]
    Index {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        /// Also build the full stage (dominators, retained sizes, inbound references).
        #[arg(long)]
        full: bool,
        /// Rebuild from the dump even if an index exists.
        #[arg(long)]
        force: bool,
        /// Worker threads (default: the config file, else one per physical core).
        #[arg(long)]
        threads: Option<usize>,
        /// Where the arrays are built (for measurements).
        #[arg(long, value_enum, default_value_t = Placement::Auto, hide = true)]
        placement: Placement,
        #[command(flatten)]
        read: ReadArgs,
        #[command(flatten)]
        common: CommonArgs,
    },
    /// Show a dump's header, counts and index state.
    ///
    /// Show a dump's header and counts and the state of its index (none, graph, full).
    /// Builds nothing.
    #[command(after_help = cmd::EXIT_CODES_HELP)]
    Info {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        #[command(flatten)]
        read: ReadArgs,
        #[command(flatten)]
        common: CommonArgs,
    },
    /// Objects and bytes per class, loader or package.
    ///
    /// Objects and bytes per class, superclass, class loader or package, over the heap, a set
    /// of objects (the selectors) or the unreachable objects. Builds the graph stage if there
    /// is no index. With the graph stage only, every object is counted, unreachable ones
    /// included; with the full stage, reachable objects only (as Eclipse MAT) and each
    /// group's retained size, a lower bound: what the group's objects that no other object of
    /// the group dominates retain (MAT's minimum retained size).
    #[command(after_help = SET_HELP)]
    Histogram {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        #[command(flatten)]
        hist: cmd::histogram::HistArgs,
        /// The unreachable objects per class, as the full stage stores them.
        #[arg(long)]
        unreachable: bool,
        #[command(flatten)]
        set: cmd::select::SetArgs,
        #[command(flatten)]
        query: QueryArgs,
    },
    /// The leak report: suspects, accumulation points, threads.
    ///
    /// The leak report: suspects, where their memory accumulates, what keeps them alive,
    /// threads and the top consumers. Builds the full stage if it is missing. JSON:
    /// docs/report-json.md.
    #[command(after_help = cmd::EXIT_CODES_HELP)]
    Report {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        /// A suspect retains at least this share of the reachable heap, in percent.
        #[arg(long, default_value_t = 10.0, value_parser = parse_percent)]
        threshold: f64,
        /// Threads shown with their stack and the objects each frame holds (the largest
        /// ones; thread suspects always are).
        #[arg(long, default_value_t = 5)]
        detailed_threads: usize,
        /// An older dump of the same program: adds a section naming the classes and
        /// class-grouped dominator-tree nodes whose retained size grew by more than the
        /// threshold (of the baseline's heap) since it, each with its accumulation point
        /// (Eclipse MAT's "Leak Suspects by Snapshot Comparison").
        #[arg(long, value_name = "OLDER.hprof")]
        baseline: Option<PathBuf>,
        /// Worker threads, if the index has to be built.
        #[arg(long)]
        threads: Option<usize>,
        #[command(flatten)]
        read: ReadArgs,
        #[command(flatten)]
        common: CommonArgs,
    },
    /// One object: fields, sizes, dominator, a class's statics.
    ///
    /// One object: class and superclasses, address, sizes, dominator, every field with its
    /// value, array elements, a class's statics and loader, a thread's name.
    #[command(after_help = OBJECT_HELP)]
    Inspect {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        /// The object: a decimal object id or a 0x address.
        object: String,
        /// Array elements shown.
        #[arg(long, default_value_t = 20)]
        elements: u64,
        /// Characters of strings shown.
        #[arg(long, default_value_t = 200)]
        chars: usize,
        #[command(flatten)]
        query: QueryArgs,
    },
    /// An object's outgoing or incoming references.
    ///
    /// An object's references: outgoing (default) with the field or array index holding each,
    /// or incoming (--in) with the referrer's field. Incoming needs the full stage.
    #[command(after_help = OBJECT_HELP)]
    Refs {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        /// The object: a decimal object id or a 0x address.
        object: String,
        /// Incoming references (referrers).
        #[arg(long = "in", conflicts_with = "outgoing")]
        incoming: bool,
        /// Outgoing references (the default).
        #[arg(long = "out")]
        outgoing: bool,
        #[command(flatten)]
        page: PageArgs,
        /// Characters of strings shown.
        #[arg(long, default_value_t = 80)]
        chars: usize,
        #[command(flatten)]
        query: QueryArgs,
    },
    /// What keeps an object, or a set of objects, alive.
    ///
    /// What keeps an object alive: the shortest path from a GC root (root kind, thread and
    /// stack frame), or with --all the merged shortest paths from every root. With a set
    /// (--object, --class, --loader, --ids-from) and --all, the shortest path to each member,
    /// merged into one tree from the roots, as Eclipse MAT's Merge Shortest Paths to GC Roots.
    /// Leaves out weak, soft and phantom referents and Finalizer.unfinalized, as Eclipse MAT
    /// does by default. Needs the full stage.
    #[command(after_help = SET_HELP)]
    Path {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        /// The object: a decimal object id or a 0x address (or give a set).
        #[arg(required_unless_present_any = ["objects", "classes", "loaders", "ids_from"])]
        object: Option<String>,
        #[command(flatten)]
        set: cmd::select::SetArgs,
        /// The merged tree of shortest paths from every GC root that reaches the object; for a
        /// set, the merged tree of the members' shortest paths.
        #[arg(long)]
        all: bool,
        /// Also follow the referents of weak, soft and phantom references and the finalizer
        /// queue (MAT's default excludes).
        #[arg(long)]
        include_weak: bool,
        /// Leave out more references, as `class:field,field` (the class a regular expression
        /// matched against the whole name, with subclasses; no fields: every reference of its
        /// objects). Repeatable.
        #[arg(long, value_name = "CLASS[:FIELD,...]")]
        exclude: Vec<String>,
        /// With --all: paths (GC roots) collected at most; for a set, the children listed per
        /// node, most members first (0: all of them).
        #[arg(long, default_value_t = 100)]
        limit: usize,
        /// For a set: nodes listed at most, in preorder, so the ones left out are the far ends
        /// of paths and the branches to fewer members (0: all of them).
        #[arg(long, default_value_t = 1000)]
        nodes: usize,
        #[command(flatten)]
        query: QueryArgs,
    },
    /// The dominator tree, optionally grouped.
    ///
    /// The dominator tree: its top, or the objects one object dominates, largest retained size
    /// first; optionally grouped by class, class loader or package. Needs the full stage.
    #[command(after_help = OBJECT_HELP)]
    Dominators {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        /// The object whose children are listed (default: the top of the tree).
        object: Option<String>,
        /// Levels listed.
        #[arg(long, default_value_t = 1)]
        depth: u32,
        /// Rows listed per parent (0: all of them).
        #[arg(long, default_value_t = 25)]
        limit: usize,
        /// Group the rows.
        #[arg(long, value_enum)]
        group_by: Option<cmd::dominators::GroupBy>,
        #[command(flatten)]
        rows: cmd::RowFilterArgs,
        #[command(flatten)]
        query: QueryArgs,
    },
    /// The objects of a class, largest retained first.
    ///
    /// The objects of a class, by name: with the full stage the reachable ones, largest
    /// retained size first; with the graph stage all of them, in file order.
    #[command(after_help = cmd::EXIT_CODES_HELP)]
    Instances {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        /// Class name as Java writes it (`java.lang.String`, `int[]`).
        class: String,
        /// Also the instances of its subclasses.
        #[arg(long)]
        subclasses: bool,
        #[command(flatten)]
        page: PageArgs,
        /// Characters of strings shown.
        #[arg(long, default_value_t = 60)]
        chars: usize,
        #[command(flatten)]
        rows: cmd::RowFilterArgs,
        #[command(flatten)]
        query: QueryArgs,
    },
    /// Threads, or one thread's stack and the objects its frames hold.
    ///
    /// Threads with name, class and retained size; or one thread (id, 0x address or name)
    /// with its stack and the objects each frame holds. Needs the full stage.
    #[command(after_help = cmd::EXIT_CODES_HELP)]
    Threads {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        /// One thread: object id, 0x address, or thread name.
        thread: Option<String>,
        #[command(flatten)]
        query: QueryArgs,
    },
    /// Run a SQL query over a dump's index.
    ///
    /// Run a SQL query over a dump's index (builds the graph stage if there is no index).
    /// `verne schema` lists the tables, columns and functions, with example queries.
    #[cfg(feature = "sql")]
    #[command(after_help = cmd::EXIT_CODES_HELP)]
    Sql(cmd::sql::Args),
    /// Print the SQL schema and example queries.
    ///
    /// Print the SQL schema: every table, column, type and function of `verne sql`, and
    /// example queries (Markdown on a terminal, JSON otherwise).
    #[cfg(feature = "sql")]
    Schema {
        /// Output format (default: table on a terminal, json otherwise).
        #[arg(long, value_enum)]
        format: Option<output::Format>,
    },
    /// Serve the browser build, and a dump if given, on 127.0.0.1.
    ///
    /// Serve the browser build's page, and a dump if given, on 127.0.0.1 only; the URL is
    /// printed on stdout. With a dump it carries a random token, which guards the dump; with
    /// none the page is at the root. The page reads the dump with HTTP Range requests and
    /// opens the files picked in it. Serves until killed.
    #[cfg(feature = "web")]
    Serve {
        /// Path to the `.hprof` file (read only); without it only the site is served.
        dump: Option<PathBuf>,
        /// Port on 127.0.0.1 (0: any free port).
        #[arg(long, default_value_t = 7878)]
        port: u16,
        /// The site directory (default: `VERNE_WEB_DIR`, else `web` next to the executable).
        #[arg(long, value_name = "DIR")]
        site: Option<PathBuf>,
    },
    /// The retained set of a set of objects, exactly.
    ///
    /// The retained set of a set of objects: what would be freed if they all went, exactly
    /// (Eclipse MAT's precise retained size), the lower bound for comparison (what the members
    /// no other member dominates retain), and the histogram of the retained objects. Needs the
    /// full stage.
    #[command(after_help = SET_HELP)]
    Retained {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        #[command(flatten)]
        set: cmd::select::SetArgs,
        #[command(flatten)]
        hist: cmd::histogram::HistArgs,
        #[command(flatten)]
        query: QueryArgs,
    },
    /// Who keeps a set of objects alive, by dominator class.
    ///
    /// Who keeps a set of objects alive: each member's immediate dominator, skipping up the
    /// dominator tree while the dominator's class matches --skip (by default JDK classes, as
    /// Eclipse MAT's Immediate Dominators), grouped by the dominator's class. Needs the full
    /// stage.
    #[command(name = "immediate-dominators", after_help = SET_HELP)]
    ImmediateDominators {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        #[command(flatten)]
        set: cmd::select::SetArgs,
        /// Skip dominators whose class name matches this regular expression (the whole name).
        /// Default: java\..*|javax\..*|com\.sun\..*|sun\..*|jdk\..*
        #[arg(long, value_name = "REGEX", conflicts_with = "no_skip")]
        skip: Option<String>,
        /// Skip no dominators.
        #[arg(long)]
        no_skip: bool,
        /// Show at most this many classes (0: all of them, the default).
        #[arg(long)]
        limit: Option<usize>,
        #[command(flatten)]
        query: QueryArgs,
    },
    /// The GC roots by kind and class, or the objects of one kind.
    ///
    /// The GC roots by kind, then class: root records, distinct objects, shallow and (full
    /// stage) retained sizes; with --kind, the objects of one kind, largest retained first.
    #[command(after_help = cmd::EXIT_CODES_HELP)]
    Roots {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        /// List the objects of this kind (`jni_global`, `java_frame`, `sticky_class`,
        /// `thread_object`, ...).
        #[arg(long)]
        kind: Option<String>,
        /// Rows skipped (with --kind).
        #[arg(long, default_value_t = 0)]
        offset: u64,
        /// Objects shown (with --kind), or classes per kind in the table (0: all of them).
        #[arg(long, default_value_t = 25)]
        limit: usize,
        /// Worker threads, if the index has to be built.
        #[arg(long)]
        threads: Option<usize>,
        #[command(flatten)]
        read: ReadArgs,
        #[command(flatten)]
        common: CommonArgs,
    },
    /// The class loaders and what they defined.
    ///
    /// The class loaders: each loader object, its parent and name, the classes it defined and
    /// the objects of those classes (Eclipse MAT's Class Loader Explorer).
    #[command(after_help = cmd::EXIT_CODES_HELP)]
    Loaders {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        /// Show at most this many loaders (0: all of them, the default).
        #[arg(long)]
        limit: Option<usize>,
        /// Worker threads, if the index has to be built.
        #[arg(long)]
        threads: Option<usize>,
        #[command(flatten)]
        read: ReadArgs,
        #[command(flatten)]
        common: CommonArgs,
    },
    /// Class names defined by more than one loader.
    ///
    /// Class names defined by more than one class loader, with each definition's loader and
    /// object count (Eclipse MAT's Duplicate Classes).
    #[command(name = "duplicate-classes", after_help = cmd::EXIT_CODES_HELP)]
    DuplicateClasses {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        /// Show at most this many class names (0: all of them, the default).
        #[arg(long)]
        limit: Option<usize>,
        /// Worker threads, if the index has to be built.
        #[arg(long)]
        threads: Option<usize>,
        #[command(flatten)]
        read: ReadArgs,
        #[command(flatten)]
        common: CommonArgs,
    },
    /// Accumulation points in the dominator tree.
    ///
    /// Accumulation points in the dominator tree: objects that retain much more than any one
    /// of their children, where many small objects add up (Eclipse MAT's Big Drops in
    /// Dominator Tree, with its defaults). Needs the full stage.
    #[command(name = "big-drops", after_help = cmd::EXIT_CODES_HELP)]
    BigDrops {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        /// A drop is more than this percent of the used heap.
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(0..=100))]
        threshold: u32,
        /// Dominators skip objects whose technical name (`class @ 0xaddress`) matches this
        /// regular expression. Default: JDK classes, as MAT.
        #[arg(long, value_name = "REGEX", conflicts_with = "no_skip")]
        skip: Option<String>,
        /// Skip no dominators.
        #[arg(long)]
        no_skip: bool,
        #[command(flatten)]
        query: QueryArgs,
    },
    /// The top consumers: objects, classes, loaders, packages.
    ///
    /// The top consumers: the biggest objects, classes, class loaders and packages by retained
    /// size, from the top of the dominator tree (Eclipse MAT's Top Consumers), for the heap or
    /// a set of objects. Needs the full stage.
    #[command(after_help = SET_HELP)]
    Top {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        /// List what retains more than this percent of the total.
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(0..=100))]
        threshold: u32,
        #[command(flatten)]
        set: cmd::select::SetArgs,
        #[command(flatten)]
        query: QueryArgs,
    },
    /// Compare two dumps: histograms, dominator trees, threads.
    ///
    /// Two dumps of one program compared, the older one first (the baseline): the difference
    /// of their histograms by class (or superclass, class loader, package), as Eclipse MAT's
    /// "Compare Snapshots"; with --dominators the top of the dominator tree grouped by class,
    /// matched by the path of class names; with --threads the threads matched by name. Builds
    /// the graph stage of both if there is no index; retained sizes, --dominators and
    /// --threads need the full stage of both (--full builds what is missing).
    #[command(after_help = cmd::EXIT_CODES_HELP)]
    Diff {
        /// The older dump (read only).
        baseline: PathBuf,
        /// The newer dump (read only).
        dump: PathBuf,
        #[command(flatten)]
        diff: cmd::diff::DiffArgs,
        /// Build the full stage of both dumps if it is missing.
        #[arg(long)]
        full: bool,
        /// Worker threads, if an index has to be built.
        #[arg(long)]
        workers: Option<usize>,
        #[command(flatten)]
        read: ReadArgs,
        #[command(flatten)]
        common: CommonArgs,
    },
    /// Texts held by several strings, most wasteful first.
    ///
    /// Texts held by several strings, the most wasteful first (Eclipse MAT's Group By Value
    /// on strings): strings, distinct character arrays and the bytes one copy would save.
    #[command(name = "duplicate-strings", after_help = SET_HELP)]
    DuplicateStrings {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        /// Texts held by at least this many strings.
        #[arg(long, default_value_t = 2)]
        min_count: u64,
        /// Texts shown (0: all of them).
        #[arg(long, default_value_t = 25)]
        limit: usize,
        /// Characters of each text shown.
        #[arg(long, default_value_t = 100)]
        chars: usize,
        #[command(flatten)]
        set: cmd::select::SetArgs,
        #[command(flatten)]
        query: QueryArgs,
    },
    /// Strings whose text matches a regular expression.
    ///
    /// Strings whose text matches a regular expression (Eclipse MAT's Find Strings), by object
    /// id, paged. Matches anywhere in the first 1,024 characters (--whole: all of them).
    #[command(name = "find-strings", after_help = SET_HELP)]
    FindStrings {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        /// The regular expression.
        pattern: String,
        /// Match the whole text (as MAT does), not anywhere in it.
        #[arg(long)]
        whole: bool,
        #[command(flatten)]
        page: PageArgs,
        /// Characters of each string shown.
        #[arg(long, default_value_t = 200)]
        chars: usize,
        #[command(flatten)]
        set: cmd::select::SetArgs,
        #[command(flatten)]
        query: QueryArgs,
    },
    /// Character arrays that strings use only part of.
    ///
    /// Character arrays that strings use only part of (Eclipse MAT's Waste in Char Arrays):
    /// only strings of the oldest layout (char[] with offset and count, JDK 6 to 7u5) share
    /// arrays this way; for others it says so.
    #[command(name = "char-array-waste", after_help = SET_HELP)]
    CharArrayWaste {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        /// Arrays with at least this many unused characters (MAT's default).
        #[arg(long, default_value_t = 50)]
        min_waste: u64,
        /// Arrays shown (0: all of them).
        #[arg(long, default_value_t = 25)]
        limit: usize,
        #[command(flatten)]
        set: cmd::select::SetArgs,
        #[command(flatten)]
        query: QueryArgs,
    },
    /// The JVM's system properties.
    ///
    /// The JVM's system properties by key (Eclipse MAT's System Properties): the entries of
    /// java.lang.System's props. Builds the graph stage if there is no index.
    #[command(name = "system-properties")]
    SystemProperties {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        #[command(flatten)]
        query: QueryArgs,
    },
    /// One collection's contents, paged.
    ///
    /// One collection's contents, paged (Eclipse MAT's Hash Entries, Extract List Values and
    /// Hash Set Values): a map's entries, a list's or set's elements, in storage order, with
    /// its size, capacity, fill and collision ratios. An object array reads as a list.
    #[command(after_help = OBJECT_HELP)]
    Collection {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        /// The collection: a decimal object id or a 0x address.
        object: String,
        #[command(flatten)]
        page: PageArgs,
        /// Characters of strings shown.
        #[arg(long, default_value_t = 200)]
        chars: usize,
        #[command(flatten)]
        query: QueryArgs,
    },
    /// Collections grouped by their number of elements.
    ///
    /// Collections grouped by their number of elements or entries (Eclipse MAT's
    /// Collections Grouped By Size), for the heap or a set of objects.
    #[command(name = "collections-by-size", after_help = SET_HELP)]
    CollectionsBySize {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        /// Show at most this many sizes (0: all of them, the default).
        #[arg(long)]
        limit: Option<usize>,
        #[command(flatten)]
        set: cmd::select::SetArgs,
        #[command(flatten)]
        query: QueryArgs,
    },
    /// How full collections are.
    ///
    /// How full collections are: size against the capacity of their backing array (Eclipse
    /// MAT's Collection Fill Ratio), with the bytes the empty slots take.
    #[command(name = "collection-fill", after_help = SET_HELP)]
    CollectionFill {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        /// Buckets per unit of fill ratio.
        #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u32).range(1..=1000))]
        segments: u32,
        #[command(flatten)]
        set: cmd::select::SetArgs,
        #[command(flatten)]
        query: QueryArgs,
    },
    /// How many entries of hash maps share a bucket.
    ///
    /// How many entries of hash maps share a bucket (Eclipse MAT's Map Collision Ratio).
    #[command(name = "map-collisions", after_help = SET_HELP)]
    MapCollisions {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        /// Buckets between 0 and 1.
        #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u32).range(1..=1000))]
        segments: u32,
        #[command(flatten)]
        set: cmd::select::SetArgs,
        #[command(flatten)]
        query: QueryArgs,
    },
    /// Arrays grouped by length and size.
    ///
    /// Arrays grouped by length and size (Eclipse MAT's Arrays Grouped By Size), for the heap
    /// or a set of objects.
    #[command(name = "arrays-by-size", after_help = SET_HELP)]
    ArraysBySize {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        /// Show at most this many groups (0: all of them, the default).
        #[arg(long)]
        limit: Option<usize>,
        #[command(flatten)]
        set: cmd::select::SetArgs,
        #[command(flatten)]
        query: QueryArgs,
    },
    /// How full object arrays are.
    ///
    /// How full object arrays are: non-null slots against length (Eclipse MAT's Array Fill
    /// Ratio), with the bytes the empty slots take.
    #[command(name = "array-fill", after_help = SET_HELP)]
    ArrayFill {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        /// Buckets between 0 and 1.
        #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u32).range(1..=1000))]
        segments: u32,
        #[command(flatten)]
        set: cmd::select::SetArgs,
        #[command(flatten)]
        query: QueryArgs,
    },
    /// Primitive arrays that hold one value throughout.
    ///
    /// Primitive arrays of more than one element that hold one value throughout (Eclipse
    /// MAT's Primitive Arrays With a Constant Value), grouped by type, length and value.
    #[command(name = "constant-arrays", after_help = SET_HELP)]
    ConstantArrays {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        /// Show at most this many groups (0: all of them, the default).
        #[arg(long)]
        limit: Option<usize>,
        #[command(flatten)]
        set: cmd::select::SetArgs,
        #[command(flatten)]
        query: QueryArgs,
    },
    /// The indexes in the index root.
    #[command(subcommand)]
    Cache(CacheCommand),
    /// The configuration.
    #[command(subcommand)]
    Config(ConfigCommand),
    /// Developer tools: measurements and internals.
    #[command(subcommand)]
    Debug(DebugCommand),
}

/// Options of the query commands.
#[derive(Debug, Args)]
struct QueryArgs {
    /// Build the full stage (dominators, retained sizes, inbound references) if it is missing.
    #[arg(long)]
    full: bool,
    /// Worker threads, if the index has to be built.
    #[arg(long)]
    threads: Option<usize>,
    #[command(flatten)]
    read: ReadArgs,
    #[command(flatten)]
    common: CommonArgs,
}

impl QueryArgs {
    fn context(&self, shape: Shape) -> anyhow::Result<Context> {
        self.read.context(&self.common, shape)
    }
}

/// Paging of long lists.
#[derive(Debug, Args)]
struct PageArgs {
    /// Rows skipped.
    #[arg(long, default_value_t = 0)]
    offset: u64,
    /// Rows shown (0: all of them).
    #[arg(long, default_value_t = 25)]
    limit: usize,
}

/// `--help` text of commands that take an object.
const OBJECT_HELP: &str = "\
Objects are named by their object id (decimal, as every command prints it) or by their
address (0x...).

Exit codes: 0 success, 1 failure, 2 wrong usage, 3 the dump changed, 4 the index is
locked, 5 the command needs the full stage (pass --full to build it).";

/// `--help` text of commands that take a set of objects.
const SET_HELP: &str = "\
Sets of objects: the union of every --object (id or 0x address), --class (reachable
instances with the full stage; --subclasses for theirs too), --loader (the instances of
the classes a loader defined) and --ids-from (a file, or - for stdin, with one id or
0x address per line).

Exit codes: 0 success, 1 failure (also unknown classes and objects), 2 wrong usage,
3 the dump changed, 4 the index is locked, 5 the command needs the full stage (pass
--full to build it).";

#[derive(Debug, Subcommand)]
enum CacheCommand {
    /// List the indexes, least recently used first.
    Ls {
        #[command(flatten)]
        common: CommonArgs,
    },
    /// Remove indexes by name (the folder name shown by `verne cache ls`).
    Rm {
        names: Vec<String>,
        /// Remove every index.
        #[arg(long, conflicts_with = "names")]
        all: bool,
        #[command(flatten)]
        common: CommonArgs,
    },
    /// Remove least recently used indexes until the root holds at most --max-size.
    Gc {
        /// Size limit, such as `20GiB` or `500MB`.
        #[arg(long, value_parser = parse_size)]
        max_size: u64,
        #[command(flatten)]
        common: CommonArgs,
    },
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    /// Print the config file's path (it may not exist).
    Path {
        #[command(flatten)]
        common: CommonArgs,
    },
    /// Print the effective settings and where each comes from.
    Show {
        #[command(flatten)]
        common: CommonArgs,
    },
}

impl ReadArgs {
    /// The context of a command that opens its dump through `Opened::open`, with this flag.
    fn context(&self, common: &CommonArgs, shape: Shape) -> anyhow::Result<Context> {
        let mut ctx = common.context(shape)?;
        ctx.no_mmap = self.no_mmap;
        Ok(ctx)
    }

    /// The read mode of a debug command (which reads no config file).
    fn mode(&self) -> verne_store::ReadMode {
        if self.no_mmap {
            verne_store::ReadMode::Positional
        } else {
            verne_store::ReadMode::Mapped
        }
    }
}

/// `--placement` of `verne index`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Placement {
    Auto,
    Ram,
    File,
}

fn parse_size(s: &str) -> Result<u64, String> {
    verne_store::config::parse_size(s).ok_or_else(|| format!("not a size: {s:?}"))
}

#[derive(Debug, Subcommand)]
enum DebugCommand {
    /// Scan the top-level records and run pass-1 statistics; print one JSON object.
    Scan {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        /// Worker threads for pass 1 (0 = one per physical core).
        #[arg(long, default_value_t = 0)]
        threads: usize,
        #[command(flatten)]
        read: ReadArgs,
    },
    /// Run the index front end (scan, pass 1, pass 2) and print counts and timings as JSON.
    Graph {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        /// Worker threads (0 = one per physical core).
        #[arg(long, default_value_t = 0)]
        threads: usize,
        /// Write the raw graph (`degree.u32`, `targets.u32`, `shallow.u32`, `roots.u32`,
        /// `thread_locals.u32`, `meta.json`) into this directory.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Read window per worker, in bytes.
        #[arg(long, default_value_t = verne_index::DEFAULT_WINDOW)]
        window: u64,
        /// Bytes of finished edges held for a slower earlier unit before workers pause.
        #[arg(long, default_value_t = verne_index::DEFAULT_PENDING_LIMIT)]
        pending_limit: u64,
        #[command(flatten)]
        read: ReadArgs,
    },
    /// Run the whole in-memory index pipeline (front end, dominators, retained sizes) and
    /// print timings, memory, counts and the largest retained objects and threads as JSON.
    Index {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        /// Worker threads (0 = one per physical core).
        #[arg(long, default_value_t = 0)]
        threads: usize,
        #[command(flatten)]
        read: ReadArgs,
    },
    /// Time single-object reads and the pass over all records on the dump's index (built if
    /// missing), checking the pass against the stored histogram; print counts and timings as
    /// JSON (never values).
    Objects {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        /// Worker threads of the pass over the records (0 = one per physical core).
        #[arg(long, default_value_t = 0)]
        threads: usize,
        /// Also pass over the instances of this class only.
        #[arg(long)]
        class: Option<String>,
        /// With --class: decode the instances and find this field in each.
        #[arg(long, requires = "class")]
        field: Option<String>,
        /// Objects located.
        #[arg(long, default_value_t = 100_000)]
        sample: u32,
        /// Runs of each pass.
        #[arg(long, default_value_t = 3)]
        repeat: usize,
        /// Readahead advice for the mapped dump before the measurements.
        #[arg(long, value_enum)]
        advise: Option<Advise>,
        #[command(flatten)]
        read: ReadArgs,
        #[command(flatten)]
        common: CommonArgs,
    },
    /// Time every engine query in process on the dump's index (the full stage, built if
    /// missing): several runs each, paths over a sample of objects, and the two-dump
    /// comparisons with --baseline; print counts, digests and timings as JSON (never names
    /// or values).
    #[command(hide = true)]
    Queries {
        /// Path to the `.hprof` file (read only).
        dump: PathBuf,
        /// An older dump of the same program, for the comparisons.
        #[arg(long)]
        baseline: Option<PathBuf>,
        /// Runs of each query.
        #[arg(long, default_value_t = 5)]
        repeat: usize,
        /// Objects whose paths to GC roots are timed.
        #[arg(long, default_value_t = 300)]
        paths: u32,
        /// Only the queries whose name contains this.
        #[arg(long)]
        only: Option<String>,
        #[command(flatten)]
        read: ReadArgs,
        #[command(flatten)]
        common: CommonArgs,
    },
}

/// `--advise` of `verne debug objects`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Advise {
    Sequential,
    Random,
    Normal,
}

/// A percentage above 0 and at most 100.
fn parse_percent(s: &str) -> Result<f64, String> {
    let v: f64 = s.parse().map_err(|e| format!("{e}"))?;
    if v > 0.0 && v <= 100.0 {
        Ok(v)
    } else {
        Err("must be above 0 and at most 100".to_owned())
    }
}

fn run_debug(command: DebugCommand) -> anyhow::Result<()> {
    match command {
        DebugCommand::Scan {
            dump,
            threads,
            read,
        } => debug_scan::run(&dump, threads, read.mode()),
        DebugCommand::Graph {
            dump,
            threads,
            out,
            window,
            pending_limit,
            read,
        } => debug_graph::run(&debug_graph::Args {
            dump: &dump,
            threads,
            out: out.as_deref(),
            window,
            pending_limit,
            mode: read.mode(),
        }),
        DebugCommand::Index {
            dump,
            threads,
            read,
        } => debug_index::run(&dump, threads, read.mode()),
        DebugCommand::Objects {
            dump,
            threads,
            class,
            field,
            sample,
            repeat,
            advise,
            read,
            common,
        } => read
            .context(&common, Shape::Document("debug objects"))
            .and_then(|ctx| {
                debug_objects::run(
                    &ctx,
                    &debug_objects::Args {
                        dump: &dump,
                        threads,
                        class: class.as_deref(),
                        field: field.as_deref(),
                        sample,
                        repeat,
                        advise: advise.map(|a| match a {
                            Advise::Sequential => verne_store::AccessPattern::Sequential,
                            Advise::Random => verne_store::AccessPattern::Random,
                            Advise::Normal => verne_store::AccessPattern::Normal,
                        }),
                    },
                )
            }),
        DebugCommand::Queries {
            dump,
            baseline,
            repeat,
            paths,
            only,
            read,
            common,
        } => read
            .context(&common, Shape::Document("debug queries"))
            .and_then(|ctx| {
                debug_queries::run(
                    &ctx,
                    &debug_queries::Args {
                        dump: &dump,
                        baseline: baseline.as_deref(),
                        repeat,
                        paths,
                        only: only.as_deref(),
                    },
                )
            }),
    }
}

#[allow(clippy::too_many_lines)] // one arm per command
fn main() -> ExitCode {
    let cli = Cli::from_arg_matches(&command_line().get_matches()).unwrap_or_else(|e| e.exit());
    let result = match cli.command {
        Command::Index {
            dump,
            full,
            force,
            threads,
            placement,
            read,
            common,
        } => common.context(Shape::Document("index")).and_then(|ctx| {
            cmd::index::run(
                &ctx,
                &cmd::index::Args {
                    dump: &dump,
                    full,
                    force,
                    threads,
                    no_mmap: read.no_mmap,
                    placement: match placement {
                        Placement::Auto => verne_index::disk::PlacementPolicy::Auto,
                        Placement::Ram => verne_index::disk::PlacementPolicy::Ram,
                        Placement::File => verne_index::disk::PlacementPolicy::File,
                    },
                },
            )
        }),
        Command::Info { dump, read, common } => common
            .context(Shape::Document("info"))
            .and_then(|ctx| cmd::info::run(&ctx, &dump, read.no_mmap)),
        Command::Histogram {
            dump,
            hist,
            unreachable,
            set,
            query,
        } => query.context(Shape::Rows).and_then(|ctx| {
            cmd::histogram::run(
                &ctx,
                &cmd::histogram::Args {
                    dump: &dump,
                    hist: &hist,
                    unreachable,
                    set: &set,
                    full: query.full,
                    threads: query.threads,
                },
            )
        }),
        Command::Report {
            dump,
            threshold,
            detailed_threads,
            baseline,
            threads,
            read,
            common,
        } => read
            .context(&common, Shape::Document("report"))
            .and_then(|ctx| {
                cmd::report::run(
                    &ctx,
                    &cmd::report::Args {
                        dump: &dump,
                        threshold,
                        detailed_threads,
                        threads,
                        baseline: baseline.as_deref(),
                    },
                )
            }),
        Command::Inspect {
            dump,
            object,
            elements,
            chars,
            query,
        } => query.context(Shape::Document("inspect")).and_then(|ctx| {
            cmd::inspect::run(
                &ctx,
                &cmd::inspect::Args {
                    dump: &dump,
                    object: &object,
                    elements,
                    chars,
                    full: query.full,
                    threads: query.threads,
                },
            )
        }),
        Command::Refs {
            dump,
            object,
            incoming,
            outgoing: _,
            page,
            chars,
            query,
        } => query.context(Shape::Rows).and_then(|ctx| {
            cmd::refs::run(
                &ctx,
                &cmd::refs::Args {
                    dump: &dump,
                    object: &object,
                    incoming,
                    offset: page.offset,
                    limit: page.limit,
                    chars,
                    full: query.full,
                    threads: query.threads,
                },
            )
        }),
        Command::Path {
            dump,
            object,
            set,
            all,
            include_weak,
            exclude,
            limit,
            nodes,
            query,
        } => query.context(Shape::Rows).and_then(|ctx| {
            cmd::path::run(
                &ctx,
                &cmd::path::Args {
                    dump: &dump,
                    object: object.as_deref(),
                    set: &set,
                    all,
                    include_weak,
                    exclude: &exclude,
                    limit,
                    nodes,
                    full: query.full,
                    threads: query.threads,
                },
            )
        }),
        Command::Dominators {
            dump,
            object,
            depth,
            limit,
            group_by,
            rows,
            query,
        } => query.context(Shape::Rows).and_then(|ctx| {
            cmd::dominators::run(
                &ctx,
                &cmd::dominators::Args {
                    dump: &dump,
                    object: object.as_deref(),
                    depth,
                    limit,
                    group_by,
                    rows: &rows,
                    full: query.full,
                    threads: query.threads,
                },
            )
        }),
        Command::Instances {
            dump,
            class,
            subclasses,
            page,
            chars,
            rows,
            query,
        } => query.context(Shape::Rows).and_then(|ctx| {
            cmd::instances::run(
                &ctx,
                &cmd::instances::Args {
                    dump: &dump,
                    class: &class,
                    subclasses,
                    offset: page.offset,
                    limit: page.limit,
                    chars,
                    rows: &rows,
                    full: query.full,
                    threads: query.threads,
                },
            )
        }),
        Command::Threads {
            dump,
            thread,
            query,
        } => query.context(Shape::Rows).and_then(|ctx| {
            cmd::threads::run(
                &ctx,
                &cmd::threads::Args {
                    dump: &dump,
                    thread: thread.as_deref(),
                    full: query.full,
                    threads: query.threads,
                },
            )
        }),
        #[cfg(feature = "sql")]
        Command::Sql(args) => return cmd::sql::main(&args),
        #[cfg(feature = "sql")]
        Command::Schema { format } => cmd::schema::run(format),
        #[cfg(feature = "web")]
        Command::Serve { dump, port, site } => cmd::serve::run(&cmd::serve::Args {
            dump: dump.as_deref(),
            port,
            site: site.as_deref(),
        }),
        Command::Retained {
            dump,
            set,
            hist,
            query,
        } => query.context(Shape::Rows).and_then(|ctx| {
            cmd::retained::run(
                &ctx,
                &cmd::retained::Args {
                    dump: &dump,
                    hist: &hist,
                    set: &set,
                    full: query.full,
                    threads: query.threads,
                },
            )
        }),
        Command::ImmediateDominators {
            dump,
            set,
            skip,
            no_skip,
            limit,
            query,
        } => query.context(Shape::Rows).and_then(|ctx| {
            cmd::immediate::run(
                &ctx,
                &cmd::immediate::Args {
                    dump: &dump,
                    set: &set,
                    skip: skip.as_deref(),
                    no_skip,
                    limit,
                    full: query.full,
                    threads: query.threads,
                },
            )
        }),
        Command::Roots {
            dump,
            kind,
            offset,
            limit,
            threads,
            read,
            common,
        } => read.context(&common, Shape::Rows).and_then(|ctx| {
            cmd::roots::run(
                &ctx,
                &cmd::roots::Args {
                    dump: &dump,
                    kind: kind.as_deref(),
                    offset,
                    limit,
                    threads,
                },
            )
        }),
        Command::Loaders {
            dump,
            limit,
            threads,
            read,
            common,
        } => read.context(&common, Shape::Rows).and_then(|ctx| {
            cmd::loaders::loaders(
                &ctx,
                &cmd::loaders::Args {
                    dump: &dump,
                    limit,
                    threads,
                },
            )
        }),
        Command::DuplicateClasses {
            dump,
            limit,
            threads,
            read,
            common,
        } => read.context(&common, Shape::Rows).and_then(|ctx| {
            cmd::loaders::duplicates(
                &ctx,
                &cmd::loaders::Args {
                    dump: &dump,
                    limit,
                    threads,
                },
            )
        }),
        Command::BigDrops {
            dump,
            threshold,
            skip,
            no_skip,
            query,
        } => query.context(Shape::Rows).and_then(|ctx| {
            cmd::big_drops::run(
                &ctx,
                &cmd::big_drops::Args {
                    dump: &dump,
                    threshold,
                    skip: skip.as_deref(),
                    no_skip,
                    full: query.full,
                    threads: query.threads,
                },
            )
        }),
        Command::Top {
            dump,
            threshold,
            set,
            query,
        } => query.context(Shape::Document("top")).and_then(|ctx| {
            cmd::top::run(
                &ctx,
                &cmd::top::Args {
                    dump: &dump,
                    threshold,
                    set: &set,
                    full: query.full,
                    threads: query.threads,
                },
            )
        }),
        Command::Diff {
            baseline,
            dump,
            diff,
            full,
            workers,
            read,
            common,
        } => read.context(&common, Shape::Rows).and_then(|ctx| {
            cmd::diff::run(
                &ctx,
                &cmd::diff::Args {
                    baseline: &baseline,
                    dump: &dump,
                    diff: &diff,
                    full,
                    workers,
                },
            )
        }),
        Command::DuplicateStrings {
            dump,
            min_count,
            limit,
            chars,
            set,
            query,
        } => query.context(Shape::Rows).and_then(|ctx| {
            cmd::strings::run(
                &ctx,
                &cmd::strings::Args {
                    dump: &dump,
                    query: cmd::strings::Query::Duplicates { min_count, limit },
                    chars,
                    set: &set,
                    full: query.full,
                    threads: query.threads,
                },
            )
        }),
        Command::CharArrayWaste {
            dump,
            min_waste,
            limit,
            set,
            query,
        } => query.context(Shape::Rows).and_then(|ctx| {
            cmd::strings::run(
                &ctx,
                &cmd::strings::Args {
                    dump: &dump,
                    query: cmd::strings::Query::Waste { min_waste, limit },
                    chars: 0,
                    set: &set,
                    full: query.full,
                    threads: query.threads,
                },
            )
        }),
        Command::FindStrings {
            dump,
            pattern,
            whole,
            page,
            chars,
            set,
            query,
        } => query.context(Shape::Rows).and_then(|ctx| {
            cmd::strings::run(
                &ctx,
                &cmd::strings::Args {
                    dump: &dump,
                    query: cmd::strings::Query::Find {
                        pattern: &pattern,
                        whole,
                        offset: page.offset,
                        limit: page.limit,
                    },
                    chars,
                    set: &set,
                    full: query.full,
                    threads: query.threads,
                },
            )
        }),
        Command::SystemProperties { dump, query } => query
            .context(Shape::Rows)
            .and_then(|ctx| cmd::sysprops::run(&ctx, &dump, query.threads)),
        Command::Collection {
            dump,
            object,
            page,
            chars,
            query,
        } => query.context(Shape::Rows).and_then(|ctx| {
            cmd::collection::run(
                &ctx,
                &cmd::collection::Args {
                    dump: &dump,
                    object: &object,
                    offset: page.offset,
                    limit: page.limit,
                    chars,
                    full: query.full,
                    threads: query.threads,
                },
            )
        }),
        Command::CollectionsBySize {
            dump,
            limit,
            set,
            query,
        } => query.context(Shape::Rows).and_then(|ctx| {
            cmd::collections::run(
                &ctx,
                &cmd::collections::Args {
                    dump: &dump,
                    query: cmd::collections::Query::BySize,
                    segments: 5,
                    limit,
                    set: &set,
                    full: query.full,
                    threads: query.threads,
                },
            )
        }),
        Command::CollectionFill {
            dump,
            segments,
            set,
            query,
        } => query.context(Shape::Rows).and_then(|ctx| {
            cmd::collections::run(
                &ctx,
                &cmd::collections::Args {
                    dump: &dump,
                    query: cmd::collections::Query::Fill,
                    segments,
                    limit: None,
                    set: &set,
                    full: query.full,
                    threads: query.threads,
                },
            )
        }),
        Command::MapCollisions {
            dump,
            segments,
            set,
            query,
        } => query.context(Shape::Rows).and_then(|ctx| {
            cmd::collections::run(
                &ctx,
                &cmd::collections::Args {
                    dump: &dump,
                    query: cmd::collections::Query::Collisions,
                    segments,
                    limit: None,
                    set: &set,
                    full: query.full,
                    threads: query.threads,
                },
            )
        }),
        Command::ArraysBySize {
            dump,
            limit,
            set,
            query,
        } => query.context(Shape::Rows).and_then(|ctx| {
            cmd::collections::run(
                &ctx,
                &cmd::collections::Args {
                    dump: &dump,
                    query: cmd::collections::Query::ArraysBySize,
                    segments: 5,
                    limit,
                    set: &set,
                    full: query.full,
                    threads: query.threads,
                },
            )
        }),
        Command::ArrayFill {
            dump,
            segments,
            set,
            query,
        } => query.context(Shape::Rows).and_then(|ctx| {
            cmd::collections::run(
                &ctx,
                &cmd::collections::Args {
                    dump: &dump,
                    query: cmd::collections::Query::ArrayFill,
                    segments,
                    limit: None,
                    set: &set,
                    full: query.full,
                    threads: query.threads,
                },
            )
        }),
        Command::ConstantArrays {
            dump,
            limit,
            set,
            query,
        } => query.context(Shape::Rows).and_then(|ctx| {
            cmd::collections::run(
                &ctx,
                &cmd::collections::Args {
                    dump: &dump,
                    query: cmd::collections::Query::Constant,
                    segments: 5,
                    limit,
                    set: &set,
                    full: query.full,
                    threads: query.threads,
                },
            )
        }),
        Command::Cache(CacheCommand::Ls { common }) => common
            .context(Shape::Rows)
            .and_then(|ctx| cmd::cache::ls(&ctx)),
        Command::Cache(CacheCommand::Rm { names, all, common }) => common
            .context(Shape::Document("cache rm"))
            .and_then(|ctx| cmd::cache::rm(&ctx, &names, all)),
        Command::Cache(CacheCommand::Gc { max_size, common }) => common
            .context(Shape::Document("cache gc"))
            .and_then(|ctx| cmd::cache::gc(&ctx, max_size)),
        Command::Config(ConfigCommand::Path { common }) => common
            .context(Shape::Document("config path"))
            .and_then(|ctx| cmd::config::path(&ctx)),
        Command::Config(ConfigCommand::Show { common }) => common
            .context(Shape::Document("config show"))
            .and_then(|ctx| cmd::config::show(&ctx)),
        Command::Debug(d) => run_debug(d),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            output::error(&e);
            ExitCode::from(cmd::exit_code(&e))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{GROUPS, command_line};

    #[test]
    fn every_command_is_in_one_group_with_a_short_summary() {
        let c = command_line();
        let mut seen = std::collections::BTreeMap::new();
        for (topic, names) in GROUPS {
            for name in *names {
                assert!(seen.insert(*name, *topic).is_none(), "{name} in two groups");
            }
        }
        for s in c.get_subcommands() {
            let name = s.get_name();
            assert!(seen.contains_key(name), "{name} is in no group");
            let about = s.get_about().map_or_else(String::new, ToString::to_string);
            assert!(!about.is_empty() && about.len() < 80, "{name}: {about:?}");
            assert!(!about.contains('\n'), "{name}: {about:?}");
        }
        // Without the sql and web features their commands are missing; every other name is a
        // command.
        for name in seen.keys() {
            assert!(
                c.find_subcommand(name).is_some() || ["sql", "schema", "serve"].contains(name),
                "{name} is no command"
            );
        }
        let help = c.clone().render_help().to_string();
        assert!(
            help.contains("Collections and arrays:\n  collection "),
            "{help}"
        );
    }
}
