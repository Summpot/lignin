//! Resolve source and assembly types in their declaring scopes, preserving
//! generic arguments along each inheritance edge.
mod bind;

use super::{
    source::{Project, Scope, qualify},
    *,
};
use lignin_sem::{
    flow::ExternalSummaryProvider,
    ssa::{MemberForm, TypeRef, TypeShape},
};
use std::{collections::BTreeSet, sync::Arc};

// Different parts of a partial type can import different aliases. Resolve
// each signature in the scope of the declaration that supplied it.
struct Declared<T> {
    scope: Arc<Scope>,
    value: T,
}

impl<T> Declared<T> {
    fn new(scope: &Arc<Scope>, value: T) -> Self {
        Self {
            scope: scope.clone(),
            value,
        }
    }
}

struct Member {
    public: bool,
    is_static: bool,
    form: MemberForm,
    result: String,
}

pub(super) struct Declaration {
    pub(super) scope: Scope,
    pub(super) value_type: bool,
    interface: bool,
    members: BTreeMap<String, Vec<Declared<Member>>>,
    operators: BTreeMap<String, Vec<Declared<[String; 2]>>>,
    bases: Vec<Declared<String>>,
}

pub(super) fn collect(project: &mut Project, scope: &mut Scope, ty: &Node) {
    let params = child(ty, K::TypeParams)
        .into_iter()
        .flat_map(|list| children(&list))
        .filter_map(ast::TypeParam::cast)
        .filter_map(|p| p.name().ok().map(|name| name.text(text).to_owned()))
        .collect::<Vec<_>>();
    let mut name = if scope.metadata_owner.is_empty() {
        scope.owner.clone()
    } else {
        qualify(
            &scope.metadata_owner,
            scope.owner.rsplit('.').next().unwrap(),
        )
    };
    if !params.is_empty() {
        name.push_str(&format!("`{}", params.len()));
    }
    scope.metadata_owner = name.clone();
    scope.type_parameters.extend(params);
    let bases = child(ty, K::BaseList)
        .into_iter()
        .flat_map(|list| children(&list))
        .filter_map(ast::BaseType::cast)
        .filter_map(|b| b.field_type().ok().map(|t| spelling(t.syntax())));
    let entry = project.shapes.entry(name).or_insert_with(|| Declaration {
        scope: scope.clone(),
        value_type: matches!(kind(ty), K::StructDecl | K::EnumDecl)
            || (kind(ty) == K::RecordDecl && token(ty, 1).as_deref() == Some("struct")),
        interface: kind(ty) == K::InterfaceDecl,
        bases: Vec::new(),
        members: BTreeMap::new(),
        operators: BTreeMap::new(),
    });
    let declaring = Arc::new(scope.clone());
    entry
        .bases
        .extend(bases.map(|base| Declared::new(&declaring, base)));
}

// Applicable forms for a call with no supplied arguments, in order of
// preference. A tie within one form is ambiguous.
const EMPTY_CALL: &[MemberForm] = &[
    MemberForm::Parameterless,
    MemberForm::Optional,
    MemberForm::Variadic {
        optional_prefix: false,
    },
    MemberForm::Variadic {
        optional_prefix: true,
    },
];

fn method_form(params: &Node) -> Option<MemberForm> {
    let parameters = children(params);
    if parameters.is_empty() {
        return Some(MemberForm::Parameterless);
    }
    for (i, p) in parameters.iter().enumerate() {
        let param = ast::Parameter::cast(p.clone())?;
        if i + 1 == parameters.len() && has_modifier(p, K::KwParams) {
            return Some(MemberForm::Variadic {
                optional_prefix: i != 0,
            });
        }
        param.default()?;
    }
    Some(MemberForm::Optional)
}

impl Declaration {
    pub(super) fn has_operators(&self) -> bool {
        !self.operators.is_empty()
    }

    pub(super) fn field(
        &mut self,
        scope: &Arc<Scope>,
        n: &Node,
        name: &str,
        field: &lignin_sem::ssa::Field,
    ) {
        let mut public =
            !has_modifier(n, K::KwPrivate) && (self.interface || has_modifier(n, K::KwPublic));
        let form = if let Some(property) = child(n, K::PropertyDecl) {
            if child(&property, K::ExpressionGetter).is_none() {
                let Some(getter) = child(&property, K::Accessors).and_then(|list| {
                    children(&list)
                        .into_iter()
                        .filter_map(ast::Accessor::cast)
                        .find(|a| a.name().is_ok_and(|t| t.text(text) == "get"))
                }) else {
                    return;
                };
                public &= ![K::KwPrivate, K::KwInternal, K::KwProtected]
                    .into_iter()
                    .any(|kw| has_modifier(getter.syntax(), kw));
            }
            MemberForm::Property
        } else if child(n, K::FieldDecl).is_some() {
            MemberForm::Field
        } else {
            return;
        };
        self.members
            .entry(name.into())
            .or_default()
            .push(Declared::new(
                scope,
                Member {
                    public,
                    is_static: field.global,
                    form,
                    result: field.ty.clone(),
                },
            ));
    }

    pub(super) fn member(&mut self, scope: &Arc<Scope>, n: &Node) {
        if has_modifier(n, K::KwPrivate) || (!self.interface && !has_modifier(n, K::KwPublic)) {
            return;
        }
        if has_modifier(n, K::KwStatic) {
            if let Some(decl) = child(n, K::OperatorDecl).and_then(ast::OperatorDecl::cast)
                && let Some(name) = operators::name(&decl)
                && let Ok(params) = decl.params()
                && let [a, b] = children(params.syntax())
                    .into_iter()
                    .filter_map(ast::Parameter::cast)
                    .filter_map(|p| p.field_type().ok().map(|t| spelling(t.syntax())))
                    .collect::<Vec<_>>()
                    .as_slice()
            {
                self.operators
                    .entry(name.into())
                    .or_default()
                    .push(Declared::new(scope, [a.clone(), b.clone()]));
            }
            return;
        }
        if let Some(method) = child(n, K::MethodDecl).and_then(ast::MethodDecl::cast)
            && let (Ok(name), Ok(params), Ok(result)) =
                (method.name(), method.params(), method.result())
            && child(method.syntax(), K::TypeParams).is_none()
            && let Some(form) = method_form(params.syntax())
        {
            self.members
                .entry(name.text(text).into())
                .or_default()
                .push(Declared::new(
                    scope,
                    Member {
                        public: true,
                        is_static: false,
                        form,
                        result: spelling(result.syntax()),
                    },
                ));
        }
    }
}

pub(super) struct Types<'a> {
    pub project: &'a Project,
    pub provider: Option<&'a dyn ExternalSummaryProvider>,
}

fn primitive(name: &str) -> Option<&'static str> {
    Some(match name {
        "int" => "System.Int32",
        "uint" => "System.UInt32",
        "long" => "System.Int64",
        "ulong" => "System.UInt64",
        "short" => "System.Int16",
        "ushort" => "System.UInt16",
        "sbyte" => "System.SByte",
        "byte" => "System.Byte",
        "nint" => "System.IntPtr",
        "nuint" => "System.UIntPtr",
        "bool" => "System.Boolean",
        "char" => "System.Char",
        "float" => "System.Single",
        "double" => "System.Double",
        "decimal" => "System.Decimal",
        "string" => "System.String",
        "object" => "System.Object",
        _ => return None,
    })
}

fn primitive_value(name: &str) -> bool {
    matches!(
        name,
        "System.Int32"
            | "System.UInt32"
            | "System.Int64"
            | "System.UInt64"
            | "System.Int16"
            | "System.UInt16"
            | "System.SByte"
            | "System.Byte"
            | "System.IntPtr"
            | "System.UIntPtr"
            | "System.Boolean"
            | "System.Char"
            | "System.Single"
            | "System.Double"
            | "System.Decimal"
    )
}

fn predefined(name: &str) -> bool {
    primitive_value(name)
        || matches!(
            name,
            "System.String" | "System.Object" | "System.Nullable`1"
        )
}

impl Types<'_> {
    /// Follow the single base class chain. Cycles must be checked on type
    /// definitions since malformed generic bases may grow the arguments.
    pub(super) fn classes(&self, ty: TypeRef) -> impl Iterator<Item = (String, Vec<TypeRef>)> + '_ {
        let mut visited = BTreeSet::new();
        std::iter::successors(Some(ty), |ty| {
            self.bases(ty).into_iter().find(|ty| !self.interface(ty))
        })
        .map_while(move |ty| {
            let TypeRef::Named(name, args) = ty else {
                return None;
            };
            visited.insert(name.clone()).then_some((name, args))
        })
    }

    /// Search each operand's type, then its base classes. An overload whose
    /// formal is a non-nullable value cannot accept the null literal. Full
    /// overload selection is shared with ordinary calls in the workspace.
    pub(super) fn operator_owner(
        &self,
        ty: TypeRef,
        member: &str,
        null: [bool; 2],
    ) -> Option<String> {
        for (ref name, ref args) in self.classes(ty) {
            let applies = |params: [Option<TypeRef>; 2]| {
                params.into_iter().zip(null).all(|(param, null)| {
                    !null || !param.is_some_and(|p| self.non_nullable_value(&p))
                })
            };
            if let Some(decl) = self.project.shapes.get(name) {
                if decl.operators.get(member).is_some_and(|overloads| {
                    overloads.iter().any(|params| {
                        applies(
                            params
                                .value
                                .each_ref()
                                .map(|p| self.parse(&params.scope, p)?.substitute(args)),
                        )
                    })
                }) {
                    return Some(decl.scope.owner.clone());
                }
            } else if predefined(name)
                || matches!(
                    name.as_str(),
                    "System.Delegate" | "System.MulticastDelegate"
                )
            {
                // Delegate equality is predefined. Reading a delegate for
                // comparison does not call it or expose it to unknown code.
                return None;
            } else if self
                .metadata(name)?
                .operators
                .get(member)
                .is_some_and(|overloads| {
                    overloads
                        .iter()
                        .any(|params| applies(params.each_ref().map(|p| p.substitute(args))))
                })
            {
                return Some(name.clone());
            }
        }
        None
    }

    pub(super) fn metadata(&self, name: &str) -> Option<&TypeShape> {
        let shape = self.provider?.type_shape(name)?;
        // A source type shadows the entire external declaration, including
        // nested types that the source owner does not declare.
        if self.project.shapes.contains_key(name)
            || name
                .match_indices('.')
                .any(|(i, _)| self.project.shapes.contains_key(&name[..i]))
        {
            return None;
        }
        Some(shape)
    }

    fn known(&self, name: &str) -> bool {
        self.project.shapes.contains_key(name) || self.metadata(name).is_some() || predefined(name)
    }

    fn resolve(
        &self,
        scope: &Scope,
        name: &str,
        mut arguments: Vec<TypeRef>,
        depth: u8,
        budget: &mut usize,
    ) -> Option<TypeRef> {
        if let Some(name) = primitive(name).or_else(|| name.strip_prefix("global::")) {
            return Some(TypeRef::Named(name.into(), arguments));
        }
        // A nested type uses the arity and open arguments of its lexical
        // owner. Box.Entry and Box<T>.Entry are independent declarations.
        let mut owner = scope.metadata_owner.as_str();
        while let Some(decl) = self.project.shapes.get(owner) {
            let path = qualify(owner, name);
            if self.known(&path) {
                let arity = decl.scope.type_parameters.len();
                arguments.splice(..0, (0..arity).map(TypeRef::Parameter));
                return Some(TypeRef::Named(path, arguments));
            }
            let Some((parent, _)) = owner.rsplit_once('.') else {
                break;
            };
            owner = parent;
        }
        for (i, (ns, imports)) in scope.levels.iter().enumerate().rev() {
            let direct = qualify(ns, name);
            if self.known(&direct) {
                return Some(TypeRef::Named(direct, arguments));
            }
            let mut candidates = BTreeSet::new();
            for level in self.project.imports(ns, imports) {
                for prefix in &level.namespaces {
                    let namespace = self.project.import_path(scope, i, prefix);
                    let path = qualify(namespace.as_deref().unwrap_or(prefix), name);
                    if self.known(&path) {
                        candidates.insert(TypeRef::Named(path, arguments.clone()));
                    }
                }
                // A static import also exposes nested types, with the
                // declaring type's constructed arguments already supplied.
                for path in &level.statics {
                    let owner = self.project.import_path(scope, i, path);
                    let qualified = format!("global::{}", owner.as_deref().unwrap_or(path));
                    let Some(TypeRef::Named(prefix, mut outer)) = self.parse_type(
                        &Scope::default(),
                        &qualified,
                        &mut BTreeSet::new(),
                        depth + 1,
                        budget,
                    ) else {
                        continue;
                    };
                    let nested = qualify(&prefix, name);
                    if self.known(&nested) {
                        outer.extend(arguments.iter().cloned());
                        candidates.insert(TypeRef::Named(nested, outer));
                    }
                }
            }
            if !candidates.is_empty() {
                return (candidates.len() == 1).then(|| candidates.pop_first().unwrap());
            }
        }
        None
    }

    pub(super) fn parse(&self, scope: &Scope, ty: &str) -> Option<TypeRef> {
        let mut budget = lignin_sem::types::MAX_TYPE_TERM_NODES;
        self.parse_type(scope, ty, &mut BTreeSet::new(), 0, &mut budget)
    }

    // Signature spellings omit trivia. Balance type argument lists before
    // splitting qualified names, so nested types keep their declaring arguments.
    fn parse_type(
        &self,
        scope: &Scope,
        ty: &str,
        aliases: &mut BTreeSet<String>,
        depth: u8,
        budget: &mut usize,
    ) -> Option<TypeRef> {
        *budget = budget.checked_sub(1)?;
        if depth >= lignin_sem::types::MAX_TYPE_TERM_DEPTH {
            return None;
        }
        if let Some(elem) = ty.strip_suffix('?') {
            let element = self.parse_type(scope, elem, aliases, depth + 1, budget)?;
            // Reference annotations do not introduce a constructed type.
            return Some(
                if self.non_nullable_value(&element) || matches!(element, TypeRef::Parameter(_)) {
                    TypeRef::Named("System.Nullable`1".into(), vec![element])
                } else {
                    element
                },
            );
        }
        if let Some(array) = ty.strip_suffix(']') {
            let (elem, commas) = array.rsplit_once('[')?;
            return Some(TypeRef::Array(
                Box::new(self.parse_type(scope, elem, aliases, depth + 1, budget)?),
                commas.len() + 1,
            ));
        }
        if let Some(index) = scope.type_parameters.iter().position(|p| p == ty) {
            return Some(TypeRef::Parameter(index));
        }
        if ty.is_empty() {
            return None;
        }
        let head = ty.split(['.', '<', ':']).next()?;
        for (i, (ns, level)) in scope.levels.iter().enumerate().rev() {
            for imports in self.project.imports(ns, level) {
                if let Some(alias) = imports.aliases.get(head) {
                    if alias.is_empty() || !aliases.insert(head.to_owned()) {
                        return None;
                    }
                    // Resolve the directive in its own scope. Reopening its
                    // spelling at the use site would make peer aliases visible.
                    let alias = if let Some(builtin) = primitive(alias) {
                        builtin.to_owned()
                    } else {
                        let target = self.project.import_path(scope, i, alias);
                        format!("global::{}", target.as_deref().unwrap_or(alias))
                    };
                    let suffix = &ty[head.len()..];
                    let expanded = if let Some(inner) = suffix.strip_prefix("::") {
                        format!("{alias}.{inner}")
                    } else {
                        format!("{alias}{suffix}")
                    };
                    let result = self.parse_type(scope, &expanded, aliases, depth + 1, budget);
                    aliases.remove(head);
                    return result;
                }
            }
        }
        let mut name = String::new();
        let mut arguments = Vec::new();
        let mut rest = ty;
        while let Some((prefix, params)) = rest.split_once('<') {
            name.push_str(prefix);
            let mut nesting = 0;
            let mut start = 0;
            let before = arguments.len();
            for (i, c) in params.char_indices() {
                match c {
                    ',' | '>' if nesting == 0 => {
                        arguments.push(self.parse_type(
                            scope,
                            &params[start..i],
                            aliases,
                            depth + 1,
                            budget,
                        )?);
                        start = i + 1;
                        if c == '>' {
                            break;
                        }
                    }
                    '<' | '[' => nesting += 1,
                    '>' | ']' => nesting -= 1,
                    _ => {}
                }
            }
            if start == 0 || !params[..start].ends_with('>') {
                return None;
            }
            name.push_str(&format!("`{}", arguments.len() - before));
            rest = &params[start..];
        }
        name.push_str(rest);
        self.resolve(scope, &name, arguments, depth, budget)
    }

    pub(super) fn non_nullable_value(&self, ty: &TypeRef) -> bool {
        let TypeRef::Named(name, _) = ty else {
            return false;
        };
        if name == "System.Nullable`1" {
            return false;
        }
        if let Some(decl) = self.project.shapes.get(name) {
            return decl.value_type;
        }
        self.metadata(name).is_some_and(|shape| shape.value_type) || primitive_value(name)
    }

    pub(super) fn bases(&self, ty: &TypeRef) -> Vec<TypeRef> {
        let TypeRef::Named(name, args) = ty else {
            return Vec::new();
        };
        if let Some(decl) = self.project.shapes.get(name) {
            decl.bases
                .iter()
                .filter_map(|base| self.parse(&base.scope, &base.value)?.substitute(args))
                .collect()
        } else {
            self.metadata(name)
                .into_iter()
                .flat_map(|shape| &shape.bases)
                .filter_map(|base| base.substitute(args))
                .collect()
        }
    }

    pub(super) fn interface(&self, ty: &TypeRef) -> bool {
        let TypeRef::Named(name, _) = ty else {
            return false;
        };
        self.project.shapes.get(name).is_some_and(|t| t.interface)
            || self.metadata(name).is_some_and(|m| m.interface)
    }

    pub(super) fn pattern(&self, ty: &TypeRef, member: &str) -> Option<TypeRef> {
        use MemberForm::*;
        // Synchronous enumeration and the awaiter pattern require genuinely
        // parameterless methods. Async enumeration uses overload resolution
        // with an empty argument list (including an optional cancellation token).
        let preference: &[MemberForm] = match member {
            "Current" | "IsCompleted" => &[Property],
            "GetAsyncEnumerator" | "MoveNextAsync" => EMPTY_CALL,
            _ => &[Parameterless],
        };
        self.member(ty, member, false, preference, true)
    }

    pub(super) fn read(&self, ty: &TypeRef, name: &str, is_static: bool) -> Option<TypeRef> {
        self.member(
            ty,
            name,
            is_static,
            &[MemberForm::Field, MemberForm::Property],
            false,
        )
    }

    pub(super) fn invoke(&self, ty: &TypeRef, name: &str) -> Option<TypeRef> {
        self.member(ty, name, false, EMPTY_CALL, false)
    }

    fn member(
        &self,
        ty: &TypeRef,
        member: &str,
        is_static: bool,
        preference: &[MemberForm],
        pattern: bool,
    ) -> Option<TypeRef> {
        // A class inherits instance members from its base class, not from
        // implemented interfaces. For an interface, visit its base interfaces
        // until a declaration hides further ancestors on that path.
        let interface = self.interface(ty);
        let mut pending = vec![(ty.clone(), BTreeSet::new())];
        let mut seen = BTreeSet::new();
        let mut candidates = Vec::new();
        while let Some((current, mut path)) = pending.pop() {
            let TypeRef::Named(name, args) = &current else {
                continue;
            };
            if !path.insert(name.clone()) || !seen.insert(current.clone()) {
                continue;
            }
            let before = candidates.len();
            if let Some(decl) = self.project.shapes.get(name) {
                for signature in decl.members.get(member).into_iter().flatten() {
                    let item = &signature.value;
                    if item.is_static == is_static
                        && (!pattern || item.public)
                        && preference.contains(&item.form)
                    {
                        let ty = self
                            .parse(&signature.scope, &item.result)
                            .and_then(|t| t.substitute(args));
                        candidates.push((item.form, ty));
                    }
                }
            } else {
                for signature in self
                    .metadata(name)?
                    .members
                    .get(member)
                    .into_iter()
                    .flatten()
                {
                    if signature.is_static == is_static && preference.contains(&signature.form) {
                        candidates.push((signature.form, signature.result.substitute(args)));
                    }
                }
            }
            if before != candidates.len() {
                continue;
            }
            pending.extend(
                self.bases(&current)
                    .into_iter()
                    .filter(|ty| self.interface(ty) == interface)
                    .map(|ty| (ty, path.clone())),
            );
        }
        for form in preference {
            let mut matching = candidates.iter().filter(|(candidate, _)| candidate == form);
            if let Some((_, ty)) = matching.next() {
                return if matching.next().is_none() {
                    ty.clone()
                } else {
                    None
                };
            }
        }
        None
    }

    /// Include the type itself. Check for cycles by declaration on each
    /// path and coalesce diamonds by constructed type across paths.
    pub(super) fn hierarchy<'a>(&'a self, root: &TypeRef) -> impl Iterator<Item = TypeRef> + 'a {
        let mut pending = vec![(root.clone(), BTreeSet::new())];
        let mut seen = BTreeSet::new();
        std::iter::from_fn(move || {
            while let Some((ty, mut path)) = pending.pop() {
                let TypeRef::Named(name, _) = &ty else {
                    continue;
                };
                if !path.insert(name.clone()) || !seen.insert(ty.clone()) {
                    continue;
                }
                pending.extend(self.bases(&ty).into_iter().map(|base| (base, path.clone())));
                return Some(ty);
            }
            None
        })
    }
}

pub(super) fn closed(ty: &TypeRef) -> bool {
    match ty {
        TypeRef::Named(_, arguments) => arguments.iter().all(closed),
        TypeRef::Array(element, _) => closed(element),
        TypeRef::Parameter(_) => false,
    }
}

pub(super) fn display(ty: &TypeRef) -> String {
    match ty {
        TypeRef::Array(elem, rank) => {
            format!("{}[{}]", display(elem), ",".repeat(rank.saturating_sub(1)))
        }
        TypeRef::Parameter(i) => format!("!{i}"),
        TypeRef::Named(name, args) if !args.is_empty() => {
            let mut args = args.iter();
            name.split('.')
                .map(|part| {
                    let Some((base, count)) = part.split_once('`') else {
                        return part.to_owned();
                    };
                    let Ok(arity) = count.parse::<usize>() else {
                        return part.to_owned();
                    };
                    let params = args.by_ref().take(arity).map(display).collect::<Vec<_>>();
                    format!("{}<{}>", base, params.join(","))
                })
                .collect::<Vec<_>>()
                .join(".")
        }
        TypeRef::Named(name, _) => name.clone(),
    }
}
