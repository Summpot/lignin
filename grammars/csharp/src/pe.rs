//! ECMA-335 contracts for already bound calls. Metadata is read without
//! loading or executing the assembly. The module version ID and MethodDef
//! token distinguish identically named overloads across reference assemblies.

use cildec::{
    Metadata, MethodSig, Names, PeImage, Rid, TableId, Token, Type, marker,
    tables::{CustomAttributeRow, InterfaceImplRow, MethodImplRow, TypeDefRow},
};
use lignin_base::CanonicalAstId;
use lignin_sem::{
    ArgumentMode, CfgNodeId,
    flow::{Conditional, ExternalSummaryProvider, FunctionSummary, Nullness, Target},
    ssa::{Bindings, FunctionSignature, Parameter, SsaBody, Symbol},
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug)]
pub struct PeMethod {
    pub symbol: Symbol,
    pub token: u32,
    pub signature: FunctionSignature,
    pub summary: FunctionSummary,
}

#[derive(Clone, Default)]
pub struct PeContracts {
    methods: BTreeMap<Symbol, PeMethod>,
    bindings: BTreeMap<CanonicalAstId, Symbol>,
}

impl PeContracts {
    pub fn from_bytes(bytes: &[u8]) -> cildec::Result<Self> {
        let mut provider = Self::default();
        provider.add_assembly(bytes)?;
        Ok(provider)
    }

    pub fn add_assembly(&mut self, bytes: &[u8]) -> cildec::Result<()> {
        let image = PeImage::parse(bytes)?;
        let metadata = image.metadata()?;
        let methods = read(&metadata)?;
        self.methods
            .extend(methods.into_iter().map(|m| (m.symbol.clone(), m)));
        Ok(())
    }

    pub fn methods(&self) -> impl Iterator<Item = &PeMethod> {
        self.methods.values()
    }

    /// Attach the result of overload resolution to this invocation's syntax.
    pub fn bind_site(&mut self, site: CanonicalAstId, symbol: Symbol) -> bool {
        if !self.methods.contains_key(&symbol) {
            return false;
        }
        self.bindings.insert(site, symbol);
        true
    }

    pub fn symbol(module: [u8; 16], method_token: u32) -> Symbol {
        Symbol::External(format!(
            "cli:{:032x}:{method_token:08x}",
            u128::from_le_bytes(module)
        ))
    }
}

impl ExternalSummaryProvider for PeContracts {
    fn bindings(&self, body: CanonicalAstId, bindings: &mut Bindings) {
        let first = CanonicalAstId {
            local: lignin_base::LocalNodeIndex(0),
            ..body
        };
        let last = CanonicalAstId {
            local: lignin_base::LocalNodeIndex(u32::MAX),
            ..body
        };
        for (site, symbol) in self.bindings.range(first..=last) {
            bindings.symbols.insert(site.local, symbol.clone());
        }
    }

    fn summary(&self, symbol: &Symbol) -> Option<FunctionSummary> {
        Some(self.methods.get(symbol)?.summary.clone())
    }

    fn conditional_symbols(&self, symbol: &Symbol) -> Option<&BTreeSet<String>> {
        Some(&self.methods.get(symbol)?.signature.conditional_symbols)
    }

    fn call_summary(
        &self,
        symbol: &Symbol,
        body: &SsaBody,
        site: CfgNodeId,
    ) -> Option<FunctionSummary> {
        let method = self.methods.get(symbol)?;
        let args = body.instructions.get(&site)?.op.arguments()?;
        let order = method.signature.argument_order(args)?;
        Some(method.summary.for_arguments(&order))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Interface {
    Dispose,
    DisposeAsync,
}

// MethodAttributes, ECMA-335 II.23.1.10.
const ACCESS_MASK: u16 = 0x7;
const PUBLIC: u16 = 0x6;
const FINAL: u16 = 0x20;
const VIRTUAL: u16 = 0x40;
const NEW_SLOT: u16 = 0x100;

fn framework_type(meta: &Metadata<'_>, token: Token) -> cildec::Result<Option<String>> {
    let tables = meta.tables();
    let (ns, name) = match token.table() {
        Some(TableId::TypeRef) => {
            let t = tables.type_ref(token.rid())?;
            if t.resolution_scope.table() != Some(TableId::AssemblyRef) {
                return Ok(None);
            }
            let a = tables.assembly_ref(t.resolution_scope.rid())?;
            let key = meta.blobs().get(a.public_key_or_token)?;
            match (meta.strings().str(a.name)?, key) {
                (
                    "System.Runtime" | "System.Runtime.Extensions" | "System.Diagnostics.Tools",
                    [0xb0, 0x3f, 0x5f, 0x7f, 0x11, 0xd5, 0x0a, 0x3a],
                )
                | ("mscorlib", [0xb7, 0x7a, 0x5c, 0x56, 0x19, 0x34, 0xe0, 0x89])
                | ("System.Private.CoreLib", [0x7c, 0xec, 0x85, 0xd7, 0xbe, 0xa7, 0x79, 0x8e])
                | ("netstandard", [0xcc, 0x7b, 0x13, 0xff, 0xcd, 0x2d, 0xdd, 0x51]) => {}
                _ => return Ok(None),
            }
            (t.type_namespace, t.type_name)
        }
        Some(TableId::TypeDef) => {
            if tables.row_count(TableId::Assembly) == 0
                || !matches!(
                    meta.strings().str(tables.assembly(1)?.name)?,
                    "System.Private.CoreLib" | "mscorlib" | "System.Runtime" | "netstandard"
                )
            {
                return Ok(None);
            }
            let t = tables.type_def(token.rid())?;
            (t.type_namespace, t.type_name)
        }
        _ => return Ok(None),
    };
    Ok(Some(format!(
        "{}.{}",
        meta.strings().str(ns)?,
        meta.strings().str(name)?
    )))
}

fn method_owner(meta: &Metadata<'_>, method: Token) -> cildec::Result<Option<(String, String)>> {
    let tables = meta.tables();
    let (parent, name) = match method.table() {
        Some(TableId::MemberRef) => {
            let m = tables.member_ref(method.rid())?;
            (m.class, m.name)
        }
        Some(TableId::MethodDef) => {
            let Some(t) = tables.type_of_method(Rid::new(method.rid()))? else {
                return Ok(None);
            };
            (t.token(), tables.method_def(method.rid())?.name)
        }
        _ => return Ok(None),
    };
    let method = meta.strings().str(name)?;
    Ok(framework_type(meta, parent)?.map(|owner| (owner, method.into())))
}

fn interface(meta: &Metadata<'_>, token: Token) -> cildec::Result<Option<Interface>> {
    Ok(match framework_type(meta, token)?.as_deref() {
        Some("System.IDisposable") => Some(Interface::Dispose),
        Some("System.IAsyncDisposable") => Some(Interface::DisposeAsync),
        _ => None,
    })
}

#[derive(Default)]
struct Attributes {
    conditional: BTreeSet<String>,
    non_null: bool,
    maybe: bool,
    when: Option<bool>,
    no_return: bool,
    no_return_if: Option<bool>,
    context: Option<u8>,
    nullable: Option<u8>,
}

fn attributes(meta: &Metadata<'_>) -> cildec::Result<BTreeMap<Token, Attributes>> {
    let mut result = BTreeMap::<Token, Attributes>::new();
    let mut constructors = BTreeMap::new();
    for (_, row) in meta.tables().iter::<CustomAttributeRow>() {
        let a = row?;
        let ctor = if let Some(ctor) = constructors.get(&a.constructor) {
            ctor
        } else {
            constructors
                .entry(a.constructor)
                .or_insert(method_owner(meta, a.constructor)?)
        };
        let Some((name, method)) = ctor else {
            continue;
        };
        if method != ".ctor" {
            continue;
        }
        let [1, 0, bytes @ ..] = meta.blobs().get(a.value)? else {
            continue;
        };
        let flag = match bytes {
            [0, _, _] => Some(false),
            [1, _, _] => Some(true),
            _ => None,
        };
        let attrs = result.entry(a.parent).or_default();
        match name.as_str() {
            "System.Diagnostics.ConditionalAttribute" => {
                if let Some(name) = attribute_string(bytes) {
                    attrs.conditional.insert(name.into());
                }
            }
            "System.Diagnostics.CodeAnalysis.NotNullAttribute" => attrs.non_null = true,
            "System.Diagnostics.CodeAnalysis.MaybeNullAttribute" => attrs.maybe = true,
            "System.Diagnostics.CodeAnalysis.NotNullWhenAttribute" => attrs.when = flag,
            "System.Diagnostics.CodeAnalysis.DoesNotReturnAttribute" => attrs.no_return = true,
            "System.Diagnostics.CodeAnalysis.DoesNotReturnIfAttribute" => attrs.no_return_if = flag,
            "System.Runtime.CompilerServices.NullableContextAttribute" => {
                attrs.context = bytes.first().copied()
            }
            "System.Runtime.CompilerServices.NullableAttribute" => {
                attrs.nullable = match bytes {
                    [n, _, _] => Some(*n),
                    [_, _, _, _, n, ..] => Some(*n),
                    _ => None,
                }
            }
            _ => {}
        }
    }
    Ok(result)
}

// ECMA-335 II.23.3 SerString after the custom attribute prolog.
fn attribute_string(bytes: &[u8]) -> Option<&str> {
    let (length, rest) = match *bytes {
        [n @ 0..=0x7f, ref rest @ ..] => (n as usize, rest),
        [a @ 0x80..=0xbf, b, ref rest @ ..] => (u16::from_be_bytes([a & 0x3f, b]) as usize, rest),
        [a @ 0xc0..=0xdf, b, c, d, ref rest @ ..] => {
            (u32::from_be_bytes([a & 0x1f, b, c, d]) as usize, rest)
        }
        _ => return None,
    };
    std::str::from_utf8(rest.get(..length)?).ok()
}

#[derive(Default)]
struct DisposalSlots {
    bases: BTreeMap<Token, Token>,
    declared: BTreeMap<Token, BTreeSet<Interface>>,
    explicit: BTreeSet<Token>,
    hidden: BTreeSet<(Token, Interface)>,
}

impl DisposalSlots {
    fn hierarchy(&self, owner: Token) -> impl Iterator<Item = Token> + '_ {
        std::iter::successors(Some(owner), |t| self.bases.get(t).copied())
            .take(self.bases.len() + 1)
    }

    fn implicit(&self, owner: Token, slot: Interface) -> bool {
        for ty in self.hierarchy(owner) {
            if self.hidden.contains(&(ty, slot)) {
                return false;
            }
            if self
                .declared
                .get(&ty)
                .is_some_and(|set| set.contains(&slot))
            {
                return true;
            }
        }
        false
    }
}

fn disposal_slots(meta: &Metadata<'_>) -> cildec::Result<DisposalSlots> {
    let tables = meta.tables();
    let mut slots = DisposalSlots::default();
    let mut derived = BTreeMap::<Token, Vec<Token>>::new();
    let mut declarations = Vec::new();
    for (rid, t) in tables.iter::<TypeDefRow>() {
        let token = Token::new(TableId::TypeDef, rid);
        let t = t?;
        if let Some(i) = interface(meta, token)? {
            declarations.push((token, i));
        }
        if t.extends.table() == Some(TableId::TypeDef) && !t.extends.is_null() {
            slots.bases.insert(token, t.extends);
        }
    }
    for (_, row) in tables.iter::<InterfaceImplRow>() {
        let row = row?;
        let owner = row.class.token();
        if let Some(i) = interface(meta, row.interface)? {
            declarations.push((owner, i));
        } else if row.interface.table() == Some(TableId::TypeDef) {
            derived.entry(row.interface).or_default().push(owner);
        }
    }
    while let Some((owner, slot)) = declarations.pop() {
        if slots.declared.entry(owner).or_default().insert(slot)
            && let Some(children) = derived.get(&owner)
        {
            declarations.extend(children.iter().map(|&child| (child, slot)));
        }
    }
    for (_, row) in tables.iter::<MethodImplRow>() {
        let row = row?;
        let Some((ty, name)) = method_owner(meta, row.method_declaration)? else {
            continue;
        };
        let slot = match (ty.as_str(), name.as_str()) {
            ("System.IDisposable", "Dispose") => Interface::Dispose,
            ("System.IAsyncDisposable", "DisposeAsync") => Interface::DisposeAsync,
            _ => continue,
        };
        slots.explicit.insert(row.method_body);
        slots.hidden.insert((row.class.token(), slot));
    }
    Ok(slots)
}

fn implicit_slot(
    meta: &Metadata<'_>,
    name: &str,
    sig: &MethodSig,
) -> cildec::Result<Option<Interface>> {
    match (name, &sig.return_type.type_) {
        ("Dispose", _) if sig.return_type.is_void() => Ok(Some(Interface::Dispose)),
        ("DisposeAsync", Type::ValueType(t))
            if framework_type(meta, *t)?.as_deref() == Some("System.Threading.Tasks.ValueTask") =>
        {
            Ok(Some(Interface::DisposeAsync))
        }
        _ => Ok(None),
    }
}

fn read(meta: &Metadata<'_>) -> cildec::Result<Vec<PeMethod>> {
    let tables = meta.tables();
    let names = Names::new(meta);
    let module = meta.guids().get(tables.module(1)?.mvid)?.0;
    let attrs = attributes(meta)?;
    let none = Attributes::default();
    let mut slots = disposal_slots(meta)?;
    let mut candidates = Vec::new();
    let mut methods = Vec::new();
    for (type_rid, _) in tables.iter::<TypeDefRow>() {
        let ty = Rid::<marker::TypeDef>::new(type_rid);
        let owner = names.type_def(ty)?;
        let disposable = slots
            .hierarchy(ty.token())
            .any(|t| slots.declared.contains_key(&t));
        for logical in tables.method_range(ty)? {
            let rid = tables.resolve_indirection(TableId::MethodDef, logical)?;
            let method = tables.method_def(rid)?;
            let token = Token::new(TableId::MethodDef, rid);
            let name = meta.strings().str(method.name)?;
            let sig = MethodSig::parse(meta.blobs().get(method.signature)?)?;
            let ctor = name == ".ctor" && sig.has_this;
            let method_attrs = attrs.get(&token).unwrap_or(&none);
            let mut signature = FunctionSignature {
                conditional_symbols: method_attrs.conditional.clone(),
                owner: owner.clone(),
                name: name.into(),
                constructor: ctor,
                is_static: !sig.has_this,
                nullable_receiver: false,
                overridable: method.flags & (VIRTUAL | FINAL) == VIRTUAL,
                fields: Default::default(),
                return_type: names.type_(&sig.return_type.type_),
                parameters: sig
                    .params
                    .iter()
                    .map(|p| Parameter {
                        ty: names.type_(&p.type_),
                        mode: if p.by_ref {
                            ArgumentMode::Ref
                        } else {
                            ArgumentMode::Value
                        },
                        name: String::new(),
                        default: None,
                    })
                    .collect(),
            };
            let context = method_attrs
                .context
                .or_else(|| attrs.get(&ty.token()).and_then(|a| a.context));
            let mut summary = FunctionSummary {
                is_static: !sig.has_this,
                unknown_effects: true,
                never_returns: method_attrs.no_return,
                returns_owned: ctor && disposable,
                ..Default::default()
            };
            let mut return_attrs = &none;
            for logical in tables.param_range(Rid::new(rid))? {
                let p = tables.resolve_indirection(TableId::Param, logical)?;
                let param = tables.param(p)?;
                let annotations = attrs.get(&Token::new(TableId::Param, p)).unwrap_or(&none);
                if param.sequence == 0 {
                    return_attrs = annotations;
                    continue;
                }
                let i = usize::from(param.sequence) - 1;
                let Some(slot) = signature.parameters.get_mut(i) else {
                    continue;
                };
                slot.name = meta.strings().str(param.name)?.to_owned();
                if sig.params[i].by_ref {
                    if param.flags & 2 != 0 {
                        slot.mode = ArgumentMode::Out;
                    } else if param.flags & 1 != 0 {
                        slot.mode = ArgumentMode::In;
                    }
                }
                let subject = Target::Argument(i);
                if annotations.non_null {
                    summary.ensures.insert(subject, Nullness::NonNull);
                }
                if let Some(truth) = annotations.when {
                    summary.conditions.insert(Conditional {
                        condition: Target::Result,
                        truth,
                        subject,
                        nullness: Nullness::NonNull,
                    });
                }
                if let Some(b) = annotations.no_return_if {
                    summary.requires_truth.insert(subject, !b);
                }
            }
            if ctor
                || return_attrs.non_null
                || !return_attrs.maybe
                    && !sig.return_type.is_void()
                    && return_attrs.nullable.or(context) == Some(1)
            {
                summary.return_null = Nullness::NonNull;
            }
            if sig.has_this
                && sig.params.is_empty()
                && sig.calling_convention.generic_param_count() == 0
            {
                // A new virtual slot that only hides an
                // inherited implementation has no interface contract.
                let closes_stream = name == "Close"
                    && method.flags & ACCESS_MASK == PUBLIC
                    && sig.return_type.is_void()
                    && disposable
                    && matches!(
                        framework_type(meta, ty.token())?.as_deref(),
                        Some(
                            "System.IO.Stream"
                                | "System.IO.FileStream"
                                | "System.IO.MemoryStream"
                                | "System.IO.TextReader"
                                | "System.IO.TextWriter"
                                | "System.IO.StreamReader"
                                | "System.IO.StreamWriter"
                                | "System.IO.BinaryReader"
                                | "System.IO.BinaryWriter"
                        )
                    );
                if slots.explicit.contains(&token) || closes_stream {
                    summary.releases.insert(Target::Receiver);
                } else if disposable
                    && method.flags & ACCESS_MASK == PUBLIC
                    && method.flags & VIRTUAL != 0
                    && let Some(slot) = implicit_slot(meta, name, &sig)?
                {
                    if method.flags & NEW_SLOT != 0
                        && !slots
                            .declared
                            .get(&ty.token())
                            .is_some_and(|v| v.contains(&slot))
                    {
                        slots.hidden.insert((ty.token(), slot));
                    }
                    candidates.push((methods.len(), ty.token(), slot));
                }
            }
            methods.push(PeMethod {
                symbol: PeContracts::symbol(module, token.0),
                token: token.0,
                signature,
                summary,
            });
        }
    }
    // TypeDef order need not place base classes before derived classes.
    for (index, owner, slot) in candidates {
        if slots.implicit(owner, slot) {
            methods[index].summary.releases.insert(Target::Receiver);
        }
    }
    Ok(methods)
}
