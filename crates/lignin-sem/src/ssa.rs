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

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Bindings {
    pub context: crate::CfgContext,
    pub symbols: BTreeMap<LocalNodeIndex, Symbol>,
    /// Host-selected mapping and call-site defaults for a bound source call.
    pub argument_orders: BTreeMap<LocalNodeIndex, ArgumentOrder>,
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

    pub fn type_name(&self, mut value: ValueId) -> Option<&str> {
        loop {
            if let Some(name) = self
                .origin(value)
                .and_then(|id| self.bindings.type_names.get(&id))
            {
                return Some(name);
            }
            let Some(Definition::Instruction(node)) = self.definitions.get(&value) else {
                if let Some(p) = self.parameters.iter().position(|v| *v == value) {
                    return Some(&self.signature.parameters[p].ty);
                }
                if let Some(Definition::Entry(Slot::Local(place))) = self.definitions.get(&value)
                    && place.declaration.is_none()
                    && place.temporary.is_none()
                {
                    return self
                        .bindings
                        .context
                        .captures
                        .get(&place.name)?
                        .ty
                        .as_deref();
                }
                return None;
            };
            let inst = &self.instructions[node];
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
