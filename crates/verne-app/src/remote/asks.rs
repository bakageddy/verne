//! The main window's questions about objects and classes: what its tab titles, object
//! actions, go-to box, object panel header and overview read of the index, and the leak
//! report, and find strings' text of a string.

use std::sync::Arc;

use gpui_kit::SharedString;
use serde::{Deserialize, Serialize};
use verne_engine::{DomChildren, FIND_CHARS, JvmInfo};

use super::Ask;
use super::proto::AskKind;
use crate::adapter::Heap;
use crate::objects;
use crate::ui::style;
use crate::ui::vtable::Target;

/// Matches the go-to box lists.
pub(crate) const GOTO_MAX: usize = 12;
/// Class names the go-to box ranks before keeping [`GOTO_MAX`].
const GOTO_CANDIDATES: usize = 400;

/// Asks for an object's [`Facts`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(crate) struct ObjectFacts {
    pub id: u32,
}

/// What the main window reads of one object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Facts {
    /// Its label for a tab title (`object {id}` when it cannot be read).
    pub label: String,
    pub address: u64,
    pub class: Option<u32>,
    pub class_name: Option<String>,
    /// Whether the dominator tree shows it (false without the full stage).
    pub dominated: bool,
}

impl Ask for ObjectFacts {
    const KIND: AskKind = AskKind::ObjectFacts;
    type Answer = Facts;

    fn answer(&self, heap: &Arc<Heap>) -> Facts {
        let id = self.id;
        let (label, address) = heap
            .with(|q| {
                (
                    objects::object_label(q, id, 40),
                    q.index.address_of(id).unwrap_or(0),
                )
            })
            .unwrap_or_else(|_| (format!("object {id}"), 0));
        let class = heap.class_of(id);
        Facts {
            label,
            address,
            class,
            class_name: class.map(|c| heap.class_name(c)),
            dominated: objects::dominators_of(heap, id).is_some(),
        }
    }
}

/// Asks for an object's [`Header`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(crate) struct ObjectHeader {
    pub id: u32,
}

/// What the object panel's header shows of one object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Header {
    /// Its label (`object {id}` when it cannot be read).
    pub label: SharedString,
    pub kind: Option<style::Kind>,
    pub address: u64,
    pub class: Option<u32>,
    pub shallow: u64,
    /// `(retained bytes, reachable bytes)`, with the full stage.
    pub retained: Option<(u64, u64)>,
    /// Its GC root kinds (empty when it is not a root).
    pub roots: String,
}

impl Ask for ObjectHeader {
    const KIND: AskKind = AskKind::ObjectHeader;
    type Answer = Header;

    fn answer(&self, heap: &Arc<Heap>) -> Header {
        let id = self.id;
        let (label, kind, address, class) = heap
            .with(|q| {
                let (label, kind) = objects::labelled(q, id, objects::ROW_STRING_CHARS);
                (
                    label,
                    kind,
                    q.index.address_of(id).unwrap_or(0),
                    q.index.class_of(id),
                )
            })
            .unwrap_or_else(|_| (format!("object {id}"), None, 0, None));
        Header {
            label: label.into(),
            kind,
            address,
            class,
            shallow: heap.shallow(id),
            retained: heap
                .has_full()
                .then(|| (heap.retained(id), heap.reachable_bytes())),
            roots: objects::root_kinds_of(heap, id),
        }
    }
}

/// Asks for a class's name.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(crate) struct ClassName {
    pub class: u32,
}

impl Ask for ClassName {
    const KIND: AskKind = AskKind::ClassName;
    type Answer = String;

    fn answer(&self, heap: &Arc<Heap>) -> String {
        heap.class_name(self.class)
    }
}

/// Asks for the go-to box's matches of `text`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct GoMatches {
    pub text: String,
}

impl Ask for GoMatches {
    const KIND: AskKind = AskKind::GoMatches;
    type Answer = Vec<GoItem>;

    fn answer(&self, heap: &Arc<Heap>) -> Vec<GoItem> {
        go_matches(heap, self.text.trim())
    }
}

/// A match of the go-to box.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum GoItem {
    Object { id: u32, label: SharedString },
    Class { id: u32, name: SharedString },
}

/// The matches of `text` in the go-to box: at most [`GOTO_MAX`].
fn go_matches(heap: &Heap, text: &str) -> Vec<GoItem> {
    let mut out = Vec::new();
    let _ = heap.with(|q| {
        let count = u64::from(q.index.objects);
        let object = |id: u32| GoItem::Object {
            id,
            label: objects::object_label(q, id, objects::ROW_STRING_CHARS).into(),
        };
        if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
            if let Some(id) = u64::from_str_radix(hex, 16)
                .ok()
                .and_then(|a| q.objects.id_at(a))
            {
                out.push(object(id));
            }
            return;
        }
        if let Ok(id) = text.parse::<u32>()
            && u64::from(id) < count
        {
            out.push(object(id));
        }
        // Class names containing the text: exact simple names first, then shorter names.
        let needle = text.to_ascii_lowercase();
        let classes = &q.index.classes;
        let mut found: Vec<(u8, usize, u32)> = Vec::new();
        for c in 0..u32::try_from(classes.len()).unwrap_or(u32::MAX) {
            let Some(cl) = classes.get(c) else { continue };
            let name = cl.name.as_str();
            if !contains_ignore_case(name, &needle) {
                continue;
            }
            let simple = &name[style::package_len(name)..];
            let rank = if simple.eq_ignore_ascii_case(text) {
                0
            } else if simple.to_ascii_lowercase().starts_with(&needle) {
                1
            } else {
                2
            };
            found.push((rank, name.len(), c));
            if found.len() >= GOTO_CANDIDATES {
                break;
            }
        }
        found.sort_unstable();
        for (_, _, c) in found.into_iter().take(GOTO_MAX.saturating_sub(out.len())) {
            let name = classes.get(c).map_or("?", |cl| cl.name.as_str());
            out.push(GoItem::Class {
                id: c,
                name: name.to_owned().into(),
            });
        }
    });
    out
}

fn contains_ignore_case(haystack: &str, lower_needle: &str) -> bool {
    let (h, n) = (haystack.as_bytes(), lower_needle.as_bytes());
    n.is_empty() || h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

/// Classes in the overview's list of the biggest classes.
const TOP_CLASSES: usize = 8;
/// Slices of the overview's pie, besides the remainder.
pub(crate) const MAX_SLICES: usize = 12;
/// A slice's least share of the reachable heap, in percent.
pub(crate) const MIN_SHARE_PCT: u64 = 1;

/// Asks for the overview's [`Biggest`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(crate) struct GetBiggest;

/// What the full stage gives the overview: the classes and the objects that retain most.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Biggest {
    /// The pie's slices: the biggest objects, largest first, then the remainder (none
    /// without the full stage).
    pub slices: Vec<Slice>,
    /// Bytes of the reachable heap (what the slices add up to).
    pub total: u64,
    /// The [`TOP_CLASSES`] classes by retained size, largest first.
    pub classes: Vec<ClassEntry>,
}

/// A slice of the overview's pie: one of the biggest objects, or (the last one) the remainder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Slice {
    /// The object; `None` for the remainder.
    pub target: Option<Target>,
    pub name: SharedString,
    pub kind: Option<style::Kind>,
    pub shallow: u64,
    pub retained: u64,
}

/// One entry of the overview's list of the biggest classes: what it opens, its name, and its
/// retained bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ClassEntry {
    pub target: Target,
    pub name: SharedString,
    pub kind: Option<style::Kind>,
    pub retained: u64,
}

impl Ask for GetBiggest {
    const KIND: AskKind = AskKind::Biggest;
    type Answer = Biggest;

    /// The pie is the dominator tree's top entries of at least [`MIN_SHARE_PCT`] percent of
    /// the reachable heap (at most [`MAX_SLICES`]) and the rest as one slice.
    fn answer(&self, heap: &Arc<Heap>) -> Biggest {
        heap.with(|q| {
            let v = q.index;
            let Some(f) = v.full.as_ref() else {
                return Biggest::default();
            };
            let mut classes: Vec<(u32, u64)> = f
                .class_retained
                .iter()
                .enumerate()
                .filter_map(|(c, &r)| Some((u32::try_from(c).ok()?, r)))
                .filter(|&(_, r)| r > 0)
                .collect();
            classes.sort_by_key(|&(c, r)| (std::cmp::Reverse(r), c));
            classes.truncate(TOP_CLASSES);
            let classes = classes
                .into_iter()
                .map(|(c, r)| ClassEntry {
                    target: Target {
                        object: c,
                        class: Some(c),
                    },
                    name: v
                        .classes
                        .get(c)
                        .map_or_else(|| "?".into(), |x| x.name.clone().into()),
                    kind: Some(style::Kind::Class),
                    retained: r,
                })
                .collect();
            let total = f.reachable_bytes;
            let mut slices = Vec::with_capacity(MAX_SLICES + 1);
            if let Some(h) = q.heap.as_ref() {
                // In retained order: the first too small ends the pie.
                let top = DomChildren::new(h, None);
                for i in 0..top.len().min(MAX_SLICES as u64) {
                    let Some(id) = top.get(h, i) else { break };
                    let retained = f.retained.get(id as usize).copied().unwrap_or(0);
                    if u128::from(retained) * 100 < u128::from(total) * u128::from(MIN_SHARE_PCT)
                        || retained == 0
                    {
                        break;
                    }
                    let (name, kind) = objects::labelled(q, id, 60);
                    slices.push(Slice {
                        target: Some(Target {
                            object: id,
                            class: v.class_of(id),
                        }),
                        name: name.into(),
                        kind,
                        shallow: v.shallow_of(id).unwrap_or(0),
                        retained,
                    });
                }
            }
            let rest = total.saturating_sub(slices.iter().map(|s| s.retained).sum());
            slices.push(Slice {
                target: None,
                name: "Remainder".into(),
                kind: None,
                shallow: 0,
                retained: rest,
            });
            Biggest {
                slices,
                total,
                classes,
            }
        })
        .unwrap_or_default()
    }
}

/// Asks for what the dump tells of the JVM ([`Jvm`]).
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(crate) struct GetJvm;

/// The overview's JVM facts: [`verne_engine::JvmInfo`]'s, and the class loaders.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Jvm {
    /// `java.version`, `java.vm.name`, `java.vm.version` and `java.vendor` from the system
    /// properties (`None` when missing).
    pub java_version: Option<String>,
    pub vm_name: Option<String>,
    pub vm_version: Option<String>,
    pub vendor: Option<String>,
    /// `sun.java.command`: the main class or jar and the program's arguments.
    pub command: Option<String>,
    /// The JVM's own arguments (`-Xmx…`, `-D…`), `None` when nothing in the JVM had asked
    /// for them before the dump.
    pub arguments: Option<Vec<String>>,
    pub loaders: u64,
}

impl Ask for GetJvm {
    const KIND: AskKind = AskKind::Jvm;
    type Answer = Jvm;

    fn answer(&self, heap: &Arc<Heap>) -> Jvm {
        heap.with(|q| {
            let JvmInfo {
                java_version,
                vm_name,
                vm_version,
                vendor,
                command,
                arguments,
            } = verne_engine::jvm_info(&q.objects).unwrap_or_default();
            Jvm {
                java_version,
                vm_name,
                vm_version,
                vendor,
                command,
                arguments,
                loaders: verne_engine::class_loaders(&q.objects)
                    .map_or(0, |l| u64::try_from(l.len()).unwrap_or(u64::MAX)),
            }
        })
        .unwrap_or_default()
    }
}

/// Asks for the leak report ([`objects::LeakModel`]), or why it could not be built.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(crate) struct GetLeakReport;

impl Ask for GetLeakReport {
    const KIND: AskKind = AskKind::LeakReport;
    type Answer = Result<objects::LeakModel, String>;

    fn answer(&self, heap: &Arc<Heap>) -> Self::Answer {
        objects::leak_report(heap)
    }
}

/// Asks for the text find strings looks for to list the strings with string `id`'s text.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(crate) struct SearchText {
    pub id: u32,
}

/// A string's text as find strings matches it: its first [`FIND_CHARS`] characters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Text {
    pub text: String,
    /// Whether that is the whole text.
    pub complete: bool,
}

impl Ask for SearchText {
    const KIND: AskKind = AskKind::SearchText;
    /// `None` when the object is not a string with a text.
    type Answer = Option<Text>;

    fn answer(&self, heap: &Arc<Heap>) -> Option<Text> {
        heap.with(|q| {
            verne_engine::brief(&q.objects, self.id, FIND_CHARS)
                .ok()
                .and_then(|b| b.string)
                .map(|s| Text {
                    text: s.text,
                    complete: s.complete,
                })
        })
        .ok()
        .flatten()
    }
}

/// Memory a query may hold for its sorts, joins and aggregations (`DataFusion`'s pool): past it
/// the query fails. The browser's worker has 4 GiB of address space, most of it the index.
#[cfg(feature = "sql")]
const SQL_MEMORY: u64 = 256 << 20;

/// Asks for the number of rows `sql` gives, run to its end on a SQL session over the heap:
/// the self-test's check that SQL runs where the index is (the SQL view will get requests of
/// its own).
#[cfg(feature = "sql")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SqlRowCount {
    pub sql: String,
}

#[cfg(feature = "sql")]
impl Ask for SqlRowCount {
    const KIND: AskKind = AskKind::SqlRowCount;
    /// The rows, or why the session or the query failed.
    type Answer = Result<u64, String>;

    fn answer(&self, heap: &Arc<Heap>) -> Self::Answer {
        // Native sessions spill into a temporary folder; wasm32 has none and does not spill.
        #[cfg(not(target_family = "wasm"))]
        let scratch = std::env::temp_dir().join("verne-sql-scratch");
        #[cfg(target_family = "wasm")]
        let scratch = std::path::PathBuf::new();
        let mut opts = verne_sql::Options::new(scratch);
        opts.memory_limit = Some(SQL_MEMORY);
        let owner: Arc<dyn verne_sql::SessionOwner> = Arc::clone(heap) as _;
        let sql = verne_sql::Sql::open_memory(owner, &opts).map_err(|e| e.to_string())?;
        let mut rows = sql.start(&self.sql, None);
        while let Some(part) = sql.step(&mut rows) {
            part.map_err(|e| e.to_string())?;
        }
        Ok(rows.rows())
    }
}
