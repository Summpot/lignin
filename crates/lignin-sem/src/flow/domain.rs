use super::*;
use crate::{Binary, Constant};
use std::sync::Arc;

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
    Closure(Node),
    /// A symbolic value from the enclosing body, resolved when invoked.
    Capture(usize),
    /// Tuple copies own distinct fields and share their element names.
    Tuple {
        site: Node,
        shape: Node,
    },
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

impl Member {
    pub(super) fn tuple(index: usize) -> Self {
        Self::Field(format!("Item{}", index + 1))
    }

    /// Named tuple elements and ItemN denote the same storage, including
    /// when a write reaches the element through a ref or a captured path.
    pub(super) fn storage(
        &self,
        body: &SsaBody,
        object: AbstractLoc,
    ) -> std::borrow::Cow<'_, Self> {
        if let AbstractLoc::Tuple { shape, .. } = object
            && let Self::Field(name) = self
            && let crate::Opcode::Tuple(names) = &body.instructions[&shape].op
            && let Some(index) = names.iter().position(|label| label.as_ref() == Some(name))
        {
            return std::borrow::Cow::Owned(Self::tuple(index));
        }
        std::borrow::Cow::Borrowed(self)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Cell {
    pub object: AbstractLoc,
    pub member: Member,
}

/// A managed reference denotes storage even if its contents are replaced.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reference {
    Local(crate::CfgPlace),
    Member(Cell),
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
    /// Shared identity for refining aliases on the current path.
    pub symbol: Option<ValueId>,
    /// Possible sources at a merge. These contribute flow edges only.
    pub sources: BTreeSet<ValueId>,
    pub nullness: Nullness,
    pub truth: Option<bool>,
    pub range: Interval,
    pub initialized: Initialization,
    pub points_to: BTreeSet<AbstractLoc>,
    /// Ordered occurrences of locally tracked callback sites. Unknown order
    /// or multiplicity still retains possible targets in `points_to`.
    pub invocation_list: Option<Arc<[AbstractLoc]>>,
    pub references: Option<Arc<BTreeSet<Reference>>>,
    /// For each allocation, this value denotes it on every path where the
    /// allocation still has an outstanding ownership obligation.
    pub owned_targets: Option<Arc<BTreeSet<AbstractLoc>>>,
    pub taint: u64,
    pub dependencies: BTreeSet<Target>,
    pub constant: Option<Constant>,
}

impl AbstractLoc {
    pub(super) fn callback(&self) -> bool {
        matches!(self, Self::Closure(_) | Self::Capture(_))
    }
}

impl Value {
    pub(super) fn has_callbacks(&self) -> bool {
        self.points_to.iter().any(AbstractLoc::callback)
    }

    pub(super) fn include_callbacks(&mut self, source: &Self) -> bool {
        let before = self.points_to.len();
        self.points_to
            .extend(source.points_to.iter().filter(|loc| loc.callback()));
        self.points_to.len() != before
    }

    pub(super) fn multicast(&mut self, left: &Self, op: Binary, right: &Self) {
        if !left.has_callbacks() && !right.has_callbacks() {
            return;
        }
        self.include_callbacks(left);
        if op == Binary::Add {
            self.include_callbacks(right);
        } else {
            self.nullness = Nullness::Maybe;
        }
        fn occurrences(value: &Value) -> Option<&[AbstractLoc]> {
            if value.has_callbacks() {
                value.invocation_list.as_deref()
            } else {
                Some(&[])
            }
        }
        let (Some(a), Some(b)) = (occurrences(left), occurrences(right)) else {
            return;
        };
        let mut list = a.to_vec();
        if op == Binary::Add {
            // Widen repeated subscriptions in loops to a finite set.
            if a.len() + b.len() > 32 {
                return;
            }
            list.extend_from_slice(b);
        } else if !b.is_empty()
            && right.invocation_list.is_some()
            && let Some(start) = a.windows(b.len()).rposition(|part| part == b)
        {
            list.drain(start..start + b.len());
            self.points_to
                .retain(|loc| !loc.callback() || list.contains(loc));
        }
        if !list.is_empty() {
            self.invocation_list = Some(list.into());
        }
    }

    pub(super) fn covers(&self, object: AbstractLoc) -> bool {
        self.owned_targets
            .as_ref()
            .is_some_and(|targets| targets.contains(&object))
    }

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
        v.join_assign(b, widen);
        v
    }

    pub(super) fn join_sources(&mut self, b: &Self) -> bool {
        let mut changed = b.taint & !self.taint != 0;
        self.taint |= b.taint;
        for &dep in &b.dependencies {
            changed |= self.dependencies.insert(dep);
        }
        if self.symbol != b.symbol {
            if let Some(source) = self.symbol.take() {
                self.sources.insert(source);
                changed = true;
            }
            if let Some(source) = b.symbol {
                changed |= self.sources.insert(source);
            }
        }
        for &source in &b.sources {
            changed |= self.sources.insert(source);
        }
        changed
    }

    pub(super) fn join_assign(&mut self, b: &Self, widen: bool) -> bool {
        let mut changed = self.join_sources(b);
        if self.invocation_list != b.invocation_list {
            changed |= self.invocation_list.take().is_some();
        }
        if self.owned_targets != b.owned_targets {
            changed |= self.owned_targets.take().is_some();
        }
        if self.nullness != b.nullness && self.nullness != Nullness::Maybe {
            self.nullness = Nullness::Maybe;
            changed = true;
        }
        if self.truth != b.truth {
            changed |= self.truth.take().is_some();
        }
        if self.initialized != b.initialized && self.initialized != Initialization::Maybe {
            self.initialized = Initialization::Maybe;
            changed = true;
        }
        if self.constant != b.constant {
            changed |= self.constant.take().is_some();
        }
        let range = self.range.join(b.range, widen);
        changed |= range != self.range;
        self.range = range;
        for &loc in &b.points_to {
            changed |= self.points_to.insert(loc);
        }
        if let Some(references) = &b.references
            && self.references.as_ref() != Some(references)
        {
            if let Some(known) = &mut self.references {
                for target in references.iter() {
                    if !known.contains(target) {
                        Arc::make_mut(known).insert(target.clone());
                        changed = true;
                    }
                }
            } else {
                self.references = Some(references.clone());
                changed = true;
            }
        }
        changed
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
            Lt | Le | Gt | Ge
                if self.nullness == Nullness::Null || b.nullness == Nullness::Null =>
            {
                Some(false)
            }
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
