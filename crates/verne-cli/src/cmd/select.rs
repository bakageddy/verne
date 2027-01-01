//! The object-set selectors every set-taking command shares: `--object`, `--class` (with
//! `--subclasses`), `--loader` and `--ids-from`. The set is the union of what they select.

use std::io::BufRead as _;
use std::path::PathBuf;

use verne_engine::{ObjectSet, SetBuilder, classes_named};
use verne_index::HeapView;

use super::object_id;

/// Which objects a command works on.
#[derive(Debug, Clone, Default, clap::Args)]
pub(crate) struct SetArgs {
    /// An object, by id or 0x address (repeatable).
    #[arg(long = "object", value_name = "ID|0xADDR")]
    pub(crate) objects: Vec<String>,
    /// The instances of a class, by name as Java writes it (repeatable). With the full stage,
    /// the reachable ones, as the histogram counts them.
    #[arg(long = "class", value_name = "NAME")]
    pub(crate) classes: Vec<String>,
    /// With --class, also the instances of subclasses.
    #[arg(long)]
    pub(crate) subclasses: bool,
    /// The instances of the classes a class loader defined, by the loader's id or 0x address
    /// (repeatable).
    #[arg(long = "loader", value_name = "ID|0xADDR")]
    pub(crate) loaders: Vec<String>,
    /// Objects listed in a file, one id or 0x address per line (`-` for stdin; empty lines
    /// and lines starting with `#` are skipped), so another command's output can be piped in.
    #[arg(long, value_name = "FILE|-")]
    pub(crate) ids_from: Option<PathBuf>,
}

/// The set and how it was chosen, for the JSON.
#[derive(Debug, serde::Serialize)]
pub(crate) struct SetSummary {
    /// Members.
    pub(crate) objects: u64,
    /// Members reachable from the GC roots (full stage).
    pub(crate) reachable_objects: Option<u64>,
    pub(crate) shallow_bytes: u64,
    /// The selectors, as given: `object <id>`, `class <name>`, `loader <id>`, `ids-from <file>`.
    pub(crate) selectors: Vec<String>,
}

impl SetArgs {
    /// Whether no selector was given.
    pub(crate) fn is_empty(&self) -> bool {
        self.objects.is_empty()
            && self.classes.is_empty()
            && self.loaders.is_empty()
            && self.ids_from.is_none()
    }

    /// The set selected in `view`. Class selectors take reachable objects only when the index
    /// has the full stage. Fails (exit code 1) on unknown classes and objects.
    pub(crate) fn resolve(&self, view: &HeapView<'_>) -> anyhow::Result<ObjectSet> {
        let reachable = view.full.is_some();
        let mut b = SetBuilder::new(view.objects);
        for o in &self.objects {
            b.insert(object_id(view, o)?)?;
        }
        let mut classes = Vec::new();
        for name in &self.classes {
            let c = classes_named(view, name, self.subclasses);
            if c.is_empty() {
                return Err(verne_engine::QueryError::NoClass(name.clone()).into());
            }
            classes.extend(c);
        }
        let mut set = if classes.is_empty() {
            None
        } else {
            Some(ObjectSet::instances_of(view, &classes, reachable))
        };
        for l in &self.loaders {
            let s = ObjectSet::loader_instances(view, object_id(view, l)?, reachable);
            set = Some(match set {
                Some(x) => x.union(&s),
                None => s,
            });
        }
        if let Some(path) = &self.ids_from {
            let reader: Box<dyn std::io::BufRead> = if path.as_os_str() == "-" {
                Box::new(std::io::stdin().lock())
            } else {
                Box::new(std::io::BufReader::new(std::fs::File::open(path).map_err(
                    |e| anyhow::anyhow!("reading {}: {e}", path.display()),
                )?))
            };
            for line in reader.lines() {
                let line = line?;
                let t = line.trim();
                if t.is_empty() || t.starts_with('#') {
                    continue;
                }
                b.insert(object_id(view, t)?)?;
            }
        }
        let listed = b.finish();
        Ok(match set {
            Some(s) if listed.is_empty() => s,
            Some(s) => s.union(&listed),
            None => listed,
        })
    }

    /// The summary of `set`, selected by these arguments.
    pub(crate) fn summary(&self, view: &HeapView<'_>, set: &ObjectSet) -> SetSummary {
        let mut selectors: Vec<String> = Vec::new();
        selectors.extend(self.objects.iter().map(|o| format!("object {o}")));
        let sub = if self.subclasses {
            " (with subclasses)"
        } else {
            ""
        };
        selectors.extend(self.classes.iter().map(|c| format!("class {c}{sub}")));
        selectors.extend(self.loaders.iter().map(|l| format!("loader {l}")));
        if let Some(p) = &self.ids_from {
            selectors.push(format!("ids-from {}", p.display()));
        }
        SetSummary {
            objects: set.len(),
            reachable_objects: view
                .full
                .as_ref()
                .map(|f| set.iter().filter(|&id| f.is_reachable(id)).count() as u64),
            shallow_bytes: set.shallow_bytes(view),
            selectors,
        }
    }
}

/// The set's line for a table: `123 objects (120 reachable), 4.5 KiB shallow`.
pub(crate) fn summary_line(s: &SetSummary) -> String {
    let reachable = s.reachable_objects.map_or_else(String::new, |r| {
        format!(" ({} reachable)", crate::output::count(r))
    });
    format!(
        "set: {} objects{reachable}, {} shallow; {}",
        crate::output::count(s.objects),
        crate::output::bytes(s.shallow_bytes),
        s.selectors.join(", ")
    )
}
