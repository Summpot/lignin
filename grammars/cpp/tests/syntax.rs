use lignin_base::{TextRange, TextSize};
use lignin_lang_cpp::{
    CppLanguage, ast, ast::static_token_text as text, parse_cpp, parse_cpp_root,
};
use lignin_std::{AstNode, StaticSyntaxLanguage};
use lignin_syntax::{BoundaryReuseCtx, TextEdit};

const SOURCE: &str = "namespace demo { const char *s = R\"tag(a)\"b\nc)tag\"; }";

#[test]
fn accepts_complete_inputs_losslessly() {
    for source in [
        SOURCE,
        "template<class T> auto wrap(T x) { return Box<Vec<T>>(x); }",
        "namespace io { std::vector<std::vector<int>> rows; }",
    ] {
        let tree = parse_cpp(source);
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
fn raw_string_stays_inside_namespace() {
    let root = parse_cpp_root(SOURCE).unwrap();
    let ast::Item::NamespaceDecl(namespace) = root.items().next().unwrap().unwrap() else {
        panic!("namespace")
    };
    assert_eq!(namespace.name().unwrap().text(text), "demo");
    let body = namespace
        .syntax()
        .children(text)
        .into_iter()
        .find_map(ast::NamespaceBody::cast)
        .unwrap();
    assert_eq!(body.items().len(), 1);
    assert!(matches!(body.items().next(), Some(Ok(ast::Item::Stmt(_)))));
}

#[test]
fn malformed_inputs_are_diagnosed_losslessly() {
    for source in ["namespace demo { int x;", "template<class T> struct Box {"] {
        let tree = parse_cpp(source);
        assert!(!tree.diagnostics.is_empty(), "{source:?}");
        assert_eq!(tree.live_root.text(text), source);
    }
}

#[test]
fn edited_parse_matches_fresh_tree() {
    let before = parse_cpp(SOURCE);
    let (at, old) = SOURCE.match_indices("b\nc").next().unwrap();
    let edit = TextEdit {
        range: TextRange::new(TextSize(at as u32), TextSize((at + old.len()) as u32)),
        replacement: "b)other\"\nc".into(),
    };
    let changed = edit.apply(SOURCE);
    let reuse = BoundaryReuseCtx::new(&before, edit.range, edit.delta_bytes()).unwrap();
    let actual = CppLanguage::parse_file(&changed, Some(&reuse));
    let fresh = parse_cpp(&changed);
    assert!(fresh.diagnostics.is_empty(), "{:?}", fresh.diagnostics);
    assert!(actual.diagnostics.is_empty(), "{:?}", actual.diagnostics);
    assert_eq!(actual.live_root.text(text), changed);
    assert_eq!(
        actual.live_root.arena.structural_digest,
        fresh.live_root.arena.structural_digest
    );
}
