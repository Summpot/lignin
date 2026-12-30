use super::*;
use crate::{Binary, Constant};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Nullness {
    Null,
    NonNull,
    #[default]
    Maybe,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Initialization {
    Uninitialized,
    #[default]
    Initialized,
    Maybe,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AbstractLoc {
    Allocation(Node),
    Parameter(usize),
    Receiver,
    Global,
    External(ValueId),
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Member {
    Field(String),
    Static {
        owner: String,
        name: String,
    },
    Bound(Symbol),
    Index(Vec<Constant>),
    AnyIndex,
    /// The reachable subgraph rooted at the preceding path.
    Any,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Cell {
    pub object: AbstractLoc,
    pub member: Member,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Interval {
    pub min: i64,
    pub max: i64,
}

impl Default for Interval {
    fn default() -> Self {
        Self {
            min: i64::MIN,
            max: i64::MAX,
        }
    }
}

impl Interval {
    pub fn exact(x: i64) -> Self {
        Self { min: x, max: x }
    }
    pub fn singleton(self) -> Option<i64> {
        (self.min == self.max).then_some(self.min)
    }
    pub(super) fn intersect(self, b: Self) -> Option<Self> {
        let i = Self {
            min: self.min.max(b.min),
            max: self.max.min(b.max),
        };
        (i.min <= i.max).then_some(i)
    }
    fn join(self, b: Self, widen: bool) -> Self {
        Self {
            min: if widen && b.min < self.min {
                i64::MIN
            } else {
                self.min.min(b.min)
            },
            max: if widen && b.max > self.max {
                i64::MAX
            } else {
                self.max.max(b.max)
            },
        }
    }
    pub(super) fn arithmetic(self, op: Binary, rhs: Self) -> Self {
        use Binary::*;
        let eval = |a: i64, b: i64| match op {
            Add => a.checked_add(b),
            Sub => a.checked_sub(b),
            Mul => a.checked_mul(b),
            Div if rhs.min > 0 || rhs.max < 0 => a.checked_div(b),
            Rem if self.min == self.max && rhs.min == rhs.max => a.checked_rem(b),
            _ => None,
        };
        let mut min = i64::MAX;
        let mut max = i64::MIN;
        for a in [self.min, self.max] {
            for b in [rhs.min, rhs.max] {
                let Some(v) = eval(a, b) else {
                    return Self::default();
                };
                min = min.min(v);
                max = max.max(v);
            }
        }
        Self { min, max }
    }
}

/// A symbolic value can be shared by multiple SSA names and heap cells.
/// Taint bits are client-defined labels. Dependencies track summary inputs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Value {
    pub symbol: Option<ValueId>,
    pub nullness: Nullness,
    pub truth: Option<bool>,
    pub range: Interval,
    pub initialized: Initialization,
    pub points_to: BTreeSet<AbstractLoc>,
    pub taint: u64,
    pub dependencies: BTreeSet<Target>,
    pub constant: Option<Constant>,
}

impl Value {
    pub(super) fn unknown(id: ValueId) -> Self {
        Self {
            symbol: Some(id),
            points_to: BTreeSet::from([AbstractLoc::External(id)]),
            ..Self::default()
        }
    }
    pub(super) fn constant(c: Constant) -> Self {
        let mut v = Self {
            nullness: Nullness::NonNull,
            ..Self::default()
        };
        match c {
            Constant::Null => v.nullness = Nullness::Null,
            Constant::Int(x) => v.range = Interval::exact(x),
            Constant::Bool(b) => v.truth = Some(b),
            _ => {}
        }
        v.constant = Some(c);
        v
    }
    pub(super) fn join(&self, b: &Self, widen: bool) -> Self {
        let mut v = self.clone();
        if self.symbol != b.symbol {
            v.symbol = None;
        }
        if self.nullness != b.nullness {
            v.nullness = Nullness::Maybe;
        }
        if self.truth != b.truth {
            v.truth = None;
        }
        if self.initialized != b.initialized {
            v.initialized = Initialization::Maybe;
        }
        if self.constant != b.constant {
            v.constant = None;
        }
        v.range = self.range.join(b.range, widen);
        v.points_to.extend(&b.points_to);
        v.dependencies.extend(&b.dependencies);
        v.taint |= b.taint;
        v
    }

    pub(super) fn compare(&self, op: Binary, b: &Self) -> Option<bool> {
        use Binary::*;
        let (x, y) = (self.range, b.range);
        if matches!(op, Eq | Ne) {
            let eq = if self.symbol.is_some() && self.symbol == b.symbol {
                true
            } else if let (Some(a), Some(b)) = (self.truth, b.truth) {
                a == b
            } else if let (Some(a), Some(b)) = (x.singleton(), y.singleton()) {
                a == b
            } else if matches!(
                (self.nullness, b.nullness),
                (Nullness::Null, Nullness::Null)
            ) {
                true
            } else if x.max < y.min
                || x.min > y.max
                || matches!(
                    (self.nullness, b.nullness),
                    (Nullness::Null, Nullness::NonNull) | (Nullness::NonNull, Nullness::Null)
                )
            {
                false
            } else {
                return None;
            };
            return Some(eq == (op == Eq));
        }
        match op {
            Lt if x.max < y.min => Some(true),
            Lt if x.min >= y.max => Some(false),
            Le if x.max <= y.min => Some(true),
            Le if x.min > y.max => Some(false),
            Gt => b.compare(Lt, self),
            Ge => b.compare(Le, self),
            _ => None,
        }
    }
}
