//! Two-pass declaration collection and lookup in a pinned source snapshot.
//! Translation units remain independent. Only external linkage shares an owner.
use super::*;
use crate::bodies::Body;
use lignin_base::TextSize;
use lignin_sem::{
    BodyInfo,
    cfg::{
        ArgumentConversion, ArgumentType, ElementType, MemberLookup, SignatureScope, SourceIndex,
    },
    flow::ExternalSummaryProvider,
    ssa::{Bindings, Definition, SsaBody},
};
use lignin_syntax::LigninFileTree;
use std::sync::Arc;

type Provider<'a> = Option<&'a dyn ExternalSummaryProvider>;
type Prototypes = BTreeMap<(String, String, usize), BTreeSet<(Vec<String>, String)>>;
const GLOBAL: &str = "::";

pub(crate) fn qualify(scope: &str, name: &str) -> String {
    if name.is_empty() {
        scope.into()
    } else if scope == GLOBAL || name.starts_with("::") {
        name.trim_start_matches("::").into()
    } else {
        format!("{scope}::{name}")
    }
}
fn internal(file: FileId, scope: &str) -> String {
    format!("<file:{}>{scope}", file.0)
}

pub(crate) fn parameters(decl: &Node) -> Vec<Parameter> {
    let Some(list) = child(decl, K::ParamList) else {
        return vec![];
    };
    // In an identifier list the parser sees each unadorned name as a
    // NamedType. Old-style declarations between ')' and '{' supply its type.
    let mut old = BTreeMap::new();
    for d in children(decl).into_iter().filter(|n| kind(n) == K::VarDecl) {
        for (_, v, ty) in declarators(&d) {
            old.insert(spelling(&v), ty);
        }
    }
    let mut params = Vec::new();
    for p in children(&list) {
        let Some(n) = child(&p, K::Parameter) else {
            continue;
        };
        let Some(param) = ast::Parameter::cast(n.clone()) else {
            continue;
        };
        let Some(spec) = child(&n, K::Type) else {
            continue;
        };
        let mut ty = declared_type(&base_type(&spec), &n);
        if ty == "void" {
            continue;
        }
        let mut name = param
            .name()
            .or_else(|| ast::GroupedParam::cast(child(&n, K::GroupedParam)?)?.name())
            .map(|t| t.text(text).to_owned());
        if !old.is_empty() && name.is_none() {
            name = Some(ty.clone());
            ty = old.get(&ty).cloned().unwrap_or_else(|| "int".into());
        }
        let default = param
            .default()
            .map(|d| literal(&spelling(d.syntax()), pointer(&ty)));
        params.push(Parameter {
            name: name.unwrap_or_else(|| format!("<{}>", params.len())),
            mode: parameter_mode(&ty),
            ty,
            default,
        });
    }
    params
}

fn function(n: &Node) -> FunctionSignature {
    let mut sig = FunctionSignature {
        parameters: parameters(n),
        ..Default::default()
    };
    sig.name = match kind(n) {
        K::FuncDecl => ast::FuncDecl::cast(n.clone())
            .and_then(|d| d.name().ok())
            .map(|t| t.text(text).to_owned()),
        K::IndirectFuncDecl => ast::IndirectFuncDecl::cast(n.clone())
            .and_then(|d| d.name().ok())
            .map(|t| t.text(text).to_owned()),
        K::GroupedFunction => child(n, K::GroupedDeclarator)
            .and_then(|d| variable(&d))
            .map(|v| spelling(&v)),
        _ => None,
    }
    .unwrap_or_default();
    if let Some(result) = child(n, K::Type) {
        sig.return_type = declared_type(&base_type(&result), n);
        let modifiers = tokens(&result);
        sig.is_static = modifiers.iter().any(|t| t == "static");
        sig.overridable = modifiers.iter().any(|t| t == "virtual");
    }
    Language::signature(n, &mut sig);
    sig
}

#[derive(Default)]
pub(crate) struct Project {
    locations: BTreeMap<(FileId, TextSize), String>,
    scopes: BTreeMap<CanonicalAstId, String>,
    functions: BTreeMap<String, BTreeSet<String>>,
    prototypes: Prototypes,
    statics: BTreeSet<(String, String, Vec<String>)>,
    virtuals: BTreeSet<(String, String, Vec<String>)>,
    pub(crate) bases: BTreeMap<String, Vec<String>>,
    fields: BTreeMap<String, BTreeMap<String, Field>>,
    layout: BTreeMap<String, Vec<String>>,
    pub(crate) imports: BTreeMap<(FileId, String), BTreeSet<String>>,
    local_imports: BTreeMap<CanonicalAstId, BTreeSet<String>>,
    pub(crate) namespaces: BTreeSet<String>,
    aliases: BTreeMap<(FileId, String), String>,
}

impl Project {
    fn scan(&mut self, file: FileId, root: &Node) {
        let mut work = vec![(root.clone(), GLOBAL.to_owned())];
        while let Some((n, mut scope)) = work.pop() {
            if let Some(inner) = Language::collect(self, file, &n, &scope) {
                scope = inner;
            }
            match kind(&n) {
                K::Block | K::ExprStmt | K::InitDeclarator | K::ParamList => continue,
                K::RecordDecl => {
                    let Some(record) = ast::RecordDecl::cast(n.clone()) else {
                        continue;
                    };
                    let Some(name) = record.name() else { continue };
                    scope = qualify(&scope, name.text(text));
                    self.bases.entry(scope.clone()).or_default();
                }
                K::FieldDecl | K::VarDecl => {
                    let global = kind(&n) == K::VarDecl;
                    let static_storage = child(&n, K::Type)
                        .is_some_and(|ty| tokens(&ty).iter().any(|s| s == "static"));
                    let owner = if global && static_storage {
                        internal(file, &scope)
                    } else {
                        scope.clone()
                    };
                    for (_, v, ty) in declarators(&n) {
                        let name = spelling(&v);
                        let fields = self.fields.entry(owner.clone()).or_default();
                        if !global && !static_storage && !fields.contains_key(&name) {
                            self.layout
                                .entry(owner.clone())
                                .or_default()
                                .push(name.clone());
                        }
                        fields.insert(
                            name,
                            Field {
                                ty,
                                global: global || static_storage,
                            },
                        );
                    }
                }
                K::TypedefDecl => {
                    if let Some(base) = child(&n, K::Type) {
                        for alias in children(&n)
                            .iter()
                            .filter(|a| kind(a) == K::AliasDeclarator)
                        {
                            let mut inner = alias.clone();
                            while let Some(nested) = child(&inner, K::GroupedAlias)
                                .and_then(|a| child(&a, K::AliasDeclarator))
                            {
                                inner = nested;
                            }
                            if let Some(name) = child(&inner, K::TypedefName) {
                                self.aliases.insert(
                                    (file, spelling(&name)),
                                    declared_type(&base_type(&base), alias),
                                );
                            }
                        }
                    }
                }
                _ => {}
            }
            if matches!(
                kind(&n),
                K::FuncDecl | K::GroupedFunction | K::IndirectFuncDecl
            ) || Language::is_function(&n)
            {
                let sig = function(&n);
                scope = qualify(&scope, &Language::qualifier(&n));
                self.locations
                    .insert((file, n.text_range().start()), scope.clone());
                let member = self.bases.contains_key(&scope);
                let key = (
                    scope.clone(),
                    sig.name.clone(),
                    sig.parameters.iter().map(|p| p.ty.clone()).collect(),
                );
                if sig.is_static && member {
                    self.statics.insert(key.clone());
                }
                if sig.overridable {
                    self.virtuals.insert(key);
                }
                if sig.is_static && !member {
                    scope = internal(file, &scope);
                }
                self.prototypes
                    .entry((scope.clone(), sig.name.clone(), sig.parameters.len()))
                    .or_default()
                    .insert((
                        sig.parameters.into_iter().map(|p| p.ty).collect(),
                        sig.return_type,
                    ));
                self.functions.entry(scope).or_default().insert(sig.name);
                continue;
            }
            work.extend(children(&n).into_iter().rev().map(|c| (c, scope.clone())));
        }
    }

    fn local(&self, file: FileId, scope: &str, name: &str) -> String {
        let local = internal(file, scope);
        if self
            .functions
            .get(&local)
            .is_some_and(|fs| fs.contains(name))
        {
            local
        } else {
            scope.to_owned()
        }
    }

    fn prefixes(&self, caller: CanonicalAstId) -> impl Iterator<Item = &str> {
        std::iter::successors(self.scopes.get(&caller).map(String::as_str), |s| {
            if *s == GLOBAL {
                None
            } else {
                Some(s.rsplit_once("::").map_or(GLOBAL, |p| p.0))
            }
        })
    }

    fn lookup(&self, caller: CanonicalAstId, name: &str) -> String {
        let known = |n: &str| {
            self.bases.contains_key(n)
                || self.namespaces.contains(n)
                || self.functions.contains_key(n)
        };
        if let Some(imports) = self.local_imports.get(&caller) {
            let mut matches = imports
                .iter()
                .map(|ns| qualify(ns, name))
                .filter(|n| known(n));
            if let Some(path) = matches.next()
                && matches.next().is_none()
            {
                return path;
            }
        }
        for prefix in self.prefixes(caller) {
            let path = qualify(prefix, name);
            if known(&path) {
                return path;
            }
            if let Some(imports) = self.imports.get(&(caller.file, prefix.into())) {
                let mut matches = imports
                    .iter()
                    .map(|s| qualify(s, name))
                    .filter(|n| known(n));
                if let Some(path) = matches.next()
                    && matches.next().is_none()
                {
                    return path;
                }
            }
        }
        name.trim_start_matches("::").into()
    }

    fn resolve_type(&self, caller: CanonicalAstId, ty: &str) -> String {
        let mut ty = ty.to_owned();
        let mut seen = BTreeSet::new();
        loop {
            let base = ty.trim_end_matches(['&', '*', '[', ']']);
            let Some(alias) = self.aliases.get(&(caller.file, base.into())) else {
                break;
            };
            if !seen.insert(base.to_owned()) {
                break;
            }
            ty = format!("{alias}{}", &ty[base.len()..]);
        }
        let bare = ty.trim_end_matches(['&', '*', '[', ']']);
        if bare.is_empty() || scalar(bare) {
            return ty;
        }
        self.lookup(caller, bare) + &ty[bare.len()..]
    }

    /// Field types are spelled relative to the declaring class. A caller
    /// in a different namespace can have a different type of the same name.
    fn field_type(&self, owner: &str, name: &str) -> Option<String> {
        let ty = &self.fields.get(owner)?.get(name)?.ty;
        let base = ty.trim_end_matches(['*', '&', '[', ']']);
        let mut scope = owner;
        loop {
            let path = qualify(scope, base);
            if self.bases.contains_key(&path) {
                return Some(path + &ty[base.len()..]);
            }
            let Some((parent, _)) = scope.rsplit_once("::") else {
                break;
            };
            scope = parent;
        }
        Some(ty.clone())
    }

    fn hierarchy(&self, owner: &str) -> Vec<String> {
        let mut seen = BTreeSet::new();
        let mut pending = std::collections::VecDeque::from([owner.to_owned()]);
        let mut result = Vec::new();
        while let Some(ty) = pending.pop_front() {
            if !seen.insert(ty.clone()) {
                continue;
            }
            if let Some(bases) = self.bases.get(&ty) {
                for base in bases {
                    let relative = ty.rsplit_once("::").map(|(ns, _)| qualify(ns, base));
                    pending.push_back(
                        relative
                            .filter(|s| self.bases.contains_key(s))
                            .unwrap_or_else(|| base.clone()),
                    );
                }
            }
            result.push(ty);
        }
        result
    }

    fn describe(&mut self, body: &Body<'_>) -> BodyInfo {
        let decl = body.declaration.syntax();
        let mut sig = function(decl);
        let scope = std::iter::successors(Some(decl.clone()), Node::parent)
            .find_map(|p| self.locations.get(&(body.id.file, p.text_range().start())))
            .cloned()
            .unwrap_or_else(|| GLOBAL.to_owned());
        self.scopes.insert(body.id, scope.clone());
        if Language::CPP {
            let namespaces: BTreeSet<_> = body
                .nodes()
                .filter_map(|(_, n)| Language::local_import(&n))
                .collect();
            if !namespaces.is_empty() {
                self.local_imports.insert(body.id, namespaces);
            }
        }
        let member = self.bases.contains_key(&scope)
            || sig.constructor
            || sig.name.starts_with('~')
            || (Language::CPP && scope != GLOBAL && !self.namespaces.contains(&scope));
        sig.owner = if member {
            scope.clone()
        } else {
            self.local(body.id.file, &scope, &sig.name)
        };
        let key = (
            scope.clone(),
            sig.name.clone(),
            sig.parameters.iter().map(|p| p.ty.clone()).collect(),
        );
        sig.is_static = !member || sig.is_static || self.statics.contains(&key);
        sig.overridable |= self.virtuals.contains(&key);
        if sig.constructor {
            sig.return_type = scope.clone();
            sig.name = scope.clone();
        }
        for ty in self
            .hierarchy(&scope)
            .into_iter()
            .chain([internal(body.id.file, GLOBAL), GLOBAL.into()])
        {
            if let Some(fields) = self.fields.get(&ty) {
                for (name, field) in fields {
                    Arc::make_mut(&mut sig.fields)
                        .entry(name.clone())
                        .or_insert_with(|| field.clone());
                }
            }
        }
        for param in &mut sig.parameters {
            param.ty = self.resolve_type(body.id, &param.ty);
            param.mode = parameter_mode(&param.ty);
        }
        sig.return_type = self.resolve_type(body.id, &sig.return_type);
        let mut context = CfgContext::default();
        for p in &sig.parameters {
            environment(&mut context, body.id.boundary, p.name.clone(), &p.ty);
        }
        if pointer(&sig.return_type) {
            environment(
                &mut context,
                body.id.boundary,
                String::new(),
                &sig.return_type,
            );
        }
        for (site, n) in body.nodes() {
            if kind(&n) == K::VarDecl {
                self.declaration_types(body, &n, &mut context);
            }
            if kind(&n) == K::CallExpr
                && let Some(base) = slot(&n, 0)
                && kind(&base) == K::NameExpr
            {
                let name = spelling(&base);
                if sig.parameters.iter().any(|p| p.name == name) || sig.fields.contains_key(&name) {
                    context.value_calls.insert(site);
                }
            }
            if kind(&n) == K::CallExpr && !context.value_calls.contains(&site) {
                self.call_types(body, &n, &mut context);
            }
        }
        Language::context(body, &sig, &mut context);
        BodyInfo {
            signature: sig,
            context,
        }
    }

    // A block lowered independently of its translation unit must still use
    // the declared order of aggregate members and expand pointer typedefs.
    fn declaration_types(&self, body: &Body<'_>, decl: &Node, ctx: &mut CfgContext) {
        for (item, var, ty) in declarators(decl) {
            let resolved = self.resolve_type(body.id, &ty);
            if resolved != ty
                && let Some(id) = body.ast_ids.local_of(var.green().node)
            {
                environment(ctx, body.id.boundary, format!("#{}", id.0), &resolved);
            }
            if Language::CPP {
                continue;
            }
            let Some(fields) = self.layout.get(&resolved) else {
                continue;
            };
            let Some(init) = child(&item, K::InitList) else {
                continue;
            };
            let mut next = 0;
            for entry in children(&init).iter().filter(|v| kind(v) == K::InitItem) {
                if let Some(key) = child(entry, K::Designator).and_then(|d| token(&d, 1)) {
                    let Some(index) = fields.iter().position(|f| f == &key) else {
                        continue;
                    };
                    next = index;
                }
                if let Some(field) = fields.get(next)
                    && let Some(id) = body.ast_ids.local_of(entry.green().node)
                    && let Some(ty) = self.field_type(&resolved, field)
                {
                    environment(ctx, body.id.boundary, format!("#{}.{field}", id.0), &ty);
                }
                next += 1;
            }
        }
    }

    // Pass declared pointer contexts into the detached lowering. The
    // workspace resolver still selects the actual body using SSA operands.
    fn call_types(&self, body: &Body<'_>, n: &Node, ctx: &mut CfgContext) {
        let (Some(callee), Some(list)) = (slot(n, 0), slot(n, 1)) else {
            return;
        };
        let (owner, name) = if kind(&callee) == K::NameExpr {
            (None, spelling(&callee))
        } else if let Some((base, op, name)) = member(&callee)
            && op == "::"
        {
            (Some(spelling(&base)), name)
        } else {
            return;
        };
        let args = children(&list);
        let lookup = self.owners(body.id, owner.as_deref(), &name, None);
        let mut candidates = lookup
            .owners
            .into_iter()
            .filter_map(|scope| self.prototypes.get(&(scope, name.clone(), args.len())))
            .flatten();
        let Some((parameters, result)) = candidates.next() else {
            return;
        };
        if candidates.next().is_some() {
            return;
        }
        for (site, ty) in args.iter().zip(parameters).chain([(n, result)]) {
            if (pointer(ty) || Language::payload(ty).is_some())
                && let Some(id) = body.ast_ids.local_of(site.green().node)
            {
                environment(ctx, body.id.boundary, format!("#{}", id.0), ty);
            }
        }
    }

    fn visible(&self, file: FileId, owner: &str, name: &str) -> Vec<String> {
        self.hierarchy(owner)
            .into_iter()
            .map(|o| self.local(file, &o, name))
            .filter(|o| self.functions.get(o).is_some_and(|fs| fs.contains(name)))
            .collect()
    }
}

impl SourceIndex for Project {
    fn collect(&mut self, file: FileId, tree: &LigninFileTree) {
        self.scan(file, &Node::new_root(tree.live_root.clone()));
    }
    fn signatures(
        &mut self,
        file: FileId,
        tree: &LigninFileTree,
        _: Option<&BTreeSet<String>>,
    ) -> BTreeMap<BoundaryId, BodyInfo> {
        crate::executable_bodies(file, tree)
            .iter()
            .map(|b| (b.id.boundary, self.describe(b)))
            .collect()
    }
    fn owners(
        &self,
        caller: CanonicalAstId,
        ty: Option<&str>,
        name: &str,
        _: Provider<'_>,
    ) -> MemberLookup {
        if let Some(ty) = ty {
            let owner = self.lookup(caller, object(ty));
            let mut owners = self.visible(caller.file, &owner, name);
            if owners.is_empty() {
                owners.push(owner);
            }
            return MemberLookup {
                owners,
                static_only: false,
            };
        }
        if let Some(imports) = self.local_imports.get(&caller) {
            let owners: Vec<_> = imports
                .iter()
                .flat_map(|ns| self.visible(caller.file, ns, name))
                .collect();
            if !owners.is_empty() {
                return MemberLookup {
                    owners,
                    static_only: true,
                };
            }
        }
        for scope in self.prefixes(caller) {
            let owners = self.visible(caller.file, scope, name);
            if !owners.is_empty() {
                return MemberLookup {
                    owners,
                    static_only: false,
                };
            }
            if let Some(imports) = self.imports.get(&(caller.file, scope.into())) {
                let owners: Vec<_> = imports
                    .iter()
                    .flat_map(|ns| self.visible(caller.file, ns, name))
                    .collect();
                if !owners.is_empty() {
                    return MemberLookup {
                        owners,
                        static_only: true,
                    };
                }
            }
        }
        MemberLookup::default()
    }
    fn static_member(
        &self,
        caller: CanonicalAstId,
        qualifier: &str,
        name: &str,
        _: Provider<'_>,
    ) -> Option<String> {
        let owner = self.lookup(caller, qualifier);
        self.fields.get(&owner)?.get(name)?.global.then_some(owner)
    }
    fn qualified_type(
        &self,
        scope: SignatureScope<'_>,
        ty: &str,
        _: Provider<'_>,
    ) -> Option<String> {
        Some(self.resolve_type(scope.body, ty))
    }
    fn conversion(
        &self,
        caller: SignatureScope<'_>,
        actual: ArgumentType<'_>,
        callee: SignatureScope<'_>,
        formal: &str,
        _: Provider<'_>,
    ) -> Option<ArgumentConversion> {
        use ArgumentConversion::*;
        let ArgumentType::Named(actual) = actual else {
            return (pointer(formal) || Language::payload(formal).is_some()).then_some(Implicit);
        };
        let from = self.resolve_type(caller.body, actual);
        let to = self.resolve_type(callee.body, formal);
        let (from, to) = (from.trim_end_matches('&'), to.trim_end_matches('&'));
        if from == to
            || from
                .strip_suffix("[]")
                .is_some_and(|t| Some(t) == to.strip_suffix('*'))
        {
            return Some(Identity);
        }
        ((scalar(from) && scalar(to))
            || (pointer(from) && pointer(to) && (from == "void*" || to == "void*"))
            || (pointer(from) == pointer(to)
                && self.hierarchy(object(from)).iter().any(|b| b == object(to))))
        .then_some(Implicit)
    }
    fn bind_operation(
        &self,
        caller: CanonicalAstId,
        ssa: &SsaBody,
        node: Id,
        bindings: &mut Bindings,
        _: Provider<'_>,
    ) {
        let Some(&site) = ssa.cfg.node_to_local.get(&node) else {
            return;
        };
        let inst = &ssa.instructions[&node];
        let Some(&v) = inst.inputs.first() else {
            return;
        };
        let ty = ssa.type_name_in(v, bindings).unwrap_or_default();
        let result = match &inst.op {
            Op::FieldAddr(name) if name == "*" => pointee(ty).map(str::to_owned),
            Op::FieldAddr(name) => {
                let owner = self.lookup(caller, object(ty));
                self.hierarchy(&owner)
                    .into_iter()
                    .find_map(|o| self.field_type(&o, name))
            }
            Op::IndexAddr => pointee(ty).map(str::to_owned),
            Op::Load
                if let Some(Definition::Instruction(addr)) = ssa.definitions.get(&v)
                    && matches!(ssa.instructions[addr].op, Op::FieldAddr(_) | Op::IndexAddr) =>
            {
                (!ty.is_empty()).then(|| ty.to_owned())
            }
            Op::Call {
                receiver: true,
                is_delegate: true,
                ..
            } if Language::CPP && !ty.is_empty() => {
                let owner = self.lookup(caller, object(ty));
                if !self.visible(caller.file, &owner, "operator()").is_empty() {
                    bindings.context.operations.member_calls.insert(site);
                }
                None
            }
            Op::Call {
                receiver: true,
                name,
                ..
            } => {
                let owner = self.lookup(caller, object(ty));
                if self
                    .fields
                    .get(&owner)
                    .is_some_and(|m| m.contains_key(name))
                {
                    bindings.context.value_calls.insert(site);
                }
                None
            }
            _ => None,
        };
        if let Some(ty) = result {
            if matches!(inst.op, Op::FieldAddr(_) | Op::IndexAddr)
                && (pointer(&ty) || Language::payload(&ty).is_some())
            {
                bindings.context.operations.elements.insert(
                    site,
                    ElementType {
                        name: ty.clone(),
                        non_null: false,
                    },
                );
            }
            bindings.type_names.insert(site, ty);
        }
    }
}

fn object(ty: &str) -> &str {
    Language::payload(ty)
        .unwrap_or(ty)
        .trim_end_matches(['*', '&'])
}

pub(crate) fn source_index() -> Box<dyn SourceIndex> {
    Box::<Project>::default()
}
pub(crate) fn signatures(
    file: FileId,
    tree: &LigninFileTree,
    symbols: Option<&BTreeSet<String>>,
) -> BTreeMap<BoundaryId, BodyInfo> {
    let mut project = Project::default();
    project.collect(file, tree);
    project.signatures(file, tree, symbols)
}
fn prepare(body: &Body<'_>) -> (Project, BodyInfo) {
    let mut project = Project::default();
    let root = std::iter::successors(Some(body.syntax.clone()), Node::parent)
        .last()
        .unwrap();
    project.scan(body.id.file, &root);
    let info = project.describe(body);
    (project, info)
}
pub(crate) fn standalone(body: &Body<'_>) -> BodyInfo {
    prepare(body).1
}
pub(crate) fn ssa(body: &Body<'_>) -> SsaBody {
    let (project, BodyInfo { signature, context }) = prepare(body);
    let mut bindings = Bindings {
        context,
        ..Default::default()
    };
    let graph = Arc::new(body.cfg_with_context(bindings.context.clone()));
    let initial = SsaBody::build(graph.clone(), signature.clone(), bindings.clone());
    for &site in initial.instructions.keys() {
        project.bind_operation(body.id, &initial, site, &mut bindings, None);
    }
    let graph = if bindings.context != initial.bindings.context {
        Arc::new(body.cfg_with_context(bindings.context.clone()))
    } else {
        graph
    };
    SsaBody::build(graph, signature, bindings)
}
