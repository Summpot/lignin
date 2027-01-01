//! Executable declarations in a single C# syntax snapshot.

use crate::ast::{self, SyntaxKind as K, static_token_text as text};
use lignin_base::{BoundaryId, CanonicalAstId, FileId, LocalNodeIndex};
use lignin_std::{AstNode, RawSyntaxKind};
use lignin_syntax::{LigninFileTree, LocalAstIdMap, SyntaxNode};

#[derive(Clone, Debug)]
pub enum CsharpDeclaration {
    TopLevel(ast::CompilationUnit),
    Method(ast::MethodDecl),
    Constructor(ast::ConstructorDecl),
    Destructor(ast::DestructorDecl),
    Operator(ast::OperatorDecl),
    Conversion(ast::ConversionDecl),
    Accessor(ast::Accessor),
    ExpressionGetter(ast::ExpressionGetter),
    /// Evaluate the initializer to the value supplied to the member. Each
    /// declarator has a distinct boundary, even in a multi-field declaration.
    MemberInitializer(ast::MemberInitializer),
    LocalFunction(ast::LocalFunction),
    Lambda(ast::LambdaExpr),
    AnonymousMethod(ast::AnonymousMethod),
}

impl CsharpDeclaration {
    /// The exact declaration node in the live file, including its containing
    /// boundary. No search by name or token range is necessary.
    pub fn syntax(&self) -> &SyntaxNode {
        match self {
            Self::TopLevel(n) => n.syntax(),
            Self::Method(n) => n.syntax(),
            Self::Constructor(n) => n.syntax(),
            Self::Destructor(n) => n.syntax(),
            Self::Operator(n) => n.syntax(),
            Self::Conversion(n) => n.syntax(),
            Self::Accessor(n) => n.syntax(),
            Self::ExpressionGetter(n) => n.syntax(),
            Self::MemberInitializer(n) => n.syntax(),
            Self::LocalFunction(n) => n.syntax(),
            Self::Lambda(n) => n.syntax(),
            Self::AnonymousMethod(n) => n.syntax(),
        }
    }

    fn owner(body: &SyntaxNode) -> Option<Self> {
        let n = body.parent()?;
        Some(match K::from_raw(n.kind()) {
            K::MethodDecl => match n.parent().and_then(ast::LocalFunction::cast) {
                Some(local) => Self::LocalFunction(local),
                None => Self::Method(ast::MethodDecl::cast(n)?),
            },
            K::ConstructorDecl => Self::Constructor(ast::ConstructorDecl::cast(n)?),
            K::DestructorDecl => Self::Destructor(ast::DestructorDecl::cast(n)?),
            K::OperatorDecl => Self::Operator(ast::OperatorDecl::cast(n)?),
            K::ConversionDecl => Self::Conversion(ast::ConversionDecl::cast(n)?),
            K::Accessor => Self::Accessor(ast::Accessor::cast(n)?),
            K::ExpressionGetter => Self::ExpressionGetter(ast::ExpressionGetter::cast(n)?),
            K::MemberInitializer => Self::MemberInitializer(ast::MemberInitializer::cast(n)?),
            K::LambdaExpr => Self::Lambda(ast::LambdaExpr::cast(n)?),
            K::AnonymousMethod => Self::AnonymousMethod(ast::AnonymousMethod::cast(n)?),
            _ => return None,
        })
    }
}

/// A body's identity is the root of its own boundary. Its owner is in the enclosing
/// syntax tree, so offsets on both the declaration and body are file-relative.
#[derive(Clone, Debug)]
pub struct CsharpBody<'a> {
    pub id: CanonicalAstId,
    pub parent: Option<CanonicalAstId>,
    pub declaration: CsharpDeclaration,
    pub syntax: SyntaxNode,
    pub ast_ids: &'a LocalAstIdMap,
    #[cfg(feature = "sem")]
    pub(crate) closures: Vec<(LocalNodeIndex, BoundaryId, SyntaxNode)>,
    #[cfg(feature = "sem")]
    pub(crate) enclosing_functions: std::collections::BTreeMap<String, (BoundaryId, SyntaxNode)>,
}

impl CsharpBody<'_> {
    /// Enumerate source nodes addressable by instructions, excluding nested bodies.
    pub fn nodes(&self) -> impl Iterator<Item = (LocalNodeIndex, SyntaxNode)> + '_ {
        self.ast_ids.nodes(&self.syntax, text)
    }

    #[cfg(feature = "sem")]
    pub fn ssa(&self) -> lignin_sem::ssa::SsaBody {
        let signature = crate::cfg::signature(&self.syntax);
        let context = crate::cfg::context(self, &signature, None);
        let graph = self.cfg_with_context(context.clone());
        lignin_sem::ssa::SsaBody::build(
            std::sync::Arc::new(graph),
            signature,
            lignin_sem::ssa::Bindings {
                context,
                ..Default::default()
            },
        )
    }

    /// Build a graph with access to the declaration's parameter names.
    #[cfg(feature = "sem")]
    pub fn cfg(&self) -> lignin_sem::BodyCfg {
        let context = crate::cfg::context(self, &crate::cfg::signature(&self.syntax), None);
        self.cfg_with_context(context)
    }

    /// Get lexical captures and conditional framework calls for the caller's
    /// active symbol set. A host can override sites with compiler bindings.
    #[cfg(feature = "sem")]
    pub fn context(&self, symbols: &std::collections::BTreeSet<String>) -> lignin_sem::CfgContext {
        crate::cfg::context(self, &crate::cfg::signature(&self.syntax), Some(symbols))
    }

    #[cfg(feature = "sem")]
    pub fn cfg_with_context(&self, context: lignin_sem::CfgContext) -> lignin_sem::BodyCfg {
        let mut builder = lignin_sem::CfgBuilder::new(self.syntax.green(), self.ast_ids);
        builder.context = context.into();
        crate::cfg::lower(&mut builder, &self.syntax);
        builder.finish(self.id.boundary)
    }
}

pub(crate) fn top_level(tree: &LigninFileTree) -> Option<ast::CompilationUnit> {
    fn executable(node: &SyntaxNode) -> bool {
        if node.header().is_list()
            || matches!(K::from_raw(node.kind()), K::Unknown | K::ConditionalItems)
        {
            return node.children(text).iter().any(executable);
        }
        matches!(ast::Item::cast(node.clone()), Some(ast::Item::Stmt(stmt))
            if !matches!(stmt, ast::Stmt::Directive(_) | ast::Stmt::MemberDecl(_) | ast::Stmt::Attributes(_)))
    }
    let unit = ast::CompilationUnit::cast(SyntaxNode::new_root(tree.live_root.clone()))?;
    unit.items()
        .flatten()
        .any(|item| executable(item.syntax()))
        .then_some(unit)
}

fn belongs_to_entry(syntax: &SyntaxNode) -> bool {
    let mut parent = syntax.parent();
    while let Some(node) = parent {
        match K::from_raw(node.kind()) {
            K::TypeDecl | K::NamespaceDecl => return false,
            K::CompilationUnit => return true,
            _ => parent = node.parent(),
        }
    }
    false
}

/// Return implemented members, member initializers, local functions and closures in source order.
/// Signature-only declarations and automatic accessors have no executable body.
pub fn executable_bodies(file: FileId, tree: &LigninFileTree) -> Vec<CsharpBody<'_>> {
    let id = |boundary| CanonicalAstId::new(file, boundary, LocalNodeIndex(0));
    let entry = top_level(tree).map(|unit| CsharpBody {
        id: id(BoundaryId::ROOT),
        parent: None,
        syntax: unit.syntax().clone(),
        declaration: CsharpDeclaration::TopLevel(unit),
        ast_ids: &tree.skeleton_ast_ids,
        #[cfg(feature = "sem")]
        closures: Vec::new(),
        #[cfg(feature = "sem")]
        enclosing_functions: Default::default(),
    });
    let has_entry = entry.is_some();
    let bodies = entry
        .into_iter()
        .chain(
            tree.boundary_roots(text)
                .filter_map(|(boundary, parent, syntax)| {
                    if matches!(
                        K::from_raw(syntax.kind()),
                        K::MethodBody | K::ConstructorBody
                    ) {
                        return None;
                    }
                    Some(CsharpBody {
                        id: id(boundary.id),
                        parent: parent.map(id).or_else(|| {
                            (has_entry && belongs_to_entry(&syntax)).then(|| id(BoundaryId::ROOT))
                        }),
                        declaration: CsharpDeclaration::owner(&syntax)?,
                        syntax,
                        ast_ids: &boundary.ast_ids,
                        #[cfg(feature = "sem")]
                        closures: Vec::new(),
                        #[cfg(feature = "sem")]
                        enclosing_functions: Default::default(),
                    })
                }),
        )
        .collect::<Vec<_>>();
    #[cfg(feature = "sem")]
    let bodies = {
        let mut bodies = bodies;
        let mut parents = std::collections::BTreeMap::<CanonicalAstId, usize>::new();
        let mut functions = std::collections::BTreeMap::<usize, Vec<_>>::new();
        for i in 0..bodies.len() {
            let (before, current) = bodies.split_at_mut(i);
            let body = &current[0];
            let declaration = match &body.declaration {
                CsharpDeclaration::Lambda(d) => Some(d.syntax()),
                CsharpDeclaration::AnonymousMethod(d) => Some(d.syntax()),
                CsharpDeclaration::LocalFunction(d) => Some(d.syntax()),
                _ => None,
            };
            if let Some(decl) = declaration
                && let Some(&parent) = body.parent.as_ref().and_then(|id| parents.get(id))
                && let Some(local) = before[parent].ast_ids.local_of(decl.green().node)
            {
                before[parent]
                    .closures
                    .push((local, body.id.boundary, decl.clone()));
                if let Some((name, scope)) = crate::cfg::local_function_scope(decl) {
                    functions.entry(parent).or_default().push((
                        name,
                        scope.text_range(),
                        body.id.boundary,
                        decl.clone(),
                    ));
                }
            }
            parents.insert(body.id, i);
        }
        // All siblings must be known before resolving a forward reference
        // inside a nested function, lambda or anonymous method.
        if !functions.is_empty() {
            for i in 0..bodies.len() {
                let (before, current) = bodies.split_at_mut(i);
                let body = &mut current[0];
                let Some(parent) = body.parent.as_ref().and_then(|id| parents.get(id)) else {
                    continue;
                };
                body.enclosing_functions
                    .clone_from(&before[*parent].enclosing_functions);
                let at = body.syntax.text_range().start();
                for (name, range, id, decl) in functions.get(parent).into_iter().flatten() {
                    if range.start() <= at && at < range.end() {
                        body.enclosing_functions
                            .insert(name.clone(), (*id, decl.clone()));
                    }
                }
            }
        }
        bodies
    };
    bodies
}
