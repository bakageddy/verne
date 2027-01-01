//! The difference of two dumps' histograms (Eclipse MAT's "Compare Snapshots",
//! `delta_histogram`): per group, the objects, shallow bytes and retained lower bound in the
//! baseline and in the newer dump, and current minus baseline. Groups present in one dump only
//! are rows too.
//!
//! Matching is by the group's name, as MAT does: MAT's delta histogram keys its class rows by
//! class name alone, so the classes of one name defined by several loaders are one row, their
//! figures added up (in each dump). Packages are matched by name, superclass rows by class
//! name, class loaders by the loader's class name (loaders of one class are one row; MAT keys
//! its per-loader view by the loader's resolved name, which verne does not decode).
//!
//! Hidden classes (lambdas), whose names end in the address the JVM gave them
//! (`$$Lambda+0x...`), are matched without it.
//!
//! Counts compare like with like: with the full stage on both sides, the reachable objects and
//! the retained lower bounds; otherwise every object in both dumps and no retained sizes.
//!
//! Cost: the two histograms ([`crate::histogram`]) and a map over their rows. Memory: per-group
//! rows of both dumps.

use std::collections::HashMap;

use serde::Serialize;
use verne_index::HeapView as IndexView;

use super::delta;
use crate::histogram::{HistogramGrouping, HistogramOptions, HistogramScope, histogram};
use crate::objects::QueryError;
use crate::pattern::Pattern;

/// Row order, largest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffSort {
    /// Difference in shallow bytes (MAT's default).
    #[default]
    Shallow,
    /// Difference in objects.
    Objects,
    /// Difference in the retained lower bound.
    Retained,
    /// Growth of shallow bytes relative to the baseline; new groups first.
    Percent,
}

/// What to compare and list.
#[derive(Debug, Clone, Copy, Default)]
pub struct DiffOptions<'p> {
    pub grouping: HistogramGrouping,
    pub sort: DiffSort,
    /// Only groups whose name matches.
    pub filter: Option<&'p Pattern>,
    /// Only groups whose difference in objects is at least this.
    pub min_objects: Option<i64>,
    /// Only groups whose difference in shallow bytes is at least this.
    pub min_shallow: Option<i64>,
    /// Only groups whose difference in retained bytes is known and at least this.
    pub min_retained: Option<i64>,
    /// Compute retained sizes (when both dumps have the full stage; never for superclasses).
    pub retained: bool,
    /// Leave out groups whose objects, shallow and retained bytes did not change.
    pub changed_only: bool,
}

/// A group in one dump.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct DiffSide {
    /// Classes (or loaders) of that name added up: more than 1 for same-named classes of
    /// several loaders.
    pub definitions: u32,
    pub objects: u64,
    pub shallow_bytes: u64,
    /// The sum of the definitions' retained lower bounds.
    pub retained_bytes: Option<u64>,
}

/// One group.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DiffRow<'v> {
    /// The class name, the loader's class name, or the package (`""` for none).
    pub label: &'v str,
    /// `None` when the group is not in that dump.
    pub baseline: Option<DiffSide>,
    pub current: Option<DiffSide>,
    /// Current minus baseline (a missing side counts 0).
    pub objects_delta: i64,
    pub shallow_delta: i64,
    pub retained_delta: Option<i64>,
    /// `shallow_delta` as a share of the baseline's shallow bytes; `None` when the baseline
    /// has none.
    pub shallow_growth_percent: Option<f64>,
}

/// Totals of one dump.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct DiffTotals {
    pub groups: u64,
    pub objects: u64,
    pub shallow_bytes: u64,
}

/// The compared histograms.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HistogramDiff<'v> {
    /// `all` (graph stage on either side) or `reachable` (full stage on both).
    pub objects_counted: &'static str,
    pub grouping: HistogramGrouping,
    /// Whether the rows have retained sizes.
    pub retained: bool,
    pub baseline: DiffTotals,
    pub current: DiffTotals,
    /// Groups in either dump, before the filters.
    pub groups: u64,
    /// The groups that pass the filters, in the order asked for.
    pub rows: Vec<DiffRow<'v>>,
}

#[allow(clippy::cast_precision_loss)]
fn growth(delta: i64, base: u64) -> Option<f64> {
    (base > 0).then(|| 100.0 * delta as f64 / base as f64)
}

/// Rows of one dump, merged by label.
fn sides<'v>(
    view: &IndexView<'v>,
    opts: &DiffOptions<'_>,
) -> Result<(HashMap<&'v str, DiffSide>, DiffTotals), QueryError> {
    let h = histogram(
        view,
        HistogramScope::Heap,
        &HistogramOptions {
            grouping: opts.grouping,
            retained: opts.retained,
            ..HistogramOptions::default()
        },
    )?;
    let mut m: HashMap<&'v str, DiffSide> = HashMap::with_capacity(h.rows.len());
    for r in &h.rows {
        let label = if opts.grouping == HistogramGrouping::Package {
            r.label
        } else {
            super::match_name(r.label)
        };
        let e = m.entry(label).or_insert(DiffSide {
            definitions: 0,
            objects: 0,
            shallow_bytes: 0,
            retained_bytes: r.retained_bytes.map(|_| 0),
        });
        e.definitions += 1;
        e.objects += r.objects;
        e.shallow_bytes += r.shallow_bytes;
        e.retained_bytes = e.retained_bytes.zip(r.retained_bytes).map(|(a, b)| a + b);
    }
    let totals = DiffTotals {
        groups: m.len() as u64,
        objects: h.objects,
        shallow_bytes: h.shallow_bytes,
    };
    Ok((m, totals))
}

fn row(
    label: &str,
    baseline: Option<DiffSide>,
    current: Option<DiffSide>,
    retained: bool,
) -> DiffRow<'_> {
    let get = |s: Option<DiffSide>, f: fn(&DiffSide) -> u64| s.as_ref().map_or(0, f);
    let shallow_delta = delta(
        get(current, |s| s.shallow_bytes),
        get(baseline, |s| s.shallow_bytes),
    );
    let retained_delta = retained.then(|| {
        delta(
            get(current, |s| s.retained_bytes.unwrap_or(0)),
            get(baseline, |s| s.retained_bytes.unwrap_or(0)),
        )
    });
    DiffRow {
        label,
        objects_delta: delta(get(current, |s| s.objects), get(baseline, |s| s.objects)),
        shallow_delta,
        retained_delta,
        shallow_growth_percent: growth(shallow_delta, get(baseline, |s| s.shallow_bytes)),
        baseline,
        current,
    }
}

/// The histograms of `baseline` and `current` compared, group by group.
pub fn histogram_diff<'v>(
    baseline: &IndexView<'v>,
    current: &IndexView<'v>,
    opts: &DiffOptions<'_>,
) -> Result<HistogramDiff<'v>, QueryError> {
    let both_full = baseline.full.is_some() && current.full.is_some();
    // Like with like: all objects on both sides unless both count reachable ones.
    let graph = |v: &IndexView<'v>| {
        let mut g = v.clone();
        if !both_full {
            g.full = None;
        }
        g
    };
    let (b_view, c_view) = (graph(baseline), graph(current));
    let retained = opts.retained && both_full && opts.grouping != HistogramGrouping::Superclass;
    let o = DiffOptions { retained, ..*opts };
    let (b, b_totals) = sides(&b_view, &o)?;
    let (mut c, c_totals) = sides(&c_view, &o)?;
    let mut rows: Vec<DiffRow<'v>> = Vec::with_capacity(b.len() + c.len());
    for (label, bs) in b {
        let cs = c.remove(label);
        rows.push(row(label, Some(bs), cs, retained));
    }
    for (label, cs) in c {
        rows.push(row(label, None, Some(cs), retained));
    }
    let groups = rows.len() as u64;
    rows.retain(|r| {
        opts.filter.is_none_or(|p| p.is_match(r.label))
            && opts.min_objects.is_none_or(|m| r.objects_delta >= m)
            && opts.min_shallow.is_none_or(|m| r.shallow_delta >= m)
            && opts
                .min_retained
                .is_none_or(|m| r.retained_delta.is_some_and(|d| d >= m))
            && (!opts.changed_only
                || r.objects_delta != 0
                || r.shallow_delta != 0
                || r.retained_delta.is_some_and(|d| d != 0))
    });
    let pct = |r: &DiffRow<'_>| match r.shallow_growth_percent {
        Some(p) => p,
        None if r.shallow_delta > 0 => f64::INFINITY,
        None => 0.0,
    };
    rows.sort_by(|x, y| {
        let by = match opts.sort {
            DiffSort::Shallow => y.shallow_delta.cmp(&x.shallow_delta),
            DiffSort::Objects => y.objects_delta.cmp(&x.objects_delta),
            DiffSort::Retained => y
                .retained_delta
                .unwrap_or(i64::MIN)
                .cmp(&x.retained_delta.unwrap_or(i64::MIN)),
            DiffSort::Percent => pct(y).total_cmp(&pct(x)),
        };
        by.then(y.shallow_delta.cmp(&x.shallow_delta))
            .then(x.label.cmp(y.label))
    });
    Ok(HistogramDiff {
        objects_counted: if both_full { "reachable" } else { "all" },
        grouping: opts.grouping,
        retained,
        baseline: b_totals,
        current: c_totals,
        groups,
        rows,
    })
}
