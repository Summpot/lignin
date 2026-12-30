//! Executable declarations in a single C# syntax snapshot.

use crate::ast::{self, SyntaxKind as K, static_token_text as text};
use lignin_base::{CanonicalAstId, FileId, LocalNodeIndex};
use lignin_std::{AstNode, RawSyntaxKind};
use lignin_syntax::{BoundaryEntry, LigninFileTree, SyntaxNode};

#[derive(Clone, Debug)]
pub enum CsharpDeclaration {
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
    pub boundary: &'a BoundaryEntry,
}

impl CsharpBody<'_> {
    /// Enumerate source nodes addressable by instructions, excluding nested bodies.
    pub fn nodes(&self) -> impl Iterator<Item = (LocalNodeIndex, SyntaxNode)> + '_ {
        self.boundary.ast_ids.nodes(&self.syntax, text)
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
        let mut builder =
            lignin_sem::CfgBuilder::new(&self.boundary.subtree, &self.boundary.ast_ids);
        crate::cfg::lower(&mut builder, &self.syntax);
        builder.finish(self.id.boundary)
    }
}

/// Return implemented members, local functions and closures in source order.
/// Signature-only declarations and automatic accessors have no executable body.
pub fn executable_bodies(file: FileId, tree: &LigninFileTree) -> Vec<CsharpBody<'_>> {
    let id = |boundary| CanonicalAstId::new(file, boundary, LocalNodeIndex(0));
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
                parent: parent.map(id),
                declaration: CsharpDeclaration::owner(&syntax)?,
                syntax,
                boundary,
            })
        })
        .collect()
}
