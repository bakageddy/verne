//! The main window's questions about objects and classes: what its tab titles, object
//! actions, go-to box and object panel header read of the index.

use std::sync::Arc;

use gpui_kit::SharedString;
use serde::{Deserialize, Serialize};

use super::Ask;
use super::proto::AskKind;
use crate::adapter::Heap;
use crate::objects;
use crate::ui::style;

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
