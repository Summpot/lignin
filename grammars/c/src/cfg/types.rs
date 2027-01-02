use super::*;
use lignin_sem::{Capture, CaptureRoot, Closure};
use std::cell::RefCell;

pub(crate) fn base_type(n: &Node) -> String {
    let Some(ty) = slot(n, 2) else {
        return String::new();
    };
    if let Some(record) = ast::RecordDecl::cast(ty.clone()) {
        return record
            .name()
            .map(|t| t.text(text).to_owned())
            .unwrap_or_default();
    }
    tokens(&ty)
        .into_iter()
        .filter(|t| !matches!(t.as_str(), "const" | "volatile" | "restrict" | "typename"))
        .collect()
}

pub(crate) fn declared_type(base: &str, n: &Node) -> String {
    let mut ty = base.to_owned();
    for part in children(n) {
        match kind(&part) {
            K::Pointer => ty.push_str(&token(&part, 0).unwrap_or_else(|| "*".into())),
            K::GroupedDeclarator | K::GroupedParam | K::GroupedAbstract => {
                let inner = child(&part, K::Declarator).unwrap_or(part);
                ty = declared_type(&ty, &inner);
            }
            K::GroupedAlias => {
                if let Some(inner) = child(&part, K::AliasDeclarator) {
                    ty = declared_type(&ty, &inner);
                }
            }
            K::ArraySuffix => ty.push_str("[]"),
            K::FunctionSuffix => ty.push_str("()"),
            _ => {}
        }
    }
    ty
}

pub(crate) fn variable(n: &Node) -> Option<Node> {
    match kind(n) {
        K::Variable => Some(n.clone()),
        K::GroupedDeclarator => variable(&child(n, K::Declarator)?),
        _ => children(n)
            .into_iter()
            .find(|c| matches!(kind(c), K::Variable | K::GroupedDeclarator))
            .and_then(|v| variable(&v)),
    }
}

pub(crate) fn declarators(n: &Node) -> Vec<(Node, Node, String)> {
    let Some(ty) = child(n, K::Type) else {
        return vec![];
    };
    let base = base_type(&ty);
    let list = child(n, K::Declarators).unwrap_or_else(|| n.clone());
    children(&list)
        .into_iter()
        .filter(|d| matches!(kind(d), K::InitDeclarator | K::Field))
        .filter_map(|d| {
            let decl = if kind(&d) == K::Field {
                child(&d, K::Declarator)?
            } else {
                slot(&d, 0)?
            };
            Some((d, variable(&decl)?, declared_type(&base, &decl)))
        })
        .collect()
}

pub(crate) fn scalar(ty: &str) -> bool {
    let ty = ty
        .trim_end_matches('&')
        .trim_start_matches("unsigned")
        .trim_start_matches("signed");
    matches!(
        ty,
        "" | "auto"
            | "void"
            | "bool"
            | "_Bool"
            | "char"
            | "short"
            | "shortint"
            | "int"
            | "long"
            | "longint"
            | "longlong"
            | "longlongint"
            | "float"
            | "double"
            | "longdouble"
            | "wchar_t"
            | "size_t"
            | "ptrdiff_t"
    ) || ty.ends_with("_t")
}
pub(crate) fn pointer(ty: &str) -> bool {
    let ty = ty.trim_end_matches('&');
    ty.ends_with('*') || ty.ends_with("()") || ty.ends_with("[]")
}
pub(crate) fn parameter_mode(ty: &str) -> ArgumentMode {
    if ty.ends_with("**") || ty.ends_with("*&") {
        ArgumentMode::Ref
    } else {
        ArgumentMode::Value
    }
}
pub(crate) fn pointee(ty: &str) -> Option<&str> {
    let ty = ty.trim_end_matches('&');
    ty.strip_suffix('*')
        .or_else(|| ty.strip_suffix("[]"))
        .or_else(|| Language::payload(ty))
}
pub(crate) fn literal(s: &str, as_pointer: bool) -> Constant {
    match s {
        "NULL" | "nullptr" | "__null" => Constant::Null,
        "true" | "false" => Constant::Bool(s == "true"),
        _ => {
            let raw = s.trim_end_matches(['u', 'U', 'L', 'l']).replace('\'', "");
            let value = if let Some(hex) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X"))
            {
                i64::from_str_radix(hex, 16)
            } else if let Some(bits) = raw.strip_prefix("0b").or_else(|| raw.strip_prefix("0B")) {
                i64::from_str_radix(bits, 2)
            } else if raw.starts_with('0') && raw.len() > 1 {
                i64::from_str_radix(&raw, 8)
            } else {
                raw.parse()
            };
            match value {
                Ok(0) if as_pointer => Constant::Null,
                Ok(i) => Constant::Int(i),
                Err(_) => Constant::Other(s.to_owned()),
            }
        }
    }
}

/// A detached block has no parent declarator. Keep the lexical inputs
/// grouped by declared type in its enclosing environment, as in Go. The
/// empty name denotes the return slot. Call and argument sites use their
/// boundary-local identities so overloads cannot overwrite one another.
/// A positional aggregate initializer also names the corresponding field.
pub(crate) fn environment(ctx: &mut CfgContext, body: BoundaryId, name: String, ty: &str) {
    let group = ctx
        .enclosing_functions
        .entry(format!(":{ty}"))
        .or_insert_with(|| Closure {
            body,
            captures: Vec::new(),
            may_invoke: false,
        });
    group.captures.push(Capture {
        root: CaptureRoot::Variable {
            name,
            local_only: false,
        },
        writes: Default::default(),
        invokes: Default::default(),
    });
}

#[derive(Default)]
pub(crate) struct Lower {
    pub(crate) inputs: BTreeMap<String, String>,
    expected_types: BTreeMap<lignin_base::LocalNodeIndex, String>,
    pub(super) initializers: BTreeMap<lignin_base::LocalNodeIndex, String>,
    pub(super) outputs: BTreeMap<CfgPlace, CfgPlace>,
    // Declaration identity, rather than spelling, distinguishes shadowed locals.
    pub(crate) types: RefCell<BTreeMap<CfgPlace, String>>,
}

impl Lower {
    pub(super) fn new(cfg: &CfgBuilder<'_>) -> Self {
        let mut lower = Self::default();
        for (key, env) in &cfg.context.enclosing_functions {
            if let Some(ty) = key.strip_prefix(':') {
                for input in &env.captures {
                    if let CaptureRoot::Variable { name, .. } = &input.root {
                        if let Some(site) = name.strip_prefix('#') {
                            let (id, field) = site.split_once('.').unzip();
                            if let Ok(index) = id.unwrap_or(site).parse() {
                                let id = lignin_base::LocalNodeIndex(index);
                                lower.expected_types.insert(id, ty.to_owned());
                                if let Some(field) = field {
                                    lower.initializers.insert(id, field.to_owned());
                                }
                            }
                        } else {
                            lower.inputs.insert(name.clone(), ty.to_owned());
                        }
                    }
                }
            }
        }
        lower
    }

    pub(super) fn expected_type(&self, cfg: &CfgBuilder<'_>, n: &Node) -> Option<&str> {
        self.expected_types.get(&cfg.local(n)?).map(String::as_str)
    }

    pub(super) fn enter(&mut self, cfg: &mut CfgBuilder<'_>, root: &Node) {
        // A reassignable pointer parameter starts in its argument slot, but
        // can subsequently select local storage, including on a backedge.
        let mut rebound = BTreeSet::new();
        if self.inputs.values().any(|ty| pointer(ty)) {
            let mut work = vec![root.clone()];
            while let Some(n) = work.pop() {
                if kind(&n) == K::AssignmentExpr
                    && let Some(lhs) = slot(&n, 0)
                    && kind(&lhs) == K::NameExpr
                {
                    rebound.insert(spelling(&lhs));
                }
                if !Language::is_function(&n) {
                    work.extend(children(&n));
                }
            }
        }
        // A reference to a pointer still has a nullable pointer payload.
        for (name, ty) in &self.inputs {
            if !name.is_empty() && ty.ends_with("**") && !rebound.contains(name) {
                // Preserve the address as a value parameter. The outgoing
                // SSA slot models the pointee, initially unknown, and is
                // updated only by a store through the original address.
                let output = cfg.place(name.clone());
                let address = cfg.declare(root, name.clone());
                typed(
                    cfg,
                    root,
                    Inst::new(Op::Copy, [V::Local(output.clone())]).bind(address.clone()),
                    ty,
                );
                cfg.assign(root, output.clone(), V::Unknown);
                self.outputs.insert(address, output);
            } else if pointer(ty) && !ty.ends_with('&') && rebound.contains(name) {
                let source = cfg.place(name.clone());
                let p = cfg.declare_reference(root, name.clone());
                self.types.borrow_mut().insert(p.clone(), ty.clone());
                typed(
                    cfg,
                    root,
                    Inst::new(Op::Copy, [V::Local(source)]).bind(p),
                    ty,
                );
            }
            if !name.is_empty()
                && !pointer(ty)
                && Language::payload(ty).is_none()
                && (ty.ends_with('&') || !scalar(ty))
            {
                let value = V::Local(cfg.place(name.clone()));
                let present = cfg.value(root, Op::Unary(Unary::Present), [value]);
                if let Some(test) = cfg.emit(root, Inst::new(Op::Branch, [present])) {
                    let next = cfg.node(None);
                    cfg.branch(test, next, Branch::True);
                    cfg.resume(next);
                }
            }
        }
    }

    pub(crate) fn name_type(&self, cfg: &CfgBuilder<'_>, name: &str) -> String {
        let p = cfg.place(name.into());
        self.types
            .borrow()
            .get(&p)
            .cloned()
            .or_else(|| cfg.context.captures.get(name).and_then(|c| c.ty.clone()))
            .or_else(|| self.inputs.get(name).cloned())
            .unwrap_or_default()
    }

    pub(crate) fn ty(&self, cfg: &CfgBuilder<'_>, n: &Node) -> String {
        if matches!(kind(n), K::MemberExpr | K::IndexExpr)
            && let Some(element) = cfg
                .local(n)
                .and_then(|i| cfg.context.operations.elements.get(&i))
        {
            return element.name.clone();
        }
        match kind(n) {
            K::NameExpr => self.name_type(cfg, &spelling(n)),
            K::ExprList | K::ParenExpr | K::InitItem => children(n)
                .last()
                .map(|v| self.ty(cfg, v))
                .unwrap_or_default(),
            K::LiteralExpr => match spelling(n).as_str() {
                "nullptr" => "void*",
                "true" | "false" => "bool",
                _ => "int",
            }
            .into(),
            K::StringExpr => "char*".into(),
            K::CastExpr => child(n, K::TypeRef)
                .map(|v| spelling(&v))
                .unwrap_or_default(),
            K::IndexExpr | K::UnaryExpr => {
                let Some(arg) = slot(n, usize::from(kind(n) == K::UnaryExpr)) else {
                    return String::new();
                };
                let ty = self.ty(cfg, &arg);
                match token(n, 0).as_deref() {
                    Some("&") => format!("{ty}*"),
                    Some("!") => "bool".into(),
                    Some("*") | None => pointee(&ty).unwrap_or_default().into(),
                    _ => ty,
                }
            }
            K::AssignmentExpr => slot(n, 0).map(|v| self.ty(cfg, &v)).unwrap_or_default(),
            K::CallExpr => slot(n, 0)
                .map(|c| {
                    let name = spelling(&c);
                    if matches!(name.as_str(), "malloc" | "calloc" | "realloc" | "fopen") {
                        return "void*".to_owned();
                    }
                    self.expected_type(cfg, n)
                        .map(str::to_owned)
                        .unwrap_or_else(|| Language::call_type(self, cfg, &c))
                })
                .unwrap_or_default(),
            _ => Language::expression_type(n),
        }
    }
}
