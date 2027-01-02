//! C# source lookup in a single compilation. A namespace declaration owns
//! its using directives, even when other declarations have the same name.
use super::*;
use lignin_base::{BoundaryId, CanonicalAstId as Id, FileId, TextSize};
use lignin_sem::{
    BodyInfo,
    cfg::{MemberLookup, SignatureScope, SourceIndex},
    ssa::TypeRef,
};
use lignin_syntax::LigninFileTree;
use std::{collections::BTreeSet, sync::Arc};

#[derive(Default, Clone)]
pub(super) struct Imports {
    pub(super) namespaces: BTreeSet<String>,
    pub(super) statics: BTreeSet<String>,
    pub(super) aliases: BTreeMap<String, String>,
}

impl Imports {
    fn insert(&mut self, node: &Node) {
        let Some(path) = child(node, K::Type) else {
            return;
        };
        let path = spelling(&path);
        if let Some(alias) = token(node, 4) {
            self.aliases
                .entry(alias)
                .and_modify(|old| {
                    if *old != path {
                        old.clear();
                    }
                })
                .or_insert(path);
        } else if token(node, 2).as_deref() == Some("static") {
            self.statics.insert(path);
        } else {
            self.namespaces.insert(path);
        }
    }
}

#[derive(Default, Clone)]
pub(super) struct Scope {
    pub owner: String,
    pub metadata_owner: String,
    pub type_parameters: Vec<String>,
    pub(super) levels: Vec<(String, Imports)>,
}

impl Scope {
    fn namespace(&self) -> &str {
        self.levels.last().map_or("", |(ns, _)| ns)
    }

    fn enter(&mut self, name: &str) {
        for part in name.split('.') {
            self.levels
                .push((qualify(self.namespace(), part), Imports::default()));
        }
    }

    pub(super) fn types(&self) -> impl Iterator<Item = &str> {
        prefixes(&self.owner).take_while(|ty| *ty != self.namespace())
    }
}

pub(super) fn qualify(base: &str, name: &str) -> String {
    if base.is_empty() {
        name.to_owned()
    } else {
        format!("{base}.{name}")
    }
}

fn prefixes(name: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(name), |name| {
        (!name.is_empty()).then(|| name.rsplit_once('.').map_or("", |(prefix, _)| prefix))
    })
}

#[derive(Default)]
pub(super) struct Project {
    types: BTreeSet<String>,
    namespaces: BTreeSet<String>,
    /// Method names and whether any declaration can be inherited.
    members: BTreeMap<String, BTreeMap<String, bool>>,
    pub(super) shapes: BTreeMap<String, types::Declaration>,
    fields: BTreeMap<String, Fields>,
    global: Imports,
    files: BTreeMap<FileId, Scopes>,
    scopes: BTreeMap<Id, Arc<Scope>>,
    pub constants: BTreeMap<String, (Arc<Scope>, Node)>,
}

#[derive(Default)]
struct Scopes {
    types: BTreeMap<TextSize, Arc<Scope>>,
    entry: Arc<Scope>,
}

impl Project {
    fn declarations(&mut self, node: &Node, mut scope: Scope, scopes: &mut Scopes) {
        if scope.levels.is_empty() {
            scope.enter("");
        }
        let owner = (kind(node) == K::TypeBody).then(|| Arc::new(scope.clone()));
        for item in children(node) {
            match kind(&item) {
                K::UsingDirective => {
                    let imports = if token(&item, 0).is_some() {
                        &mut self.global
                    } else {
                        &mut scope.levels.last_mut().unwrap().1
                    };
                    imports.insert(&item);
                }
                K::NamespaceDecl => {
                    let Some(ns) = ast::NamespaceDecl::cast(item) else {
                        continue;
                    };
                    let (Ok(name), Ok(body)) = (ns.name(), ns.body()) else {
                        continue;
                    };
                    let name = spelling(name.syntax());
                    let mut nested = scope.clone();
                    nested.enter(&name);
                    self.namespaces
                        .extend(prefixes(nested.namespace()).map(str::to_owned));
                    if let Some(block) = child(body.syntax(), K::NamespaceBody) {
                        self.declarations(&block, nested, scopes);
                    } else if token(body.syntax(), 0).as_deref() == Some(";") {
                        scope = nested;
                    }
                }
                K::TypeDecl => {
                    let Some(decl) = ast::TypeDecl::cast(item).and_then(|d| d.value().ok()) else {
                        continue;
                    };
                    let ty = decl.syntax();
                    let slot = if matches!(kind(ty), K::RecordDecl | K::DelegateDecl) {
                        2
                    } else {
                        1
                    };
                    let Some(name) = token(ty, slot) else {
                        continue;
                    };
                    let mut nested = scope.clone();
                    let parent = if scope.owner.is_empty() {
                        scope.namespace()
                    } else {
                        &scope.owner
                    };
                    nested.owner = qualify(parent, &name);
                    self.types.insert(nested.owner.clone());
                    types::collect(self, &mut nested, ty);
                    scopes
                        .types
                        .insert(ty.text_range().start(), Arc::new(nested.clone()));
                    if let Some(body) = child(ty, K::TypeBody) {
                        self.declarations(&body, nested, scopes);
                    }
                }
                K::MemberDecl => {
                    if let Some(owner) = &owner
                        && let Some(ty) = self.shapes.get_mut(&scope.metadata_owner)
                    {
                        ty.member(owner, &item);
                        let fields = self.fields.entry(scope.owner.clone()).or_default();
                        fields_of(&item, |name, field| {
                            ty.field(owner, &item, &name, &field);
                            Arc::make_mut(fields).insert(name, field);
                        });
                    }
                    if let Some(method) =
                        child(&item, K::MethodDecl).and_then(ast::MethodDecl::cast)
                        && let Ok(name) = method.name()
                    {
                        let inherited = [K::KwPublic, K::KwInternal, K::KwProtected]
                            .into_iter()
                            .any(|modifier| has_modifier(&item, modifier));
                        self.members
                            .entry(scope.owner.clone())
                            .or_default()
                            .entry(name.text(text).to_owned())
                            .and_modify(|visible| *visible |= inherited)
                            .or_insert(inherited);
                    }
                    if has_modifier(&item, K::KwConst)
                        && let Some(vars) =
                            child(&item, K::FieldDecl).and_then(|f| child(&f, K::FieldDeclarators))
                    {
                        let owner = Arc::new(scope.clone());
                        for var in children(&vars)
                            .into_iter()
                            .filter_map(ast::FieldVariable::cast)
                        {
                            if let (Ok(name), Some(value)) =
                                (var.name(), var.initializer().and_then(|i| i.value().ok()))
                            {
                                let key = qualify(&scope.owner, name.text(text));
                                self.constants.insert(key, (owner.clone(), syntax(value)));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if kind(node) == K::CompilationUnit {
            scope.owner = "Program".into();
            scopes.entry = Arc::new(scope);
        }
    }

    fn scope_of(node: &Node, scopes: &Scopes) -> Arc<Scope> {
        let mut current = Some(node.clone());
        while let Some(n) = current {
            if matches!(
                kind(&n),
                K::ClassDecl | K::StructDecl | K::RecordDecl | K::InterfaceDecl
            ) && let Some(scope) = scopes.types.get(&n.text_range().start())
            {
                return scope.clone();
            }
            current = n.parent();
        }
        scopes.entry.clone()
    }

    pub fn enclosing(node: &Node) -> (Self, Arc<Scope>) {
        let mut root = node.clone();
        while let Some(p) = root.parent() {
            root = p;
        }
        let mut project = Self::default();
        let mut scopes = Scopes::default();
        project.declarations(&root, Scope::default(), &mut scopes);
        (project, Self::scope_of(node, &scopes))
    }

    fn known(&self, name: &str) -> bool {
        self.types.contains(name)
            || self.namespaces.contains(name)
            || matches!(
                name,
                "System"
                    | "System.Diagnostics"
                    | "System.Diagnostics.Debug"
                    | "System.Diagnostics.Trace"
                    | "System.Diagnostics.ConditionalAttribute"
            )
    }

    /// The right side of a using directive sees aliases from enclosing
    /// scopes. Peer directives cannot refer to one another.
    pub(super) fn import_path(&self, scope: &Scope, level: usize, path: &str) -> Option<String> {
        if let Some(path) = path.strip_prefix("global::") {
            return Some(path.to_owned());
        }
        let alias = path.split_once("::");
        let head = alias.map_or_else(|| path.split('.').next().unwrap(), |(name, _)| name);
        for i in (0..=level).rev() {
            let (ns, imports) = &scope.levels[i];
            let direct = alias.is_none() && self.known(&qualify(ns, head));
            if i < level {
                let mut aliases = self
                    .imports(ns, imports)
                    .filter_map(|u| u.aliases.get(head));
                if let Some(target) = aliases.next() {
                    if direct || target.is_empty() || aliases.next().is_some() {
                        return None;
                    }
                    let prefix = self.import_path(scope, i, target)?;
                    return Some(match alias {
                        Some((_, rest)) => qualify(&prefix, rest),
                        None => format!("{prefix}{}", &path[head.len()..]),
                    });
                }
            }
            if direct {
                return Some(qualify(ns, path));
            }
        }
        None
    }

    pub(super) fn imports<'a>(
        &'a self,
        ns: &str,
        local: &'a Imports,
    ) -> impl Iterator<Item = &'a Imports> {
        std::iter::once(local).chain(ns.is_empty().then_some(&self.global))
    }

    pub fn lookup(&self, scope: &Scope, name: &str) -> Option<String> {
        if let Some(global) = name
            .strip_prefix("global::")
            .or_else(|| name.strip_prefix("global."))
        {
            return Some(global.to_owned());
        }
        let head = name.split('.').next()?;
        let suffix = &name[head.len()..];
        for ty in scope.types() {
            if self.types.contains(&qualify(ty, head)) {
                return Some(qualify(ty, name));
            }
        }
        for (level, (ns, imports)) in scope.levels.iter().enumerate().rev() {
            let direct = self.known(&qualify(ns, head));
            let mut aliases = self
                .imports(ns, imports)
                .filter_map(|i| i.aliases.get(head));
            if let Some(path) = aliases.next() {
                if direct || path.is_empty() || aliases.next().is_some() {
                    return None;
                }
                return Some(format!("{}{suffix}", self.import_path(scope, level, path)?));
            }
            if direct {
                return Some(qualify(ns, name));
            }
            let mut selected = None;
            for using in self.imports(ns, imports) {
                for path in using.namespaces.iter().chain(&using.statics) {
                    let Some(prefix) = self.import_path(scope, level, path) else {
                        continue;
                    };
                    let candidate = qualify(&prefix, head);
                    if !self.known(&candidate) || self.namespaces.contains(&candidate) {
                        continue;
                    }
                    if selected.as_ref().is_some_and(|s| *s != candidate) {
                        return None;
                    }
                    selected = Some(candidate);
                }
            }
            if let Some(ty) = selected {
                return Some(format!("{ty}{suffix}"));
            }
        }
        None
    }

    pub(super) fn declares(&self, owner: &str, name: &str) -> bool {
        self.members
            .get(owner)
            .is_some_and(|m| m.contains_key(name))
            || self
                .fields
                .get(owner)
                .is_some_and(|fields| fields.contains_key(name))
    }

    fn inherited(&self, types: &types::Types<'_>, ty: TypeRef, name: &str) -> Option<String> {
        types.classes(ty).skip(1).find_map(|(base, _)| {
            let owner = &self.shapes.get(&base)?.scope.owner;
            self.members.get(owner)?.get(name)?.then(|| owner.clone())
        })
    }

    pub fn unqualified(
        &self,
        scope: &Scope,
        name: &str,
        provider: Option<&dyn lignin_sem::flow::ExternalSummaryProvider>,
    ) -> MemberLookup {
        let types = types::Types {
            project: self,
            provider,
        };
        for (index, (owner, definition)) in scope
            .types()
            .zip(prefixes(&scope.metadata_owner))
            .enumerate()
        {
            let ty = TypeRef::Named(
                definition.into(),
                (0..scope.type_parameters.len())
                    .map(TypeRef::Parameter)
                    .collect(),
            );
            if let Some(owner) = self
                .declares(owner, name)
                .then(|| owner.to_owned())
                .or_else(|| self.inherited(&types, ty, name))
            {
                return MemberLookup {
                    owners: vec![owner],
                    static_only: index != 0,
                };
            }
        }
        for (level, (ns, imports)) in scope.levels.iter().enumerate().rev() {
            let owners: BTreeSet<_> = self
                .imports(ns, imports)
                .flat_map(|i| &i.statics)
                .filter_map(|path| self.import_path(scope, level, path))
                .filter(|ty| {
                    self.declares(ty, name) || conditional::framework_symbol(ty, name).is_some()
                })
                .collect();
            if !owners.is_empty() {
                return MemberLookup {
                    owners: owners.into_iter().collect(),
                    static_only: true,
                };
            }
        }
        MemberLookup::default()
    }

    pub fn framework(&self, owner: &str) -> bool {
        !self.types.contains(owner)
    }
}

impl types::Types<'_> {
    fn signature_type(&self, scope: SignatureScope<'_>, spelling: &str) -> Option<TypeRef> {
        let declaration = self.project.scopes.get(&scope.body)?;
        let ty = self.parse(declaration, spelling)?;
        let Some((caller, receiver)) = scope.receiver else {
            return Some(ty);
        };
        if types::closed(&ty) {
            return Some(ty);
        }
        let receiver = self.parse(self.project.scopes.get(&caller)?, receiver)?;
        let arguments = self.hierarchy(&receiver).find_map(|base| match base {
            TypeRef::Named(name, arguments) if name == declaration.metadata_owner => {
                Some(arguments)
            }
            _ => None,
        })?;
        ty.substitute(&arguments)
    }
}

impl SourceIndex for Project {
    fn collect(&mut self, file: FileId, tree: &LigninFileTree) {
        let mut scopes = Scopes::default();
        self.declarations(
            &Node::new_root(tree.live_root.clone()),
            Scope::default(),
            &mut scopes,
        );
        self.files.insert(file, scopes);
    }

    fn signatures(
        &mut self,
        file: FileId,
        tree: &LigninFileTree,
        symbols: Option<&BTreeSet<String>>,
    ) -> BTreeMap<BoundaryId, BodyInfo> {
        let scopes = self.files.remove(&file).expect("file declarations");
        let bodies = crate::executable_bodies(file, tree)
            .into_iter()
            .map(|body| {
                let scope = Self::scope_of(&body.syntax, &scopes);
                let mut signature = describe(&body.syntax, Some(&scope.owner));
                if let Some(fields) = self.fields.get(&signature.owner) {
                    signature.fields = fields.clone();
                }
                if let Some(member) = conditional::attributed_method(&body.syntax) {
                    signature.conditional_symbols = conditional::attributes(self, &scope, &member);
                }
                let context = body_context(&body, &signature, symbols, Some((self, &scope)));
                self.scopes.insert(body.id, scope);
                (body.id.boundary, BodyInfo { signature, context })
            })
            .collect();
        // Constant expression nodes retain their file trees. Call binding
        // needs only names once every method's attributes have been evaluated.
        if self.files.is_empty() {
            self.constants.clear();
        }
        bodies
    }

    fn bind_operation(
        &self,
        caller: Id,
        ssa: &lignin_sem::ssa::SsaBody,
        node: lignin_sem::CfgNodeId,
        bindings: &mut lignin_sem::ssa::Bindings,
        provider: Option<&dyn lignin_sem::flow::ExternalSummaryProvider>,
    ) {
        types::Types {
            project: self,
            provider,
        }
        .bind(&self.scopes[&caller], ssa, node, bindings)
    }

    fn owners(
        &self,
        caller: Id,
        ty: Option<&str>,
        name: &str,
        provider: Option<&dyn lignin_sem::flow::ExternalSummaryProvider>,
    ) -> MemberLookup {
        let scope = &self.scopes[&caller];
        let Some(ty) = ty else {
            return self.unqualified(scope, name, provider);
        };
        let types = types::Types {
            project: self,
            provider,
        };
        let owner = if let Some(ty) = types.parse(scope, ty)
            && let TypeRef::Named(definition, _) = &ty
            && let Some(decl) = self.shapes.get(definition)
        {
            let owner = &decl.scope.owner;
            if self.declares(owner, name) {
                Some(owner.clone())
            } else {
                Some(
                    self.inherited(&types, ty, name)
                        .unwrap_or_else(|| owner.clone()),
                )
            }
        } else if ty == scope.owner {
            Some(ty.to_owned())
        } else {
            self.lookup(scope, ty)
        };
        MemberLookup {
            owners: owner.into_iter().collect(),
            static_only: false,
        }
    }

    fn static_member(
        &self,
        caller: Id,
        qualifier: &str,
        name: &str,
        provider: Option<&dyn lignin_sem::flow::ExternalSummaryProvider>,
    ) -> Option<String> {
        let scope = &self.scopes[&caller];
        if let Some(owner) = self.lookup(scope, qualifier)
            && self.types.contains(&owner)
        {
            return self.fields.get(&owner)?.get(name)?.global.then_some(owner);
        }
        let types = types::Types {
            project: self,
            provider,
        };
        let ty = types.parse(scope, qualifier)?;
        let lignin_sem::ssa::TypeRef::Named(owner, _) = &ty else {
            return None;
        };
        if let Some(declaration) = self.shapes.get(owner) {
            if !self.fields.get(&declaration.scope.owner)?.get(name)?.global {
                return None;
            }
        } else {
            types.metadata(owner)?;
        }
        // Static fields belong to the constructed type. Separate closed
        // instantiations of one declaration have different storage.
        Some(types::display(&ty))
    }

    fn qualified_type(
        &self,
        scope: SignatureScope<'_>,
        ty: &str,
        provider: Option<&dyn lignin_sem::flow::ExternalSummaryProvider>,
    ) -> Option<String> {
        let types = types::Types {
            project: self,
            provider,
        };
        let ty = types.signature_type(scope, ty)?;
        types::closed(&ty).then(|| format!("global::{}", types::display(&ty)))
    }

    fn conversion(
        &self,
        caller: SignatureScope<'_>,
        actual: lignin_sem::cfg::ArgumentType<'_>,
        callee: SignatureScope<'_>,
        formal: &str,
        provider: Option<&dyn lignin_sem::flow::ExternalSummaryProvider>,
    ) -> Option<lignin_sem::cfg::ArgumentConversion> {
        use lignin_sem::{
            cfg::{ArgumentConversion::*, ArgumentType},
            ssa::TypeRef,
        };
        let types = types::Types {
            project: self,
            provider,
        };
        let formal_ty = types.signature_type(callee, formal);
        let actual = match actual {
            ArgumentType::Null => {
                return (!formal_ty
                    .as_ref()
                    .is_some_and(|ty| types.non_nullable_value(ty)))
                .then_some(Implicit);
            }
            ArgumentType::Named("[]") => return formal.ends_with("[]").then_some(Implicit),
            ArgumentType::Named(name) => name,
        };
        let actual_ty = types.signature_type(caller, actual);
        match (actual_ty, formal_ty) {
            (Some(from), Some(to)) if from == to => Some(Identity),
            (Some(from), Some(to))
                if matches!(&to, TypeRef::Named(name, _) if name == "System.Object")
                    || types.hierarchy(&from).any(|ty| ty == to) =>
            {
                Some(Implicit)
            }
            (None, None) if actual == formal => Some(Identity),
            _ => None,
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
