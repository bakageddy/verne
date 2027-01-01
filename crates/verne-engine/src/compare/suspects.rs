//! Leak suspects by comparison with a baseline (Eclipse MAT's "Find Leaks between Snapshots",
//! `leakhunter2` and `find_leaks2`): what grew by more than a threshold since the baseline.
//!
//! MAT compares the two dominator trees with each row masked to its class name, takes the
//! top-level rows whose retained size grew by more than the threshold (a share of the
//! **baseline**'s used heap; 10% in `leakhunter2`) as suspects, adds the growth of the other
//! top-level rows up per class for group suspects, and finds each suspect's accumulation point
//! by descending to the child that grew most while it keeps at least 0.7 of its parent's
//! growth. verne does the same on the class-grouped tree ([`super::dominator_diff`]), where a
//! top-level node is exactly MAT's per-class bucket, and adds the classes whose retained lower
//! bound grew by more than the threshold ([`super::histogram_diff`]). The descent goes through
//! one object per node: the node's largest object in each dump (taken to be the same object)
//! when it carries the ratio of the node's growth; where no single object does, the growth
//! fans out and the descent stops. The accumulation point in the newer dump is then the
//! single-dump one ([`crate::accumulation`]) of the object reached.
//!
//! Cost: the two class histograms, one pass over each dump's top-level objects, and per grown
//! node the children of one object per level of the descent. Memory: per-class rows and the
//! children of one object on a descent.

use serde::Serialize;
use verne_index::HeapView as IndexView;

use super::dominators::{DomDiffNode, DomSide, Members, compare_level};
use super::histogram::{DiffOptions, DiffRow, DiffSort, histogram_diff};
use crate::analyze::{accumulation, threshold_bytes};
use crate::histogram::HistogramGrouping;
use crate::objects::QueryError;
use crate::report::{Accumulation, Options};
use crate::view::HeapView;

/// Settings of the comparison.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct ComparisonOptions {
    /// A class or node is listed when its retained size grew by more than this share of the
    /// baseline's reachable heap, in percent (`leakhunter2`'s default: 10).
    pub threshold_percent: f64,
    /// The descent to the node where the growth accumulates continues while the child that
    /// grew most keeps at least this fraction of its parent's growth (MAT: 0.7).
    pub growth_ratio: f64,
    /// Levels the descent goes at most.
    pub max_depth: u32,
    /// Most classes and most nodes listed.
    pub max_rows: usize,
}

impl Default for ComparisonOptions {
    fn default() -> Self {
        Self {
            threshold_percent: 10.0,
            growth_ratio: 0.7,
            max_depth: 100,
            max_rows: 20,
        }
    }
}

/// A class-grouped dominator-tree node that grew by more than the threshold.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GrownNode<'v> {
    /// The top-level node: its class, both sides and its growth.
    pub node: DomDiffNode<'v>,
    /// Class names from the top-level node down to the object where the growth accumulates
    /// (the first is `node.label`).
    pub path: Vec<&'v str>,
    /// The growth that object carries (its retained size minus that of the largest object at
    /// the same path in the baseline), or the node's when no single object carries it.
    pub point_growth: i64,
    /// The class of the objects below it over which the growth spreads, if one class took
    /// the ratio of it.
    pub fans_out_into: Option<&'v str>,
    /// The single-dump accumulation point, in the newer dump, of that object (or of the
    /// node's largest object); `None` when the node is not in the newer dump.
    pub accumulation: Option<Accumulation<'v>>,
}

/// What grew since the baseline.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Comparison<'v> {
    pub options: ComparisonOptions,
    pub baseline_reachable_bytes: u64,
    pub current_reachable_bytes: u64,
    pub reachable_delta: i64,
    /// `threshold_percent` of the baseline's reachable heap, rounded up.
    pub threshold_bytes: u64,
    /// Classes whose retained lower bound grew by more than the threshold, largest growth
    /// first.
    pub classes: Vec<DiffRow<'v>>,
    /// Top-level class-grouped nodes that grew by more than the threshold, largest first.
    pub dominators: Vec<GrownNode<'v>>,
}

/// What grew between `baseline` and `current` by more than the threshold: classes and
/// class-grouped dominator-tree nodes, each node with where its growth accumulates. Both
/// dumps need the full stage (the index views for the histograms, the heap views for the
/// tree).
pub fn compare_suspects<'v>(
    baseline_index: &IndexView<'v>,
    current_index: &IndexView<'v>,
    baseline: &HeapView<'v>,
    current: &HeapView<'v>,
    opts: &ComparisonOptions,
) -> Result<Comparison<'v>, QueryError> {
    if baseline_index.full.is_none() || current_index.full.is_none() {
        return Err(QueryError::NoFullStage);
    }
    let threshold = threshold_bytes(baseline.reachable_bytes, opts.threshold_percent);
    let limit = i64::try_from(threshold).unwrap_or(i64::MAX);
    let hist = histogram_diff(
        baseline_index,
        current_index,
        &DiffOptions {
            grouping: HistogramGrouping::Class,
            sort: DiffSort::Retained,
            retained: true,
            min_retained: Some(limit.saturating_add(1)),
            ..DiffOptions::default()
        },
    )?;
    let mut classes = hist.rows;
    classes.truncate(opts.max_rows);

    let top = compare_level(baseline, current, Members::Top, Members::Top, None, 1);
    let grown: Vec<DomDiffNode<'v>> = top
        .into_iter()
        .filter(|n| n.retained_delta > limit)
        .take(opts.max_rows)
        .collect();
    let dominators = grown
        .into_iter()
        .map(|node| descend(baseline, current, node, opts))
        .collect();
    Ok(Comparison {
        options: *opts,
        baseline_reachable_bytes: baseline.reachable_bytes,
        current_reachable_bytes: current.reachable_bytes,
        reachable_delta: super::delta(current.reachable_bytes, baseline.reachable_bytes),
        threshold_bytes: threshold,
        classes,
        dominators,
    })
}

/// Where a node's growth is carried: the node's largest object in each dump when that
/// object's growth (the largest of the class under the same path being taken as the same
/// object) keeps the ratio of the node's growth, else `None` (the growth is spread over the
/// node's objects).
fn concentrated(
    baseline: &HeapView<'_>,
    current: &HeapView<'_>,
    node: &DomDiffNode<'_>,
    ratio: f64,
) -> Option<(Option<u32>, u32, i64)> {
    let c = node.current?;
    let b = node.baseline.map(|s| s.largest);
    let grown = super::delta(
        current.retained_of(c.largest),
        b.map_or(0, |x| baseline.retained_of(x)),
    );
    #[allow(clippy::cast_precision_loss)] // a ratio
    let keeps = grown > 0 && grown as f64 >= ratio * node.retained_delta as f64;
    keeps.then_some((b, c.largest, grown))
}

/// From a grown top-level node down the class-grouped tree: while the growth is carried by
/// one object of the node (see [`concentrated`]), step to the child node that grew most if it
/// keeps the ratio of that growth. The last node reached is where the growth accumulates: the
/// growth fans out below it (over many objects, or many child nodes).
fn descend<'v>(
    baseline: &HeapView<'v>,
    current: &HeapView<'v>,
    node: DomDiffNode<'v>,
    opts: &ComparisonOptions,
) -> GrownNode<'v> {
    let mut path = vec![node.label];
    let mut at = node.clone();
    // The object reached and the growth it carries; at first the node as a whole.
    let mut point = node.current.map(|s| s.largest);
    let mut growth = node.retained_delta;
    let mut fans_out_into = None;
    for depth in 2..=opts.max_depth.max(1).saturating_add(1) {
        // Narrow to the one object that carries the growth, or stop: it fans out here.
        let Some((b_obj, c_obj, grown)) = concentrated(baseline, current, &at, opts.growth_ratio)
        else {
            if depth > 2 {
                fans_out_into = path.pop();
            }
            break;
        };
        point = Some(c_obj);
        growth = grown;
        let bk: Vec<u32> = b_obj
            .into_iter()
            .flat_map(|m| baseline.children(m))
            .collect();
        let ck: Vec<u32> = current.children(c_obj).collect();
        let mut level = compare_level(
            baseline,
            current,
            Members::List(&bk),
            Members::List(&ck),
            None,
            depth,
        );
        level.truncate(1);
        let Some(child) = level.pop() else { break };
        #[allow(clippy::cast_precision_loss)] // a ratio
        let keeps = child.retained_delta > 0
            && child.retained_delta as f64 >= opts.growth_ratio * grown as f64;
        if !keeps {
            break;
        }
        path.push(child.label);
        at = child;
    }
    let accumulation = point.map(|p| accumulation(current, p, &Options::default()));
    GrownNode {
        path,
        point_growth: growth,
        fans_out_into,
        accumulation,
        node,
    }
}

/// The comparison as the report's text section.
#[derive(Debug, Clone, Copy)]
pub struct ComparisonText<'r, 'v>(pub &'r Comparison<'v>);

impl std::fmt::Display for ComparisonText<'_, '_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use crate::text::Bytes;
        let c = self.0;
        writeln!(
            f,
            "GROWTH SINCE THE BASELINE\n\nreachable heap {} -> {} ({}); listed: growth above {}% of \
             the baseline ({})",
            Bytes(c.baseline_reachable_bytes),
            Bytes(c.current_reachable_bytes),
            super::SignedBytes(c.reachable_delta),
            c.options.threshold_percent,
            Bytes(c.threshold_bytes)
        )?;
        if c.classes.is_empty() && c.dominators.is_empty() {
            return writeln!(f, "\nnothing grew by more than the threshold");
        }
        if !c.classes.is_empty() {
            writeln!(f, "\nclasses (retained lower bound):")?;
            for r in &c.classes {
                let b = r.baseline.and_then(|s| s.retained_bytes).unwrap_or(0);
                let n = r.current.and_then(|s| s.retained_bytes).unwrap_or(0);
                writeln!(
                    f,
                    "  {:>11}  {} -> {}  {} ({:+} objects)",
                    super::SignedBytes(r.retained_delta.unwrap_or(0)).to_string(),
                    Bytes(b),
                    Bytes(n),
                    r.label,
                    r.objects_delta
                )?;
            }
        }
        if !c.dominators.is_empty() {
            writeln!(f, "\ndominator tree by class:")?;
            for g in &c.dominators {
                let side = |s: Option<DomSide>| s.map_or(0, |s| s.retained_bytes);
                writeln!(
                    f,
                    "  {:>11}  {} -> {}  {} ({:+} objects)",
                    super::SignedBytes(g.node.retained_delta).to_string(),
                    Bytes(side(g.node.baseline)),
                    Bytes(side(g.node.current)),
                    g.node.label,
                    g.node.objects_delta
                )?;
                if g.path.len() > 1 || g.fans_out_into.is_some() {
                    write!(
                        f,
                        "               grows under {} ({})",
                        g.path.join(" > "),
                        super::SignedBytes(g.point_growth)
                    )?;
                    match g.fans_out_into {
                        Some(c) => writeln!(f, ", spread over its {c} objects")?,
                        None => writeln!(f)?,
                    }
                }
                if let Some(a) = &g.accumulation {
                    writeln!(
                        f,
                        "               accumulates in {} (id {}), retaining {}",
                        a.point.class,
                        a.point.id,
                        Bytes(a.point.retained_bytes)
                    )?;
                }
            }
        }
        Ok(())
    }
}
