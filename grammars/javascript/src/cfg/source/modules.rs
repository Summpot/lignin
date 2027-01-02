use super::*;

/// A module owns its local declarations. Only explicit ES exports participate
/// in imports. Retain the original name even through a local export alias.
#[derive(Default)]
pub(super) struct Module {
    pub(super) locals: BTreeSet<String>,
    exports: BTreeMap<String, String>,
    imports: BTreeMap<String, (String, String)>,
    namespaces: BTreeMap<String, String>,
    pub(super) objects: BTreeMap<String, String>,
}

fn specifiers(n: &Node) -> Vec<(String, String)> {
    children(n)
        .iter()
        .filter(|x| kind(x) == K::ImportName)
        .filter_map(|x| {
            let words = tokens(x);
            let key = ast::ImportName::cast(x.clone())?.name().ok()?;
            Some((
                unquote(&spelling(key.syntax())).into(),
                unquote(words.last()?).into(),
            ))
        })
        .collect()
}

impl Module {
    fn import(&mut self, n: &Node) {
        let Some(decl) = ast::ImportDecl::cast(n.clone()) else {
            return;
        };
        let (Ok(path), Some(clause)) = (decl.path(), decl.clause()) else {
            return;
        };
        let path = unquote(path.text(text)).to_owned();
        if let Some(name) = token(clause.syntax(), 0) {
            self.imports.insert(name, (path.clone(), "default".into()));
        }
        for item in children(clause.syntax()) {
            if kind(&item) == K::NamespaceImport
                && let Some(alias) = token(&item, 2)
            {
                self.namespaces.insert(alias, path.clone());
            }
            for (key, alias) in specifiers(&item) {
                self.imports.insert(alias, (path.clone(), key));
            }
        }
    }

    fn declare(&mut self, key: String, export: bool, default: bool) {
        if key.is_empty() {
            return;
        }
        self.locals.insert(key.clone());
        if export {
            self.exports.insert(
                if default {
                    "default".into()
                } else {
                    key.clone()
                },
                key,
            );
        }
    }

    fn visit(&mut self, n: &Node, export: bool, default: bool) {
        match kind(n) {
            K::ImportDecl => self.import(n),
            K::ExportDecl => {
                for item in children(n) {
                    self.visit(&item, true, has_token(n, "default"));
                }
            }
            K::VarDecl | K::ConstBindings | K::VarBindings | K::Bindings | K::DecoratedDecl => {
                for item in children(n) {
                    self.visit(&item, export, default);
                }
            }
            K::Binding | K::ConstBinding if let Some(key) = bound_name(n) => {
                self.declare(key, export, default)
            }
            K::NamedImports if export => {
                for (key, alias) in specifiers(n) {
                    self.exports.insert(alias, key);
                }
            }
            K::ExprStmt | K::ExprList if default => {
                if let Some(item) = first(n) {
                    self.visit(&item, export, default);
                }
            }
            K::FuncDecl | K::FunctionExpr | K::ArrowExpr | K::ClassDecl | K::ClassExpr => {
                self.declare(declaration_name(n), export, default)
            }
            K::NameExpr if default => {
                self.exports.insert("default".into(), spelling(n));
            }
            _ if tag(n) == "ExportList" => {
                for item in children(n) {
                    self.visit(&item, export, default);
                }
            }
            _ => {}
        }
    }
}

impl Project {
    pub(super) fn collect_module(&mut self, file: FileId, tree: &LigninFileTree) {
        let mut m = Module::default();
        for n in children(&Node::new_root(tree.live_root.clone())) {
            m.visit(&n, false, false);
        }
        let mut pending = children(&Node::new_root(tree.live_root.clone()));
        while let Some(n) = pending.pop() {
            if matches!(kind(&n), K::ClassDecl | K::ClassExpr) {
                let key = declaration_name(&n);
                self.classes
                    .insert(format!("{}.{key}", module(file)), (file, class(&n)));
            }
            pending.extend(children(&n));
        }
        self.files.insert(file, m);
    }

    // SourceIndex receives file IDs and trees, without VFS paths. Intersect
    // every requested export for this specifier. Never break ties by file order.
    pub(super) fn imported(
        &self,
        file: FileId,
        qualifier: Option<&str>,
        key: &str,
    ) -> Option<(FileId, String)> {
        let scope = self.files.get(&file)?;
        let (path, name) = if let Some(q) = qualifier {
            (scope.namespaces.get(q)?, key)
        } else {
            let (path, name) = scope.imports.get(key)?;
            (path, name.as_str())
        };
        let mut matches = self.files.iter().filter_map(|(&id, m)| {
            if id == file
                || !scope
                    .imports
                    .values()
                    .filter(|(p, _)| p == path)
                    .all(|(_, k)| m.exports.contains_key(k))
            {
                return None;
            }
            Some((id, m.exports.get(name)?.clone()))
        });
        let result = matches.next()?;
        matches.next().is_none().then_some(result)
    }

    pub(super) fn class_name(&self, file: FileId, ty: &str) -> Option<String> {
        let ty = bare(ty);
        if self.classes.contains_key(ty) {
            return Some(ty.into());
        }
        let (q, key) = ty
            .rsplit_once('.')
            .map_or((None, ty), |(q, key)| (Some(q), key));
        let (owner, name) = self
            .imported(file, q, key)
            .unwrap_or_else(|| (file, ty.to_owned()));
        if let Some(obj) = self.files.get(&owner)?.objects.get(&name) {
            return Some(obj.clone());
        }
        let class = format!("{}.{name}", module(owner));
        self.classes.contains_key(&class).then_some(class)
    }

    pub(super) fn declaring(&self, mut owner: String, key: &str) -> Option<String> {
        let mut seen = BTreeSet::new();
        while seen.insert(owner.clone()) {
            let (file, class) = self.classes.get(&owner)?;
            if class.fields.contains_key(key)
                || class.methods.contains(key)
                || owner.rsplit('.').next() == Some(key)
            {
                return Some(owner);
            }
            owner = self.class_name(*file, class.base.as_deref()?)?;
        }
        None
    }
}
