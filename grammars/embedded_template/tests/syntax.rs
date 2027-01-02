use lignin_base::{TextRange, TextSize};
use lignin_lang_embedded_template::{
    EmbeddedTemplateLanguage, ast, ast::static_token_text as text, parse_embedded_template,
    parse_embedded_template_root,
};
use lignin_std::{AstNode, StaticSyntaxLanguage};
use lignin_syntax::{BoundaryReuseCtx, TextEdit};

const SOURCE: &str = "<%# note %><% if user %><%= user.name -%><% end %>";

#[test]
fn accepts_complete_inputs_losslessly() {
    for source in [
        SOURCE,
        "<ul><% users.forEach(function(u) { %><li><%- u.name %></li><% }); %></ul>",
        "<p><%%= literal %></p>",
    ] {
        let tree = parse_embedded_template(source);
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
fn directives_comments_and_output_are_distinct() {
    let root = parse_embedded_template_root(SOURCE).unwrap();
    let mut parts = root.parts();
    assert!(matches!(
        parts.next(),
        Some(Ok(ast::Part::CommentDirective(_)))
    ));
    assert!(matches!(parts.next(), Some(Ok(ast::Part::Directive(_)))));
    let ast::Part::OutputDirective(output) = parts.next().unwrap().unwrap() else {
        panic!("output")
    };
    assert_eq!(output.open().unwrap().text(text), "<%=");
    assert_eq!(output.code().unwrap().syntax().text(text), " user.name ");
    assert_eq!(output.close().unwrap().text(text), "-%>");
    assert!(matches!(parts.next(), Some(Ok(ast::Part::Directive(_)))));
    assert!(parts.next().is_none());
}

#[test]
fn malformed_inputs_are_diagnosed_losslessly() {
    for source in ["before <%= user.name", "<%# no close"] {
        let tree = parse_embedded_template(source);
        assert!(!tree.diagnostics.is_empty(), "{source:?}");
        assert_eq!(tree.live_root.text(text), source);
    }
}

#[test]
fn edited_parse_matches_fresh_tree() {
    let before = parse_embedded_template(SOURCE);
    let (at, old) = SOURCE.match_indices("user.name").next().unwrap();
    let edit = TextEdit {
        range: TextRange::new(TextSize(at as u32), TextSize((at + old.len()) as u32)),
        replacement: "user.display_name".into(),
    };
    let changed = edit.apply(SOURCE);
    let reuse = BoundaryReuseCtx::new(&before, edit.range, edit.delta_bytes()).unwrap();
    let actual = EmbeddedTemplateLanguage::parse_file(&changed, Some(&reuse));
    let fresh = parse_embedded_template(&changed);
    assert!(fresh.diagnostics.is_empty(), "{:?}", fresh.diagnostics);
    assert!(actual.diagnostics.is_empty(), "{:?}", actual.diagnostics);
    assert_eq!(actual.live_root.text(text), changed);
    assert_eq!(
        actual.live_root.arena.structural_digest,
        fresh.live_root.arena.structural_digest
    );
}
