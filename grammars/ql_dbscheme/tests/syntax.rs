use lignin_base::{TextRange, TextSize};
use lignin_lang_ql_dbscheme::{
    QlDbschemeLanguage, ast, ast::static_token_text as text, parse_ql_dbscheme,
    parse_ql_dbscheme_root,
};
use lignin_std::{AstNode, StaticSyntaxLanguage};
use lignin_syntax::{BoundaryReuseCtx, TextEdit};

const SOURCE: &str = "items(unique int id: @item, varchar(20) label: string ref);\n@node = @item | @group;\ncase @node.kind of 1 = @item | 2 = @group;";

#[test]
fn accepts_complete_inputs_losslessly() {
    for source in [SOURCE, "links(int src: @node ref, int dst: @node ref);"] {
        let tree = parse_ql_dbscheme(source);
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
fn columns_union_members_and_case_branches() {
    let root = parse_ql_dbscheme_root(SOURCE).unwrap();
    let mut entries = root.entries();
    let ast::Entry::Table(table) = entries.next().unwrap().unwrap() else {
        panic!("table")
    };
    assert_eq!(table.name().unwrap().text(text), "items");
    let id = table.first().unwrap();
    assert!(id.unique().is_some());
    assert_eq!(id.field_type().unwrap().text(text), "@item");
    let label = table.rest().next().unwrap().unwrap();
    assert!(label.reference().is_some());
    assert_eq!(
        label.storage().unwrap().syntax().text(text).trim(),
        "varchar(20)"
    );
    let ast::Entry::UnionDecl(union) = entries.next().unwrap().unwrap() else {
        panic!("union")
    };
    assert_eq!(union.rest().len(), 1);
    let ast::Entry::CaseDecl(case) = entries.next().unwrap().unwrap() else {
        panic!("case")
    };
    assert_eq!(case.discriminator().unwrap().text(text), "kind");
    assert_eq!(case.first().unwrap().target().unwrap().text(text), "@item");
}

#[test]
fn malformed_inputs_are_diagnosed_losslessly() {
    for source in ["items(unique int id: ", "@node = @item |"] {
        let tree = parse_ql_dbscheme(source);
        assert!(!tree.diagnostics.is_empty(), "{source:?}");
        assert_eq!(tree.live_root.text(text), source);
    }
}

#[test]
fn edited_parse_matches_fresh_tree() {
    let before = parse_ql_dbscheme(SOURCE);
    let (at, old) = SOURCE.match_indices("20").next().unwrap();
    let edit = TextEdit {
        range: TextRange::new(TextSize(at as u32), TextSize((at + old.len()) as u32)),
        replacement: "255".into(),
    };
    let changed = edit.apply(SOURCE);
    let reuse = BoundaryReuseCtx::new(&before, edit.range, edit.delta_bytes()).unwrap();
    let actual = QlDbschemeLanguage::parse_file(&changed, Some(&reuse));
    let fresh = parse_ql_dbscheme(&changed);
    assert!(fresh.diagnostics.is_empty(), "{:?}", fresh.diagnostics);
    assert!(actual.diagnostics.is_empty(), "{:?}", actual.diagnostics);
    assert_eq!(actual.live_root.text(text), changed);
    assert_eq!(
        actual.live_root.arena.structural_digest,
        fresh.live_root.arena.structural_digest
    );
}
