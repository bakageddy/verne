//! Saving the stages' arrays and tables through an [`Outputs`].

use verne_store::{Element, Outputs, Placement};

use super::tables::{encode_full, encode_graph};
use crate::cancel::Cancel;
use crate::error::IndexError;
use crate::index::{FullStage, Graph, GraphStage, names};
use crate::scan::Scan;

/// Writes an array computed in RAM (not a column).
fn ram<T: Element>(out: &Outputs<'_>, name: &str, data: &[T]) -> Result<(), IndexError> {
    Ok(out.save_slice(name, data, Placement::Ram)?)
}

fn save_graph_arrays(
    out: &Outputs<'_>,
    g: &Graph<'_>,
    low: &str,
    base: &str,
    targets: &str,
) -> Result<(), IndexError> {
    let (l, b) = g.offsets.parts();
    out.save(low, l)?;
    ram(out, base, b)?;
    out.save(targets, &g.targets)?;
    Ok(())
}

/// Writes the graph stage: its columns (those in RAM; file columns are already in place),
/// the address index, the histogram, the string table of `scan` and the `tables` blob.
pub(crate) fn save_graph(
    out: &Outputs<'_>,
    g: &GraphStage<'_>,
    scan: &Scan,
    cancel: &Cancel,
) -> Result<(), IndexError> {
    save_graph_arrays(
        out,
        &g.outbound,
        names::OUT_LOW,
        names::OUT_BASE,
        names::OUT_TARGETS,
    )?;
    cancel.check()?;
    out.save(names::SHALLOW, &g.shallow)?;
    out.save(names::OBJ_CHECKPOINTS, &g.checkpoints)?;
    cancel.check()?;
    let a = g.address_index.parts();
    ram(out, names::ADDR_KEYS, a.bitmap.keys)?;
    ram(out, names::ADDR_DIR, a.bitmap.dir_table)?;
    ram(out, names::ADDR_BITS, a.bitmap.bits)?;
    ram(out, names::ADDR_RANK, a.bitmap.block_rank.as_flattened())?;
    ram(out, names::ADDR_FILE_INDEX, a.file_index)?;
    ram(out, names::ADDR_RANK_OF_FILE, a.rank)?;
    ram(out, names::CLASS_ADDR, a.class_addresses)?;
    ram(out, names::CLASS_MAP_KEYS, a.class_keys)?;
    ram(out, names::CLASS_MAP_VALUES, a.class_values)?;
    ram(out, names::HIST, g.histogram.as_slice().as_flattened())?;
    cancel.check()?;
    let (arena, ids, spans) = scan.strings.parts();
    ram(out, names::STR_IDS, ids)?;
    ram(out, names::STR_SPANS, spans.as_flattened())?;
    ram(out, names::STR_BYTES, arena)?;
    ram(out, names::TABLES, &encode_graph(g, scan))?;
    Ok(())
}

/// Writes the full stage: its columns, the per-class summaries and the `full.tables` blob.
pub(crate) fn save_full(
    out: &Outputs<'_>,
    f: &FullStage<'_>,
    cancel: &Cancel,
) -> Result<(), IndexError> {
    out.save(names::IDOM, &f.idom)?;
    out.save(names::RETAINED, &f.retained)?;
    cancel.check()?;
    out.save(names::SUBTREE, &f.subtree)?;
    out.save(names::DOM_POS, &f.dom_pos)?;
    out.save(names::DOM_ORDER, &f.dom_order)?;
    cancel.check()?;
    save_graph_arrays(
        out,
        &f.inbound,
        names::IN_LOW,
        names::IN_BASE,
        names::IN_SOURCES,
    )?;
    ram(
        out,
        names::HIST_REACHABLE,
        f.reachable_histogram.as_flattened(),
    )?;
    ram(out, names::CLASS_RETAINED, &f.class_retained)?;
    ram(out, names::FULL_TABLES, &encode_full(f))?;
    Ok(())
}
