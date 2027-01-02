use lignin_base::{TextRange, TextSize};
use lignin_lang_regex::{
    RegexLanguage, ast, ast::static_token_text as text, parse_regex, parse_regex_root,
};
use lignin_std::StaticSyntaxLanguage;
use lignin_syntax::{BoundaryReuseCtx, TextEdit};

const SOURCE: &str = "(?<id>[a-z]+)(?!\\w)\\k<id>";

#[test]
fn accepts_complete_inputs_losslessly() {
    for source in [
        SOURCE,
        "^(?:ab|cd)([0-9]{2,4})-\\1$",
        "(?<=prefix)[^\\s]+(?=:)",
    ] {
        let tree = parse_regex(source);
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
fn capture_and_reference_are_distinct_atoms() {
    let root = parse_regex_root(SOURCE).unwrap();
    let mut pieces = root.first().unwrap().items();
    let ast::Atom::NamedGroup(group) = pieces.next().unwrap().unwrap().atom().unwrap() else {
        panic!("named capture")
    };
    assert_eq!(group.name().unwrap().text(text), "id");
    let class = group
        .body()
        .unwrap()
        .first()
        .unwrap()
        .items()
        .next()
        .unwrap()
        .unwrap();
    assert!(matches!(class.atom(), Ok(ast::Atom::CharacterClass(_))));
    assert_eq!(class.quantifier().unwrap().count().unwrap().text(text), "+");
    assert!(matches!(
        pieces.next().unwrap().unwrap().atom(),
        Ok(ast::Atom::Lookaround(_))
    ));
    assert!(matches!(
        pieces.next().unwrap().unwrap().atom(),
        Ok(ast::Atom::NamedReference(_))
    ));
}

#[test]
fn malformed_inputs_are_diagnosed_losslessly() {
    for source in ["(?<id>[a-z]+", "[abc"] {
        let tree = parse_regex(source);
        assert!(!tree.diagnostics.is_empty(), "{source:?}");
        assert_eq!(tree.live_root.text(text), source);
    }
}

#[test]
fn edited_parse_matches_fresh_tree() {
    let before = parse_regex(SOURCE);
    let (at, old) = SOURCE.match_indices("a-z").next().unwrap();
    let edit = TextEdit {
        range: TextRange::new(TextSize(at as u32), TextSize((at + old.len()) as u32)),
        replacement: "a-zA-Z".into(),
    };
    let changed = edit.apply(SOURCE);
    let reuse = BoundaryReuseCtx::new(&before, edit.range, edit.delta_bytes()).unwrap();
    let actual = RegexLanguage::parse_file(&changed, Some(&reuse));
    let fresh = parse_regex(&changed);
    assert!(fresh.diagnostics.is_empty(), "{:?}", fresh.diagnostics);
    assert!(actual.diagnostics.is_empty(), "{:?}", actual.diagnostics);
    assert_eq!(actual.live_root.text(text), changed);
    assert_eq!(
        actual.live_root.arena.structural_digest,
        fresh.live_root.arena.structural_digest
    );
}
