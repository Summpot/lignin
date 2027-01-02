use lignin_base::{TextRange, TextSize};
use lignin_lang_julia::{
    JuliaLanguage, ast, ast::static_token_text as text, parse_julia, parse_julia_root,
};
use lignin_std::{AstNode, StaticSyntaxLanguage};
use lignin_syntax::{BoundaryReuseCtx, TextEdit};

const SOURCE: &str = "function scale!(xs, α)\n    xs .= α .* xs .+ 1\nend\n";

#[test]
fn accepts_complete_inputs_losslessly() {
    for source in [
        SOURCE,
        "squares = [x^2 for x in 1:4]\n",
        "f!(xs) = sin.(xs)\n",
    ] {
        let tree = parse_julia(source);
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
fn mutating_function_keeps_bang_in_name() {
    let root = parse_julia_root(SOURCE).unwrap();
    let ast::Stmt::FuncDecl(function) = root.statements().next().unwrap().unwrap() else {
        panic!("function")
    };
    assert_eq!(
        function.name().unwrap().syntax().text(text).trim(),
        "scale!"
    );
    assert_eq!(function.params().unwrap().items().len(), 2);
    assert!(matches!(
        function.body().unwrap().stmts().next(),
        Some(Ok(ast::Stmt::ExprStmt(_)))
    ));
}

#[test]
fn malformed_inputs_are_diagnosed_losslessly() {
    for source in ["function f!(x)\n  x +=", "values = [1, 2"] {
        let tree = parse_julia(source);
        assert!(!tree.diagnostics.is_empty(), "{source:?}");
        assert_eq!(tree.live_root.text(text), source);
    }
}

#[test]
fn edited_parse_matches_fresh_tree() {
    let before = parse_julia(SOURCE);
    let (at, old) = SOURCE.match_indices("1\n").next().unwrap();
    let edit = TextEdit {
        range: TextRange::new(TextSize(at as u32), TextSize((at + old.len()) as u32)),
        replacement: "π\n".into(),
    };
    let changed = edit.apply(SOURCE);
    let reuse = BoundaryReuseCtx::new(&before, edit.range, edit.delta_bytes()).unwrap();
    let actual = JuliaLanguage::parse_file(&changed, Some(&reuse));
    let fresh = parse_julia(&changed);
    assert!(fresh.diagnostics.is_empty(), "{:?}", fresh.diagnostics);
    assert!(actual.diagnostics.is_empty(), "{:?}", actual.diagnostics);
    assert_eq!(actual.live_root.text(text), changed);
    assert_eq!(
        actual.live_root.arena.structural_digest,
        fresh.live_root.arena.structural_digest
    );
}
