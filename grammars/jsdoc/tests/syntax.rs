use lignin_base::{TextRange, TextSize};
use lignin_lang_jsdoc::{
    JsdocLanguage, ast, ast::static_token_text as text, parse_jsdoc, parse_jsdoc_root,
};
use lignin_std::{AstNode, StaticSyntaxLanguage};
use lignin_syntax::{BoundaryReuseCtx, TextEdit};

const SOURCE: &str =
    "/** Find {@link User}.\n * @param {{id: number}} user - Input\n * @returns {string} Name\n */";
const EXAMPLE: &str = "/** @example\n * ```js\n * // @param is code\n * lookup(42)\n * ```\n */";

#[test]
fn accepts_complete_inputs_losslessly() {
    for source in [
        SOURCE,
        EXAMPLE,
        "/** @param {number} [limit=10] - Maximum */",
    ] {
        let tree = parse_jsdoc(source);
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
fn parameter_keeps_record_type_and_name() {
    let root = parse_jsdoc_root(SOURCE).unwrap();
    let ast::DocumentComment::Comment(comment) = root.comment().unwrap() else {
        panic!("doc comment")
    };
    let mut tags = comment.tags();
    let ast::Tag::ParamTag(param) = tags.next().unwrap().unwrap() else {
        panic!("parameter")
    };
    assert_eq!(
        param.field_type().unwrap().syntax().text(text).trim(),
        "{{id: number}}"
    );
    let ast::Parameter::Name(name) = param.parameter().unwrap() else {
        panic!("parameter name")
    };
    assert_eq!(name.name().unwrap().text(text), "user");
    assert!(matches!(tags.next(), Some(Ok(ast::Tag::TypeTag(_)))));
}

#[test]
fn tag_inside_fence_stays_in_example() {
    let root = parse_jsdoc_root(EXAMPLE).unwrap();
    let ast::DocumentComment::Comment(comment) = root.comment().unwrap() else {
        panic!("doc comment")
    };
    assert_eq!(comment.tags().len(), 1);
    let ast::Tag::PlainTag(example) = comment.tags().next().unwrap().unwrap() else {
        panic!("example tag")
    };
    assert_eq!(example.tag().unwrap().text(text), "@example");
    let mut parts = example.description().unwrap().parts();
    assert!(matches!(parts.next(), Some(Ok(ast::Part::CodeBlock(_)))));
}

#[test]
fn malformed_inputs_are_diagnosed_losslessly() {
    for source in ["/** @param {number x */", "/** @example\n * ```js\n * x()"] {
        let tree = parse_jsdoc(source);
        assert!(!tree.diagnostics.is_empty(), "{source:?}");
        assert_eq!(tree.live_root.text(text), source);
    }
}

#[test]
fn edited_parse_matches_fresh_tree() {
    let before = parse_jsdoc(SOURCE);
    let (at, old) = SOURCE.match_indices("number").next().unwrap();
    let edit = TextEdit {
        range: TextRange::new(TextSize(at as u32), TextSize((at + old.len()) as u32)),
        replacement: "string[]".into(),
    };
    let changed = edit.apply(SOURCE);
    let reuse = BoundaryReuseCtx::new(&before, edit.range, edit.delta_bytes()).unwrap();
    let actual = JsdocLanguage::parse_file(&changed, Some(&reuse));
    let fresh = parse_jsdoc(&changed);
    assert!(fresh.diagnostics.is_empty(), "{:?}", fresh.diagnostics);
    assert!(actual.diagnostics.is_empty(), "{:?}", actual.diagnostics);
    assert_eq!(actual.live_root.text(text), changed);
    assert_eq!(
        actual.live_root.arena.structural_digest,
        fresh.live_root.arena.structural_digest
    );
}
