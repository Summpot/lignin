//! File import scopes and package-wide Go declarations for source binding.
use super::*;
use lignin_base::{BoundaryId, CanonicalAstId as Body, FileId};
use lignin_sem::{
    BodyInfo,
    cfg::{
        ArgumentConversion, ArgumentType, ElementType, MemberLookup, SignatureScope, SourceIndex,
        ValueReceiver,
    },
    flow::ExternalSummaryProvider,
    ssa::{Bindings, Definition, Field, FunctionSignature, Parameter, SsaBody},
};
use lignin_syntax::LigninFileTree;
use std::sync::Arc;

#[derive(Default)]
struct File {
    package: String,
    imports: BTreeMap<String, String>,
    dots: Vec<String>,
}

#[derive(Default)]
struct Type {
    fields: BTreeMap<String, String>,
    embedded: Vec<String>,
    methods: BTreeSet<String>,
    interface: bool,
    pointer_methods: BTreeSet<String>,
}

#[derive(Default)]
struct Project {
    files: BTreeMap<FileId, File>,
    globals: BTreeMap<String, Arc<BTreeMap<String, Field>>>,
    functions: BTreeMap<String, BTreeSet<String>>,
    recovery: BTreeSet<(String, String)>,
    types: BTreeMap<String, Type>,
}

pub(super) fn parameters(list: Option<Node>) -> Vec<Parameter> {
    let Some(list) = list else { return vec![] };
    let mut params = vec![];
    let mut first = 0;
    for item in children(&list) {
        let name = child(&item, K::ParamName)
            .as_ref()
            .map(spelling)
            .unwrap_or_default();
        params.push(Parameter {
            name,
            ..Default::default()
        });
        if let Some(t) = children(&item).iter().find(|c| kind(c) != K::ParamName) {
            let ty = spelling(t);
            for param in &mut params[first..] {
                param.ty = ty.clone()
            }
            first = params.len();
        }
    }
    params
}

fn base(ty: &str) -> &str {
    ty.trim_start_matches('*')
        .split('[')
        .next()
        .unwrap_or_default()
}
pub(super) fn scalar(ty: &str) -> bool {
    matches!(
        ty,
        "bool"
            | "byte"
            | "rune"
            | "string"
            | "int"
            | "int8"
            | "int16"
            | "int32"
            | "int64"
            | "uint"
            | "uint8"
            | "uint16"
            | "uint32"
            | "uint64"
            | "uintptr"
            | "float32"
            | "float64"
            | "complex64"
            | "complex128"
    )
}
fn nillable(ty: &str) -> bool {
    [
        "*",
        "[]",
        "map[",
        "chan",
        "<-chan",
        "func(",
        "interface{",
        "any",
        "error",
    ]
    .iter()
    .any(|s| ty.starts_with(s))
}

impl File {
    fn qualify(&self, ty: &str) -> String {
        if let Some(elem) = ty.strip_prefix("[]") {
            return format!("[]{}", self.qualify(elem));
        }
        if let Some(list) = ty.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
            return format!(
                "({})",
                list.split(',')
                    .map(|s| self.qualify(s))
                    .collect::<Vec<_>>()
                    .join(",")
            );
        }
        let bare = ty.trim_start_matches('*');
        let prefix = &ty[..ty.len() - bare.len()];
        if bare.is_empty() || scalar(bare) || nillable(bare) || bare.starts_with(['[', '(']) {
            return ty.into();
        }
        let name = if let Some((alias, item)) = bare.split_once('.') {
            format!(
                "{}.{item}",
                self.imports.get(alias).map_or(alias, String::as_str)
            )
        } else {
            format!("{}.{bare}", self.package)
        };
        format!("{prefix}{name}")
    }

    fn collect_type(&self, spec: &Node, types: &mut BTreeMap<String, Type>) {
        let Some(name) = token(spec, 0) else { return };
        let ty = types.entry(self.qualify(&name)).or_default();
        for body in children(spec) {
            match kind(&body) {
                K::StructType => {
                    for f in children(&body) {
                        let mut ts = tokens(&f);
                        if ts.last().is_some_and(|t| t.starts_with(['"', '`'])) {
                            ts.pop();
                        }
                        let Some(first) = ts.first() else { continue };
                        if first == "*" || ts.len() == 1 || ts.get(1).is_some_and(|t| t == ".") {
                            let field = self.qualify(&ts.concat());
                            let label = base(&field).rsplit('.').next().unwrap_or(first);
                            ty.fields.insert(label.to_owned(), field.clone());
                            ty.embedded.push(field);
                        } else {
                            let mut end = 1;
                            while ts.get(end).is_some_and(|t| t == ",") && end + 1 < ts.len() {
                                end += 2
                            }
                            let field = self.qualify(&ts[end..].concat());
                            for label in ts[..end].iter().step_by(2) {
                                ty.fields.insert(label.clone(), field.clone());
                            }
                        }
                    }
                }
                K::InterfaceType => {
                    ty.interface = true;
                    for item in children(&body) {
                        if kind(&item) == K::MethodElem {
                            if let Some(name) = token(&item, 0) {
                                ty.methods.insert(name);
                            }
                        } else {
                            ty.embedded.push(self.qualify(&spelling(&item)))
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

impl Project {
    fn collect_root(&mut self, file: FileId, root: &Node) {
        let mut scope = File::default();
        let decls = children(root);
        for n in &decls {
            match kind(n) {
                K::PackageClause => scope.package = token(n, 1).unwrap_or_default(),
                K::ImportDecl => {
                    for spec in specs(n, K::ImportSpec) {
                        let ts = tokens(&spec);
                        let Some(path) = ts.last() else { continue };
                        let pkg = path
                            .trim_matches(['"', '`'])
                            .rsplit('/')
                            .next()
                            .unwrap_or_default()
                            .to_owned();
                        let alias = if ts.len() > 1 { &ts[0] } else { &pkg };
                        match alias.as_str() {
                            "_" => {}
                            "." => scope.dots.push(pkg),
                            _ => {
                                scope.imports.insert(alias.clone(), pkg);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        let globals = Arc::make_mut(self.globals.entry(scope.package.clone()).or_default());
        for n in &decls {
            match kind(n) {
                K::TypeDecl => {
                    for spec in specs(n, K::TypeSpec) {
                        scope.collect_type(&spec, &mut self.types)
                    }
                }
                K::VarDecl | K::ConstDecl => {
                    for spec in children(n) {
                        let declared = spec_type(&spec);
                        let args = child(&spec, K::ExprList)
                            .as_ref()
                            .map(children)
                            .unwrap_or_default();
                        for (i, name) in names(&spec).into_iter().enumerate() {
                            let ty = declared
                                .clone()
                                .or_else(|| initial_type(args.get(i)?))
                                .map(|t| scope.qualify(&t))
                                .unwrap_or_default();
                            globals.insert(name, Field { ty, global: true });
                        }
                    }
                }
                K::FuncDecl => {
                    let Some(name) = token(n, 2) else { continue };
                    if let Some(r) = parameters(slot(n, 1)).first() {
                        let ty = self.types.entry(scope.qualify(base(&r.ty))).or_default();
                        if r.ty.starts_with('*') {
                            ty.pointer_methods.insert(name.clone());
                        }
                        ty.methods.insert(name);
                    } else {
                        if capture::recovers(n) {
                            self.recovery.insert((scope.package.clone(), name.clone()));
                        }
                        self.functions
                            .entry(scope.package.clone())
                            .or_default()
                            .insert(name);
                    }
                }
                _ => {}
            }
        }
        self.files.insert(file, scope);
    }

    fn info(&self, b: &crate::GoBody<'_>) -> BodyInfo {
        let file = &self.files[&b.id.file];
        let decl = b.declaration.syntax();
        let literal = kind(decl) == K::FuncLit;
        let receiver = if literal {
            None
        } else {
            parameters(slot(decl, 1)).into_iter().next()
        };
        let result = slot(decl, if literal { 2 } else { 5 });
        let results = parameters(result.clone().filter(|n| kind(n) == K::NamedParamList));
        let mut signature = FunctionSignature {
            owner: receiver
                .as_ref()
                .map_or_else(|| file.package.clone(), |p| file.qualify(base(&p.ty))),
            name: if literal {
                String::new()
            } else {
                token(decl, 2).unwrap_or_default()
            },
            parameters: parameters(slot(decl, if literal { 1 } else { 4 })),
            is_static: receiver.is_none(),
            nullable_receiver: receiver.as_ref().is_some_and(|p| p.ty.starts_with('*')),
            return_type: result.as_ref().map(spelling).unwrap_or_default(),
            fields: self.globals[&file.package].clone(),
            ..Default::default()
        };
        if let Some(list) =
            result.filter(|n| matches!(kind(n), K::NamedParamList | K::UnnamedTypeParamList))
        {
            let tys = parameters(Some(list))
                .into_iter()
                .map(|p| p.ty)
                .collect::<Vec<_>>();
            signature.return_type = if tys.len() == 1 {
                tys[0].clone()
            } else {
                format!("({})", tys.join(","))
            };
        }
        let context = capture::context(b, &signature, receiver.as_ref(), &results, |callee| {
            let (pkg, name) = match callee.split_once('.') {
                Some((alias, name)) => {
                    let Some(pkg) = file.imports.get(alias) else {
                        return false;
                    };
                    (pkg, name)
                }
                None => (&file.package, callee),
            };
            self.recovery.contains(&(pkg.clone(), name.to_owned()))
        });
        BodyInfo { signature, context }
    }

    /// Go promotion searches one embedding depth at a time. Two paths to
    /// the same name at the first matching depth are ambiguous.
    fn member(&self, owner: &str, name: &str) -> Option<(&str, &Type)> {
        let mut level = vec![base(owner).to_owned()];
        let mut seen = BTreeSet::new();
        while !level.is_empty() {
            let mut next = vec![];
            let mut found = None;
            for ty in &level {
                let Some((key, t)) = self.types.get_key_value(ty) else {
                    continue;
                };
                if t.fields.contains_key(name) || t.methods.contains(name) {
                    if found.is_some() {
                        return None;
                    }
                    found = Some((key.as_str(), t));
                }
                for e in &t.embedded {
                    if !seen.contains(base(e)) {
                        next.push(base(e).to_owned())
                    }
                }
            }
            if found.is_some() {
                return found;
            }
            seen.extend(level);
            level = next;
        }
        None
    }

    fn value(&self, ty: &str) -> bool {
        scalar(ty) || (!nillable(ty) && self.types.get(base(ty)).is_some_and(|t| !t.interface))
    }
}

fn specs(n: &Node, k: K) -> Vec<Node> {
    children(n)
        .into_iter()
        .flat_map(|s| if kind(&s) == k { vec![s] } else { children(&s) })
        .filter(|s| kind(s) == k)
        .collect()
}
fn initial_type(n: &Node) -> Option<String> {
    match kind(n) {
        K::UnaryExpr if token(n, 0)?.as_str() == "&" => {
            Some(format!("*{}", initial_type(&slot(n, 1)?)?))
        }
        K::CompositeLitExpr | K::SliceOrArrayLitExpr | K::MapLitExpr | K::StructLitExpr => {
            Some(spelling(&slot(n, 0)?))
        }
        K::CallExpr => {
            let arg = children(&slot(n, 1)?).first().map(spelling)?;
            match spelling(&slot(n, 0)?).as_str() {
                "new" => Some(format!("*{arg}")),
                "make" => Some(arg),
                _ => None,
            }
        }
        _ => None,
    }
}

pub(super) fn spec_type(n: &Node) -> Option<String> {
    children(n)
        .get(1)
        .filter(|t| kind(t) != K::ExprList)
        .map(spelling)
}

impl SourceIndex for Project {
    fn collect(&mut self, file: FileId, tree: &LigninFileTree) {
        self.collect_root(file, &Node::new_root(tree.live_root.clone()))
    }
    fn signatures(
        &mut self,
        file: FileId,
        tree: &LigninFileTree,
        _: Option<&BTreeSet<String>>,
    ) -> BTreeMap<BoundaryId, BodyInfo> {
        crate::executable_bodies(file, tree)
            .iter()
            .map(|b| (b.id.boundary, self.info(b)))
            .collect()
    }
    fn owners(
        &self,
        caller: Body,
        ty: Option<&str>,
        name: &str,
        _: Option<&dyn ExternalSummaryProvider>,
    ) -> MemberLookup {
        let file = &self.files[&caller.file];
        let exported = name.starts_with(char::is_uppercase);
        if let Some(ty) = ty {
            if let Some(pkg) = file.imports.get(ty) {
                return MemberLookup {
                    owners: exported.then(|| pkg.clone()).into_iter().collect(),
                    static_only: true,
                };
            }
            let owner = file.qualify(ty);
            if let Some((decl, t)) = self.member(&owner, name)
                && !t.interface
                && t.methods.contains(name)
                && (exported || decl.split('.').next() == Some(&file.package))
            {
                return MemberLookup {
                    owners: vec![decl.into()],
                    static_only: false,
                };
            }
            return MemberLookup::default();
        }
        let mut owners = vec![file.package.clone()];
        if exported
            && !self
                .functions
                .get(&file.package)
                .is_some_and(|set| set.contains(name))
        {
            owners.extend(file.dots.clone())
        }
        MemberLookup {
            owners,
            static_only: true,
        }
    }
    fn static_member(
        &self,
        caller: Body,
        qualifier: &str,
        name: &str,
        _: Option<&dyn ExternalSummaryProvider>,
    ) -> Option<String> {
        let pkg = self.files[&caller.file].imports.get(qualifier)?;
        name.starts_with(char::is_uppercase).then(|| pkg.clone())
    }
    fn qualified_type(
        &self,
        scope: SignatureScope<'_>,
        ty: &str,
        _: Option<&dyn ExternalSummaryProvider>,
    ) -> Option<String> {
        Some(self.files[&scope.body.file].qualify(ty))
    }
    fn conversion(
        &self,
        caller: SignatureScope<'_>,
        actual: ArgumentType<'_>,
        callee: SignatureScope<'_>,
        formal: &str,
        _: Option<&dyn ExternalSummaryProvider>,
    ) -> Option<ArgumentConversion> {
        let expected = self.files[&callee.body.file].qualify(formal);
        let interface = self.types.get(&expected).is_some_and(|t| t.interface);
        match actual {
            ArgumentType::Named(t) if self.files[&caller.body.file].qualify(t) == expected => {
                Some(ArgumentConversion::Identity)
            }
            ArgumentType::Null if nillable(formal) || interface => {
                Some(ArgumentConversion::Implicit)
            }
            ArgumentType::Named(_)
                if interface || matches!(formal, "any" | "interface{}" | "error") =>
            {
                Some(ArgumentConversion::Implicit)
            }
            _ => None,
        }
    }
    fn bind_operation(
        &self,
        caller: Body,
        ssa: &SsaBody,
        node: Id,
        bindings: &mut Bindings,
        _: Option<&dyn ExternalSummaryProvider>,
    ) {
        let Some(&site) = ssa.cfg.node_to_local.get(&node) else {
            return;
        };
        let file = &self.files[&caller.file];
        let inst = &ssa.instructions[&node];
        if let Op::Reference(Some(place)) = &inst.op
            && let Some(ty) = ssa.local_types.get(place)
        {
            bindings
                .type_names
                .insert(site, format!("*{}", file.qualify(ty)));
        }
        let Some(&input) = inst.inputs.first() else {
            return;
        };
        let ty = ssa.type_name_in(input, bindings).map(|t| file.qualify(t));
        let mut direct = false;
        let result = match &inst.op {
            Op::FieldAddr(name) => {
                if let Definition::Instruction(i) = ssa.definitions[&input]
                    && let Op::TypeReference(pkg) = &ssa.instructions[&i].op
                {
                    self.globals
                        .get(pkg)
                        .and_then(|fs| fs.get(name))
                        .map(|f| f.ty.clone())
                } else if let Some(owner) = ty {
                    direct = self.value(&owner);
                    if name == "*" {
                        owner.strip_prefix('*').map(str::to_owned)
                    } else {
                        self.member(&owner, name)
                            .and_then(|(_, t)| t.fields.get(name))
                            .cloned()
                    }
                } else {
                    None
                }
            }
            Op::Reference(None) => ty.map(|t| format!("*{t}")),
            Op::Call {
                receiver: true,
                name,
                ..
            } => {
                if let Some(owner) = ty {
                    direct = self.value(&owner)
                        || self
                            .member(&owner, name)
                            .is_some_and(|(_, t)| t.pointer_methods.contains(name));
                }
                None
            }
            Op::IndexAddr | Op::IterationValue => {
                let Some(ty) = ty else { return };
                direct = ty.starts_with("map[") || ty.starts_with('[') && !ty.starts_with("[]");
                ty.split_once(']').map(|(_, elem)| file.qualify(elem))
            }
            Op::TupleElement(index) => ty.as_deref().and_then(|ty| {
                ty.strip_prefix('(')?
                    .strip_suffix(')')?
                    .split(',')
                    .nth(index.parse().ok()?)
                    .map(|s| file.qualify(s))
            }),
            _ => None,
        };
        if direct {
            bindings
                .context
                .operations
                .value_receivers
                .insert(site, ValueReceiver::Direct);
        }
        if let Some(name) = result.filter(|s| !s.is_empty()) {
            bindings.context.operations.elements.insert(
                site,
                ElementType {
                    non_null: self.value(&name),
                    name,
                },
            );
        }
    }
}

pub(crate) fn standalone(body: &crate::GoBody<'_>) -> BodyInfo {
    let mut project = Project::default();
    let root = std::iter::successors(Some(body.syntax.clone()), Node::parent)
        .last()
        .unwrap();
    project.collect_root(body.id.file, &root);
    let mut info = project.info(body);
    let preliminary = SsaBody::build(
        body.build(info.context.clone()).into(),
        info.signature.clone(),
        Bindings::default(),
    );
    let mut bindings = Bindings::default();
    for &site in preliminary.instructions.keys() {
        project.bind_operation(body.id, &preliminary, site, &mut bindings, None)
    }
    info.context.operations = bindings.context.operations;
    info
}

pub(super) fn signatures(
    file: FileId,
    tree: &LigninFileTree,
    symbols: Option<&BTreeSet<String>>,
) -> BTreeMap<BoundaryId, BodyInfo> {
    let mut project = Project::default();
    project.collect(file, tree);
    project.signatures(file, tree, symbols)
}
pub(super) fn source_index() -> Box<dyn SourceIndex> {
    Box::<Project>::default()
}
