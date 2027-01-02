use lignin_base::{TextRange, TextSize};
use lignin_lang_php::{
    PhpLanguage, ast, ast::static_token_text as text, parse_php, parse_php_root,
};
use lignin_std::{AstNode, StaticSyntaxLanguage};
use lignin_syntax::{BoundaryReuseCtx, TextEdit};

const SOURCE: &str = "<p><?php echo \"Hello {$name}\"; ?></p>";

#[test]
fn accepts_complete_inputs_losslessly() {
    for source in [
        SOURCE,
        "<?php $msg = <<<TEXT\nHello $name!\nTEXT;\necho $msg; ?>",
        "<h1><?= $user?->name ?? \"guest\" ?></h1>",
    ] {
        let tree = parse_php(source);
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
fn echo_statement_returns_to_html() {
    let root = parse_php_root(SOURCE).unwrap();
    assert_eq!(root.html().unwrap().syntax().text(text), "<p>");
    assert_eq!(root.open().unwrap().text(text), "<?php");
    let mut statements = root.statements();
    let ast::Stmt::EchoStmt(echo) = statements.next().unwrap().unwrap() else {
        panic!("echo statement")
    };
    assert!(matches!(
        echo.values().unwrap().first(),
        Ok(ast::Expr::StringExpr(_))
    ));
    let ast::Stmt::TextInterpolation(tail) = statements.next().unwrap().unwrap() else {
        panic!("return to HTML")
    };
    assert_eq!(tail.html().unwrap().syntax().text(text), "</p>");
}

#[test]
fn malformed_inputs_are_diagnosed_losslessly() {
    for source in ["<?php function greet(", "<?php echo ($x +"] {
        let tree = parse_php(source);
        assert!(!tree.diagnostics.is_empty(), "{source:?}");
        assert_eq!(tree.live_root.text(text), source);
    }
}

#[test]
fn edited_parse_matches_fresh_tree() {
    let before = parse_php(SOURCE);
    let (at, old) = SOURCE.match_indices("name").next().unwrap();
    let edit = TextEdit {
        range: TextRange::new(TextSize(at as u32), TextSize((at + old.len()) as u32)),
        replacement: "username".into(),
    };
    let changed = edit.apply(SOURCE);
    let reuse = BoundaryReuseCtx::new(&before, edit.range, edit.delta_bytes()).unwrap();
    let actual = PhpLanguage::parse_file(&changed, Some(&reuse));
    let fresh = parse_php(&changed);
    assert!(fresh.diagnostics.is_empty(), "{:?}", fresh.diagnostics);
    assert!(actual.diagnostics.is_empty(), "{:?}", actual.diagnostics);
    assert_eq!(actual.live_root.text(text), changed);
    assert_eq!(
        actual.live_root.arena.structural_digest,
        fresh.live_root.arena.structural_digest
    );
}
