use lignin_lang_lig::{ast, parse_lig, parse_lig_root};

#[test]
fn grammar_is_lossless_and_has_a_typed_root() {
    let source = include_str!("../lig.lig");
    let tree = parse_lig(source);
    assert!(tree.diagnostics.is_empty(), "{:?}", tree.diagnostics);
    assert_eq!(tree.live_root.text(ast::static_token_text), source);
    assert!(parse_lig_root(source).is_some());
}
