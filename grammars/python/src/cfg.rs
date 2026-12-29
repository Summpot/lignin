//! Control-flow roles that supplement the grammar's universal traits.
use crate::ast::SyntaxKind;
use lignin_sem::CfgSyntaxKinds;

pub(super) fn cfg_kinds() -> CfgSyntaxKinds {
    CfgSyntaxKinds {
        block_kinds: vec![
            SyntaxKind::BlockSuite as u16,
            SyntaxKind::SingleLineSuite as u16,
        ],
        else_kinds: vec![SyntaxKind::ElifClause as u16, SyntaxKind::ElseClause as u16],
        except_kinds: vec![SyntaxKind::ExceptClause as u16],
        finally_kinds: vec![SyntaxKind::FinallyClause as u16],
        case_kinds: vec![SyntaxKind::CaseBlock as u16],
        break_kinds: vec![SyntaxKind::BreakStmt as u16],
        continue_kinds: vec![SyntaxKind::ContinueStmt as u16],
        stmt_kinds: vec![
            SyntaxKind::AssignStmt as u16,
            SyntaxKind::ExprStmt as u16,
            SyntaxKind::CallExpr as u16,
        ],
        ..CfgSyntaxKinds::from_sem_tables(&crate::sem_tables::SEM_FACT_TABLES)
    }
}
