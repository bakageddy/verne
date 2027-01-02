//! The front end of the pipeline: dump → raw object graph. Runs unit planning, pass 1, the
//! address index (with the permutation pass when needed), the class table, GC roots and pass 2,
//! and times each stage.

use web_time::Instant;

use verne_store::DumpSource;

use crate::address::AddressIndex;
use crate::cancel::Cancel;
use crate::classes::ClassTable;
use crate::error::IndexError;
use crate::pass1::{
    DEFAULT_FINE_UNIT, HeapLayout, IdMap, IdSet, Pass1Options, SubRecordCounts,
    last_instance_sizes, pass1_in,
};
use crate::pass2::{
    DEFAULT_PENDING_LIMIT, Pass2Input, Pass2Options, Pass2Outputs, RawGraph, pass2_in,
};
use crate::perm::build_permutation;
use crate::roots::Roots;
use crate::scan::Scan;
use crate::walk::{
    DEFAULT_SPLIT_ABOVE, DEFAULT_UNIT_TARGET, DEFAULT_WINDOW, Unit, UnitOptions, plan_units_in,
};

/// Options for [`build_raw_graph`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrontOptions {
    /// Worker threads (`0` = one per physical core: the passes are bound by memory bandwidth,
    /// so hardware threads beyond one per core do not help). Ignored without the `parallel`
    /// feature.
    pub threads: usize,
    /// Read window per worker, in bytes.
    pub window: u64,
    /// Heap dump bodies longer than this are cut into units.
    pub split_above: u64,
    /// Target unit length when cutting.
    pub unit_target: u64,
    /// See [`crate::Pass2Options::pending_limit`].
    pub pending_limit: u64,
    /// See [`crate::Pass1Options::fine_unit`].
    pub fine_unit: u64,
    /// Refuse dumps with more objects than this (synthetic object included), with
    /// [`IndexError::ObjectLimit`], before the object graph is built.
    pub max_objects: Option<u64>,
}

impl Default for FrontOptions {
    fn default() -> Self {
        Self {
            threads: 0,
            window: DEFAULT_WINDOW,
            split_above: DEFAULT_SPLIT_ABOVE,
            unit_target: DEFAULT_UNIT_TARGET,
            pending_limit: DEFAULT_PENDING_LIMIT,
            fine_unit: DEFAULT_FINE_UNIT,
            max_objects: None,
        }
    }
}

/// Wall time per stage, in seconds.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct StageTimes {
    pub plan_units: f64,
    pub pass1: f64,
    /// The rank → file-order pass (0 when objects are address-ordered).
    pub permutation: f64,
    pub class_table: f64,
    pub roots: f64,
    pub pass2: f64,
}

impl StageTimes {
    pub fn total(&self) -> f64 {
        self.plan_units + self.pass1 + self.permutation + self.class_table + self.roots + self.pass2
    }
}

/// Everything the front end produces.
#[derive(Debug)]
pub struct FrontEnd<'o> {
    pub units: Vec<Unit>,
    /// Instances and arrays per unit (raw-id order within the non-class objects).
    pub unit_objects: Vec<u32>,
    pub counts: SubRecordCounts,
    pub layout: HeapLayout,
    pub classes: ClassTable,
    pub index: AddressIndex,
    pub roots: Roots,
    pub graph: RawGraph<'o>,
    pub times: StageTimes,
    /// Workers used by pass 1.
    pub threads: usize,
    /// Bytes read from the dump by pass 1 (and the permutation pass, if any).
    pub pass1_bytes_read: u64,
}

fn seconds(t: Instant) -> f64 {
    t.elapsed().as_secs_f64()
}

/// Builds the raw graph of the dump that `scan` describes, in RAM.
pub fn build_raw_graph<S: DumpSource + ?Sized>(
    src: &S,
    scan: &Scan,
    opts: &FrontOptions,
) -> Result<FrontEnd<'static>, IndexError> {
    build_raw_graph_to(src, scan, opts, &Pass2Outputs::RAM)
}

/// Builds the raw graph of the dump that `scan` describes, allocating the shallow sizes and
/// edge targets through `out`.
pub fn build_raw_graph_to<'o, S: DumpSource + ?Sized>(
    src: &S,
    scan: &Scan,
    opts: &FrontOptions,
    out: &Pass2Outputs<'_, 'o>,
) -> Result<FrontEnd<'o>, IndexError> {
    build_raw_graph_in(src, scan, opts, out, &Cancel::new())
}

/// [`build_raw_graph_to`], stopping with [`IndexError::Cancelled`] once `cancel` is set.
#[allow(clippy::too_many_lines)]
pub(crate) fn build_raw_graph_in<'o, S: DumpSource + ?Sized>(
    src: &S,
    scan: &Scan,
    opts: &FrontOptions,
    out: &Pass2Outputs<'_, 'o>,
    cancel: &Cancel,
) -> Result<FrontEnd<'o>, IndexError> {
    let id_size = scan.header.id_size;
    let mut times = StageTimes::default();

    let t = Instant::now();
    let units = plan_units_in(
        src,
        id_size,
        &scan.segments,
        &UnitOptions {
            window: opts.window,
            split_above: opts.split_above,
            unit_target: opts.unit_target,
        },
        cancel,
    )?;
    times.plan_units = seconds(t);

    let t = Instant::now();
    let mut p1 = pass1_in(
        src,
        id_size,
        units,
        &Pass1Options {
            threads: opts.threads,
            window: opts.window,
            fine_unit: opts.fine_unit,
        },
        cancel,
    )?;
    times.pass1 = seconds(t);
    let mut pass1_bytes_read = p1.bytes_read;

    let t = Instant::now();
    let perm = if p1.layout.non_class_ascending {
        None
    } else {
        let p = build_permutation(
            src,
            id_size,
            &p1.units,
            &p1.unit_objects,
            &p1.bitmap,
            opts.threads,
            opts.window,
            cancel,
        )?;
        pass1_bytes_read += p1.bytes_read;
        Some(p)
    };
    times.permutation = seconds(t);

    let t = Instant::now();
    let dumped: IdSet = p1.class_dumps.iter().map(|c| c.class_id).collect();
    let missing: IdSet = p1
        .instance_classes
        .iter()
        .copied()
        .filter(|c| !dumped.contains(c))
        .collect();
    let instance_sizes = if missing.is_empty() {
        IdMap::default()
    } else {
        last_instance_sizes(
            src,
            id_size,
            &p1.units,
            &missing,
            opts.threads,
            opts.window,
            cancel,
        )?
    };
    // The class table takes the dumps' field and static lists over (moved, not cloned).
    let class_dumps = std::mem::take(&mut p1.class_dumps);
    let classes = ClassTable::build(scan, &p1, class_dumps, &instance_sizes)?;
    if classes.len() >= 1 << 31 {
        return Err(IndexError::TooManyObjects);
    }
    let class_count = u32::try_from(classes.len()).map_err(|_| IndexError::TooManyObjects)?;
    let non_class = p1.bitmap.len();
    let objects = u64::from(class_count) + u64::from(non_class) + 1;
    if objects > u64::from(u32::MAX) {
        return Err(IndexError::TooManyObjects);
    }
    if let Some(max) = opts.max_objects
        && objects > max
    {
        return Err(IndexError::ObjectLimit { objects, max });
    }
    times.class_table = seconds(t);
    cancel.check()?;

    let crate::pass1::Pass1 {
        units,
        unit_objects,
        counts,
        roots: raw_roots,
        bitmap,
        layout,
        threads,
        ..
    } = p1;
    let index = AddressIndex {
        bitmap,
        perm,
        classes: classes.address_map(),
        class_addresses: classes.classes.iter().map(|c| c.address).collect(),
        class_count,
    };

    let t = Instant::now();
    let roots = Roots::resolve(&raw_roots, &index, &classes);
    drop(raw_roots);
    times.roots = seconds(t);

    let t = Instant::now();
    // Upper bound: one class edge per object, every array element, every identifier-sized
    // slot of instance data, and the class objects' edges.
    let statics: u64 = classes
        .classes
        .iter()
        .map(|c| 3 + c.statics.len() as u64)
        .sum();
    let edge_capacity = u64::from(index.len())
        + counts.object_array_elements
        + counts.instance_field_bytes / id_size.bytes()
        + statics
        + roots.local_objects.len() as u64;
    cancel.check()?;
    let graph = pass2_in(
        src,
        &Pass2Input {
            units: &units,
            unit_objects: &unit_objects,
            layout: &layout,
            classes: &classes,
            index: &index,
            roots: &roots,
            edge_capacity,
        },
        &Pass2Options {
            threads: opts.threads,
            window: opts.window,
            pending_limit: opts.pending_limit,
        },
        out,
        cancel,
    )?;
    times.pass2 = seconds(t);

    Ok(FrontEnd {
        units,
        unit_objects,
        counts,
        layout,
        classes,
        index,
        roots,
        graph,
        times,
        threads,
        pass1_bytes_read,
    })
}
