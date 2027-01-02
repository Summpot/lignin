use lignin_base::{TextRange, TextSize};
use lignin_lang_typescript::{
    TypescriptLanguage, ast, ast::static_token_text as text, parse_typescript,
    parse_typescript_root,
};
use lignin_std::{AstNode, StaticSyntaxLanguage};
use lignin_syntax::{BoundaryReuseCtx, TextEdit};

const SOURCE: &str = "type Unwrap<T> = T extends Promise<infer U> ? U : T;";

#[test]
fn accepts_complete_inputs_losslessly() {
    for source in [
        SOURCE,
        "type PartialMap<T> = { readonly [K in keyof T]?: T[K] };",
        "const names: Map<string, Array<Set<number>>> = new Map();",
    ] {
        let tree = parse_typescript(source);
        assert!(
            tree.diagnostics.is_empty(),
            "{source:?} -> {:?}",
            tree.diagnostics
        );
        assert!(!tree.is_incomplete(), "{source:?}");
        assert_eq!(tree.live_root.text(text), source);
    }
}

#[test]
fn conditional_type_keeps_both_branches() {
    let root = parse_typescript_root(SOURCE).unwrap();
    let ast::Stmt::TypeAliasDecl(alias) = root.statements().next().unwrap().unwrap() else {
        panic!("type alias")
    };
    assert_eq!(alias.name().unwrap().text(text), "Unwrap");
    let conditional = alias.value().unwrap();
    assert!(conditional.constraint().is_some());
    assert_eq!(conditional.yes().unwrap().syntax().text(text).trim(), "U");
    assert_eq!(conditional.no().unwrap().syntax().text(text).trim(), "T");
}

#[test]
fn malformed_inputs_are_diagnosed_losslessly() {
    for source in ["type Bad<T> = T extends U ? T :", "interface Box { value: "] {
        let tree = parse_typescript(source);
        assert!(!tree.diagnostics.is_empty(), "{source:?}");
        assert_eq!(tree.live_root.text(text), source);
    }
}

#[test]
fn edited_parse_matches_fresh_tree() {
    let before = parse_typescript(SOURCE);
    let (at, old) = SOURCE.match_indices("U :").next().unwrap();
    let edit = TextEdit {
        range: TextRange::new(TextSize(at as u32), TextSize((at + old.len()) as u32)),
        replacement: "U[] :".into(),
    };
    let changed = edit.apply(SOURCE);
    let reuse = BoundaryReuseCtx::new(&before, edit.range, edit.delta_bytes()).unwrap();
    let actual = TypescriptLanguage::parse_file(&changed, Some(&reuse));
    let fresh = parse_typescript(&changed);
    assert!(fresh.diagnostics.is_empty(), "{:?}", fresh.diagnostics);
    assert!(actual.diagnostics.is_empty(), "{:?}", actual.diagnostics);
    assert_eq!(actual.live_root.text(text), changed);
    assert_eq!(
        actual.live_root.arena.structural_digest,
        fresh.live_root.arena.structural_digest
    );
}
