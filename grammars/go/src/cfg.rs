//! Control-flow roles that supplement the grammar's universal traits.
use crate::ast::SyntaxKind;
use lignin_sem::CfgSyntaxKinds;

pub(super) fn cfg_kinds() -> CfgSyntaxKinds {
    CfgSyntaxKinds {
        case_kinds: vec![SyntaxKind::CaseClause as u16, SyntaxKind::CommClause as u16],
        else_token_kinds: vec![SyntaxKind::KwElse as u16],
        default_token_kinds: vec![SyntaxKind::KwDefault as u16],
        fallthrough_token_kinds: vec![SyntaxKind::KwFallthrough as u16],
        break_token_kinds: vec![SyntaxKind::KwBreak as u16],
        continue_token_kinds: vec![SyntaxKind::KwContinue as u16],
        stmt_kinds: vec![
            SyntaxKind::SimpleStmt as u16,
            SyntaxKind::VarDecl as u16,
            SyntaxKind::CallExpr as u16,
        ],
        ..CfgSyntaxKinds::from_sem_tables(&crate::sem_tables::SEM_FACT_TABLES)
    }
}
