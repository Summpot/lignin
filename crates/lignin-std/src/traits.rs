//! Zero-copy universal AST traits for declarations, expressions and control flow.

use lignin_syntax::SyntaxNode;

use crate::error::SyntaxResult;

// L1. Declarations and bindings

pub trait SymbolDecl {
    fn name_text(&self) -> SyntaxResult<&str>;
    fn node(&self) -> &SyntaxNode;
}

pub trait FunctionDecl: SymbolDecl {
    fn param_nodes(&self) -> Vec<SyntaxNode>;
    fn body_node(&self) -> Option<SyntaxNode>;
}

pub trait TypeDecl: SymbolDecl {
    fn member_nodes(&self) -> Vec<SyntaxNode>;
}

pub trait VarDecl {
    fn bindings(&self) -> Vec<SyntaxNode>;
}

pub trait ParamDecl: SymbolDecl {}

pub trait ImportDecl {
    fn module_path(&self) -> SyntaxResult<&str>;
}

pub trait ExportDecl {
    fn exported_name(&self) -> SyntaxResult<&str>;
}

// L2. Expressions and references

pub trait CallExpr {
    fn callee_node(&self) -> SyntaxResult<SyntaxNode>;
    fn arg_nodes(&self) -> Vec<SyntaxNode>;
}

pub trait MemberAccess {
    fn receiver_node(&self) -> SyntaxResult<SyntaxNode>;
    fn member_name(&self) -> SyntaxResult<&str>;
}

pub trait AssignExpr {
    fn lhs_node(&self) -> SyntaxResult<SyntaxNode>;
    fn rhs_node(&self) -> SyntaxResult<SyntaxNode>;
}

pub trait IdentifierRef {
    fn ident_text(&self) -> SyntaxResult<&str>;
}

pub trait Literal {
    fn literal_text(&self) -> &str;
}

// L3. Control flow and resource cleanup

pub trait Block {
    fn statements(&self) -> Vec<SyntaxNode>;
}

pub trait Branch {
    fn condition_node(&self) -> Option<SyntaxNode>;
    fn then_branch(&self) -> SyntaxResult<SyntaxNode>;
    fn else_branch(&self) -> Option<SyntaxNode>;
    /// Go switch cases break implicitly. Only an explicit `fallthrough` returns true.
    fn falls_through(&self) -> bool {
        false
    }
}

pub trait Loop {
    fn body_node(&self) -> SyntaxResult<SyntaxNode>;
}

pub trait ReturnLike {
    fn value_nodes(&self) -> Vec<SyntaxNode>;
}

pub trait Jump {
    fn label_text(&self) -> Option<&str>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CleanupKind {
    DeferLifo,
    FinallyBlock,
    ContextManagerExit,
}

pub trait CleanupScope {
    fn cleanup_kind(&self) -> CleanupKind;
    /// Distinguishes an unconditional top-level `defer` from one inside a branch or loop.
    fn is_unconditional_in_scope(&self) -> bool;
    fn cleanup_node(&self) -> SyntaxResult<SyntaxNode>;
}

pub trait ExceptionEdge {
    fn try_body(&self) -> SyntaxResult<SyntaxNode>;
    fn handler_nodes(&self) -> Vec<SyntaxNode>;
    fn raises(&self) -> Vec<SyntaxNode> {
        Vec::new()
    }
}
