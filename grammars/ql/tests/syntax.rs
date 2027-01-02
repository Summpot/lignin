use lignin_base::{TextRange, TextSize};
use lignin_lang_ql::{QlLanguage, ast, ast::static_token_text as text, parse_ql, parse_ql_root};
use lignin_std::{AstNode, StaticSyntaxLanguage};
use lignin_syntax::{BoundaryReuseCtx, TextEdit};

const SOURCE: &str = "class Positive extends int { Positive() { this > 0 } }\npredicate hasBelow(int n) { exists(Positive p | p < n) }";

#[test]
fn accepts_complete_inputs_losslessly() {
    for source in [
        SOURCE,
        "from File f where f.getName() = \"app.js\" select f",
        "select count(int i | i in [1..10] | i) as total",
    ] {
        let tree = parse_ql(source);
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
fn predicate_body_binds_quantifier() {
    let root = parse_ql_root(SOURCE).unwrap();
    let mut items = root.items();
    let ast::Declaration::ClassDecl(class) = items.next().unwrap().unwrap().declaration().unwrap()
    else {
        panic!("class")
    };
    assert_eq!(class.name().unwrap().text(text), "Positive");
    let ast::Declaration::PredicateDecl(predicate) =
        items.next().unwrap().unwrap().declaration().unwrap()
    else {
        panic!("predicate")
    };
    assert_eq!(predicate.name().unwrap().text(text), "hasBelow");
    assert_eq!(predicate.params().unwrap().items().len(), 1);
    let body = predicate
        .body()
        .unwrap()
        .syntax()
        .children(text)
        .into_iter()
        .find_map(ast::Body::cast)
        .unwrap();
    assert!(matches!(body.formula(), Ok(ast::Expr::QuantifiedExpr(_))));
}

#[test]
fn malformed_inputs_are_diagnosed_losslessly() {
    for source in ["predicate broken(int n) { exists(", "from File f where f ="] {
        let tree = parse_ql(source);
        assert!(!tree.diagnostics.is_empty(), "{source:?}");
        assert_eq!(tree.live_root.text(text), source);
    }
}

#[test]
fn edited_parse_matches_fresh_tree() {
    let before = parse_ql(SOURCE);
    let (at, old) = SOURCE.match_indices("p < n").next().unwrap();
    let edit = TextEdit {
        range: TextRange::new(TextSize(at as u32), TextSize((at + old.len()) as u32)),
        replacement: "p <= n".into(),
    };
    let changed = edit.apply(SOURCE);
    let reuse = BoundaryReuseCtx::new(&before, edit.range, edit.delta_bytes()).unwrap();
    let actual = QlLanguage::parse_file(&changed, Some(&reuse));
    let fresh = parse_ql(&changed);
    assert!(fresh.diagnostics.is_empty(), "{:?}", fresh.diagnostics);
    assert!(actual.diagnostics.is_empty(), "{:?}", actual.diagnostics);
    assert_eq!(actual.live_root.text(text), changed);
    assert_eq!(
        actual.live_root.arena.structural_digest,
        fresh.live_root.arena.structural_digest
    );
}
