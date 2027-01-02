//! Pruned SSA over the executable nodes of a body. The control graph retains
//! source locations, dominators and distinct unwind and normal continuations.
//! A memory version orders effects independently of scalar definitions.

mod build;
use crate::{
    ArgumentMode, BodyCfg, BodyScopeGraph, CfgNodeId as Node, CfgPlace, Instruction, Opcode,
    Resolution, ResolvedBody, TypeTerm,
};
use lignin_base::{CanonicalAstId, LocalNodeIndex};
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Parameter {
    pub name: String,
    pub ty: String,
    pub mode: ArgumentMode,
    /// An omitted argument takes this constant at the call site.
    pub default: Option<crate::Constant>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Field {
    pub ty: String,
    pub global: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct FunctionSignature {
    pub owner: String,
    pub name: String,
    pub parameters: Vec<Parameter>,
    pub return_type: String,
    pub constructor: bool,
    pub is_static: bool,
    /// Dispatch can enter this body with a null receiver.
    pub nullable_receiver: bool,
    /// Signature lookup alone cannot select a concrete body for this method.
    pub overridable: bool,
    /// A call is emitted if any one of these symbols is defined by the caller.
    pub conditional_symbols: std::collections::BTreeSet<String>,
    pub fields: Arc<BTreeMap<String, Field>>,
}

/// The caller evaluates supplied arguments in source order. Defaulted
/// parameters have no corresponding SSA operand in that sequence.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct ArgumentOrder {
    pub supplied: BTreeMap<usize, usize>,
    pub defaults: BTreeMap<usize, crate::Constant>,
}

impl ArgumentOrder {
    /// Parameter index for each supplied operand in evaluation order.
    pub fn parameter_indices(&self) -> Vec<usize> {
        let mut supplied: Vec<_> = self.supplied.iter().map(|(&p, &i)| (i, p)).collect();
        supplied.sort_unstable();
        supplied.into_iter().map(|(_, p)| p).collect()
    }
}

impl FunctionSignature {
    /// Map the arguments of a selected overload. The resolver determines
    /// whether omitted parameters are allowed by the language.
    pub fn argument_order(&self, args: &[crate::CfgArgument]) -> Option<ArgumentOrder> {
        let mut order = ArgumentOrder::default();
        for (index, arg) in args.iter().enumerate() {
            let formal = match &arg.name {
                Some(name) => self.parameters.iter().position(|p| p.name == *name)?,
                None => index,
            };
            if formal >= self.parameters.len() || order.supplied.insert(formal, index).is_some() {
                return None;
            }
        }
        for (i, p) in self.parameters.iter().enumerate() {
            if let Some(value) = &p.default
                && !order.supplied.contains_key(&i)
            {
                order.defaults.insert(i, value.clone());
            }
        }
        Some(order)
    }
}

/// A resolver supplies stable identities, including the assembly and overload
/// for external methods. Display names alone are not external identities.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Symbol {
    Source(CanonicalAstId),
    External(String),
}

/// How a member can be read or invoked without supplying
/// arguments. The language frontend decides which forms participate in
/// lookup and how to rank them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum MemberForm {
    Field,
    Property,
    Parameterless,
    Optional,
    /// An empty argument list expands the final parameter to zero elements.
    Variadic {
        optional_prefix: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MemberSignature<T = TypeRef> {
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "std::ops::Not::not")
    )]
    pub is_static: bool,
    pub form: MemberForm,
    pub result: T,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
/// Member signatures of a metadata type definition, keyed by its qualified
/// name and generic arity. References are supplied by the binding host.
pub struct TypeShape {
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "std::ops::Not::not")
    )]
    pub value_type: bool,
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "std::ops::Not::not")
    )]
    pub interface: bool,
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Vec::is_empty")
    )]
    pub bases: Vec<TypeRef>,
    /// Retain all candidates, including equally applicable overloads.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "BTreeMap::is_empty")
    )]
    pub members: BTreeMap<String, Vec<MemberSignature>>,
    /// Formal operand types for public static binary operators.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "BTreeMap::is_empty")
    )]
    pub operators: BTreeMap<String, Vec<[TypeRef; 2]>>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
/// Type in a reference signature. A parameter refers to a slot in the
/// declaring type, including slots inherited from a containing type.
pub enum TypeRef {
    Named(String, Vec<TypeRef>),
    Parameter(usize),
    Array(Box<TypeRef>, usize),
}

impl TypeRef {
    /// Instantiate a signature without re-substituting parameters in the
    /// caller's arguments. The ordinary type-term limits apply to the result,
    /// including when a recursive base duplicates one of its arguments.
    pub fn substitute(&self, arguments: &[TypeRef]) -> Option<Self> {
        fn visit(
            ty: &TypeRef,
            args: Option<&[TypeRef]>,
            depth: u8,
            budget: &mut usize,
        ) -> Option<TypeRef> {
            if let (TypeRef::Parameter(i), Some(args)) = (ty, args) {
                return visit(args.get(*i)?, None, depth, budget);
            }
            if depth >= crate::types::MAX_TYPE_TERM_DEPTH {
                return None;
            }
            *budget = budget.checked_sub(1)?;
            Some(match ty {
                TypeRef::Parameter(i) => TypeRef::Parameter(*i),
                TypeRef::Array(element, rank) => {
                    TypeRef::Array(Box::new(visit(element, args, depth + 1, budget)?), *rank)
                }
                TypeRef::Named(name, inner) => TypeRef::Named(
                    name.clone(),
                    inner
                        .iter()
                        .map(|arg| visit(arg, args, depth + 1, budget))
                        .collect::<Option<_>>()?,
                ),
            })
        }
        let mut budget = crate::types::MAX_TYPE_TERM_NODES;
        visit(self, Some(arguments), 0, &mut budget)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Bindings {
    pub context: crate::CfgContext,
    pub symbols: BTreeMap<LocalNodeIndex, Symbol>,
    /// Selected argument mapping and call-site defaults for a bound source call.
    pub argument_orders: BTreeMap<LocalNodeIndex, ArgumentOrder>,
    /// Ownership contracts attach to the operation, including implicit
    /// constructors with no method body or metadata token to bind.
    pub ownership: BTreeMap<LocalNodeIndex, crate::flow::OwnershipContract>,
    pub types: BTreeMap<LocalNodeIndex, TypeTerm>,
    pub type_names: BTreeMap<LocalNodeIndex, String>,
}

impl Bindings {
    pub fn from_resolution(scope: &BodyScopeGraph, resolved: &ResolvedBody) -> Self {
        let mut result = Self::default();
        for (reference, resolution) in &resolved.resolutions {
            if reference.boundary == scope.boundary_id
                && let Resolution::Exact(id) = resolution
                && let Some(decl) = scope.graph.decls.get(id)
            {
                result
                    .symbols
                    .insert(reference.local, Symbol::Source(decl.canonical_ast_id));
                if let Some(ty) = &decl.meta.type_term {
                    result.types.insert(reference.local, ty.clone());
                }
            }
        }
        for (call, callee) in &scope.calls {
            if call.boundary == scope.boundary_id
                && callee.boundary == scope.boundary_id
                && let Some(target) = result.symbols.get(&callee.local).cloned()
            {
                result.symbols.insert(call.local, target);
            }
        }
        result
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ValueId(pub u32);

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Slot {
    Local(CfgPlace),
    Receiver,
    Global,
    Memory,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Definition {
    Entry(Slot),
    /// Address of a lexically bound field on the implicit receiver or global object.
    FieldAddr {
        base: ValueId,
        field: String,
        global: bool,
    },
    Instruction(Node),
    Effect(Node),
    Phi(Node),
    Unknown,
    Uninitialized,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Phi {
    pub slot: Slot,
    pub result: ValueId,
    pub incoming: BTreeMap<Node, ValueId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryAccess {
    pub input: ValueId,
    pub output: Option<ValueId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Use {
    pub node: Node,
    /// For a phi, the operand is read on this incoming edge.
    pub predecessor: Option<Node>,
    pub result: ValueId,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SsaBody {
    pub cfg: Arc<BodyCfg>,
    pub signature: FunctionSignature,
    pub bindings: Bindings,
    /// Static types belong to storage declarations, including across SSA
    /// updates that replace their contents with an untyped null literal.
    pub local_types: BTreeMap<CfgPlace, String>,
    pub instructions: BTreeMap<Node, Instruction<ValueId>>,
    pub results: BTreeMap<Node, ValueId>,
    pub memory: BTreeMap<Node, MemoryAccess>,
    pub definitions: BTreeMap<ValueId, Definition>,
    pub uses: BTreeMap<ValueId, Vec<Use>>,
    pub phis: BTreeMap<Node, Vec<Phi>>,
    pub parameters: Vec<ValueId>,
    /// Values of ref and out parameters on normal exit.
    pub outputs: BTreeMap<usize, ValueId>,
}

impl SsaBody {
    pub fn build(cfg: Arc<BodyCfg>, signature: FunctionSignature, bindings: Bindings) -> Self {
        build::build(cfg, signature, bindings)
    }

    pub fn symbol(&self, site: Node) -> Option<&Symbol> {
        self.bindings
            .symbols
            .get(self.cfg.node_to_local.get(&site)?)
    }

    pub fn origin(&self, value: ValueId) -> Option<LocalNodeIndex> {
        match self.definitions.get(&value)? {
            Definition::Instruction(id) | Definition::Effect(id) | Definition::Phi(id) => {
                self.cfg.node_to_local.get(id).copied()
            }
            Definition::Entry(Slot::Local(p)) => p.declaration,
            _ => None,
        }
    }

    /// Follow pure copies without crossing a merge or rereading memory.
    pub fn canonical(&self, mut value: ValueId) -> ValueId {
        while let Some(Definition::Instruction(node)) = self.definitions.get(&value) {
            let i = &self.instructions[node];
            if !matches!(
                i.op,
                Opcode::Copy | Opcode::CallResult | Opcode::ScopeEnter | Opcode::Return
            ) {
                break;
            }
            let Some(&v) = i.inputs.first() else {
                break;
            };
            value = v;
        }
        value
    }

    /// Resolve a source type on the value or through a chain of pure copies.
    pub fn type_term(&self, mut value: ValueId) -> Option<&TypeTerm> {
        loop {
            if let Some(ty) = self
                .origin(value)
                .and_then(|id| self.bindings.types.get(&id))
            {
                return Some(ty);
            }
            let Definition::Instruction(site) = self.definitions.get(&value)? else {
                return None;
            };
            let inst = &self.instructions[site];
            if !matches!(
                inst.op,
                Opcode::Copy | Opcode::CallResult | Opcode::ScopeEnter | Opcode::Return
            ) {
                return None;
            }
            value = *inst.inputs.first()?;
        }
    }

    /// An explicitly typed expression keeps its declared type, even if its
    /// current value is known to be null.
    pub fn argument_type<'a>(
        &'a self,
        value: ValueId,
        bindings: &'a Bindings,
    ) -> Option<crate::cfg::ArgumentType<'a>> {
        use crate::cfg::ArgumentType;
        if let Some(ty) = self
            .type_name_in(value, bindings)
            .filter(|ty| !ty.is_empty())
        {
            return Some(ArgumentType::Named(ty));
        }
        let Definition::Instruction(site) = self.definitions.get(&self.canonical(value))? else {
            return None;
        };
        (self.instructions[site].op == Opcode::Const(crate::Constant::Null))
            .then_some(ArgumentType::Null)
    }

    pub(crate) fn is_indexed_iterator(&self, value: ValueId) -> bool {
        matches!(self.definitions[&value], Definition::Instruction(start)
            if matches!(self.instructions[&start].op, Opcode::IterationStart { indexed: true, .. }))
    }

    pub fn type_name(&self, value: ValueId) -> Option<&str> {
        self.type_name_in(value, &self.bindings)
    }

    /// During binding, an earlier operand can already have a selected
    /// member or call result even though the SSA still describes the
    /// unbound syntax. Respect declared types along the entire copy chain.
    pub fn type_name_in<'a>(
        &'a self,
        mut value: ValueId,
        bindings: &'a Bindings,
    ) -> Option<&'a str> {
        loop {
            if let Some(origin) = self.origin(value) {
                if let Some(name) = bindings.type_names.get(&origin) {
                    return Some(name);
                }
                if let Some(element) = bindings.context.operations.elements.get(&origin) {
                    return Some(&element.name);
                }
            }
            let node = match self.definitions.get(&value)? {
                Definition::Instruction(node) => node,
                Definition::Entry(Slot::Local(p)) => {
                    return self.local_types.get(p).map(String::as_str);
                }
                Definition::Phi(node) => {
                    let phi = self.phis.get(node)?.iter().find(|p| p.result == value)?;
                    let Slot::Local(place) = &phi.slot else {
                        return None;
                    };
                    return self.local_types.get(place).map(String::as_str);
                }
                _ => return None,
            };
            let inst = &self.instructions[node];
            if let Some(name) = inst.target.as_ref().and_then(|p| self.local_types.get(p)) {
                return Some(name);
            }
            if let Some(ty) = &inst.ty {
                return Some(ty);
            }
            match &inst.op {
                Opcode::Alloc { ty, .. } | Opcode::Cast { ty, .. } => return Some(ty),
                Opcode::Receiver => return Some(&self.signature.owner),
                Opcode::Copy
                | Opcode::CallResult
                | Opcode::ScopeEnter
                | Opcode::Return
                | Opcode::CallbackTarget(_) => value = *inst.inputs.first()?,
                _ => return None,
            }
        }
    }
}

impl BodyCfg {
    pub fn into_ssa(self) -> SsaBody {
        SsaBody::build(
            Arc::new(self),
            FunctionSignature::default(),
            Bindings::default(),
        )
    }
}
