//! Turning `DataFusion`'s logical filters into id ranges, id lists and class equality, which the
//! scans apply exactly (so `DataFusion` does not filter again).

use datafusion::logical_expr::{Between, BinaryExpr, Expr, Operator};
use datafusion::scalar::ScalarValue;

/// Column name, looking through casts the type coercer may have added.
fn col_name(e: &Expr) -> Option<&str> {
    match e {
        Expr::Column(c) => Some(c.name.as_str()),
        Expr::Cast(c) => col_name(&c.expr),
        Expr::TryCast(c) => col_name(&c.expr),
        _ => None,
    }
}

/// Integer literal value (any integer type), looking through casts.
fn lit_int(e: &Expr) -> Option<i128> {
    match e {
        Expr::Literal(v, _) => match v {
            ScalarValue::Int8(Some(x)) => Some(i128::from(*x)),
            ScalarValue::Int16(Some(x)) => Some(i128::from(*x)),
            ScalarValue::Int32(Some(x)) => Some(i128::from(*x)),
            ScalarValue::Int64(Some(x)) => Some(i128::from(*x)),
            ScalarValue::UInt8(Some(x)) => Some(i128::from(*x)),
            ScalarValue::UInt16(Some(x)) => Some(i128::from(*x)),
            ScalarValue::UInt32(Some(x)) => Some(i128::from(*x)),
            ScalarValue::UInt64(Some(x)) => Some(i128::from(*x)),
            _ => None,
        },
        Expr::Cast(c) => lit_int(&c.expr),
        Expr::TryCast(c) => lit_int(&c.expr),
        _ => None,
    }
}

/// A half-open range `[lo, hi)` over i128, so out-of-range literals stay correct.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Range {
    pub(crate) lo: i128,
    pub(crate) hi: i128,
}

impl Range {
    pub(crate) fn all() -> Self {
        Self {
            lo: i128::MIN,
            hi: i128::MAX,
        }
    }

    fn and(self, o: Self) -> Self {
        Self {
            lo: self.lo.max(o.lo),
            hi: self.hi.min(o.hi),
        }
    }

    /// Clamped to `[0, n)`; empty ranges come out as `(x, x)`.
    pub(crate) fn clamp(self, n: u32) -> (u32, u32) {
        let c = |v: i128| u32::try_from(v.clamp(0, i128::from(n))).unwrap_or(n);
        let (lo, hi) = (c(self.lo), c(self.hi));
        (lo, hi.max(lo))
    }
}

/// If `e` restricts `column` to a range, the range.
fn as_range(e: &Expr, column: &str) -> Option<Range> {
    match e {
        Expr::BinaryExpr(BinaryExpr { left, op, right }) => {
            let (op, v) = if col_name(left) == Some(column) {
                (*op, lit_int(right)?)
            } else if col_name(right) == Some(column) {
                (op.swap()?, lit_int(left)?)
            } else {
                return None;
            };
            Some(match op {
                Operator::Eq => Range { lo: v, hi: v + 1 },
                Operator::Gt => Range {
                    lo: v + 1,
                    hi: i128::MAX,
                },
                Operator::GtEq => Range {
                    lo: v,
                    hi: i128::MAX,
                },
                Operator::Lt => Range {
                    lo: i128::MIN,
                    hi: v,
                },
                Operator::LtEq => Range {
                    lo: i128::MIN,
                    hi: v + 1,
                },
                _ => return None,
            })
        }
        Expr::Between(Between {
            expr,
            negated: false,
            low,
            high,
        }) if col_name(expr) == Some(column) => Some(Range {
            lo: lit_int(low)?,
            hi: lit_int(high)? + 1,
        }),
        _ => None,
    }
}

/// If `e` is `column IN (literals)`, or `column = a OR column = b OR ...` (what `DataFusion`
/// makes of short IN lists), the values (any order, repeats allowed).
fn as_list(e: &Expr, column: &str) -> Option<Vec<i128>> {
    match e {
        Expr::InList(l) if !l.negated && col_name(&l.expr) == Some(column) => {
            l.list.iter().map(lit_int).collect()
        }
        Expr::BinaryExpr(BinaryExpr {
            left,
            op: Operator::Or,
            right,
        }) => {
            let side = |x: &Expr| as_list(x, column).or_else(|| Some(vec![as_eq(x, column)?]));
            let mut l = side(left)?;
            l.extend(side(right)?);
            Some(l)
        }
        _ => None,
    }
}

/// If `e` is `column = literal`, the literal.
fn as_eq(e: &Expr, column: &str) -> Option<i128> {
    as_range(e, column)
        .filter(|r| r.hi == r.lo + 1)
        .map(|r| r.lo)
}

/// Whether the scan applies `e` exactly: a range or list on `key`, or `eq = literal`.
pub(crate) fn supported(e: &Expr, key: &str, eq: Option<&str>) -> bool {
    as_range(e, key).is_some()
        || as_list(e, key).is_some()
        || eq.is_some_and(|c| as_eq(e, c).is_some())
}

/// Whether `e` pins `key` to a few values: `key = literal` or `key IN (literals)`.
pub(crate) fn supported_points(e: &Expr, key: &str) -> bool {
    as_eq(e, key).is_some() || as_list(e, key).is_some()
}

/// What a scan was asked to restrict itself to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Pushed {
    pub(crate) range: Range,
    /// The key must be one of these (sorted, distinct, in `range`), if a list was pushed.
    pub(crate) list: Option<Vec<u32>>,
    /// `Some(None)`: contradictory equalities on `eq` (no row matches).
    #[allow(clippy::option_option)] // none pushed, one value, or contradictory
    pub(crate) eq: Option<Option<u32>>,
}

impl Pushed {
    /// Nothing can match (keys are never negative).
    pub(crate) fn is_empty(&self) -> bool {
        self.range.lo.max(0) >= self.range.hi
            || self.list.as_ref().is_some_and(Vec::is_empty)
            || self.eq == Some(None)
    }
}

/// Combines the filters the scan accepted (see [`supported`]).
pub(crate) fn collect(filters: &[Expr], key: &str, eq: Option<&str>) -> Pushed {
    let mut range = Range::all();
    let mut lists: Vec<Vec<i128>> = Vec::new();
    let mut eq_value: Option<Option<u32>> = None;
    for f in filters {
        if let Some(r) = as_range(f, key) {
            range = range.and(r);
        } else if let Some(l) = as_list(f, key) {
            lists.push(l);
        } else if let Some(v) = eq.and_then(|c| as_eq(f, c)) {
            let v = u32::try_from(v).ok();
            eq_value = Some(match eq_value {
                None => v,
                Some(prev) if prev == v => v,
                Some(_) => None,
            });
        }
    }
    let list = lists
        .into_iter()
        .reduce(|a, b| a.into_iter().filter(|x| b.contains(x)).collect());
    let list = list.map(|l| {
        let mut v: Vec<u32> = l
            .into_iter()
            .filter(|&x| x >= range.lo && x < range.hi)
            .filter_map(|x| u32::try_from(x).ok())
            .collect();
        v.sort_unstable();
        v.dedup();
        v
    });
    Pushed {
        range,
        list,
        eq: eq_value,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use datafusion::prelude::{col, lit};

    use super::*;

    #[test]
    fn ranges_lists_and_equalities_combine() {
        let f = [
            col("id").gt_eq(lit(10i64)),
            col("id").lt(lit(20u32)),
            col("id").in_list(vec![lit(12), lit(5), lit(12), lit(19)], false),
            col("class_id").eq(lit(3)),
        ];
        assert!(f.iter().all(|e| supported(e, "id", Some("class_id"))));
        let p = collect(&f, "id", Some("class_id"));
        assert_eq!(p.range.clamp(100), (10, 20));
        assert_eq!(p.list, Some(vec![12, 19]));
        assert_eq!(p.eq, Some(Some(3)));
        let p = collect(
            &[col("class_id").eq(lit(3)), col("class_id").eq(lit(4))],
            "id",
            Some("class_id"),
        );
        assert!(p.is_empty());
        assert!(!supported(
            &col("shallow_size").gt(lit(1)),
            "id",
            Some("class_id")
        ));
        assert!(!supported(
            &col("class_id").gt(lit(1)),
            "id",
            Some("class_id")
        ));
        let p = collect(&[col("id").lt(lit(-5))], "id", None);
        assert!(p.is_empty());
        let or = col("id")
            .eq(lit(7))
            .or(col("id").eq(lit(3)))
            .or(col("id").eq(lit(5)));
        assert!(supported(&or, "id", None));
        assert_eq!(collect(&[or], "id", None).list, Some(vec![3, 5, 7]));
        assert!(!supported(
            &col("id").eq(lit(7)).or(col("class_id").eq(lit(3))),
            "id",
            None
        ));
    }
}
