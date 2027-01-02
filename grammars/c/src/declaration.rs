use crate::ast;
use lignin_std::AstNode;
use lignin_syntax::SyntaxNode;

#[derive(Clone, Debug)]
pub enum Declaration {
    Function(ast::FuncDecl),
    Indirect(ast::IndirectFuncDecl),
    Grouped(ast::GroupedFunction),
}

impl Declaration {
    pub fn syntax(&self) -> &SyntaxNode {
        match self {
            Self::Function(d) => d.syntax(),
            Self::Indirect(d) => d.syntax(),
            Self::Grouped(d) => d.syntax(),
        }
    }

    pub(crate) fn owner(body: &SyntaxNode) -> Option<Self> {
        if !ast::Block::can_cast(lignin_std::RawSyntaxKind::from_raw(body.kind()))
            && !body
                .children(ast::static_token_text)
                .into_iter()
                .any(|c| ast::Block::cast(c).is_some())
        {
            return None;
        }
        let n = body.parent()?;
        ast::FuncDecl::cast(n.clone())
            .map(Self::Function)
            .or_else(|| ast::IndirectFuncDecl::cast(n.clone()).map(Self::Indirect))
            .or_else(|| ast::GroupedFunction::cast(n).map(Self::Grouped))
    }
}
