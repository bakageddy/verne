//! Turning DataFusion's logical filters into id ranges and class equality.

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
            ScalarValue::Int8(Some(x)) => Some(*x as i128),
            ScalarValue::Int16(Some(x)) => Some(*x as i128),
            ScalarValue::Int32(Some(x)) => Some(*x as i128),
            ScalarValue::Int64(Some(x)) => Some(*x as i128),
            ScalarValue::UInt8(Some(x)) => Some(*x as i128),
            ScalarValue::UInt16(Some(x)) => Some(*x as i128),
            ScalarValue::UInt32(Some(x)) => Some(*x as i128),
            ScalarValue::UInt64(Some(x)) => Some(*x as i128),
            _ => None,
        },
        Expr::Cast(c) => lit_int(&c.expr),
        Expr::TryCast(c) => lit_int(&c.expr),
        _ => None,
    }
}

/// A half-open range `[lo, hi)` over i128, so out-of-range literals stay correct.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    pub lo: i128,
    pub hi: i128,
}

impl Range {
    pub fn all() -> Self {
        Range { lo: i128::MIN, hi: i128::MAX }
    }
    fn and(self, o: Range) -> Range {
        Range { lo: self.lo.max(o.lo), hi: self.hi.min(o.hi) }
    }
    /// Clamp to `[0, n)` as usize.
    pub fn clamp(self, n: usize) -> (usize, usize) {
        let lo = self.lo.clamp(0, n as i128) as usize;
        let hi = self.hi.clamp(0, n as i128) as usize;
        (lo, hi.max(lo))
    }
}

/// If `e` restricts `column` to a range, return it.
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
                Operator::Gt => Range { lo: v + 1, hi: i128::MAX },
                Operator::GtEq => Range { lo: v, hi: i128::MAX },
                Operator::Lt => Range { lo: i128::MIN, hi: v },
                Operator::LtEq => Range { lo: i128::MIN, hi: v + 1 },
                _ => return None,
            })
        }
        Expr::Between(Between { expr, negated: false, low, high }) if col_name(expr) == Some(column) => {
            Some(Range { lo: lit_int(low)?, hi: lit_int(high)? + 1 })
        }
        _ => None,
    }
}

/// If `e` is `column = literal`, return the literal.
fn as_eq(e: &Expr, column: &str) -> Option<i128> {
    as_range(e, column).filter(|r| r.hi == r.lo + 1).map(|r| r.lo)
}

/// What a scan was asked to restrict itself to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pushed {
    pub range: Range,
    /// `Some(None)` = contradictory / impossible class filter (empty result).
    pub class: Option<Option<u32>>,
}

/// Which filters a table can apply exactly.
pub fn supported(e: &Expr, range_col: &str, eq_col: Option<&str>) -> bool {
    as_range(e, range_col).is_some() || eq_col.is_some_and(|c| as_eq(e, c).is_some())
}

pub fn collect(filters: &[Expr], range_col: &str, eq_col: Option<&str>) -> Pushed {
    let mut p = Pushed { range: Range::all(), class: None };
    for f in filters {
        if let Some(r) = as_range(f, range_col) {
            p.range = p.range.and(r);
        } else if let Some(v) = eq_col.and_then(|c| as_eq(f, c)) {
            let v = u32::try_from(v).ok();
            p.class = Some(match p.class {
                None => v,
                Some(prev) if prev == v => v,
                Some(_) => None,
            });
        }
    }
    p
}
