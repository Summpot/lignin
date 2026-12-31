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
    LocalFunction(ast::LocalFunction),
    Lambda(ast::LambdaExpr),
    AnonymousMethod(ast::AnonymousMethod),
}

impl CsharpDeclaration {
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
}

impl CsharpBody<'_> {
    /// Enumerate source nodes addressable by instructions, excluding nested bodies.
    pub fn nodes(&self) -> impl Iterator<Item = (LocalNodeIndex, SyntaxNode)> + '_ {
        self.ast_ids.nodes(&self.syntax, text)
    }

    #[cfg(feature = "sem")]
    pub fn ssa(&self) -> lignin_sem::ssa::SsaBody {
        lignin_sem::ssa::SsaBody::build(
            std::sync::Arc::new(self.cfg()),
            crate::cfg::signature(&self.syntax),
            Default::default(),
        )
    }

    /// Build a graph with access to the declaration's parameter names.
    #[cfg(feature = "sem")]
    pub fn cfg(&self) -> lignin_sem::BodyCfg {
        self.cfg_with_context(crate::cfg::context(self))
    }

    /// Get lexical captures and framework assertion sites for the caller's
    /// active symbol set. A host can override sites with compiler bindings.
    #[cfg(feature = "sem")]
    pub fn context(&self, symbols: &std::collections::BTreeSet<String>) -> lignin_sem::CfgContext {
        crate::cfg::configured_context(self, &crate::cfg::signature(&self.syntax), symbols)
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

/// Return implemented members, local functions and closures in source order.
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
                    })
                }),
        )
        .collect::<Vec<_>>();
    #[cfg(feature = "sem")]
    let bodies = {
        let mut bodies = bodies;
        let mut parents = std::collections::BTreeMap::<CanonicalAstId, usize>::new();
        for i in 0..bodies.len() {
            let (before, current) = bodies.split_at_mut(i);
            let body = &current[0];
            if matches!(
                body.declaration,
                CsharpDeclaration::Lambda(_) | CsharpDeclaration::AnonymousMethod(_)
            ) && let Some(&parent) = body.parent.as_ref().and_then(|id| parents.get(id))
                && let Some(decl) = body.syntax.parent()
                && let Some(local) = before[parent].ast_ids.local_of(decl.green().node)
            {
                before[parent]
                    .closures
                    .push((local, body.id.boundary, decl));
            }
            parents.insert(body.id, i);
        }
        bodies
    };
    bodies
}
