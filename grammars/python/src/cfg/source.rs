//! Source declarations and binding for a single pinned analysis snapshot.
use super::*;
use crate::{PythonBody, PythonDeclaration};
use lignin_base::{BoundaryId, CanonicalAstId, FileId, LocalNodeIndex};
use lignin_sem::{
    BodyInfo,
    cfg::{
        ArgumentConversion, ArgumentType, MemberLookup, SignatureScope, SourceIndex, ValueReceiver,
    },
    flow::ExternalSummaryProvider,
    ssa::{Bindings, Definition, Field, FunctionSignature, Parameter, SsaBody},
};
use lignin_syntax::LigninFileTree;

type Provider<'a> = Option<&'a dyn ExternalSummaryProvider>;

#[derive(Default)]
struct Module {
    exports: BTreeSet<String>,
    modules: BTreeMap<String, String>,
    imports: BTreeMap<String, (String, String)>,
    star: bool,
}

#[derive(Default)]
struct Class {
    bases: Vec<String>,
    fields: BTreeMap<String, Field>,
    methods: BTreeSet<String>,
}

#[derive(Default)]
struct Project {
    files: BTreeMap<FileId, Module>,
    classes: BTreeMap<String, (FileId, Class)>,
    local_imports: BTreeMap<CanonicalAstId, Module>,
    // Resolved names for detached call sites. A class is bound at the
    // construction site, a renamed module member at the callee expression.
    calls: BTreeMap<(CanonicalAstId, LocalNodeIndex), (LocalNodeIndex, String)>,
    receivers: BTreeSet<(CanonicalAstId, LocalNodeIndex)>,
}

fn module(file: FileId) -> String {
    format!("<module:{}>", file.0)
}

fn bare(ty: &str) -> &str {
    let ty = ty.trim_matches(['\'', '"']);
    ty.strip_suffix("|None")
        .or_else(|| ty.strip_prefix("None|"))
        .or_else(|| {
            ty.strip_prefix("Optional[")
                .or_else(|| ty.strip_prefix("typing.Optional["))
                .and_then(|x| x.strip_suffix(']'))
        })
        .unwrap_or(ty)
        .trim_matches(['\'', '"'])
}

fn params(n: &Node) -> Vec<Parameter> {
    let list = child(n, K::ParamList).unwrap_or_else(|| n.clone());
    children(&list)
        .iter()
        .filter(|x| matches!(kind(x), K::ParamItem | K::LambdaParam))
        .filter_map(|p| {
            let words = tokens(p);
            let name = words
                .iter()
                .find(|x| lignin_sem::driver::identifier(x))?
                .clone();
            let annotation = words.iter().position(|w| w == ":");
            let equal = words.iter().position(|w| w == "=");
            let end = words.len() - usize::from(words.last().is_some_and(|s| s == ","));
            let ty = annotation
                .filter(|&start| start < equal.unwrap_or(end))
                .map(|start| words[start + 1..equal.unwrap_or(end)].concat())
                .unwrap_or_default();
            let default = equal.map(|i| expr::constant(&words[i + 1..end].concat()));
            Some(Parameter {
                name,
                ty,
                default,
                ..Default::default()
            })
        })
        .collect()
}

fn name(n: &Node) -> String {
    n.token_at_slot(1, text)
        .map(|t| t.text(text).into())
        .unwrap_or_default()
}

fn enclosing(n: &Node) -> Option<Node> {
    std::iter::successors(n.parent(), Node::parent)
        .find(|p| matches!(kind(p), K::ClassDef | K::FuncDef | K::LambdaExpr))
}

fn describe(body: &PythonBody<'_>) -> (FunctionSignature, Option<String>) {
    let decl = body.declaration.syntax();
    let mut receiver = None;
    let mut sig = FunctionSignature {
        owner: module(body.id.file),
        is_static: true,
        ..Default::default()
    };
    match &body.declaration {
        PythonDeclaration::Module(_) => sig.name = "<module>".into(),
        PythonDeclaration::Lambda(_) => {
            sig.parameters = params(decl);
        }
        PythonDeclaration::Function(f) => {
            sig.name = name(decl);
            sig.parameters = params(decl);
            sig.return_type = f.ret().map(|r| spelling(r.syntax())).unwrap_or_default();
            if let Some(parent) = enclosing(decl) {
                if kind(&parent) == K::ClassDef {
                    let class = name(&parent);
                    sig.owner = format!("{}.{class}", sig.owner);
                    let mut decorators = Vec::new();
                    for p in std::iter::successors(decl.parent(), Node::parent)
                        .take_while(|p| matches!(kind(p), K::AsyncStmt | K::DecoratedDef))
                    {
                        decorators.extend(
                            children(&p)
                                .iter()
                                .filter(|d| kind(d) == K::Decorator)
                                .map(spelling),
                        );
                    }
                    let static_method = decorators.iter().any(|d| d == "@staticmethod");
                    sig.is_static = static_method || decorators.iter().any(|d| d == "@classmethod");
                    if !static_method && !sig.parameters.is_empty() {
                        receiver = Some(sig.parameters.remove(0).name);
                    }
                    if sig.name == "__init__" {
                        sig.constructor = true;
                        sig.name = class.clone();
                    }
                    if matches!(bare(&sig.return_type), "Self" | "typing.Self") {
                        sig.return_type = class;
                    }
                } else {
                    // Lexical calls use the boundary identity, never module lookup.
                    sig.owner = format!("{}.<local:{}>", sig.owner, body.id.boundary.0);
                }
            }
        }
    }
    (sig, receiver)
}

impl Module {
    fn import(&mut self, n: &Node) {
        let alias = |n: &Node| {
            tokens(n)
                .windows(2)
                .find(|p| p[0] == "as")
                .map(|p| p[1].clone())
        };
        if kind(n) == K::ImportStmt {
            for item in children(n).iter().flat_map(children) {
                if let Some(path) = child(&item, K::DottedName) {
                    let path = spelling(&path);
                    let key = alias(&item)
                        .unwrap_or_else(|| path.split('.').next().unwrap_or_default().into());
                    self.modules.insert(key, path);
                }
            }
        } else {
            let path = child(n, K::DottedName)
                .map(|x| spelling(&x))
                .unwrap_or_default();
            self.star |= tokens(n).iter().any(|t| t == "*");
            let mut work = children(n);
            while let Some(item) = work.pop() {
                if kind(&item) == K::ImportAlias
                    && let Some(t) = item.token_at_slot(0, text)
                {
                    let actual = t.text(text).to_owned();
                    let key = alias(&item).unwrap_or_else(|| actual.clone());
                    self.imports.insert(key, (path.clone(), actual));
                } else if kind(&item) == K::ImportAliasParen {
                    work.extend(children(&item));
                }
            }
        }
    }
}

fn field(n: &Node, receiver: Option<&str>, parameters: &[Parameter]) -> Option<(String, Field)> {
    let parts = children(n);
    let [lhs, tail] = parts.as_slice() else {
        return None;
    };
    let lhs = spelling(lhs);
    let name = if let Some(r) = receiver {
        lhs.strip_prefix(r)?.strip_prefix('.')?
    } else {
        &lhs
    };
    if !lignin_sem::driver::identifier(name) {
        return None;
    }
    let fields = children(tail);
    let annotated = tail
        .token_at_slot(0, text)
        .is_some_and(|t| t.text(text) == ":");
    let ty = if annotated {
        spelling(fields.first()?)
    } else {
        let rhs = spelling(fields.last()?);
        parameters
            .iter()
            .find(|p| p.name == rhs)
            .map(|p| p.ty.clone())
            .or_else(|| rhs.split_once('(').map(|p| p.0.into()))
            .unwrap_or_default()
    };
    let global = receiver.is_none()
        && (!annotated || ty.starts_with("ClassVar[") || ty.starts_with("typing.ClassVar["));
    Some((name.into(), Field { ty, global }))
}

fn class_decl(n: &Node) -> Class {
    let mut class = Class::default();
    if let Some(bases) = child(n, K::ArgList) {
        class.bases = children(&bases)
            .iter()
            .map(spelling)
            .filter(|s| !s.contains('='))
            .collect();
    }
    let mut work = children(n);
    while let Some(item) = work.pop() {
        match kind(&item) {
            K::FuncDef => {
                let method = name(&item);
                if method == "__init__" {
                    let parameters = params(&item);
                    if let Some(receiver) = parameters.first() {
                        let mut inner = children(&item);
                        while let Some(node) = inner.pop() {
                            match kind(&node) {
                                K::FuncDef | K::ClassDef | K::LambdaExpr => {}
                                K::AssignStmt => {
                                    if let Some((key, value)) =
                                        field(&node, Some(&receiver.name), &parameters)
                                    {
                                        class.fields.entry(key).or_insert(value);
                                    }
                                }
                                _ => inner.extend(children(&node)),
                            }
                        }
                    }
                }
                class.methods.insert(method);
            }
            K::AssignStmt => {
                if let Some((key, value)) = field(&item, None, &[]) {
                    class.fields.insert(key, value);
                }
            }
            K::ClassDef | K::LambdaExpr => {}
            _ => work.extend(children(&item)),
        }
    }
    class
}

impl Project {
    fn populate(&mut self, bodies: &mut [PythonBody<'_>]) {
        let mut receivers = Vec::new();
        for b in bodies.iter_mut() {
            let (mut sig, receiver) = describe(b);
            receivers.push(receiver);
            if let Some((_, class)) = self.classes.get(&sig.owner) {
                sig.fields = class.fields.clone().into();
            }
            b.info.signature = sig;
            let mut imports = Module::default();
            for (_, n) in b
                .nodes()
                .filter(|(_, n)| matches!(kind(n), K::ImportStmt | K::FromImportStmt))
            {
                imports.import(&n);
            }
            self.local_imports.insert(b.id, imports);
        }
        capture::attach(bodies, &mut receivers);
        for (body, receiver) in bodies.iter_mut().zip(receivers) {
            if let Some(name) = receiver {
                let sites = body
                    .nodes()
                    .filter_map(|(id, n)| {
                        (kind(&n) == K::NameExpr && spelling(&n) == name)
                            .then_some((id, ValueReceiver::Direct))
                    })
                    .collect::<BTreeMap<_, _>>();
                self.receivers.extend(sites.keys().map(|&id| (body.id, id)));
                body.info.context.operations.value_receivers = sites;
            }
            for (id, n) in body.nodes().filter(|(id, n)| {
                kind(n) == K::CallExpr && !body.info.context.value_calls.contains(id)
            }) {
                let Some(callee) = children(&n).into_iter().next() else {
                    continue;
                };
                if !matches!(kind(&callee), K::NameExpr | K::AttrExpr) {
                    continue;
                }
                let key = spelling(&callee);
                let alias = self.scopes(body.id).find_map(|s| s.imports.get(&key));
                if body.info.context.enclosing_functions.contains_key(&key) {
                    continue;
                }
                if let Some(owner) = self.class(body.id, &key) {
                    self.calls.insert((body.id, id), (id, owner));
                } else if let Some((path, actual)) = alias
                    && actual != &key
                    && let Some(local) = body.ast_ids.local_of(callee.green().node)
                {
                    let qualified = format!("{path}.{actual}");
                    self.calls.insert((body.id, id), (local, qualified));
                }
            }
        }
    }

    fn scopes(&self, id: CanonicalAstId) -> impl Iterator<Item = &Module> {
        self.local_imports
            .get(&id)
            .into_iter()
            .chain(self.files.get(&id.file))
    }

    // SourceIndex has file identities but no VFS paths. Intersect the exports
    // requested from a module and keep all compatible files for ambiguity checks.
    fn imported(&self, id: CanonicalAstId, path: &str, name: &str) -> Vec<FileId> {
        let required: Vec<_> = self
            .scopes(id)
            .flat_map(|m| m.imports.values())
            .filter(|(p, _)| p == path)
            .map(|(_, n)| n)
            .collect();
        self.files
            .iter()
            .filter(|(file, m)| {
                **file != id.file
                    && m.exports.contains(name)
                    && required.iter().all(|n| m.exports.contains(*n))
            })
            .map(|(f, _)| *f)
            .collect()
    }

    fn candidates(&self, id: CanonicalAstId, qualifier: Option<&str>, name: &str) -> Vec<FileId> {
        for scope in self.scopes(id) {
            if let Some(q) = qualifier {
                if let Some(path) = scope.modules.get(q) {
                    return self.imported(id, path, name);
                }
                if scope
                    .imports
                    .values()
                    .any(|(path, item)| path == q && item == name)
                {
                    return self.imported(id, q, name);
                }
            } else if let Some((path, actual)) = scope.imports.get(name) {
                return self.imported(id, path, actual);
            }
        }
        if qualifier.is_none() {
            if self
                .files
                .get(&id.file)
                .is_some_and(|m| m.exports.contains(name))
            {
                return vec![id.file];
            }
            if self.scopes(id).any(|s| s.star) {
                return self.imported(id, "*", name);
            }
        }
        vec![]
    }

    fn class(&self, id: CanonicalAstId, ty: &str) -> Option<String> {
        let ty = bare(ty);
        if self.classes.contains_key(ty) {
            return Some(ty.into());
        }
        let (qualifier, key) = ty
            .rsplit_once('.')
            .map_or((None, ty), |(q, k)| (Some(q), k));
        let actual = self
            .scopes(id)
            .find_map(|s| s.imports.get(key))
            .map_or(key, |(_, n)| n);
        let files = self.candidates(id, qualifier, key);
        let [file] = files.as_slice() else {
            return None;
        };
        let owner = format!("{}.{actual}", module(*file));
        self.classes.contains_key(&owner).then_some(owner)
    }

    fn declaring(&self, owner: String, key: &str) -> Option<String> {
        let mut work = vec![owner];
        let mut seen = BTreeSet::new();
        while let Some(current) = work.pop() {
            if !seen.insert(current.clone()) {
                continue;
            }
            let (file, class) = self.classes.get(&current)?;
            if class.fields.contains_key(key)
                || class.methods.contains(key)
                || current.rsplit('.').next() == Some(key)
            {
                return Some(current);
            }
            let id = CanonicalAstId::new(*file, BoundaryId::ROOT, lignin_base::LocalNodeIndex(0));
            work.extend(
                class
                    .bases
                    .iter()
                    .rev()
                    .filter_map(|base| self.class(id, base)),
            );
        }
        None
    }
}

impl SourceIndex for Project {
    fn collect(&mut self, file: FileId, tree: &LigninFileTree) {
        let mut scope = Module::default();
        let mut work = children(&Node::new_root(tree.live_root.clone()));
        while let Some(n) = work.pop() {
            match kind(&n) {
                K::FuncDef | K::ClassDef => {
                    let key = name(&n);
                    if kind(&n) == K::ClassDef {
                        self.classes
                            .insert(format!("{}.{key}", module(file)), (file, class_decl(&n)));
                    }
                    scope.exports.insert(key);
                }
                K::ImportStmt | K::FromImportStmt => scope.import(&n),
                K::AsyncStmt | K::DecoratedDef | K::BlockSuite | K::IfStmt | K::ElseClause => {
                    work.extend(children(&n))
                }
                _ => {}
            }
        }
        self.files.insert(file, scope);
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
        let inst = &ssa.instructions[&node];
        if self.receivers.contains(&(caller, site)) && matches!(inst.op, Op::Copy | Op::Receiver) {
            bindings
                .context
                .operations
                .value_receivers
                .insert(site, ValueReceiver::Direct);
            bindings
                .type_names
                .insert(site, ssa.signature.owner.clone());
        }
        match &inst.op {
            Op::Call { .. } if !ssa.cfg.local_calls.contains_key(&node) => {
                if let Some((local, owner)) = self.calls.get(&(caller, site)) {
                    bindings
                        .context
                        .static_members
                        .insert(*local, owner.clone());
                }
            }
            Op::FieldAddr(name) => {
                if let Some(ty) = ssa.type_name_in(inst.inputs[0], bindings)
                    && let Some(owner) =
                        self.class(caller, ty).and_then(|o| self.declaring(o, name))
                    && let Some((file, class)) = self.classes.get(&owner)
                    && let Some(field) = class.fields.get(name).filter(|f| !f.ty.is_empty())
                {
                    let scope = CanonicalAstId::new(
                        *file,
                        BoundaryId::ROOT,
                        lignin_base::LocalNodeIndex(0),
                    );
                    let ty = self
                        .class(scope, &field.ty)
                        .unwrap_or_else(|| field.ty.clone());
                    bindings.type_names.insert(site, ty);
                }
            }
            Op::Await => {
                if let Some(ty) = ssa.type_name_in(inst.inputs[0], bindings) {
                    bindings.type_names.insert(site, ty.to_owned());
                }
            }
            Op::IterationValue | Op::IndexAddr => {
                let mut value = inst.inputs[0];
                if let Definition::Instruction(start) = ssa.definitions[&value]
                    && matches!(ssa.instructions[&start].op, Op::IterationStart { .. })
                {
                    value = ssa.instructions[&start].inputs[0];
                }
                if let Some(ty) = ssa.type_name_in(value, bindings)
                    && let Some((_, element)) =
                        bare(ty).strip_suffix(']').and_then(|s| s.split_once('['))
                {
                    bindings.type_names.insert(site, element.into());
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
        if let Some(class) = ty.and_then(|t| self.class(caller, t)) {
            return MemberLookup {
                owners: self.declaring(class, name).into_iter().collect(),
                static_only: false,
            };
        }
        MemberLookup {
            owners: self
                .candidates(caller, ty, name)
                .into_iter()
                .map(module)
                .collect(),
            static_only: true,
        }
    }

    fn static_member(
        &self,
        caller: CanonicalAstId,
        qualifier: &str,
        name: &str,
        _: Provider<'_>,
    ) -> Option<String> {
        if let Some(owner) = self
            .class(caller, qualifier)
            .and_then(|o| self.declaring(o, name))
        {
            return self.classes[&owner]
                .1
                .fields
                .get(name)?
                .global
                .then_some(owner);
        }
        self.scopes(caller)
            .find_map(|s| s.modules.get(qualifier).cloned())
    }

    fn qualified_type(
        &self,
        scope: SignatureScope<'_>,
        ty: &str,
        _: Provider<'_>,
    ) -> Option<String> {
        (!ty.is_empty()).then(|| self.class(scope.body, ty).unwrap_or_else(|| ty.into()))
    }

    fn conversion(
        &self,
        caller: SignatureScope<'_>,
        actual: ArgumentType<'_>,
        callee: SignatureScope<'_>,
        formal: &str,
        provider: Provider<'_>,
    ) -> Option<ArgumentConversion> {
        // Python annotations guide lookup but never reject a runtime call.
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

pub(crate) fn prepare(file: FileId, tree: &LigninFileTree, bodies: &mut [PythonBody<'_>]) {
    let mut project = Project::default();
    project.collect(file, tree);
    project.populate(bodies);
    for body in bodies {
        body.info.context.static_members = project
            .calls
            .range((body.id, LocalNodeIndex(0))..=(body.id, LocalNodeIndex(u32::MAX)))
            .map(|(_, entry)| entry.clone())
            .collect();
    }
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
