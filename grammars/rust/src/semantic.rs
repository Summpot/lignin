use crate::{ast::SyntaxKind, generated::parser_lir::raw_tokens};
use lignin_sem::{
    BuiltinScope, CfgSyntaxKinds, EdgeLabel::*, ImportSite, ParsedImport, ScopeLanguageConfig,
    WrapperKind,
};
use lignin_std::RawSyntaxKind;

pub(super) fn cfg_kinds() -> CfgSyntaxKinds {
    use SyntaxKind::*;
    CfgSyntaxKinds {
        case_kinds: vec![MatchArm as u16],
        else_token_kinds: vec![KwElse as u16],
        break_token_kinds: vec![KwBreak as u16],
        continue_token_kinds: vec![KwContinue as u16],
        stmt_kinds: vec![
            ExprStmt as u16,
            LetStmt as u16,
            CallExpr as u16,
            MacroStmt as u16,
        ],
        ..CfgSyntaxKinds::from_sem_tables(&crate::sem_tables::SEM_FACT_TABLES)
    }
}

pub(super) const SCOPE: ScopeLanguageConfig = ScopeLanguageConfig {
    language_name: crate::sem_tables::SEM_FACT_TABLES.language_name,
    parse_import,
    ignored_binding: Some("_"),
    auto_deref_wrappers: &[WrapperKind::Ref],
    transitions: &[
        (0, Lex, 0),
        (0, Imp, 1),
        (0, StarImp, 1),
        (1, Exp, 2),
        (0, Universe, 2),
    ],
    builtins: Some(BuiltinScope {
        edge: Universe,
        types: &[
            ("bool", &[]),
            ("char", &[]),
            ("str", &[]),
            ("String", &[]),
            ("Vec", &[]),
            ("Box", &[]),
            ("Option", &[]),
            ("Result", &[]),
            ("Copy", &[]),
            ("Clone", &[]),
            ("Send", &[]),
            ("Sync", &[]),
            ("Default", &[]),
            ("Iterator", &[]),
            ("i8", &[]),
            ("i16", &[]),
            ("i32", &[]),
            ("i64", &[]),
            ("i128", &[]),
            ("u8", &[]),
            ("u16", &[]),
            ("u32", &[]),
            ("u64", &[]),
            ("u128", &[]),
            ("usize", &[]),
            ("isize", &[]),
            ("f32", &[]),
            ("f64", &[]),
        ],
        values: &["Some", "None", "Ok", "Err", "drop"],
    }),
    ..ScopeLanguageConfig::DEFAULT
};

/// A single module import, possibly with several leaves sharing a prefix.
/// Nested use trees require more than one edge and remain syntax-only.
pub(super) struct UseImport {
    pub module: String,
    pub names: Vec<(String, String)>,
    pub star: bool,
}

pub(super) fn use_import(tokens: &[&str]) -> Option<UseImport> {
    let (path, leaves) = if let Some(i) = tokens.iter().position(|&t| t == "{") {
        let path = tokens[..i].strip_suffix(&["::"])?;
        (path, tokens[i + 1..].strip_suffix(&["}"])?)
    } else {
        let i = tokens.iter().rposition(|&t| t == "::")?;
        (&tokens[..i], &tokens[i + 1..])
    };
    let module = path.concat();
    let mut names = Vec::new();
    let mut star = false;
    for leaf in leaves.split(|&token| token == ",") {
        let (original, alias) = match leaf {
            [] => continue,
            ["*"] => {
                star = true;
                continue;
            }
            ["self"] => (path.last()?, path.last()?),
            [name] => (name, name),
            [name, "as", alias] => (name, alias),
            _ => return None,
        };
        names.push((original.to_string(), alias.to_string()));
    }
    (!module.is_empty()).then_some(UseImport {
        module,
        names,
        star,
    })
}

fn parse_import(site: ImportSite<'_>) -> Option<ParsedImport> {
    let raw = site.text(site.node, site.path_slot)?;
    if SyntaxKind::from_raw(site.arena.nodes[site.node.0 as usize].kind) == SyntaxKind::ModuleItem {
        // Inline modules own a block. Only `mod child;` depends on another file.
        return (site.text(site.node, site.path_slot + 1)? == ";").then(|| ParsedImport {
            path: format!("self::{raw}"),
            relative_level: 0,
            star: false,
            bindings: vec![],
        });
    }
    let tokens = raw_tokens(&raw)
        .filter_map(|token| {
            use SyntaxKind::*;
            match SyntaxKind::from_raw(token.kind) {
                WS | NEWLINE | LineComment | BlockComment => None,
                _ => Some(&raw[token.range]),
            }
        })
        .collect::<Vec<_>>();
    let import = use_import(&tokens)?;
    Some(ParsedImport {
        path: import.module,
        relative_level: 0,
        star: import.star,
        bindings: import
            .names
            .into_iter()
            .map(|(_, alias)| (site.node, alias))
            .collect(),
    })
}
