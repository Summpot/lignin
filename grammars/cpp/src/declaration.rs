use crate::ast::{self, SyntaxKind as K, static_token_text as text};
use lignin_std::{AstNode, RawSyntaxKind};
use lignin_syntax::SyntaxNode;

#[derive(Clone, Debug)]
pub enum Declaration {
    Function(ast::FuncDecl),
    Method(ast::FuncDecl),
    Indirect(ast::IndirectFuncDecl),
    Grouped(ast::GroupedFunction),
    Constructor(ast::ConstructorDecl),
    Destructor(ast::ConstructorDecl),
    Operator(ast::OperatorDecl),
    Lambda(ast::LambdaExpr),
}

impl Declaration {
    pub fn syntax(&self) -> &SyntaxNode {
        match self {
            Self::Function(d) | Self::Method(d) => d.syntax(),
            Self::Indirect(d) => d.syntax(),
            Self::Grouped(d) => d.syntax(),
            Self::Constructor(d) | Self::Destructor(d) => d.syntax(),
            Self::Operator(d) => d.syntax(),
            Self::Lambda(d) => d.syntax(),
        }
    }

    pub(crate) fn owner(body: &SyntaxNode) -> Option<Self> {
        if !matches!(
            K::from_raw(body.kind()),
            K::Block | K::TryStmt | K::Initializers
        ) && !(K::from_raw(body.kind()) == K::IndirectFuncDeclBody
            && body
                .children(text)
                .iter()
                .any(|n| K::from_raw(n.kind()) == K::Block))
        {
            return None;
        }
        let n = body.parent()?;
        Some(match K::from_raw(n.kind()) {
            K::FuncDecl => {
                let member = std::iter::successors(n.parent(), SyntaxNode::parent)
                    .any(|p| K::from_raw(p.kind()) == K::RecordBody);
                let d = ast::FuncDecl::cast(n)?;
                if member {
                    Self::Method(d)
                } else {
                    Self::Function(d)
                }
            }
            K::ConstructorDecl => {
                let destructor = n.token_at_slot(4, text).is_some();
                let d = ast::ConstructorDecl::cast(n)?;
                if destructor {
                    Self::Destructor(d)
                } else {
                    Self::Constructor(d)
                }
            }
            K::OperatorDecl => Self::Operator(ast::OperatorDecl::cast(n)?),
            K::IndirectFuncDecl => Self::Indirect(ast::IndirectFuncDecl::cast(n)?),
            K::GroupedFunction => Self::Grouped(ast::GroupedFunction::cast(n)?),
            K::LambdaExpr => Self::Lambda(ast::LambdaExpr::cast(n)?),
            _ => return None,
        })
    }
}
