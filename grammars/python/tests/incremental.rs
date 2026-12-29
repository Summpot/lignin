use lignin_lang_python::{PythonLanguage, parse_python};
use lignin_std::StaticSyntaxLanguage;

#[test]
fn local_and_full_parses_agree_on_writes_and_import_levels() {
    for (stmt, expected) in [
        ("self.x = 1", true),
        ("self . x: int = 1", true),
        ("self.x == 1", false),
        ("self.x.y = 1", false),
        ("self.x[0] = 1", false),
        ("other.x = 1", false),
        ("s = 'self.x = 1'", false),
    ] {
        let src = format!(
            "def f(self):\n    import os, sys as runtime\n    from ..pkg.sub import x\n    from . import sibling\n    {stmt}\n    return x\n"
        );
        let tree = parse_python(&src);
        assert!(tree.diagnostics.is_empty(), "{stmt} {:?}", tree.diagnostics);
        let [entry] = &*tree.boundaries.entries else {
            panic!("expected a single body")
        };
        assert_eq!(entry.has_member_write, expected, "{stmt}");
        let imports: Vec<_> = entry
            .local_imports
            .iter()
            .map(|i| (i.relative_level, i.specifier.as_ref()))
            .collect();
        assert_eq!(imports, [(0, "os"), (0, "sys"), (2, "pkg.sub"), (1, "")]);
        let slice = &src[entry.lex_range.start.0 as usize..entry.lex_range.end.0 as usize];
        let body = (PythonLanguage::PARSER.parse_boundary)(
            entry.rule_id,
            slice,
            &entry.entry_state,
            entry.termination,
        );
        assert!(body.diagnostics.is_empty(), "{stmt} {:?}", body.diagnostics);
        assert_eq!(body.has_member_write, expected, "{stmt}");
        assert_eq!(body.local_imports, entry.local_imports, "{stmt}");
    }
}
