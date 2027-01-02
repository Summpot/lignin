use lignin_base::{TextRange, TextSize};
use lignin_lang_tsx::{
    TsxLanguage, ast, ast::static_token_text as text, parse_tsx, parse_tsx_root,
};
use lignin_std::{AstNode, StaticSyntaxLanguage};
use lignin_syntax::{BoundaryReuseCtx, TextEdit};

const SOURCE: &str = "<T,>() => <Comp/>;";

#[test]
fn accepts_complete_inputs_losslessly() {
    for source in [
        SOURCE,
        "const view = <T,>(x: T) => <UI.Card><Row data={x}/></UI.Card>;",
        "const title = <><b>Hello</b> {name}</>;",
    ] {
        let tree = parse_tsx(source);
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
fn generic_arrow_returns_jsx() {
    let root = parse_tsx_root(SOURCE).unwrap();
    let ast::Stmt::ExprStmt(stmt) = root.statements().next().unwrap().unwrap() else {
        panic!("expression statement")
    };
    let ast::Expr::ArrowExpr(arrow) = stmt.expr().unwrap().first().unwrap() else {
        panic!("arrow")
    };
    assert!(matches!(
        arrow.lhs(),
        Ok(ast::Expr::AngleAtom(ast::AngleAtom::GenericParameters(_)))
    ));
    let ast::ArrowTailBody::Expr(ast::Expr::AngleAtom(ast::AngleAtom::JsxElement(element))) =
        arrow.op().unwrap().body().unwrap()
    else {
        panic!("JSX arrow body")
    };
    let ast::JsxBodyValue::JsxTag(tag) = element.body().unwrap().value().unwrap() else {
        panic!("tag")
    };
    assert_eq!(tag.name().unwrap().syntax().text(text), "Comp");
    assert!(tag.slash().is_some());
}

#[test]
fn malformed_inputs_are_diagnosed_losslessly() {
    for source in ["const bad = <div></span>;", "<T,>() => <Comp"] {
        let tree = parse_tsx(source);
        assert!(!tree.diagnostics.is_empty(), "{source:?}");
        assert_eq!(tree.live_root.text(text), source);
    }
}

#[test]
fn edited_parse_matches_fresh_tree() {
    let before = parse_tsx(SOURCE);
    let (at, old) = SOURCE.match_indices("Comp").next().unwrap();
    let edit = TextEdit {
        range: TextRange::new(TextSize(at as u32), TextSize((at + old.len()) as u32)),
        replacement: "Comp id={1}".into(),
    };
    let changed = edit.apply(SOURCE);
    let reuse = BoundaryReuseCtx::new(&before, edit.range, edit.delta_bytes()).unwrap();
    let actual = TsxLanguage::parse_file(&changed, Some(&reuse));
    let fresh = parse_tsx(&changed);
    assert!(fresh.diagnostics.is_empty(), "{:?}", fresh.diagnostics);
    assert!(actual.diagnostics.is_empty(), "{:?}", actual.diagnostics);
    assert_eq!(actual.live_root.text(text), changed);
    assert_eq!(
        actual.live_root.arena.structural_digest,
        fresh.live_root.arena.structural_digest
    );
}
