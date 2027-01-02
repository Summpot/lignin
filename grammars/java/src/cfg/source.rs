//! Source binding is split into declaration collection and body binding.
//! Every type spelling is interpreted in the file that introduced it.
use super::*;
use crate::{JavaBody, JavaDeclaration};
use lignin_base::{BoundaryId, CanonicalAstId, FileId, TextSize};
use lignin_sem::{
    BodyInfo,
    cfg::{
        ArgumentConversion, ArgumentType, ElementType, MemberLookup, SignatureScope, SourceIndex,
    },
    flow::ExternalSummaryProvider,
    ssa::{Bindings, Definition, Field, FunctionSignature, Parameter, SsaBody},
};
use lignin_syntax::LigninFileTree;
use std::sync::Arc;

#[derive(Default)]
struct Imports {
    package: String,
    explicit: BTreeMap<String, String>,
    stars: BTreeSet<String>,
    statics: Vec<(String, Option<String>)>,
}

impl Imports {
    fn read(root: &Node) -> Self {
        let mut imports = Self::default();
        for item in children(root) {
            let item = if kind(&item) == K::AttributedItem {
                let Some(pkg) = child(&item, K::PackageDecl) else {
                    continue;
                };
                pkg
            } else {
                item
            };
            if !matches!(kind(&item), K::ImportDecl | K::PackageDecl) {
                continue;
            }
            let Some(path) = child(&item, K::QualifiedName).map(|p| spelling(&p)) else {
                continue;
            };
            let star = item.child_at_slot(3, text).is_some();
            if kind(&item) == K::PackageDecl {
                imports.package = path
            } else if token(&item, 1).is_some() {
                if star {
                    imports.statics.push((path, None))
                } else if let Some((owner, name)) = path.rsplit_once('.') {
                    imports.statics.push((owner.into(), Some(name.into())))
                }
            } else if star {
                imports.stars.insert(path);
            } else if let Some((_, name)) = path.rsplit_once('.') {
                imports.explicit.insert(name.into(), path);
            }
        }
        imports
    }
}

#[derive(Default)]
struct Class {
    imports: Arc<Imports>,
    parameters: Vec<String>,
    bases: Vec<String>,
    fields: BTreeMap<String, Field>,
    methods: BTreeMap<String, BTreeSet<Vec<String>>>,
    statics: BTreeSet<String>,
    abstract_methods: BTreeSet<String>,
}

#[derive(Default)]
struct Project {
    classes: BTreeMap<String, Class>,
    locations: BTreeMap<(FileId, TextSize), String>,
    owners: BTreeMap<CanonicalAstId, String>,
}

fn qualify(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.into()
    } else {
        format!("{prefix}.{name}")
    }
}

fn modifier(decl: &Node, k: K) -> bool {
    children(decl).iter().any(|m| {
        kind(m) == K::Modifier
            && m.token_at_slot(0, text)
                .is_some_and(|t| K::from_raw(t.kind()) == k)
    })
}

pub(super) fn parameters(decl: &Node) -> Vec<Parameter> {
    let list = if kind(decl) == K::LambdaExpr {
        first(decl)
    } else {
        child(decl, K::ParamList)
    };
    let Some(list) = list else { return vec![] };
    let params = if kind(&list) == K::NameExpr {
        vec![list]
    } else {
        children(&list)
    };
    params
        .into_iter()
        .filter_map(|p| {
            let (name, ty) = match kind(&p) {
                K::NameExpr => (spelling(&p), String::new()),
                K::Param => {
                    let name = spelling(&p.child_at_slot(3, text)?);
                    if name.ends_with(".this") || name == "this" {
                        return None;
                    }
                    let mut ty = type_name(&child(&p, K::Type)?) + &dimensions(&p);
                    if p.child_at_slot(2, text).is_some() {
                        ty.push_str("[]");
                    }
                    (name, ty)
                }
                _ => return None,
            };
            Some(Parameter {
                name,
                ty,
                ..Default::default()
            })
        })
        .collect()
}

fn primitive(ty: &str) -> bool {
    matches!(
        ty,
        "boolean" | "char" | "byte" | "short" | "int" | "long" | "float" | "double" | "void"
    )
}

fn erased(ty: &str) -> &str {
    ty.split('<').next().unwrap_or(ty)
}

fn type_arguments(ty: &str) -> impl Iterator<Item = &str> {
    let args = ty
        .split_once('<')
        .and_then(|(_, args)| args.strip_suffix('>'))
        .unwrap_or_default();
    let mut depth = 0usize;
    args.split(move |c| match c {
        '<' => {
            depth += 1;
            false
        }
        '>' => {
            depth = depth.saturating_sub(1);
            false
        }
        ',' => depth == 0,
        _ => false,
    })
    .filter(|s| !s.is_empty())
}

impl Project {
    fn collect_root(&mut self, file: FileId, root: &Node) {
        let imports = Arc::new(Imports::read(root));
        let mut work = vec![(root.clone(), imports.package.clone())];
        while let Some((n, mut owner)) = work.pop() {
            let name = match kind(&n) {
                K::ClassDecl | K::InterfaceDecl | K::EnumDecl | K::RecordDecl => token(&n, 1),
                K::AnnotationDecl => token(&n, 2),
                K::ClassBody
                    if n.parent()
                        .is_some_and(|p| matches!(kind(&p), K::NewExpr | K::EnumConstant)) =>
                {
                    Some(format!("$anonymous{}", n.text_range().start().0))
                }
                _ => None,
            };
            if let Some(name) = name {
                owner = qualify(&owner, &name);
                self.locations
                    .insert((file, n.text_range().start()), owner.clone());
                let mut class = Class {
                    imports: imports.clone(),
                    ..Default::default()
                };
                if kind(&n) == K::RecordDecl {
                    for param in parameters(&n) {
                        class.fields.insert(
                            param.name,
                            Field {
                                ty: param.ty,
                                global: false,
                            },
                        );
                    }
                }
                if kind(&n) == K::ClassBody
                    && let Some(base) = n.parent().and_then(|p| child(&p, K::NamedType))
                {
                    class.bases.push(spelling(&base));
                }
                for part in children(&n) {
                    match kind(&part) {
                        K::TypeParams => {
                            class.parameters =
                                children(&part).iter().filter_map(|p| token(p, 1)).collect()
                        }
                        K::Type => class.bases.push(type_name(&part)),
                        K::TypeList
                            if part
                                .parent()
                                .is_some_and(|g| token(&g, 0).as_deref() != Some("permits")) =>
                        {
                            class.bases.extend(children(&part).iter().map(type_name));
                        }
                        K::EnumConstant if let Some(name) = token(&part, 1) => {
                            class.fields.insert(
                                name,
                                Field {
                                    ty: owner.clone(),
                                    global: true,
                                },
                            );
                        }
                        _ => {}
                    }
                }
                let body = child(&n, K::ClassBody).unwrap_or_else(|| n.clone());
                for decl in children(&body).iter().filter(|d| kind(d) == K::Declaration) {
                    let Some(typed) = child(decl, K::TypedDecl) else {
                        continue;
                    };
                    if let Some(method) = child(&typed, K::MethodDecl)
                        && let Some(name) = token(&method, 0)
                    {
                        if child(&method, K::AbstractBody).is_some() {
                            class.abstract_methods.insert(name.clone());
                        }
                        if modifier(decl, K::KwStatic) {
                            class.statics.insert(name.clone());
                        }
                        class
                            .methods
                            .entry(name)
                            .or_default()
                            .insert(parameters(&method).into_iter().map(|p| p.ty).collect());
                    }
                    let global = kind(&n) == K::InterfaceDecl || modifier(decl, K::KwStatic);
                    for (_, name, ty) in variables(&typed) {
                        class.fields.insert(name, Field { ty, global });
                    }
                }
                self.classes.insert(owner.clone(), class);
            }
            work.extend(children(&n).into_iter().map(|c| (c, owner.clone())));
        }
    }

    fn lookup(&self, owner: &str, name: &str) -> Option<String> {
        if name.is_empty() {
            return None;
        }
        if primitive(name) || name.contains('.') && self.classes.contains_key(name) {
            return Some(name.into());
        }
        let imports = &self.classes.get(owner)?.imports;
        let mut outer = owner;
        while outer != imports.package && !outer.is_empty() {
            let nested = qualify(outer, name);
            if self.classes.contains_key(&nested) {
                return Some(nested);
            }
            outer = outer.rsplit_once('.').map_or("", |p| p.0);
        }
        let head = name.split('.').next()?;
        if let Some(path) = imports.explicit.get(head) {
            return Some(format!("{path}{}", &name[head.len()..]));
        }
        let local = qualify(&imports.package, name);
        if self.classes.contains_key(&local) {
            return Some(local);
        }
        let mut stars = imports
            .stars
            .iter()
            .map(|p| qualify(p, name))
            .filter(|n| self.classes.contains_key(n));
        if let Some(found) = stars.next() {
            return stars.next().is_none().then_some(found);
        }
        if matches!(
            name,
            "Object"
                | "String"
                | "CharSequence"
                | "Number"
                | "Integer"
                | "Long"
                | "Boolean"
                | "Short"
                | "Byte"
                | "Character"
                | "Double"
                | "Float"
                | "Throwable"
                | "Exception"
                | "RuntimeException"
                | "Runnable"
                | "Iterable"
                | "AutoCloseable"
        ) {
            return Some(qualify("java.lang", name));
        }
        Some(name.to_owned())
    }

    fn resolve_type(&self, owner: &str, ty: &str) -> Option<String> {
        if let Some(base) = ty.strip_suffix("[]") {
            return Some(self.resolve_type(owner, base)? + "[]");
        }
        let name = erased(ty);
        let mut resolved = self.lookup(owner, name)?;
        if ty.ends_with('>') {
            let parts = type_arguments(ty)
                .map(|arg| self.resolve_type(owner, arg))
                .collect::<Option<Vec<_>>>()?;
            resolved.push_str(&format!("<{}>", parts.join(",")));
        }
        Some(resolved)
    }

    fn hierarchy(&self, owner: &str) -> Vec<String> {
        let mut seen = BTreeSet::new();
        let mut queue = std::collections::VecDeque::from([owner.to_owned()]);
        let mut out = Vec::new();
        while let Some(ty) = queue.pop_front() {
            if !seen.insert(ty.clone()) {
                continue;
            }
            if let Some(class) = self.classes.get(&ty) {
                queue.extend(
                    class
                        .bases
                        .iter()
                        .filter_map(|base| self.lookup(&ty, erased(base))),
                );
            }
            out.push(ty);
        }
        out
    }

    fn field(&self, owner: &str, name: &str) -> Option<(String, &Field)> {
        self.hierarchy(owner).into_iter().find_map(|ty| {
            let f = self.classes.get(&ty)?.fields.get(name)?;
            Some((ty, f))
        })
    }

    fn imported(&self, owner: &str, name: &str, field: bool) -> Vec<String> {
        let Some(class) = self.classes.get(owner) else {
            return vec![];
        };
        let mut exact = BTreeSet::new();
        let mut stars = BTreeSet::new();
        for (ty, member) in &class.imports.statics {
            if member.as_ref().is_some_and(|m| m != name) {
                continue;
            }
            let Some(c) = self.classes.get(ty) else {
                continue;
            };
            if if field {
                c.fields.get(name).is_some_and(|f| f.global)
            } else {
                c.statics.contains(name)
            } {
                if member.is_some() {
                    exact.insert(ty.clone());
                } else {
                    stars.insert(ty.clone());
                }
            }
        }
        if exact.is_empty() { stars } else { exact }
            .into_iter()
            .collect()
    }

    fn describe(&mut self, body: &JavaBody<'_>) -> BodyInfo {
        let decl = body.declaration.syntax();
        let ancestors = || std::iter::successors(decl.parent(), Node::parent);
        let owner = ancestors()
            .find_map(|p| self.locations.get(&(body.id.file, p.text_range().start())))
            .cloned()
            .unwrap_or_default();
        self.owners.insert(body.id, owner.clone());
        let mut sig = FunctionSignature {
            owner: owner.clone(),
            parameters: parameters(decl),
            ..Default::default()
        };
        sig.is_static = ancestors()
            .find(|p| matches!(kind(p), K::Declaration | K::StaticInitializer))
            .is_some_and(|d| kind(&d) == K::StaticInitializer || modifier(&d, K::KwStatic));
        match &body.declaration {
            JavaDeclaration::Method(_) => {
                sig.name = token(decl, 0).unwrap_or_default();
                if let Some(result) = decl.parent().and_then(|t| child(&t, K::TypedDeclFieldType)) {
                    sig.return_type = child(&result, K::Type)
                        .map(|t| type_name(&t))
                        .unwrap_or_else(|| "void".into())
                        + &dimensions(decl);
                }
            }
            JavaDeclaration::Constructor(_) | JavaDeclaration::CompactConstructor(_) => {
                sig.constructor = true;
                sig.name = token(decl, 0).unwrap_or_default();
                sig.return_type = owner.clone();
                if kind(decl) == K::CompactConstructor
                    && let Some(record) = ancestors().find(|p| kind(p) == K::RecordDecl)
                {
                    sig.parameters = parameters(&record);
                }
            }
            JavaDeclaration::StaticInitializer(_) => sig.is_static = true,
            JavaDeclaration::InstanceInitializer(_) => sig.is_static = false,
            JavaDeclaration::Lambda(_) => {}
        }
        for ty in self.hierarchy(&owner) {
            if let Some(class) = self.classes.get(&ty) {
                for (name, field) in &class.fields {
                    Arc::make_mut(&mut sig.fields)
                        .entry(name.clone())
                        .or_insert_with(|| Field {
                            global: field.global,
                            ty: self
                                .resolve_type(&ty, &field.ty)
                                .unwrap_or_else(|| field.ty.clone()),
                        });
                }
            }
        }
        let context = capture::closures(body, &sig);
        BodyInfo {
            signature: sig,
            context,
        }
    }
}

impl SourceIndex for Project {
    fn collect(&mut self, file: FileId, tree: &LigninFileTree) {
        self.collect_root(file, &Node::new_root(tree.live_root.clone()));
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
        _: Option<&dyn ExternalSummaryProvider>,
    ) -> MemberLookup {
        let scope = &self.owners[&caller];
        let mut owner = match ty {
            Some(t) if t.ends_with("[]") => return MemberLookup::default(),
            Some(t) => self.lookup(scope, erased(t)).unwrap_or_default(),
            None => scope.clone(),
        };
        let mut outer = false;
        while let Some(class) = self.classes.get(&owner) {
            // An overload in a derived class leaves differently typed base
            // overloads visible. An override hides the matching declaration.
            let mut seen = BTreeSet::new();
            let mut owners = Vec::new();
            for ty in self.hierarchy(&owner) {
                if let Some(methods) = self.classes.get(&ty).and_then(|c| c.methods.get(name)) {
                    let before = seen.len();
                    seen.extend(methods.iter().map(|args| {
                        args.iter()
                            .map(|arg| self.resolve_type(&ty, arg))
                            .collect::<Vec<_>>()
                    }));
                    if seen.len() > before {
                        owners.push(ty)
                    }
                }
            }
            if !owners.is_empty() {
                return MemberLookup {
                    owners,
                    static_only: outer,
                };
            }
            if ty.is_some() {
                return MemberLookup {
                    owners: vec![owner],
                    static_only: false,
                };
            }
            let Some((parent, _)) = owner.rsplit_once('.') else {
                break;
            };
            if parent == class.imports.package {
                break;
            }
            owner = parent.to_owned();
            outer = true;
        }
        MemberLookup {
            owners: if ty.is_none() {
                self.imported(scope, name, false)
            } else {
                vec![]
            },
            static_only: true,
        }
    }

    fn static_member(
        &self,
        caller: CanonicalAstId,
        qualifier: &str,
        name: &str,
        _: Option<&dyn ExternalSummaryProvider>,
    ) -> Option<String> {
        let owner = self.lookup(&self.owners[&caller], qualifier)?;
        let (ty, field) = self.field(&owner, name)?;
        field.global.then_some(ty)
    }

    fn qualified_type(
        &self,
        scope: SignatureScope<'_>,
        ty: &str,
        _: Option<&dyn ExternalSummaryProvider>,
    ) -> Option<String> {
        let owner = self.owners.get(&scope.body)?;
        let base = ty.trim_end_matches("[]");
        if let Some(class) = self.classes.get(owner)
            && let Some(index) = class.parameters.iter().position(|p| p == base)
            && let Some((caller, receiver)) = scope.receiver
        {
            let caller = self.owners.get(&caller)?;
            if self.lookup(caller, erased(receiver))?.as_str() == owner {
                let argument = type_arguments(receiver).nth(index)?;
                return Some(self.resolve_type(caller, argument)? + &ty[base.len()..]);
            }
        }
        self.resolve_type(owner, ty)
    }

    fn conversion(
        &self,
        caller: SignatureScope<'_>,
        actual: ArgumentType<'_>,
        callee: SignatureScope<'_>,
        formal: &str,
        _: Option<&dyn ExternalSummaryProvider>,
    ) -> Option<ArgumentConversion> {
        use ArgumentConversion::*;
        let ArgumentType::Named(actual) = actual else {
            return (!primitive(formal)).then_some(Implicit);
        };
        if actual == "[]" {
            return formal.ends_with("[]").then_some(Implicit);
        }
        let from = self.qualified_type(caller, actual, None)?;
        let to = self.qualified_type(callee, formal, None)?;
        if from == to {
            return Some(Identity);
        }
        let widening = matches!(
            (from.as_str(), to.as_str()),
            ("byte", "short")
                | ("byte" | "short" | "char", "int")
                | ("byte" | "short" | "char" | "int", "long")
                | ("byte" | "short" | "char" | "int" | "long", "float")
                | (
                    "byte" | "short" | "char" | "int" | "long" | "float",
                    "double"
                )
                | ("java.lang.String", "java.lang.CharSequence")
        );
        (widening
            || to == "java.lang.Object"
            || self
                .hierarchy(erased(&from))
                .iter()
                .any(|t| t == erased(&to)))
        .then_some(Implicit)
    }

    fn bind_operation(
        &self,
        caller: CanonicalAstId,
        ssa: &SsaBody,
        node: Id,
        bindings: &mut Bindings,
        _: Option<&dyn ExternalSummaryProvider>,
    ) {
        let Some(&site) = ssa.cfg.node_to_local.get(&node) else {
            return;
        };
        let owner = &self.owners[&caller];
        let inst = &ssa.instructions[&node];
        let input_type = |i| ssa.type_name_in(i, bindings);
        match &inst.op {
            Op::Receiver if inst.ty.as_deref() == Some("super") => {
                if let Some(base) = self.classes.get(owner).and_then(|c| c.bases.first())
                    && let Some(base) = self.resolve_type(owner, base)
                {
                    bindings.type_names.insert(site, base);
                }
            }
            Op::IterationStart { .. }
                if input_type(inst.inputs[0]).is_some_and(|t| t.ends_with("[]")) =>
            {
                bindings.context.operations.indexed_iterations.insert(site);
            }
            Op::IterationValue | Op::IndexAddr => {
                let element = if inst.op == Op::IndexAddr {
                    input_type(inst.inputs[0]).and_then(|s| s.strip_suffix("[]"))
                } else if let Some(Definition::Instruction(start)) =
                    ssa.definitions.get(&inst.inputs[0])
                {
                    let source = ssa.instructions[start].inputs[0];
                    inst.ty.as_deref().or_else(|| {
                        input_type(source).and_then(|s| {
                            s.strip_suffix("[]")
                                .or_else(|| s.split_once('<')?.1.strip_suffix('>'))
                        })
                    })
                } else {
                    None
                };
                if let Some(name) = element {
                    let ty = ElementType {
                        name: name.into(),
                        non_null: primitive(name),
                    };
                    bindings.context.operations.elements.insert(site, ty);
                }
            }
            Op::Load
                if let Some(Definition::Instruction(addr)) =
                    ssa.definitions.get(&inst.inputs[0]) =>
            {
                let address = &ssa.instructions[addr];
                if let Op::FieldAddr(name) = &address.op {
                    let base = address.inputs[0];
                    let ty = bindings
                        .context
                        .static_members
                        .get(&site)
                        .cloned()
                        .or_else(|| self.lookup(owner, erased(input_type(base)?)));
                    if let Some((decl, field)) = ty.and_then(|t| self.field(&t, name))
                        && let Some(ty) = self.resolve_type(&decl, &field.ty)
                    {
                        bindings.type_names.insert(site, ty);
                    }
                }
            }
            Op::FieldAddr(name)
            | Op::Call {
                receiver: true,
                name,
                ..
            } => {
                if let Some(ty) =
                    input_type(inst.inputs[0]).and_then(|s| self.lookup(owner, erased(s)))
                {
                    let functional = match self.classes.get(&ty) {
                        Some(class) => {
                            class.abstract_methods.len() == 1
                                && class.abstract_methods.contains(name)
                        }
                        None => matches!(
                            (ty.rsplit('.').next().unwrap_or_default(), name.as_str()),
                            ("Runnable", "run")
                                | ("Callable", "call")
                                | ("Supplier", "get")
                                | (
                                    "Consumer"
                                        | "BiConsumer"
                                        | "IntConsumer"
                                        | "DoubleConsumer"
                                        | "LongConsumer",
                                    "accept"
                                )
                                | (
                                    "Function" | "BiFunction" | "UnaryOperator" | "BinaryOperator",
                                    "apply"
                                )
                                | ("Predicate" | "BiPredicate", "test")
                                | ("Comparator", "compare")
                                | ("IntFunction" | "DoubleFunction" | "LongFunction", "apply")
                                | ("ToIntFunction", "applyAsInt")
                                | ("ToLongFunction", "applyAsLong")
                                | ("ToDoubleFunction", "applyAsDouble")
                        ),
                    };
                    if functional {
                        bindings.context.value_calls.insert(site);
                    }
                } else if let Some(Definition::Entry(lignin_sem::ssa::Slot::Local(p))) =
                    ssa.definitions.get(&ssa.canonical(inst.inputs[0]))
                    && p.declaration.is_none()
                    && p.temporary.is_none()
                    && !ssa.signature.parameters.iter().any(|a| a.name == p.name)
                    && !bindings.context.captures.contains_key(&p.name)
                    && let Some(ty) = self.lookup(owner, &p.name)
                    && let Some(class) = self.classes.get(&ty)
                {
                    // Standalone bodies have no workspace call resolution pass.
                    if matches!(inst.op, Op::Call { .. }) && class.statics.contains(name) {
                        bindings.context.static_calls.insert(site);
                    } else if let Some((decl, field)) = self.field(&ty, name)
                        && field.global
                    {
                        bindings.context.static_members.insert(site, decl);
                    } else if class.methods.contains_key(name) {
                        // Type::method has no bound receiver, even when the
                        // first argument of the resulting function supplies one.
                        bindings.context.method_groups.insert(site, true);
                    }
                }
            }
            Op::Copy => {
                let raw = &ssa.cfg.instructions[&node];
                let place = raw.target.as_ref().or_else(|| match raw.inputs.first() {
                    Some(V::Local(p)) => Some(p),
                    _ => None,
                });
                if let Some(p) = place
                    && p.declaration.is_none()
                    && p.temporary.is_none()
                    && !ssa.signature.parameters.iter().any(|a| a.name == p.name)
                    && !bindings.context.captures.contains_key(&p.name)
                    && let [ty] = self.imported(owner, &p.name, true).as_slice()
                {
                    bindings.context.static_members.insert(site, ty.clone());
                }
            }
            _ => {}
        }
    }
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

pub(crate) fn source_index() -> Box<dyn SourceIndex> {
    Box::<Project>::default()
}

pub(crate) fn standalone(body: &JavaBody<'_>) -> (FunctionSignature, Bindings) {
    let mut project = Project::default();
    let mut root = body.syntax.clone();
    while let Some(p) = root.parent() {
        root = p
    }
    project.collect_root(body.id.file, &root);
    let BodyInfo { signature, context } = project.describe(body);
    let mut bindings = Bindings {
        context,
        ..Default::default()
    };
    if body.nodes().any(|(_, n)| {
        matches!(
            kind(&n),
            K::ForStmt | K::IndexExpr | K::MemberExpr | K::MethodRef
        )
    }) {
        let graph = body.cfg_with_context(bindings.context.clone());
        let ssa = SsaBody::build(graph.into(), signature.clone(), bindings.clone());
        for &node in ssa.instructions.keys() {
            project.bind_operation(body.id, &ssa, node, &mut bindings, None);
        }
    }
    (signature, bindings)
}
