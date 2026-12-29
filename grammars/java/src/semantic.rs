use crate::ast::SyntaxKind;
use lignin_sem::{
    BuiltinScope, CfgSyntaxKinds, EdgeLabel::*, ImportSite, ParsedImport, ScopeLanguageConfig,
};
use lignin_std::StaticSyntaxLanguage;

pub(super) fn cfg_kinds() -> CfgSyntaxKinds {
    use SyntaxKind::*;
    CfgSyntaxKinds {
        case_kinds: vec![SwitchArm as u16],
        else_token_kinds: vec![KwElse as u16],
        default_token_kinds: vec![KwDefault as u16],
        break_token_kinds: vec![KwBreak as u16],
        continue_token_kinds: vec![KwContinue as u16],
        exception_kinds: vec![ThrowStmt as u16],
        except_kinds: vec![CatchClause as u16],
        finally_kinds: vec![FinallyClause as u16],
        stmt_kinds: vec![ExprStmt as u16, Declaration as u16, CallExpr as u16],
        ..CfgSyntaxKinds::from_sem_tables(&crate::sem_tables::SEM_FACT_TABLES)
    }
}

pub(super) const SCOPE: ScopeLanguageConfig = ScopeLanguageConfig {
    language_name: crate::sem_tables::SEM_FACT_TABLES.language_name,
    parse_import,
    root_tag: lignin_sem::ScopeTag::Package,
    ignored_binding: Some("_"),
    transitions: &[
        (0, Lex, 0),
        (0, Pkg, 1),
        (0, StarImp, 1),
        (0, Imp, 1),
        (1, Exp, 2),
        (0, Universe, 2),
    ],
    builtins: Some(BuiltinScope {
        edge: Universe,
        language: crate::JavaLanguage::ID,
        types: &[
            ("Object", &[]),
            ("String", &[]),
            ("Class", &[]),
            ("Throwable", &[]),
            ("Exception", &[]),
            ("RuntimeException", &[]),
            ("Integer", &[]),
            ("Long", &[]),
            ("Boolean", &[]),
            ("Double", &[]),
            ("System", &[]),
        ],
        values: &["System", "Math"],
    }),
    ..ScopeLanguageConfig::DEFAULT
};

fn parse_import(site: ImportSite<'_>) -> Option<ParsedImport> {
    let path = site.text(site.node, site.path_slot)?;
    let mut path = path.split_whitespace().collect::<String>();
    let star = site
        .text(site.node, site.path_slot + 1)
        .is_some_and(|s| s.ends_with('*'));
    let is_static = site.text(site.node, 1).as_deref() == Some("static");
    let mut bindings = Vec::new();
    if !star {
        let name = path.rsplit('.').next()?.to_owned();
        if is_static {
            path.truncate(path.rfind('.')?);
        }
        bindings.push((site.node, name));
    } else if !is_static {
        path.push_str(".*");
    }
    Some(ParsedImport {
        path,
        relative_level: 0,
        star: star && !is_static,
        bindings,
    })
}
