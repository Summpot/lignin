use crate::ast::SyntaxKind;
use lignin_sem::{
    BuiltinScope, CfgSyntaxKinds, EdgeLabel::*, ImportSite, ParsedImport, ScopeLanguageConfig,
};

pub(super) fn cfg_kinds() -> CfgSyntaxKinds {
    use SyntaxKind::*;
    CfgSyntaxKinds {
        lower_body: Some(crate::cfg::lower),
        signatures: Some(crate::cfg::signatures),
        source_index: Some(crate::cfg::source_index),
        scoped_cleanup_kinds: vec![UsingDecl as u16],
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
                // The TS type prefix and the JS alias group use different
                // slots. Read the final token, ignoring trivia around "as".
                let mut current = node;
                let binding = loop {
                    let (i, slot) = site
                        .arena
                        .node_slots(current)
                        .iter()
                        .enumerate()
                        .rev()
                        .find(|(_, s)| {
                            matches!(
                                s.decode(),
                                DecodedSlot::LocalNode(_) | DecodedSlot::LocalToken(_)
                            )
                        })?;
                    match slot.decode() {
                        DecodedSlot::LocalNode(id) => current = NodeId(id),
                        DecodedSlot::LocalToken(_) => break site.text(current, i)?,
                        _ => return None,
                    }
                };
                import.bindings.push((node, binding));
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
