use crate::ast::SyntaxKind;
use lignin_sem::{
    BuiltinScope, CfgSyntaxKinds, EdgeLabel::*, ImportSite, ParsedImport, ScopeLanguageConfig,
};
use lignin_std::StaticSyntaxLanguage;

pub(super) fn cfg_kinds() -> CfgSyntaxKinds {
    use SyntaxKind::*;
    CfgSyntaxKinds {
        case_kinds: vec![CaseClause as u16],
        else_token_kinds: vec![KwElse as u16],
        default_token_kinds: vec![KwDefault as u16],
        break_token_kinds: vec![KwBreak as u16],
        continue_token_kinds: vec![KwContinue as u16],
        exception_kinds: vec![ThrowStmt as u16],
        except_kinds: vec![CatchClause as u16],
        finally_kinds: vec![FinallyClause as u16],
        stmt_kinds: vec![ExprStmt as u16, VarDecl as u16, CallExpr as u16],
        ..CfgSyntaxKinds::from_sem_tables(&crate::sem_tables::SEM_FACT_TABLES)
    }
}

pub(super) const SCOPE: ScopeLanguageConfig = ScopeLanguageConfig {
    language_name: crate::sem_tables::SEM_FACT_TABLES.language_name,
    parse_import,
    transitions: &[(0, Lex, 0), (0, Imp, 1), (1, Exp, 2), (0, Universe, 2)],
    builtins: Some(BuiltinScope {
        edge: Universe,
        language: crate::JavascriptLanguage::ID,
        types: &[],
        values: &[
            "undefined",
            "Infinity",
            "NaN",
            "globalThis",
            "Object",
            "Array",
            "Number",
            "String",
            "Boolean",
            "Date",
            "RegExp",
            "Error",
            "Promise",
            "Map",
            "Set",
            "Symbol",
            "JSON",
            "Math",
            "BigInt",
            "console",
            "parseInt",
            "parseFloat",
            "isNaN",
        ],
    }),
    ..ScopeLanguageConfig::DEFAULT
};

fn parse_import(site: ImportSite<'_>) -> Option<ParsedImport> {
    use lignin_base::NodeId;
    use lignin_std::RawSyntaxKind;
    use lignin_syntax::DecodedSlot;

    let mut import = site.path_import()?;
    import.bindings.clear();
    let mut stack = Vec::new();
    for slot in site.arena.node_slots(site.node).iter().take(site.path_slot) {
        if let DecodedSlot::LocalNode(id) = slot.decode() {
            stack.push(NodeId(id));
        }
    }
    while let Some(node) = stack.pop() {
        let slots = site.arena.node_slots(node);
        match SyntaxKind::from_raw(site.arena.nodes[node.0 as usize].kind) {
            SyntaxKind::ImportClause => {
                if slots
                    .first()
                    .is_some_and(|s| matches!(s.decode(), DecodedSlot::LocalToken(_)))
                    && let Some(name) = site.text(node, 0)
                {
                    import.bindings.push((node, name));
                }
            }
            SyntaxKind::NamespaceImport => {
                import.bindings.push((site.node, site.text(node, 2)?));
                continue;
            }
            SyntaxKind::ImportName => {
                let alias = slots.get(1).and_then(|slot| match slot.decode() {
                    DecodedSlot::LocalNode(id) => site.text(NodeId(id), 1),
                    _ => None,
                });
                import
                    .bindings
                    .push((node, alias.or_else(|| site.text(node, 0))?));
                continue;
            }
            _ => {}
        }
        for slot in slots.iter().rev() {
            if let DecodedSlot::LocalNode(id) = slot.decode() {
                stack.push(NodeId(id));
            }
        }
    }
    Some(import)
}
