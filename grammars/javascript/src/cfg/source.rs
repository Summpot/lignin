//! Source binding for a pinned, single-language workspace snapshot.
mod modules;
use super::*;
use lignin_sem::{
    BodyInfo,
    cfg::{
        ArgumentConversion, ArgumentType, ElementType, MemberLookup, SignatureScope, SourceIndex,
    },
    flow::ExternalSummaryProvider,
    ssa::{Bindings, Definition, Field, FunctionSignature, Parameter, Slot, SsaBody},
};
use lignin_syntax::LigninFileTree;
use modules::Module;

type Provider<'a> = Option<&'a dyn ExternalSummaryProvider>;

#[derive(Default)]
struct Class {
    base: Option<String>,
    fields: BTreeMap<String, Field>,
    methods: BTreeSet<String>,
    mutable: BTreeSet<String>,
}

#[derive(Default)]
struct Project {
    files: BTreeMap<FileId, Module>,
    classes: BTreeMap<String, (FileId, Class)>,
    types: BTreeMap<(CanonicalAstId, LocalNodeIndex), ElementType>,
    aliases: BTreeMap<(CanonicalAstId, LocalNodeIndex), String>,
    objects: BTreeMap<(CanonicalAstId, String), String>,
}

fn module(file: FileId) -> String {
    format!("<module:{}>", file.0)
}
pub(super) fn object_type(id: LocalNodeIndex) -> String {
    format!("<object:{}>", id.0)
}

fn bare(ty: &str) -> &str {
    let ty = ty
        .split('|')
        .find(|t| !matches!(*t, "null" | "undefined" | "void"))
        .unwrap_or(ty);
    if ty.starts_with('<') {
        return ty;
    }
    ty.split('<').next().unwrap_or(ty)
}

fn element(ty: String) -> ElementType {
    let non_null = !ty.is_empty()
        && !ty
            .split('|')
            .any(|t| matches!(t, "undefined" | "null" | "void" | "any" | "unknown"));
    ElementType { name: ty, non_null }
}

fn declaration_name(n: &Node) -> String {
    let name = match kind(n) {
        K::FuncDecl | K::FunctionExpr => token(n, 3),
        K::ClassDecl => ast::ClassDecl::cast(n.clone())
            .and_then(|d| d.name().ok())
            .map(|t| t.text(text).to_string()),
        K::ClassExpr => ast::ClassExpr::cast(n.clone())
            .and_then(|d| d.name())
            .map(|t| t.text(text).to_string()),
        _ => None,
    };
    name.unwrap_or_else(|| "default".into())
}

fn constructed(n: &Node) -> Option<String> {
    if kind(n) != K::NewExpr {
        return None;
    }
    let rhs = first(n)?;
    let target = if kind(&rhs) == K::CallExpr {
        first(&rhs)?
    } else {
        rhs
    };
    let mut base = target.clone();
    while kind(&base) == K::MemberExpr {
        base = first(&base)?;
    }
    (kind(&base) == K::NameExpr).then(|| spelling(&target))
}

fn inferred(n: &Node) -> String {
    match kind(n) {
        K::NewExpr => constructed(n).unwrap_or_default(),
        K::LiteralExpr => match expr::constant(&spelling(n)) {
            Constant::Null => "null",
            Constant::Bool(_) => "boolean",
            Constant::Text(_) => "string",
            _ => "number",
        }
        .into(),
        K::ObjectExpr => "object".into(),
        K::ArrayExpr => "Array".into(),
        K::NameExpr if spelling(n) == "undefined" => "undefined".into(),
        _ => String::new(),
    }
}

fn class(n: &Node) -> Class {
    let mut class = Class {
        base: children(n)
            .iter()
            .find(|c| ast::Expr::can_cast(kind(c)))
            .map(spelling),
        ..Default::default()
    };
    if let Some(body) = child(n, K::ClassBody) {
        // A mutable initializer is not a permanent guarantee. Keep its type
        // for lookup, but let the memory version determine its nullness.
        let mut todo = children(&body);
        while let Some(node) = todo.pop() {
            if matches!(kind(&node), K::ClassExpr | K::ClassDecl) {
                continue;
            }
            if kind(&node) == K::AssignmentExpr
                && let Some(lhs) = first(&node)
                && kind(&lhs) == K::MemberExpr
                && let Some(tail) = slot(&lhs, 1)
            {
                class
                    .mutable
                    .insert(spelling(&tail).trim_start_matches('.').into());
            }
            todo.extend(children(&node));
        }
        for member in children(&body)
            .iter()
            .filter_map(|m| child(m, K::ClassMember))
        {
            let name = property(&member);
            if child(&member, K::ParamList).is_some() {
                class.methods.insert(method_name(&member));
            } else {
                let mut ty = annotation(&member);
                if ty.is_empty()
                    && let Some(v) = child(&member, K::FieldInitializer).as_ref().and_then(first)
                {
                    ty = inferred(&v);
                }
                class.fields.insert(
                    name,
                    Field {
                        ty,
                        global: modifier(&member, "static"),
                    },
                );
            }
        }
    }
    class
}

fn method_name(n: &Node) -> String {
    let name = property(n);
    if modifier(n, "get") {
        format!("get {name}")
    } else if modifier(n, "set") {
        format!("set {name}")
    } else {
        name
    }
}

fn parameter(n: &Node, i: usize) -> Parameter {
    let (name, ty, value) = match kind(n) {
        K::Param => (
            child(n, K::ParamName).as_ref().map(spelling),
            annotation(n),
            binding_value(n),
        ),
        K::AsyncParam => (token(n, 1), String::new(), None),
        K::AssignmentExpr => (slot(n, 0).as_ref().map(spelling), String::new(), slot(n, 2)),
        K::NameExpr => (Some(spelling(n)), String::new(), None),
        _ => (None, String::new(), None),
    };
    // Omitted ECMAScript arguments are undefined, including unannotated ones.
    let default = value
        .as_ref()
        .map(|x| expr::constant(&spelling(x)))
        .unwrap_or(Constant::Null);
    Parameter {
        name: name.unwrap_or_else(|| format!("<pattern:{i}>")),
        ty,
        default: Some(default),
        ..Default::default()
    }
}

fn parameters(n: &Node) -> Vec<Parameter> {
    let list = child(n, K::ParamList).unwrap_or_else(|| n.clone());
    let nodes = match kind(&list) {
        K::ParamList | K::ArrowParameters => children(&list),
        K::NameExpr | K::AsyncParam => vec![list],
        _ => vec![],
    };
    nodes
        .iter()
        .enumerate()
        .map(|(i, p)| parameter(p, i))
        .filter(|p| p.name != "this")
        .collect()
}

fn lexical_name(decl: &Node) -> Option<String> {
    for p in std::iter::successors(decl.parent(), Node::parent) {
        match kind(&p) {
            K::Unknown | K::ExprList | K::ExprStmt | K::ParenExpr => continue,
            K::Binding | K::ConstBinding => return bound_name(&p),
            K::ExportDecl if has_token(&p, "default") => return Some(declaration_name(decl)),
            _ => break,
        }
    }
    None
}

fn describe(b: &Body<'_>) -> FunctionSignature {
    let decl = b.declaration.syntax();
    let mut sig = FunctionSignature {
        owner: module(b.id.file),
        is_static: true,
        ..Default::default()
    };
    if matches!(b.declaration, Declaration::Module(_)) {
        sig.name = "<module>".into();
        return sig;
    }
    let head = if kind(decl) == K::ArrowExpr {
        first(decl)
    } else {
        None
    };
    let params = head.as_ref().unwrap_or(decl);
    sig.parameters = parameters(params);
    sig.return_type = annotation(params);
    if sig.return_type.is_empty() {
        // JS factories can provide the receiver of the next call without
        // a type annotation. Never choose between conflicting return types.
        let mut returned = b
            .nodes()
            .filter(|(_, n)| kind(n) == K::ReturnStmt)
            .map(|(_, n)| {
                let list = first(&n)?;
                let value = children(&list).pop()?;
                constructed(&value)
            });
        if kind(&b.syntax) != K::Block {
            sig.return_type = constructed(&b.syntax).unwrap_or_default();
        } else if let Some(Some(ty)) = returned.next()
            && returned.all(|r| r.as_ref() == Some(&ty))
        {
            sig.return_type = ty;
        }
    }
    let nested = b.parent.is_some_and(|p| p.boundary != BoundaryId::ROOT);
    match &b.declaration {
        Declaration::Function(_) => sig.name = declaration_name(decl),
        Declaration::Arrow(_) | Declaration::FunctionExpression(_) => {
            sig.name = lexical_name(decl).unwrap_or_default();
        }
        Declaration::ObjectMethod(_) => {
            sig.name = method_name(decl);
            sig.is_static = false;
        }
        _ => {
            let owner = std::iter::successors(decl.parent(), Node::parent)
                .find(|n| matches!(kind(n), K::ClassDecl | K::ClassExpr));
            if let Some(owner) = owner {
                let class = declaration_name(&owner);
                sig.owner.push('.');
                sig.owner.push_str(&class);
                sig.is_static = modifier(decl, "static");
                sig.constructor = matches!(b.declaration, Declaration::Constructor(_));
                sig.name = match &b.declaration {
                    Declaration::Constructor(_) => class,
                    Declaration::StaticBlock(_) => "<static>".into(),
                    Declaration::FieldInitializer(_) => format!("<init:{}>", property(decl)),
                    _ => method_name(decl),
                };
            }
            return sig;
        }
    }
    if nested {
        sig.owner.push_str(&format!(".<local:{}>", b.id.boundary.0));
    }
    sig
}

impl Project {
    fn populate(&mut self, bodies: &mut [Body<'_>]) {
        let mut objects = BTreeMap::new();
        for b in bodies.iter() {
            for (id, n) in b.nodes().filter(|(_, n)| kind(n) == K::ObjectExpr) {
                let ty = object_type(id);
                let owner = format!("{}.<body:{}>.{ty}", module(b.id.file), b.id.boundary.0);
                self.objects.insert((b.id, ty), owner.clone());
                if b.id.boundary == BoundaryId::ROOT
                    && let Some(key) = lexical_name(&n)
                {
                    self.files
                        .get_mut(&b.id.file)
                        .unwrap()
                        .objects
                        .insert(key, owner.clone());
                }
                let mut class = Class::default();
                for m in children(&n)
                    .iter()
                    .filter(|m| kind(m) == K::Property && child(m, K::MemberBody).is_some())
                {
                    class.methods.insert(method_name(m));
                }
                self.classes.insert(owner.clone(), (b.id.file, class));
                objects.insert(n.text_range().start(), owner);
            }
        }
        for b in bodies.iter_mut() {
            let mut sig = describe(b);
            if matches!(b.declaration, Declaration::ObjectMethod(_))
                && let Some(obj) = enclosing(b.declaration.syntax(), K::ObjectExpr)
                && let Some(owner) = objects.get(&obj.text_range().start())
            {
                sig.owner = owner.clone();
            }
            if let Some((_, class)) = self.classes.get(&sig.owner) {
                sig.fields = class.fields.clone().into();
            }
            b.info.signature = sig;
        }
        capture::attach(bodies);
        for b in bodies {
            let mut types = BTreeMap::new();
            let mut aliases = BTreeMap::new();
            let sig = &b.info.signature;
            let mutated: BTreeSet<_> = b
                .nodes()
                .filter(|(_, n)| kind(n) == K::AssignmentExpr)
                .filter_map(|(_, n)| first(&n))
                .map(|n| spelling(&n))
                .collect();
            for (id, n) in b.nodes() {
                match kind(&n) {
                    K::Expr if matches!(token(&n, 0).as_deref(), Some("super" | "this")) => {
                        if let Some((file, class)) = self.classes.get(&sig.owner) {
                            let owner = if spelling(&n) == "super" {
                                class
                                    .base
                                    .as_deref()
                                    .and_then(|base| self.class_name(*file, base))
                            } else {
                                Some(sig.owner.clone())
                            };
                            if let Some(owner) = owner {
                                if sig.is_static {
                                    aliases.insert(id, owner);
                                } else {
                                    types.insert(id, element(owner));
                                }
                            }
                        }
                    }
                    K::NameExpr => {
                        let key = spelling(&n);
                        if let Some(p) = sig.parameters.iter().find(|p| p.name == key)
                            && (!p.ty.is_empty() || key == "undefined")
                            && !mutated.contains(&key)
                        {
                            types.insert(id, element(p.ty.clone()));
                        }
                    }
                    K::MemberExpr if let [base, tail] = children(&n).as_slice() => {
                        let name = spelling(tail).trim_start_matches('.').to_owned();
                        let owner = if kind(base) == K::Expr && spelling(base) == "this" {
                            Some(sig.owner.clone())
                        } else if kind(base) == K::NameExpr {
                            self.class_name(b.id.file, &spelling(base))
                        } else {
                            None
                        };
                        if let Some(owner) = owner.and_then(|o| self.declaring(o, &name))
                            && let Some((_, class)) = self.classes.get(&owner)
                            && let Some(field) = class.fields.get(&name)
                            && !class.mutable.contains(&name)
                            && !field.ty.is_empty()
                            && !mutated.contains(&spelling(&n))
                        {
                            types.insert(id, element(field.ty.clone()));
                        }
                    }
                    K::CallExpr
                        if !b.info.context.value_calls.contains(&id)
                            && let Some(callee) = first(&n) =>
                    {
                        let (qualifier, key) = match kind(&callee) {
                            K::NameExpr => (None, spelling(&callee)),
                            K::MemberExpr
                                if let [base, tail] = children(&callee).as_slice()
                                    && kind(base) == K::NameExpr =>
                            {
                                (
                                    Some(spelling(base)),
                                    spelling(tail).trim_start_matches('.').into(),
                                )
                            }
                            _ => continue,
                        };
                        if let Some((file, name)) =
                            self.imported(b.id.file, qualifier.as_deref(), &key)
                            && name != key
                        {
                            aliases.insert(id, format!("{}.{name}", module(file)));
                        }
                    }
                    _ => {}
                }
            }
            for (&site, ty) in &types {
                self.types.insert((b.id, site), ty.clone());
            }
            for (&site, name) in &aliases {
                self.aliases.insert((b.id, site), name.clone());
            }
            b.info.context.operations.elements = types;
            b.info.context.static_members = aliases;
        }
    }
}

impl SourceIndex for Project {
    fn collect(&mut self, file: FileId, tree: &LigninFileTree) {
        self.collect_module(file, tree);
    }
    fn signatures(
        &mut self,
        file: FileId,
        tree: &LigninFileTree,
        _: Option<&BTreeSet<String>>,
    ) -> BTreeMap<BoundaryId, BodyInfo> {
        let mut bodies = crate::bodies::raw(file, tree);
        self.populate(&mut bodies);
        bodies
            .into_iter()
            .map(|b| (b.id.boundary, b.info))
            .collect()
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
        if let Some(ty) = self.types.get(&(caller, site)) {
            bindings
                .context
                .operations
                .elements
                .insert(site, ty.clone());
        }
        let inst = &ssa.instructions[&node];
        if let Some(alias) = self.aliases.get(&(caller, site))
            && !ssa.cfg.local_calls.contains_key(&node)
        {
            bindings.context.static_members.insert(site, alias.clone());
        }
        match &inst.op {
            Op::Copy
                if inst.target.is_none()
                    && let Definition::Entry(Slot::Local(p)) =
                        &ssa.definitions[&inst.inputs[0]]
                    && p.declaration.is_none()
                    && !ssa.parameters.contains(&inst.inputs[0])
                    && let Some(owner) = self.class_name(caller.file, &p.name)
                    && owner.contains(".<object:") =>
            {
                bindings
                    .context
                    .operations
                    .elements
                    .insert(site, element(owner));
            }
            Op::Load | Op::Store
                if let Definition::Instruction(address) = ssa.definitions[&inst.inputs[0]]
                    && let addr = &ssa.instructions[&address]
                    && let Op::FieldAddr(name) = &addr.op
                    && let Some(ty) = ssa.type_name_in(addr.inputs[0], bindings)
                    && let Some(owner) = self.class_name(caller.file, ty) =>
            {
                let action = if inst.op == Op::Load { "get" } else { "set" };
                if self.declaring(owner, &format!("{action} {name}")).is_some()
                    && let Some(&origin) = ssa.cfg.node_to_local.get(&address)
                {
                    bindings.context.operations.member_calls.insert(origin);
                }
            }
            Op::Alloc { ty, .. } => {
                if let Some(owner) = self
                    .objects
                    .get(&(caller, ty.clone()))
                    .cloned()
                    .or_else(|| self.class_name(caller.file, ty))
                {
                    bindings.type_names.insert(site, owner);
                }
            }
            Op::FieldAddr(name) => {
                if let Some(ty) = ssa.type_name_in(inst.inputs[0], bindings)
                    && let Some(owner) = self
                        .class_name(caller.file, ty)
                        .and_then(|o| self.declaring(o, name))
                    && let Some((file, class)) = self.classes.get(&owner)
                    && let Some(field) = class.fields.get(name).filter(|f| !f.ty.is_empty())
                {
                    let ty = self
                        .class_name(*file, &field.ty)
                        .unwrap_or_else(|| field.ty.clone());
                    bindings.type_names.insert(site, ty);
                }
            }
            Op::Await => {
                if let Some(ty) = ssa.type_name_in(inst.inputs[0], bindings) {
                    let ty = ty
                        .strip_prefix("Promise<")
                        .and_then(|t| t.strip_suffix('>'))
                        .unwrap_or(ty);
                    bindings.type_names.insert(site, ty.into());
                }
            }
            _ => {}
        }
    }

    fn owners(
        &self,
        caller: CanonicalAstId,
        ty: Option<&str>,
        name: &str,
        _: Provider<'_>,
    ) -> MemberLookup {
        if let Some(t) = ty {
            if let Some(owner) = self
                .objects
                .get(&(caller, t.into()))
                .cloned()
                .or_else(|| self.class_name(caller.file, t))
            {
                let owner = if t.rsplit('.').next() == Some(name) {
                    Some(owner)
                } else {
                    self.declaring(owner, name)
                };
                return MemberLookup {
                    owners: owner.into_iter().collect(),
                    static_only: false,
                };
            }
            if t.starts_with("<module:") {
                return MemberLookup {
                    owners: vec![t.into()],
                    static_only: true,
                };
            }
        }
        let owner = if ty.is_none()
            && self
                .files
                .get(&caller.file)
                .is_some_and(|m| m.locals.contains(name))
        {
            Some(caller.file)
        } else {
            self.imported(caller.file, ty, name).map(|(id, _)| id)
        };
        MemberLookup {
            owners: owner.map(module).into_iter().collect(),
            static_only: true,
        }
    }

    fn static_member(
        &self,
        caller: CanonicalAstId,
        q: &str,
        name: &str,
        _: Provider<'_>,
    ) -> Option<String> {
        let owner = self
            .class_name(caller.file, q)
            .and_then(|o| self.declaring(o, name))?;
        self.classes[&owner]
            .1
            .fields
            .get(name)?
            .global
            .then_some(owner)
    }
    fn qualified_type(
        &self,
        scope: SignatureScope<'_>,
        ty: &str,
        _: Provider<'_>,
    ) -> Option<String> {
        (!ty.is_empty()).then(|| {
            self.class_name(scope.body.file, ty)
                .unwrap_or_else(|| ty.into())
        })
    }
    fn conversion(
        &self,
        caller: SignatureScope<'_>,
        actual: ArgumentType<'_>,
        callee: SignatureScope<'_>,
        formal: &str,
        provider: Provider<'_>,
    ) -> Option<ArgumentConversion> {
        // Type annotations guide dispatch but never reject a runtime JS call.
        if let ArgumentType::Named(ty) = actual
            && self.qualified_type(caller, ty, provider)
                == self.qualified_type(callee, formal, provider)
        {
            Some(ArgumentConversion::Identity)
        } else {
            Some(ArgumentConversion::Implicit)
        }
    }
}

pub(crate) fn prepare(file: FileId, tree: &LigninFileTree, bodies: &mut [Body<'_>]) {
    let mut project = Project::default();
    project.collect(file, tree);
    project.populate(bodies);
}
pub(crate) fn source_index() -> Box<dyn SourceIndex> {
    Box::<Project>::default()
}
pub(crate) fn signatures(
    file: FileId,
    tree: &LigninFileTree,
    symbols: Option<&BTreeSet<String>>,
) -> BTreeMap<BoundaryId, BodyInfo> {
    let mut p = Project::default();
    p.collect(file, tree);
    p.signatures(file, tree, symbols)
}
