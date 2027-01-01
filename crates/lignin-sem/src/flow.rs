//! Path-sensitive abstract interpretation of SSA bodies. Language frontends
//! provide evaluation order. Resolvers supply effects for bound symbols.

mod domain;
mod solve;
mod state;
mod summary;
mod transfer;
pub use domain::*;
pub use solve::{analyze, analyze_null_diagnostics};
pub use summary::*;

use crate::{
    CfgNodeId as Node,
    ssa::{SsaBody, Symbol, ValueId},
};
use std::collections::{BTreeMap, BTreeSet};

pub type Calls = BTreeMap<Node, FunctionSummary>;

/// A finite state machine is instantiated per abstract object, on its first
/// event. Missing transitions in a strict machine report a violation.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct StateMachine {
    /// If supplied, only these bound receivers can instantiate this machine.
    /// A namesake field on an unrelated object never acquires the protocol.
    pub objects: Option<BTreeSet<AbstractLoc>>,
    pub initial: String,
    pub transitions: BTreeMap<(String, String), String>,
    pub obligations: BTreeSet<String>,
    pub strict: bool,
}

impl StateMachine {
    pub fn transition(&mut self, from: &str, event: &str, to: &str) {
        self.transitions
            .insert((from.into(), event.into()), to.into());
    }
    fn ownership() -> Self {
        let mut machine = Self {
            initial: "untracked".into(),
            ..Self::default()
        };
        machine.obligations.insert("owned".into());
        for from in ["untracked", "owned", "released", "escaped"] {
            machine.transition(from, "acquire", "owned");
            machine.transition(from, "release", "released");
            machine.transition(
                from,
                "escape",
                if from == "released" {
                    "released"
                } else {
                    "escaped"
                },
            );
        }
        machine
    }
}

pub const OWNERSHIP: &str = "ownership";

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Event {
    pub machine: String,
    pub name: String,
}

impl Event {
    pub fn new(machine: &str, name: &str) -> Self {
        Self {
            machine: machine.into(),
            name: name.into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct StoreEvent {
    /// An absent filter matches any stored value.
    pub value: Option<crate::Constant>,
    pub event: Event,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FlowConfig {
    pub path_budget: usize,
    pub widen_after: usize,
    pub machines: BTreeMap<String, StateMachine>,
    pub store_events: BTreeMap<Member, Vec<StoreEvent>>,
    /// Discharge ownership when a value becomes reachable from external storage.
    /// Returning a value or calling an explicit ownership sink is independent.
    pub transfer_on_store: bool,
    pub parameter_taint: BTreeMap<usize, u64>,
    /// Preconditions for one invocation, indexed by formal parameter.
    pub parameter_nullness: BTreeMap<usize, Nullness>,
}

impl Default for FlowConfig {
    fn default() -> Self {
        Self {
            path_budget: 8,
            widen_after: 3,
            machines: BTreeMap::from([(OWNERSHIP.into(), StateMachine::ownership())]),
            store_events: BTreeMap::new(),
            transfer_on_store: true,
            parameter_taint: BTreeMap::new(),
            parameter_nullness: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Transition {
    pub site: Node,
    pub object: AbstractLoc,
    pub event: Event,
    pub state: String,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Obligation {
    pub object: AbstractLoc,
    pub machine: String,
    pub state: String,
    pub exit: Node,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FlowResult {
    pub summary: FunctionSummary,
    pub reachable: BTreeSet<Node>,
    pub feasible_edges: BTreeSet<(Node, Node)>,
    pub values: BTreeMap<ValueId, Value>,
    /// Possible transfers through copies, phis and memory on feasible paths.
    pub value_flow: BTreeSet<(ValueId, ValueId)>,
    /// Joined facts at the point of use, after incoming branch refinements.
    pub operands: BTreeMap<(Node, usize), Value>,
    pub dereferences: BTreeMap<Node, Nullness>,
    pub uninitialized_reads: BTreeSet<Node>,
    pub transitions: BTreeSet<Transition>,
    pub violations: BTreeSet<Transition>,
    pub obligations: BTreeSet<Obligation>,
    /// Allocation sites whose outstanding handle was delivered directly to
    /// the caller. A shared, previously released, or nested handle is excluded.
    pub returned_allocations: BTreeSet<Node>,
    pub merged_at: BTreeSet<Node>,
}

impl FlowResult {
    fn observe_value(&mut self, id: ValueId, value: &Value) {
        for source in value
            .symbol
            .into_iter()
            .chain(value.sources.iter().copied())
        {
            if source != id {
                self.value_flow.insert((source, id));
            }
        }
        observe(&mut self.values, id, value);
    }

    pub fn leaks(&self) -> BTreeSet<Node> {
        self.obligations
            .iter()
            .filter_map(|o| match o.object {
                AbstractLoc::Allocation(n) if o.machine == OWNERSHIP => Some(n),
                _ => None,
            })
            .collect()
    }
}

impl SsaBody {
    pub fn analyze(&self, calls: &Calls) -> FlowResult {
        analyze(self, calls, &FlowConfig::default())
    }
}

struct Engine<'a> {
    body: &'a SsaBody,
    calls: &'a Calls,
    config: &'a FlowConfig,
    continue_after_null: bool,
    result: FlowResult,
}

fn observe<K: Ord>(map: &mut BTreeMap<K, Value>, key: K, value: &Value) {
    map.entry(key)
        .and_modify(|v| {
            v.join_assign(value, false);
        })
        .or_insert_with(|| value.clone());
}
