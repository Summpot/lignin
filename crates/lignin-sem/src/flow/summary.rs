use super::*;

/// Formal positions are independent of syntax order. Use `for_arguments`
/// when a resolver has reordered named arguments.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Target {
    Receiver,
    Global,
    Argument(usize),
    /// A lexical input of a nested body, independent of formal arguments.
    Capture(usize),
    Result,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AccessPath {
    pub root: Target,
    pub members: Vec<Member>,
}

impl AccessPath {
    pub fn new(root: Target) -> Self {
        Self {
            root,
            members: Vec::new(),
        }
    }
    pub(super) fn extend(&self, m: Member) -> Self {
        let mut path = self.clone();
        if path.members.last() != Some(&Member::Any) {
            path.members.push(if path.members.len() < 4 {
                m
            } else {
                Member::Any
            });
        }
        path
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Conditional {
    pub condition: Target,
    pub truth: bool,
    pub subject: Target,
    pub nullness: Nullness,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CallEvent {
    pub target: Target,
    pub event: Event,
    /// Attempt effects also occur on unwind.
    pub on_attempt: bool,
}

/// Ownership established by a bound API (for example an interface slot)
/// is independent of the executable summary of its implementation.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct OwnershipContract {
    /// Successful construction or a factory result produces an owned object.
    pub returns_owned: bool,
    /// Targets discharged on dispatch, also when the implementation throws.
    /// Argument positions are in the bound caller's evaluation order.
    pub releases: BTreeSet<Target>,
}

/// A strong heap edge that holds on every successful return. Both ends are
/// relative to the call site. Storing an argument in the receiver does not,
/// by itself, mean the receiver is externally reachable in the caller.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StoredValue {
    pub base: Target,
    pub member: Member,
    pub value: Target,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct FunctionSummary {
    pub reads: BTreeSet<AccessPath>,
    pub writes: BTreeSet<AccessPath>,
    /// Callable values that may be invoked, including event backing fields.
    pub invokes: BTreeSet<AccessPath>,
    /// A declaration without a body may mutate any reachable argument.
    pub unknown_effects: bool,
    pub is_static: bool,
    pub return_null: Nullness,
    pub return_truth: Option<bool>,
    pub return_alias: Option<Target>,
    pub ensures: BTreeMap<Target, Nullness>,
    pub conditions: BTreeSet<Conditional>,
    pub throws_if_null: BTreeSet<Target>,
    pub requires_truth: BTreeMap<Target, bool>,
    pub returns_owned: bool,
    /// Releases guaranteed on every exit, including a failed call.
    pub releases: BTreeSet<Target>,
    /// Additional guarantees specific to the indicated continuation.
    pub releases_on_return: BTreeSet<Target>,
    pub releases_on_throw: BTreeSet<Target>,
    /// Explicit sinks take ownership independently of a field transfer policy.
    pub captures: BTreeSet<Target>,
    /// A newly allocated result has a distinct heap identity at the call site.
    pub fresh_result: bool,
    pub stores: BTreeSet<StoredValue>,
    pub never_returns: bool,
    pub no_throw: bool,
    pub events: Vec<CallEvent>,
    pub taint_source: u64,
    pub taint_from: BTreeSet<Target>,
    pub sanitizes: u64,
}

impl FunctionSummary {
    /// Map formal parameter indices to evaluation-order indices.
    pub fn for_arguments(&self, order: &crate::ssa::ArgumentOrder) -> Self {
        let pos = |target| match target {
            Target::Argument(i) => order.supplied.get(&i).copied().map(Target::Argument),
            t => Some(t),
        };
        let path = |p: &AccessPath| {
            Some(AccessPath {
                root: pos(p.root)?,
                members: p.members.clone(),
            })
        };
        let mut mapped = Self {
            reads: self.reads.iter().filter_map(path).collect(),
            writes: self.writes.iter().filter_map(path).collect(),
            invokes: self.invokes.iter().filter_map(path).collect(),
            return_alias: self.return_alias.and_then(pos),
            ensures: self
                .ensures
                .iter()
                .filter_map(|(&t, &n)| Some((pos(t)?, n)))
                .collect(),
            conditions: self
                .conditions
                .iter()
                .filter_map(|c| {
                    Some(Conditional {
                        condition: pos(c.condition)?,
                        subject: pos(c.subject)?,
                        ..*c
                    })
                })
                .collect(),
            throws_if_null: self
                .throws_if_null
                .iter()
                .copied()
                .filter_map(pos)
                .collect(),
            requires_truth: self
                .requires_truth
                .iter()
                .filter_map(|(&t, &v)| Some((pos(t)?, v)))
                .collect(),
            releases: self.releases.iter().copied().filter_map(pos).collect(),
            releases_on_return: self
                .releases_on_return
                .iter()
                .copied()
                .filter_map(pos)
                .collect(),
            releases_on_throw: self
                .releases_on_throw
                .iter()
                .copied()
                .filter_map(pos)
                .collect(),
            captures: self.captures.iter().copied().filter_map(pos).collect(),
            stores: self
                .stores
                .iter()
                .filter_map(|s| {
                    Some(StoredValue {
                        base: pos(s.base)?,
                        member: s.member.clone(),
                        value: pos(s.value)?,
                    })
                })
                .collect(),
            taint_from: self.taint_from.iter().copied().filter_map(pos).collect(),
            events: self
                .events
                .iter()
                .filter_map(|e| {
                    Some(CallEvent {
                        target: pos(e.target)?,
                        ..e.clone()
                    })
                })
                .collect(),
            ..self.clone()
        };
        // Resolve contracts on omitted operands before dropping their formal
        // indices. A default is a constant, never an alias of a supplied value.
        for (&formal, value) in &order.defaults {
            use crate::Constant;
            let target = Target::Argument(formal);
            if self.return_alias == Some(target) {
                mapped.return_null = match value {
                    Constant::Null => Nullness::Null,
                    Constant::Other(_) => Nullness::Maybe,
                    _ => Nullness::NonNull,
                };
                if let Constant::Bool(truth) = value {
                    mapped.return_truth = Some(*truth);
                }
            }
            if value == &Constant::Null && self.throws_if_null.contains(&target) {
                mapped.never_returns = true;
            }
            if let Constant::Bool(truth) = value {
                if self.requires_truth.get(&target).is_some_and(|t| t != truth) {
                    mapped.never_returns = true;
                }
                for c in &self.conditions {
                    if c.condition == target
                        && c.truth == *truth
                        && let Some(subject) = pos(c.subject)
                    {
                        if subject == Target::Result {
                            mapped.return_null = c.nullness;
                        } else {
                            mapped.ensures.insert(subject, c.nullness);
                        }
                    }
                }
            }
        }
        mapped
    }
}

/// A host can supply compiler bindings and metadata contracts. The optional
/// binder must return a unique symbol, including the selected overload.
pub trait ExternalSummaryProvider: Send + Sync {
    /// Declaration metadata used by the language's type-directed lowering.
    fn type_shape(&self, _name: &str) -> Option<&crate::ssa::TypeShape> {
        None
    }
    fn bindings(&self, _body: lignin_base::CanonicalAstId, _bindings: &mut crate::ssa::Bindings) {}
    fn bind(&self, _body: &SsaBody, _site: Node) -> Option<Symbol> {
        None
    }
    fn conditional_symbols(&self, _symbol: &Symbol) -> Option<&BTreeSet<String>> {
        None
    }
    fn summary(&self, symbol: &Symbol) -> Option<FunctionSummary>;
    fn call_summary(
        &self,
        symbol: &Symbol,
        _body: &SsaBody,
        _site: Node,
    ) -> Option<FunctionSummary> {
        self.summary(symbol)
    }
}

impl ExternalSummaryProvider for BTreeMap<Symbol, FunctionSummary> {
    fn summary(&self, symbol: &Symbol) -> Option<FunctionSummary> {
        self.get(symbol).cloned()
    }
}

impl SsaBody {
    pub fn external_calls(&self, provider: &dyn ExternalSummaryProvider) -> Calls {
        let mut bound = BTreeMap::new();
        let mut calls = Calls::new();
        for (&node, i) in &self.instructions {
            if i.op.arguments().is_none() {
                continue;
            }
            let Some(&site) = self.cfg.node_to_local.get(&node) else {
                continue;
            };
            let contract = bound.entry(site).or_insert_with(|| {
                let target = self
                    .symbol(node)
                    .cloned()
                    .or_else(|| provider.bind(self, node))?;
                provider.call_summary(&target, self, node)
            });
            if let Some(summary) = contract {
                calls.insert(node, summary.clone());
            }
        }
        calls
    }
}
