use lignin_base::{TextRange, TextSize};
use lignin_lang_ruby::{
    RubyLanguage, ast, ast::static_token_text as text, parse_ruby, parse_ruby_root,
};
use lignin_std::StaticSyntaxLanguage;
use lignin_syntax::{BoundaryReuseCtx, TextEdit};

const SOURCE: &str = "class Cart\n  def names(items)\n    items.map { |item| item[:name] }.compact.sort\n  end\nend\n";

#[test]
fn accepts_complete_inputs_losslessly() {
    for source in [
        SOURCE,
        "message = <<~TEXT\n  Hello #{user.name}!\nTEXT\nputs message\n",
        "users.select(&:active?).map(&:name)\n",
    ] {
        let tree = parse_ruby(source);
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
fn class_body_exposes_named_method() {
    let root = parse_ruby_root(SOURCE).unwrap();
    let ast::Stmt::ClassDecl(class) = root.statements().next().unwrap().unwrap() else {
        panic!("class")
    };
    assert_eq!(class.name().unwrap().text(text), "Cart");
    let ast::Stmt::MethodDecl(method) = class.body().unwrap().stmts().next().unwrap().unwrap()
    else {
        panic!("method")
    };
    assert_eq!(method.name().unwrap().text(text), "names");
    assert!(method.params().is_some());
}

#[test]
fn malformed_inputs_are_diagnosed_losslessly() {
    for source in ["class Cart\n  def names(items)\n", "items.map { |x| x +"] {
        let tree = parse_ruby(source);
        assert!(!tree.diagnostics.is_empty(), "{source:?}");
        assert_eq!(tree.live_root.text(text), source);
    }
}

#[test]
fn edited_parse_matches_fresh_tree() {
    let before = parse_ruby(SOURCE);
    let (at, old) = SOURCE.match_indices(":name").next().unwrap();
    let edit = TextEdit {
        range: TextRange::new(TextSize(at as u32), TextSize((at + old.len()) as u32)),
        replacement: ":full_name".into(),
    };
    let changed = edit.apply(SOURCE);
    let reuse = BoundaryReuseCtx::new(&before, edit.range, edit.delta_bytes()).unwrap();
    let actual = RubyLanguage::parse_file(&changed, Some(&reuse));
    let fresh = parse_ruby(&changed);
    assert!(fresh.diagnostics.is_empty(), "{:?}", fresh.diagnostics);
    assert!(actual.diagnostics.is_empty(), "{:?}", actual.diagnostics);
    assert_eq!(actual.live_root.text(text), changed);
    assert_eq!(
        actual.live_root.arena.structural_digest,
        fresh.live_root.arena.structural_digest
    );
}
