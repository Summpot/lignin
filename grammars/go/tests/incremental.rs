use lignin_lang_go::{GoLanguage, parse_go};
use lignin_std::StaticSyntaxLanguage;

#[test]
fn ordinary_identifiers_do_not_contribute_to_the_interface() {
    let src = "package p\ntype T struct { x int }\nfunc f(self *T) {\n    self.x = 1\n}\n";
    let tree = parse_go(src);
    assert!(tree.diagnostics.is_empty(), "{:?}", tree.diagnostics);
    let [entry] = &*tree.boundaries.entries else {
        panic!("expected a single body")
    };
    assert!(!entry.has_member_write);
    assert!(entry.local_imports.is_empty());
    let slice = &src[entry.lex_range.start.0 as usize..entry.lex_range.end.0 as usize];
    let body = (GoLanguage::PARSER.parse_boundary)(
        entry.rule_id,
        slice,
        &entry.entry_state,
        entry.termination,
    );
    assert!(body.diagnostics.is_empty(), "{:?}", body.diagnostics);
    assert!(!body.has_member_write);
    assert!(body.local_imports.is_empty());
}
