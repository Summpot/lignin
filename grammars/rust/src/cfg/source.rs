//! Source lookup shared by standalone and workspace SSA construction.
use super::*;
use lignin_sem::{
    BodyInfo,
    cfg::{
        ArgumentConversion, ArgumentType, ElementType, MemberLookup, SignatureScope, SourceIndex,
    },
    flow::ExternalSummaryProvider as Provider,
    ssa::{Definition, Field},
};
use lignin_syntax::LigninFileTree;
use std::sync::Arc;

#[derive(Default)]
struct Module {
    functions: BTreeSet<String>,
    imports: BTreeMap<String, String>,
    stars: BTreeSet<String>,
    external: BTreeSet<String>,
}

#[derive(Default)]
struct Project {
    modules: BTreeMap<String, Module>,
    types: BTreeMap<String, Arc<BTreeMap<String, Field>>>,
    methods: BTreeSet<(String, String)>,
    traits: BTreeMap<String, BTreeSet<String>>,
    scopes: BTreeMap<CanonicalAstId, (String, String)>,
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

pub(crate) fn ssa(body: &RustBody<'_>) -> SsaBody {
    let mut project = Project::default();
    let root = std::iter::successors(Some(body.syntax.clone()), Node::parent)
        .last()
        .unwrap();
    project.scan(&root, &file_root(body.id.file));
    let signature = project.describe(body);
    let mut bindings = Bindings {
        context: context(body),
        ..Default::default()
    };
    let graph = Arc::new(body.build(bindings.context.clone()));
    let initial = SsaBody::build(graph.clone(), signature.clone(), bindings.clone());
    for &site in initial.instructions.keys() {
        project.bind_operation(body.id, &initial, site, &mut bindings, None);
    }
    let graph = if bindings.context.operations.member_calls.is_empty()
        && bindings.context.static_members.is_empty()
    {
        graph
    } else {
        Arc::new(body.build(bindings.context.clone()))
    };
    SsaBody::build(graph, signature, bindings)
}

fn file_root(id: FileId) -> String {
    format!("crate#{}", id.0)
}

fn base(ty: &str) -> &str {
    let ty = ty.trim_start_matches('&').trim_start_matches("mut");
    ty.split('<').next().unwrap_or(ty)
}

fn element(ty: &str) -> Option<&str> {
    let array = ty
        .trim_start_matches('&')
        .strip_prefix('[')?
        .strip_suffix(']')?;
    array.split(';').next().filter(|s| !s.is_empty())
}

fn first_arg(ty: &str) -> Option<&str> {
    let args = ty.split_once('<')?.1.strip_suffix('>')?;
    let mut depth = 0;
    for (i, c) in args.char_indices() {
        match c {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth -= 1,
            ',' if depth == 0 => return Some(&args[..i]),
            _ => {}
        }
    }
    Some(args)
}

fn impl_types(n: &Node) -> (String, Option<String>) {
    let types: Vec<_> = children(n)
        .into_iter()
        .filter(|c| kind(c) == K::Type)
        .map(|t| base(&spelling(&t)).to_owned())
        .collect();
    (
        types.last().cloned().unwrap_or_default(),
        (types.len() == 2).then(|| types[0].clone()),
    )
}

fn params(n: &Node) -> (Vec<Parameter>, bool) {
    let mut receiver = false;
    let mut out = Vec::new();
    let Some(list) = child(n, K::ParamList).or_else(|| child(n, K::ClosureParams)) else {
        return (out, false);
    };
    for param in children(&list) {
        let Some(p) = (if kind(&param) == K::Param {
            slot(&param, 1)
        } else {
            Some(param)
        }) else {
            continue;
        };
        let name = match kind(&p) {
            K::ReceiverParam => Some("self".into()),
            K::NamedParam => token(&p, 1),
            K::ClosureParam | K::PatternParam => children(&p)
                .into_iter()
                .find(|c| matches!(kind(c), K::PatternTerm | K::Pattern))
                .map(|p| spelling(&p).trim_start_matches("mut").to_owned()),
            _ => None,
        };
        if name.as_deref() == Some("self") {
            receiver = true;
            continue;
        }
        let ty = child(&p, K::Type).map(|t| spelling(&t)).unwrap_or_default();
        out.push(Parameter {
            name: name.unwrap_or_default(),
            ty,
            ..Default::default()
        });
    }
    (out, receiver)
}

impl Project {
    fn scan(&mut self, root: &Node, module: &str) {
        let mut scope = Module::default();
        for item in children(root) {
            let item = if kind(&item) == K::VisibleItem {
                let Some(i) = slot(&item, 1) else { continue };
                i
            } else {
                item
            };
            match kind(&item) {
                K::FunctionItem => scope.functions.extend(token(&item, 7)),
                K::ModuleItem if let Some(name) = token(&item, 1) => {
                    if let Some(block) = child(&item, K::Block) {
                        self.scan(&block, &format!("{module}::{name}"))
                    } else {
                        scope.external.insert(name);
                    }
                }
                K::UseItem if let Some(tree) = slot(&item, 1) => {
                    let tokens = tokens(&tree);
                    if let Some(import) = crate::semantic::use_import(
                        &tokens.iter().map(String::as_str).collect::<Vec<_>>(),
                    ) {
                        for (name, alias) in import.names {
                            scope
                                .imports
                                .insert(alias, format!("{}::{name}", import.module));
                        }
                        if import.star {
                            scope.stars.insert(import.module);
                        }
                    }
                }
                K::StructItem | K::EnumItem | K::TraitItem | K::TypeItem | K::ImplItem => {
                    let (name, trait_name) = match kind(&item) {
                        K::ImplItem => impl_types(&item),
                        K::TraitItem => (token(&item, 2).unwrap_or_default(), None),
                        _ => (token(&item, 1).unwrap_or_default(), None),
                    };
                    let owner = format!("{module}::{name}");
                    if let Some(tr) = trait_name {
                        self.traits
                            .entry(owner.clone())
                            .or_default()
                            .insert(format!("{module}::{tr}"));
                    }
                    let fields = self.types.entry(owner.clone()).or_default();
                    for list in children(&item) {
                        match kind(&list) {
                            K::NamedFields | K::TupleFields => {
                                for (i, f) in children(&list).iter().enumerate() {
                                    let name = token(f, 2).unwrap_or_else(|| i.to_string());
                                    let ty =
                                        child(f, K::Type).map(|t| spelling(&t)).unwrap_or_default();
                                    Arc::make_mut(fields).insert(name, Field { ty, global: false });
                                }
                            }
                            K::Variant => {
                                if let Some(name) = token(&list, 1) {
                                    self.methods.insert((owner.clone(), name));
                                }
                            }
                            K::Block => {
                                for m in children(&list) {
                                    let m = if kind(&m) == K::VisibleItem {
                                        slot(&m, 1)
                                    } else {
                                        Some(m)
                                    };
                                    if let Some(m) = m
                                        && kind(&m) == K::FunctionItem
                                        && let Some(name) = token(&m, 7)
                                    {
                                        self.methods.insert((owner.clone(), name));
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        self.modules.insert(module.into(), scope);
    }

    fn describe(&mut self, body: &RustBody<'_>) -> FunctionSignature {
        let decl = body.declaration.syntax();
        let mut module = file_root(body.id.file);
        let mut owner = None;
        let mut ancestors = std::iter::successors(decl.parent(), Node::parent).collect::<Vec<_>>();
        ancestors.reverse();
        for p in ancestors {
            match kind(&p) {
                K::ModuleItem => {
                    module.push_str(&format!("::{}", token(&p, 1).unwrap_or_default()))
                }
                K::ImplItem => owner = Some(impl_types(&p).0),
                K::TraitItem => owner = token(&p, 2),
                K::FunctionItem if kind(decl) == K::FunctionItem => owner = None,
                _ => {}
            }
        }
        let owner = owner.map_or_else(|| module.clone(), |ty| format!("{module}::{ty}"));
        let (parameters, receiver) = params(decl);
        let mut return_type = child(decl, K::Type)
            .map(|t| spelling(&t))
            .unwrap_or_default();
        if return_type == "Self" {
            return_type.clone_from(&owner)
        }
        self.scopes.insert(body.id, (module, owner.clone()));
        FunctionSignature {
            name: if body.parent.is_none() {
                token(decl, 7).unwrap_or_default()
            } else {
                String::new()
            },
            fields: self.types.get(&owner).cloned().unwrap_or_default(),
            owner,
            parameters,
            return_type,
            is_static: !receiver,
            ..Default::default()
        }
    }

    // SourceIndex has no VFS paths. Keep each file in its own namespace.
    // For an out-of-line mod, pass every matching file to overload resolution
    // so ambiguous declarations cannot silently win by collection order.
    fn modules_for(&self, module: &str, path: &str) -> Vec<String> {
        let mut start = module;
        let mut parts = path.trim_start_matches("::").split("::").peekable();
        while let Some(&part) = parts.peek() {
            match part {
                "crate" => start = module.split("::").next().unwrap_or(module),
                "super" => start = start.rsplit_once("::").map_or(start, |(p, _)| p),
                "self" | "" => {}
                _ => break,
            }
            parts.next();
        }
        let mut result = vec![start.to_owned()];
        for part in parts {
            let mut next = Vec::new();
            for parent in result {
                let nested = format!("{parent}::{part}");
                if self.modules.contains_key(&nested) {
                    next.push(nested)
                } else if self
                    .modules
                    .get(&parent)
                    .is_some_and(|m| m.external.contains(part))
                {
                    next.extend(
                        self.modules
                            .keys()
                            .filter(|m| !m.contains("::") && **m != parent)
                            .cloned(),
                    );
                }
            }
            result = next;
        }
        result
    }

    fn resolve_type(&self, id: CanonicalAstId, ty: &str) -> Option<String> {
        let (module, owner) = self.scopes.get(&id)?;
        self.type_in(module, owner, ty)
    }

    fn type_in(&self, module: &str, owner: &str, ty: &str) -> Option<String> {
        let ty = base(ty);
        if ty == "Self" {
            return Some(owner.to_owned());
        }
        if self.types.contains_key(ty) {
            return Some(ty.into());
        }
        let scope = self.modules.get(module)?;
        let path = scope.imports.get(ty).map_or(ty, String::as_str);
        let (prefix, name) = path.rsplit_once("::").unwrap_or(("", path));
        let mut modules = self.modules_for(module, prefix);
        if prefix.is_empty() && !self.types.contains_key(&format!("{module}::{name}")) {
            for star in &scope.stars {
                modules.extend(self.modules_for(module, star))
            }
        }
        let mut matches = modules
            .iter()
            .map(|m| format!("{m}::{name}"))
            .filter(|t| self.types.contains_key(t));
        let first = matches.next()?;
        matches.next().is_none().then_some(first)
    }

    // Keep the payload in its declaring scope even if the caller imports
    // just the factory and never names the type returned by unwrap or '?'.
    fn qualify(&self, module: &str, owner: &str, ty: &str) -> String {
        let name = self.type_in(module, owner, ty);
        if let Some(arg) = first_arg(ty)
            && let Some((head, args)) = ty.split_once('<')
        {
            let payload = self.qualify(module, owner, arg);
            return format!(
                "{}<{payload}{}",
                name.as_deref().unwrap_or(head),
                &args[arg.len()..]
            );
        }
        name.unwrap_or_else(|| ty.to_owned())
    }
}

impl SourceIndex for Project {
    fn collect(&mut self, file: FileId, tree: &LigninFileTree) {
        self.scan(&Node::new_root(tree.live_root.clone()), &file_root(file));
    }

    fn signatures(
        &mut self,
        file: FileId,
        tree: &LigninFileTree,
        _: Option<&BTreeSet<String>>,
    ) -> BTreeMap<BoundaryId, BodyInfo> {
        crate::executable_bodies(file, tree)
            .iter()
            .map(|b| {
                (
                    b.id.boundary,
                    BodyInfo {
                        signature: self.describe(b),
                        context: context(b),
                    },
                )
            })
            .collect()
    }

    fn bind_operation(
        &self,
        caller: CanonicalAstId,
        ssa: &SsaBody,
        node: Id,
        bindings: &mut Bindings,
        _: Option<&dyn Provider>,
    ) {
        let Some(&site) = ssa.cfg.node_to_local.get(&node) else {
            return;
        };
        let inst = &ssa.instructions[&node];
        let input = |i: usize| ssa.type_name_in(inst.inputs[i], bindings);
        let ty = match &inst.op {
            Op::Const(Constant::Null) | Op::Tuple(_)
                if matches!(inst.ty.as_deref(), Some("Option" | "Result")) =>
            {
                bindings
                    .context
                    .operations
                    .optional_constructions
                    .insert(site);
                None
            }
            Op::FieldAddr(name) => {
                // The synthetic $ prefix distinguishes protocol operations from
                // ordinary Rust fields with names such as 'unwrap'.
                if let Some(method) = name.strip_prefix('$')
                    && let Some(owner) = input(0).and_then(|ty| self.resolve_type(caller, ty))
                    && self.methods.contains(&(owner, method.into()))
                {
                    bindings.context.operations.member_calls.insert(site);
                    return;
                }
                let receiver = match name.as_str() {
                    "$is_some" | "$is_none" | "$is_ok" | "$is_err" => ValueReceiver::Presence,
                    "$unwrap" | "$expect" | "$?" => ValueReceiver::Unwrap,
                    _ => ValueReceiver::Direct,
                };
                bindings
                    .context
                    .operations
                    .value_receivers
                    .insert(site, receiver);
                None
            }
            Op::Call {
                receiver: false,
                name,
                ..
            } => {
                // Resolve an imported alias to the qualified static item
                // before the workspace binds calls on its second pass.
                if let Some((module, _)) = self.scopes.get(&caller)
                    && let Some(import) = self.modules.get(module).and_then(|m| m.imports.get(name))
                    && let Some((_, original)) = import.rsplit_once("::")
                    && original != name
                    && !ssa.cfg.local_calls.contains_key(&node)
                {
                    bindings.context.static_members.insert(site, import.clone());
                }
                None
            }
            Op::Call { receiver: true, .. } | Op::IterationStart { .. } => {
                bindings
                    .context
                    .operations
                    .value_receivers
                    .insert(site, ValueReceiver::Direct);
                None
            }
            Op::Load
                if let Some(Definition::Instruction(addr)) =
                    ssa.definitions.get(&inst.inputs[0]) =>
            {
                let address = &ssa.instructions[addr];
                let Op::FieldAddr(name) = &address.op else {
                    return;
                };
                let Some(t) = ssa.type_name_in(address.inputs[0], bindings) else {
                    return;
                };
                if matches!(name.as_str(), "$unwrap" | "$expect" | "$?") {
                    first_arg(t).map(str::to_owned)
                } else {
                    self.resolve_type(caller, t).and_then(|owner| {
                        let field = self.types.get(&owner)?.get(name)?;
                        let (module, _) = owner.rsplit_once("::")?;
                        Some(self.qualify(module, &owner, &field.ty))
                    })
                }
            }
            Op::TupleElement(name) if name == "0" && !bindings.type_names.contains_key(&site) => {
                input(0).and_then(first_arg).map(str::to_owned)
            }
            Op::IndexAddr | Op::IterationValue => {
                let collection = if inst.op == Op::IterationValue
                    && let Some(Definition::Instruction(start)) =
                        ssa.definitions.get(&inst.inputs[0])
                {
                    ssa.type_name_in(ssa.instructions[start].inputs[0], bindings)
                } else {
                    input(0)
                };
                if let Some(ty) = collection.and_then(|t| element(t).or_else(|| first_arg(t))) {
                    let element = ElementType {
                        name: ty.into(),
                        non_null: !matches!(base(ty), "Option" | "Result"),
                    };
                    bindings.context.operations.elements.insert(site, element);
                }
                None
            }
            Op::Alloc { ty, .. } => self.resolve_type(caller, ty),
            _ => None,
        };
        if let Some(ty) = ty {
            bindings.type_names.entry(site).or_insert(ty);
        }
    }

    fn owners(
        &self,
        caller: CanonicalAstId,
        ty: Option<&str>,
        name: &str,
        _: Option<&dyn Provider>,
    ) -> MemberLookup {
        let Some((module, _)) = self.scopes.get(&caller) else {
            return MemberLookup::default();
        };
        if let Some(ty) = ty
            && let Some(owner) = self.resolve_type(caller, ty)
        {
            let owners = if self.methods.contains(&(owner.clone(), name.into())) {
                vec![owner]
            } else {
                self.traits
                    .get(&owner)
                    .into_iter()
                    .flatten()
                    .cloned()
                    .collect()
            };
            return MemberLookup {
                owners,
                static_only: false,
            };
        }
        let Some(scope) = self.modules.get(module) else {
            return MemberLookup::default();
        };
        let mut owners = if let Some(path) = ty {
            self.modules_for(module, path)
        } else if let Some((path, _)) = scope.imports.get(name).and_then(|s| s.rsplit_once("::")) {
            self.modules_for(module, path)
        } else if scope.functions.contains(name) {
            vec![module.clone()]
        } else {
            scope
                .stars
                .iter()
                .flat_map(|p| self.modules_for(module, p))
                .collect()
        };
        owners.retain(|m| {
            self.modules
                .get(m)
                .is_some_and(|s| s.functions.contains(name))
        });
        MemberLookup {
            owners,
            static_only: true,
        }
    }

    fn static_member(
        &self,
        caller: CanonicalAstId,
        qualifier: &str,
        name: &str,
        p: Option<&dyn Provider>,
    ) -> Option<String> {
        let lookup = self.owners(caller, Some(qualifier), name, p);
        match lookup.owners.as_slice() {
            [one] => Some(one.clone()),
            _ => None,
        }
    }

    fn qualified_type(
        &self,
        scope: SignatureScope<'_>,
        ty: &str,
        _: Option<&dyn Provider>,
    ) -> Option<String> {
        let (module, owner) = self.scopes.get(&scope.body)?;
        Some(self.qualify(module, owner, ty))
    }

    fn conversion(
        &self,
        caller: SignatureScope<'_>,
        actual: ArgumentType<'_>,
        callee: SignatureScope<'_>,
        formal: &str,
        p: Option<&dyn Provider>,
    ) -> Option<ArgumentConversion> {
        let ArgumentType::Named(actual) = actual else {
            return matches!(base(formal), "Option" | "Result")
                .then_some(ArgumentConversion::Implicit);
        };
        let a = self.qualified_type(caller, actual, p)?;
        let b = self.qualified_type(callee, formal, p)?;
        if a == b {
            Some(ArgumentConversion::Identity)
        } else if base(&a) == base(&b)
            || formal.starts_with("impl")
            || formal.len() == 1 && formal.starts_with(char::is_uppercase)
        {
            Some(ArgumentConversion::Implicit)
        } else {
            None
        }
    }
}
