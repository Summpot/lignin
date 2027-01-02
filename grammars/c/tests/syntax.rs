use lignin_base::{TextRange, TextSize};
use lignin_lang_c::{CLanguage, ast, ast::static_token_text as text, parse_c, parse_c_root};
use lignin_std::{AstNode, StaticSyntaxLanguage};
use lignin_syntax::{BoundaryReuseCtx, TextEdit};

const SOURCE: &str = "#if 0\nnot C { (\n#endif\nint twice(int x) { return x * 2; }\n";

#[test]
fn accepts_complete_inputs_losslessly() {
    for source in [
        SOURCE,
        "struct Handler { int (*call)(int, void *); void *ctx; };",
        "typedef int (*Callback)(int);\nint apply(Callback f, int x) { return f(x); }",
    ] {
        let tree = parse_c(source);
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
fn disabled_region_ends_before_function() {
    let root = parse_c_root(SOURCE).unwrap();
    let mut items = root.items();
    let ast::Item::Directive(directive) = items.next().unwrap().unwrap() else {
        panic!("directive")
    };
    assert!(
        directive
            .value()
            .unwrap()
            .syntax()
            .text(text)
            .contains("not C")
    );
    let ast::Item::FuncDecl(function) = items.next().unwrap().unwrap() else {
        panic!("function after #endif")
    };
    assert_eq!(function.name().unwrap().text(text), "twice");
    assert_eq!(function.params().unwrap().items().len(), 1);
    assert!(items.next().is_none());
}

#[test]
fn malformed_inputs_are_diagnosed_losslessly() {
    for source in ["struct Broken { int x;", "int f(int x) { return x +"] {
        let tree = parse_c(source);
        assert!(!tree.diagnostics.is_empty(), "{source:?}");
        assert_eq!(tree.live_root.text(text), source);
    }
}

#[test]
fn edited_parse_matches_fresh_tree() {
    let before = parse_c(SOURCE);
    let (at, old) = SOURCE.match_indices("2;").next().unwrap();
    let edit = TextEdit {
        range: TextRange::new(TextSize(at as u32), TextSize((at + old.len()) as u32)),
        replacement: "12;".into(),
    };
    let changed = edit.apply(SOURCE);
    let reuse = BoundaryReuseCtx::new(&before, edit.range, edit.delta_bytes()).unwrap();
    let actual = CLanguage::parse_file(&changed, Some(&reuse));
    let fresh = parse_c(&changed);
    assert!(fresh.diagnostics.is_empty(), "{:?}", fresh.diagnostics);
    assert!(actual.diagnostics.is_empty(), "{:?}", actual.diagnostics);
    assert_eq!(actual.live_root.text(text), changed);
    assert_eq!(
        actual.live_root.arena.structural_digest,
        fresh.live_root.arena.structural_digest
    );
}
