//! Table functions (`referents`, `referrers`, `dominated`, `dominator_children`,
//! `path_to_root`, `instances_of`) and scalar functions (`class_name`, `object_class`,
//! `address_to_id`, `id_to_address`, `hex_address`, `human_bytes`).

use std::hash::{Hash, Hasher};
use std::sync::Arc;

use datafusion::arrow::array::{Array, ArrayRef, AsArray, StringArray, UInt32Array, UInt64Array};
use datafusion::arrow::compute::cast;
use datafusion::arrow::datatypes::{DataType, UInt64Type};
use datafusion::catalog::{TableFunctionArgs, TableFunctionImpl, TableProvider};
use datafusion::common::{Result, ScalarValue};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, TypeSignature,
    Volatility,
};
use datafusion::prelude::SessionContext;
use verne_graph::NONE;

use crate::error::Error;
use crate::heap::Heap;
use crate::scan::{ClassFilter, IdSource};
use crate::tables::ObjectsTable;

/// Registers every function on `ctx`.
pub(crate) fn register(ctx: &SessionContext, heap: &Arc<Heap>) {
    let list = |name: &'static str, kind: ListKind| {
        ctx.register_udtf(
            name,
            Arc::new(ListFunction {
                heap: Arc::clone(heap),
                name,
                kind,
            }),
        );
    };
    list("referents", ListKind::Referents);
    list("referrers", ListKind::Referrers);
    list("dominated", ListKind::Dominated);
    list("dominator_children", ListKind::Children);
    list("path_to_root", ListKind::PathToRoot);
    ctx.register_udtf(
        "instances_of",
        Arc::new(InstancesOf {
            heap: Arc::clone(heap),
        }),
    );
    for f in scalar_functions(heap) {
        ctx.register_udf(ScalarUDF::from(f));
    }
}

fn plan_error(message: String) -> datafusion::error::DataFusionError {
    Error::Sql { message }.into_datafusion()
}

/// A constant argument, looking through casts.
fn literal(e: &Expr) -> Option<&ScalarValue> {
    match e {
        Expr::Literal(v, _) => Some(v),
        Expr::Cast(c) => literal(&c.expr),
        Expr::TryCast(c) => literal(&c.expr),
        _ => None,
    }
}

/// The object id argument of `name(id)`.
fn id_arg(heap: &Heap, name: &str, args: &[Expr]) -> Result<u32> {
    let usage = || {
        plan_error(format!(
            "{name}(id) takes one constant object id, as in {name}(1234); to find an id, \
             query objects first"
        ))
    };
    let [arg] = args else {
        return Err(usage());
    };
    let v = literal(arg).ok_or_else(usage)?;
    let id = match v.cast_to(&DataType::Int64) {
        Ok(ScalarValue::Int64(Some(x))) => x,
        _ => return Err(usage()),
    };
    match u32::try_from(id) {
        Ok(id) if id < heap.objects => Ok(id),
        _ => Err(plan_error(format!(
            "{name}({id}): no such object (ids are 0 to {})",
            heap.objects.saturating_sub(1)
        ))),
    }
}

#[derive(Debug, Clone, Copy)]
enum ListKind {
    Referents,
    Referrers,
    Dominated,
    Children,
    PathToRoot,
}

/// A table function returning a list of objects.
#[derive(Debug)]
struct ListFunction {
    heap: Arc<Heap>,
    name: &'static str,
    kind: ListKind,
}

impl TableFunctionImpl for ListFunction {
    fn call_with_args(&self, args: TableFunctionArgs<'_, '_>) -> Result<Arc<dyn TableProvider>> {
        let h = &self.heap;
        let id = id_arg(h, self.name, args.exprs())?;
        let need = |what: &str| h.full(&format!("{what}()")).map_err(Error::into_datafusion);
        let source = match self.kind {
            ListKind::Referents => IdSource::List(h.outbound_of(id).into()),
            ListKind::Referrers => match &h.full {
                Some(_) => IdSource::List(h.inbound_of(id).into()),
                None => IdSource::List(referrers_by_scan(h, id).into()),
            },
            ListKind::Dominated => {
                let f = need(self.name)?;
                let (a, b) = h.retained_positions(f, id);
                IdSource::DomOrder { a, b }
            }
            ListKind::Children => {
                let f = need(self.name)?;
                let (a, b) = h.retained_positions(f, id);
                let order = f.dom_order.as_slice();
                let subtree = f.subtree.as_slice();
                let mut kids = Vec::new();
                let mut i = a + 1;
                while i < b {
                    let Some(&v) = order.get(i) else { break };
                    kids.push(v);
                    i += subtree.get(v as usize).copied().unwrap_or(1).max(1) as usize;
                }
                IdSource::List(kids.into())
            }
            ListKind::PathToRoot => {
                need(self.name)?;
                IdSource::List(path_to_root(h, id)?.into())
            }
        };
        Ok(Arc::new(ObjectsTable::list(
            Arc::clone(h),
            self.name,
            source,
        )))
    }
}

/// The sources of every reference to `id`, ascending (graph stage: a scan of all references
/// on every core).
fn referrers_by_scan(h: &Heap, id: u32) -> Vec<u32> {
    let targets = h.graph.out_targets.as_slice();
    let parts = verne_store::cpu::physical_cores().max(1);
    let per = targets.len().div_ceil(parts).max(1);
    let edges: Vec<usize> = std::thread::scope(|s| {
        let handles: Vec<_> = targets
            .chunks(per)
            .enumerate()
            .map(|(p, c)| {
                s.spawn(move || {
                    c.iter()
                        .enumerate()
                        .filter(|(_, t)| **t == id)
                        .map(|(i, _)| p * per + i)
                        .collect::<Vec<usize>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|j| j.join().unwrap_or_default())
            .collect()
    });
    let out = h.outbound_offsets();
    edges
        .into_iter()
        .map(|e| {
            // The source owning edge `e`: the last node whose start is <= e.
            let (mut l, mut r) = (0usize, out.num_nodes());
            while l < r {
                let m = l + (r - l) / 2;
                if out.start(m + 1) <= e as u64 {
                    l = m + 1;
                } else {
                    r = m;
                }
            }
            u32::try_from(l).unwrap_or(NONE)
        })
        .collect()
}

/// The engine's shortest path from a GC root to `id`, root first.
fn path_to_root(h: &Heap, id: u32) -> Result<Vec<u32>> {
    let view = h
        .index
        .view()
        .map_err(|e| Error::Index(e).into_datafusion())?;
    let view = verne_engine::HeapView::from_view(&view).map_err(|e| {
        Error::Sql {
            message: e.to_string(),
        }
        .into_datafusion()
    })?;
    let limit = verne_engine::Options::default().path_search_limit;
    let (status, path) = verne_engine::path_to_gc_root(&view, id, limit);
    match status {
        verne_engine::PathStatus::SearchLimit => Err(plan_error(format!(
            "path_to_root({id}): the search stopped after {limit} objects without reaching a \
             GC root"
        ))),
        _ => Ok(path),
    }
}

/// `instances_of(class_name [, include_subclasses])`.
#[derive(Debug)]
struct InstancesOf {
    heap: Arc<Heap>,
}

impl TableFunctionImpl for InstancesOf {
    fn call_with_args(&self, args: TableFunctionArgs<'_, '_>) -> Result<Arc<dyn TableProvider>> {
        let usage = || {
            plan_error(
                "instances_of(class_name [, include_subclasses]) takes a constant class name \
                 such as 'java.util.HashMap' and optionally true or false"
                    .to_owned(),
            )
        };
        let (name, subclasses) = match args.exprs() {
            [n] => (n, None),
            [n, s] => (n, Some(s)),
            _ => return Err(usage()),
        };
        let name = match literal(name) {
            Some(
                ScalarValue::Utf8(Some(s))
                | ScalarValue::LargeUtf8(Some(s))
                | ScalarValue::Utf8View(Some(s)),
            ) => s,
            _ => return Err(usage()),
        };
        let subclasses = match subclasses.map(literal) {
            None => false,
            Some(Some(ScalarValue::Boolean(Some(b)))) => *b,
            Some(_) => return Err(usage()),
        };
        let h = &self.heap;
        let t = h.tables().map_err(Error::into_datafusion)?;
        let classes = &t.classes;
        let n = classes.classes.len();
        let mut keep = vec![false; n];
        for c in classes.by_name(name) {
            if let Some(k) = keep.get_mut(c as usize) {
                *k = true;
            }
        }
        if !keep.contains(&true) {
            return Err(plan_error(format!(
                "instances_of: no class is named {name:?} (names are Java names such as \
                 java.util.HashMap$Node or int[]; find one with SELECT name FROM classes \
                 WHERE name LIKE '%HashMap%')"
            )));
        }
        if subclasses {
            // A class is kept if a superclass is; superclass chains are short, memoised here.
            let mut state: Vec<Option<bool>> = keep.iter().map(|&k| k.then_some(true)).collect();
            for c in 0..n {
                let mut chain = Vec::new();
                let mut x = Some(u32::try_from(c).unwrap_or(NONE));
                let verdict = loop {
                    let Some(xc) = x else { break false };
                    match state.get(xc as usize).copied().flatten() {
                        Some(v) => break v,
                        None => {
                            if chain.len() > n {
                                break false;
                            }
                            chain.push(xc);
                            x = classes.get(xc).and_then(|i| i.super_index);
                        }
                    }
                };
                for y in chain {
                    if let Some(s) = state.get_mut(y as usize) {
                        *s = Some(verdict);
                    }
                }
            }
            keep = state.into_iter().map(|s| s.unwrap_or(false)).collect();
        }
        Ok(Arc::new(ObjectsTable::of_classes(
            Arc::clone(h),
            ClassFilter::Set(Arc::new(keep)),
        )))
    }
}

/// A scalar function over one argument.
struct Scalar {
    name: &'static str,
    signature: Signature,
    ret: DataType,
    heap: Arc<Heap>,
    f: fn(&Heap, &ArrayRef) -> Result<ArrayRef>,
}

impl std::fmt::Debug for Scalar {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Scalar")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl PartialEq for Scalar {
    fn eq(&self, o: &Self) -> bool {
        self.name == o.name && Arc::ptr_eq(&self.heap, &o.heap)
    }
}

impl Eq for Scalar {}

impl Hash for Scalar {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.name.hash(state);
    }
}

impl ScalarUDFImpl for Scalar {
    fn name(&self) -> &str {
        self.name
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(self.ret.clone())
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let [arg] = args.args.as_slice() else {
            return Err(plan_error(format!("{} takes one argument", self.name)));
        };
        let arr = arg.to_array(args.number_rows)?;
        Ok(ColumnarValue::Array((self.f)(&self.heap, &arr)?))
    }
}

const INTEGERS: [DataType; 8] = [
    DataType::UInt64,
    DataType::UInt32,
    DataType::UInt16,
    DataType::UInt8,
    DataType::Int64,
    DataType::Int32,
    DataType::Int16,
    DataType::Int8,
];

fn integer_signature(extra: &[DataType]) -> Signature {
    Signature::one_of(
        INTEGERS
            .iter()
            .chain(extra)
            .map(|t| TypeSignature::Exact(vec![t.clone()]))
            .collect(),
        Volatility::Immutable,
    )
}

/// The argument as `u64`s (NULL where negative or NULL).
fn as_u64(a: &ArrayRef) -> Result<UInt64Array> {
    Ok(cast(a, &DataType::UInt64)?
        .as_primitive::<UInt64Type>()
        .clone())
}

fn map_u32(a: &ArrayRef, f: impl Fn(u64) -> Option<u32>) -> Result<ArrayRef> {
    let v = as_u64(a)?;
    let out: UInt32Array = v.iter().map(|x| x.and_then(&f)).collect();
    Ok(Arc::new(out))
}

fn map_u64(a: &ArrayRef, f: impl Fn(u64) -> Option<u64>) -> Result<ArrayRef> {
    let v = as_u64(a)?;
    let out: UInt64Array = v.iter().map(|x| x.and_then(&f)).collect();
    Ok(Arc::new(out))
}

fn map_str(a: &ArrayRef, f: impl Fn(u64) -> Option<String>) -> Result<ArrayRef> {
    let v = as_u64(a)?;
    let out: StringArray = v.iter().map(|x| x.and_then(&f)).collect();
    Ok(Arc::new(out))
}

fn class_name(h: &Heap, a: &ArrayRef) -> Result<ArrayRef> {
    let t = h.tables().map_err(Error::into_datafusion)?;
    let v = as_u64(a)?;
    let out: StringArray = v
        .iter()
        .map(|x| {
            x.and_then(|c| u32::try_from(c).ok())
                .and_then(|c| t.classes.get(c))
                .map(|c| c.name.as_str())
        })
        .collect();
    Ok(Arc::new(out))
}

fn object_class(h: &Heap, a: &ArrayRef) -> Result<ArrayRef> {
    map_u32(a, |id| {
        let id = u32::try_from(id).ok().filter(|&i| i < h.objects)?;
        Some(h.class_of(id)).filter(|&c| c != NONE)
    })
}

/// `0x7ff0012a8`, `7ff0012a8` or decimal digits.
fn parse_address(s: &str) -> Option<u64> {
    let s = s.trim();
    match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => s.parse().ok().or_else(|| u64::from_str_radix(s, 16).ok()),
    }
}

fn address_to_id(h: &Heap, a: &ArrayRef) -> Result<ArrayRef> {
    let ai = h.address_index().map_err(Error::into_datafusion)?;
    let lookup = |addr: u64| ai.raw_id(addr);
    if matches!(
        a.data_type(),
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
    ) {
        let s = cast(a, &DataType::Utf8)?;
        let out: UInt32Array = s
            .as_string::<i32>()
            .iter()
            .map(|x| x.and_then(parse_address).and_then(lookup))
            .collect();
        return Ok(Arc::new(out));
    }
    map_u32(a, lookup)
}

fn id_to_address(h: &Heap, a: &ArrayRef) -> Result<ArrayRef> {
    let ai = h.address_index().map_err(Error::into_datafusion)?;
    map_u64(a, |id| {
        let id = u32::try_from(id).ok().filter(|&i| i < h.objects)?;
        ai.address(id)
    })
}

fn hex_address(_: &Heap, a: &ArrayRef) -> Result<ArrayRef> {
    map_str(a, |x| Some(format!("{x:#x}")))
}

/// `512 B`, `1.5 KiB`, `2.7 GiB` (as the other commands print sizes).
#[allow(clippy::cast_precision_loss)]
pub(crate) fn human(n: u64) -> String {
    const UNITS: [&str; 6] = ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    if n < 1024 {
        return format!("{n} B");
    }
    let mut v = n as f64 / 1024.0;
    let mut unit = 0;
    while v >= 1024.0 && unit + 1 < UNITS.len() {
        v /= 1024.0;
        unit += 1;
    }
    format!("{v:.1} {}", UNITS.get(unit).copied().unwrap_or("?"))
}

fn human_bytes(_: &Heap, a: &ArrayRef) -> Result<ArrayRef> {
    map_str(a, |x| Some(human(x)))
}

fn scalar_functions(heap: &Arc<Heap>) -> Vec<Scalar> {
    let mk = |name, signature, ret, f| Scalar {
        name,
        signature,
        ret,
        heap: Arc::clone(heap),
        f,
    };
    let floats = [DataType::Float64, DataType::Decimal128(38, 0)];
    vec![
        mk(
            "class_name",
            integer_signature(&[]),
            DataType::Utf8,
            class_name,
        ),
        mk(
            "object_class",
            integer_signature(&[]),
            DataType::UInt32,
            object_class,
        ),
        mk(
            "address_to_id",
            integer_signature(&[DataType::Utf8, DataType::Utf8View, DataType::LargeUtf8]),
            DataType::UInt32,
            address_to_id,
        ),
        mk(
            "id_to_address",
            integer_signature(&[]),
            DataType::UInt64,
            id_to_address,
        ),
        mk(
            "hex_address",
            integer_signature(&[]),
            DataType::Utf8,
            hex_address,
        ),
        mk(
            "human_bytes",
            integer_signature(&floats),
            DataType::Utf8,
            human_bytes,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_parse_and_sizes_print() {
        assert_eq!(parse_address("0x7ff0012a8"), Some(0x7ff0_012a8));
        assert_eq!(parse_address("34342113960"), Some(34_342_113_960));
        assert_eq!(parse_address("7ff0012a8"), Some(0x7ff0_012a8));
        assert_eq!(parse_address("nope"), None);
        assert_eq!(human(10), "10 B");
        assert_eq!(human(1536), "1.5 KiB");
        assert_eq!(human(3 << 30), "3.0 GiB");
    }
}
