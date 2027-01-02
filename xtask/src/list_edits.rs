//! Differential checks for the generated list entry points, independent of
//! the optional performance harness.
use std::sync::Arc;

use lignin_base::{TextRange, TextSize};
use lignin_std::StaticSyntaxLanguage;
use lignin_syntax::{BoundaryReuseCtx, LigninFileTree, TextEdit};

fn edit<L: StaticSyntaxLanguage>(
    text: &mut String,
    old: &LigninFileTree,
    needle: &str,
    replacement: &str,
    expect_splice: bool,
) -> LigninFileTree {
    let at = text.find(needle).unwrap();
    let edit = TextEdit {
        range: TextRange::new(TextSize(at as u32), TextSize((at + needle.len()) as u32)),
        replacement: replacement.into(),
    };
    let reuse = BoundaryReuseCtx::new(old, edit.range, edit.delta_bytes()).unwrap();
    *text = edit.apply(text);
    let next = L::parse_file(text, Some(&reuse));
    verify::<L>(text, &next);
    let parsed = next.boundaries.list.as_ref().and_then(|l| l.reparsed_items);
    assert_eq!(
        parsed.is_some(),
        expect_splice,
        "edit {needle:?} -> {replacement:?}"
    );
    next
}

#[test]
fn splice_nested_separated_lists_across_repeated_unicode_edits() {
    use lignin_lang_json::JsonLanguage;
    let items = (0..40)
        .map(|i| format!(r#"{{"id": {i}, "label": "item-{i}"}}"#))
        .collect::<Vec<_>>()
        .join(",\r\n");
    let mut text = format!(r#"{{"a": [0], "items": [{items}], "after": true}}"#);
    let mut tree = JsonLanguage::parse_file(&text, None);
    for (needle, replacement) in [
        ("item-12", "中文🍂"),
        ("中文🍂", "a"),
        (
            r#""id": 18"#,
            "\"id\": [1,2], /* 多行\r\n注释 */ \"new\": 23",
        ),
        (r#"{"id": 21"#, "true,\r\nnull,\r\n{\"id\": 21"),
        ("true,\r\nnull,\r\n", ""),
        ("item-27", "last"),
    ] {
        tree = edit::<JsonLanguage>(&mut text, &tree, needle, replacement, true);
    }
    let invalid = edit::<JsonLanguage>(&mut text, &tree, "item-30\"", "missing", false);
    assert!(!invalid.diagnostics.is_empty() || invalid.is_incomplete());
}

#[test]
fn reuse_headers_and_bodies_around_a_new_go_declaration() {
    use lignin_lang_go::GoLanguage;
    let mut text = "package p\n\ntype A int\ntype B string\n".to_owned();
    for i in 0..32 {
        text.push_str(&format!("func f{i}() int {{ return {i} }}\n"));
    }
    let old = GoLanguage::parse_file(&text, None);
    let next = edit::<GoLanguage>(
        &mut text,
        &old,
        "func f16",
        "// comment\nfunc inserted() {}\nfunc f16",
        true,
    );
    for (i, j) in [(0, 0), (14, 14), (16, 17), (31, 32)] {
        let a = &old.boundaries.entries[i];
        let b = &next.boundaries.entries[j];
        assert!(Arc::ptr_eq(&a.subtree.arena, &b.subtree.arena));
        assert!(Arc::ptr_eq(&a.ast_ids, &b.ast_ids));
    }
    // A paste can contain more new anchors than there are old items.
    let pasted = (0..40)
        .map(|i| format!("func paste{i}() {{}}\n"))
        .collect::<String>();
    let marker = format!("{pasted}func inserted");
    let inserted = edit::<GoLanguage>(&mut text, &next, "func inserted", &marker, true);
    let next = edit::<GoLanguage>(&mut text, &inserted, &marker, "func inserted", true);
    let collision = format!("{pasted}func f31");
    edit::<GoLanguage>(&mut text.clone(), &next, "func inserted", &collision, false);
    // A name collision changes the occurrence number outside the window.
    edit::<GoLanguage>(&mut text, &next, "func inserted", "func f31", false);
}

#[test]
fn nested_modes_and_mismatched_closing_tags() {
    use lignin_lang_html::HtmlLanguage;
    let mut text = format!(
        "<main>{}</main>",
        (0..30)
            .map(|i| format!("<p title='x'>item-{i}</p>"))
            .collect::<String>()
    );
    let old = HtmlLanguage::parse_file(&text, None);
    let next = edit::<HtmlLanguage>(
        &mut text,
        &old,
        "item-15",
        "<script>const text = '<p>';</script>",
        true,
    );
    let invalid = edit::<HtmlLanguage>(&mut text, &next, "item-19</p>", "item-19</h1>", false);
    assert!(!invalid.diagnostics.is_empty() || invalid.is_incomplete());
}

#[test]
fn edges_and_unterminated_delimiters_use_the_file_parser() {
    use lignin_lang_rust::RustLanguage;
    let mut text = (0..32)
        .map(|i| format!("fn f{i}() {{ let n = {i}; }}\n"))
        .collect::<String>();
    let original = RustLanguage::parse_file(&text, None);
    let mut first = text.clone();
    edit::<RustLanguage>(&mut first, &original, "fn f0", "pub fn head", false);
    let mut last = text.clone();
    edit::<RustLanguage>(&mut last, &original, "fn f31", "fn tail", false);
    let next = edit::<RustLanguage>(
        &mut text,
        &original,
        "let n = 15",
        r##"let n = r#"a/*b*/"#"##,
        true,
    );
    edit::<RustLanguage>(&mut text, &next, "fn f20", "/* fn f20", false);
}

#[test]
fn list_annotations_require_a_single_named_repetition() {
    for decl in [
        "(@reparse-list other) (field xs (* Atom))",
        "(@reparse-list xs) (field xs Atom)",
        "(@reparse-list xs) (@reparse-list xs) (field xs (* Atom))",
        "(@reparse-list xs) (field xs (* BYTE))",
    ] {
        let source = format!(
            r#"(grammar test (lexer (mode default (token BYTE "x"))) (node Root {decl}) (node Atom BYTE))"#
        );
        let err = lignin_codegen::lower_source(&source, None).err().unwrap();
        assert!(err.contains("@reparse-list"), "{err}");
    }
}

fn verify<L: StaticSyntaxLanguage>(text: &str, next: &LigninFileTree) {
    let full = L::parse_file(text, None);
    assert_eq!(next.live_root.text(L::static_token_text), text);
    assert_eq!(
        next.live_root.arena.structural_digest,
        full.live_root.arena.structural_digest
    );
    assert_eq!(
        next.erased_skeleton.arena.structural_digest,
        full.erased_skeleton.arena.structural_digest
    );
    assert!(crate::verify_lir::same_identities(next, &full));
    assert_eq!(next.diagnostics, full.diagnostics);
}

#[test]
fn leaf_edits_and_file_fallback_keep_list_checkpoints_usable() {
    use lignin_lang_rust::RustLanguage;
    use lignin_syntax::incremental::{LiveDigestCache, patch_live_root_external};
    let mut text = (0..48)
        .map(|i| format!("fn f{i}() {{ let n = {i}; }}\n"))
        .collect::<String>();
    let original = RustLanguage::parse_file(&text, None);
    // Changing the head of the file requires a file parse which skips bodies.
    let mut tree = edit::<RustLanguage>(&mut text, &original, "fn f0", "pub fn head", false);
    let mut cache = LiveDigestCache::default();
    for (from, to, suffix, target) in [
        ("= 12;", "= 123456;", "fn f32", "fn middle"),
        ("= 123456;", "= 98;", "fn middle", "fn short"),
        ("= 98;", "= 99;", "fn short", "fn f32"),
    ] {
        let start = text.find(from).unwrap() as u32;
        let change = TextEdit {
            range: TextRange::new(TextSize(start), TextSize(start + from.len() as u32)),
            replacement: to.into(),
        };
        text = change.apply(&text);
        let updated = tree
            .boundaries
            .reparse_leaf(&text, &change, RustLanguage::PARSER.parse_boundary)
            .unwrap();
        let old = tree.boundaries.find_by_id(updated.id).unwrap();
        patch_live_root_external(
            &mut tree.live_root,
            &old.subtree,
            updated.subtree.clone(),
            &mut cache,
        )
        .unwrap();
        Arc::make_mut(&mut tree.boundaries).replace_leaf(updated);
        verify::<RustLanguage>(&text, &tree);
        assert!(
            tree.boundaries
                .list
                .as_ref()
                .unwrap()
                .reparsed_items
                .is_none()
        );
        tree = edit::<RustLanguage>(&mut text, &tree, suffix, target, true);
        assert!(
            tree.boundaries
                .list
                .as_ref()
                .unwrap()
                .reparsed_items
                .unwrap()
                < 12
        );
    }
}

#[test]
fn a_deleted_comment_terminator_can_absorb_the_next_function() {
    use lignin_lang_go::GoLanguage;
    let mut text =
        "package p\nfunc a() int { return x/*note*/*y }\nfunc b() int { return z/*end*/*w }\n"
            .to_string();
    let old = GoLanguage::parse_file(&text, None);
    assert_eq!(old.boundaries.entries.len(), 2);
    let at = text.find("*/").unwrap() as u32;
    let change = TextEdit {
        range: TextRange::new(TextSize(at), TextSize(at + 1)),
        replacement: String::new(),
    };
    let next = change.apply(&text);
    assert!(
        old.boundaries
            .reparse_leaf(&next, &change, GoLanguage::PARSER.parse_boundary)
            .is_none()
    );
    let tree = edit::<GoLanguage>(&mut text, &old, "*/", "/", false);
    assert_eq!(tree.boundaries.entries.len(), 1);
}

#[test]
fn removing_the_last_newline_updates_boundary_termination() {
    use lignin_lang_java::JavaLanguage;
    use lignin_syntax::BoundaryTermination;
    let methods = (0..24)
        .map(|i| format!("int f{i}() {{\r\n return {i};\r\n }}\r\n"))
        .collect::<String>();
    let mut text = format!("class A {{\r\n{methods}}}");
    let old = JavaLanguage::parse_file(&text, None);
    let before = "\r\n return 12;\r\n";
    let at = text.find(before).unwrap() as u32;
    let change = TextEdit {
        range: TextRange::new(TextSize(at), TextSize(at + before.len() as u32)),
        replacement: " return 1;".to_owned(),
    };
    let next = change.apply(&text);
    assert!(
        old.boundaries
            .reparse_leaf(&next, &change, JavaLanguage::PARSER.parse_boundary)
            .is_none()
    );
    let tree = edit::<JavaLanguage>(&mut text, &old, before, &change.replacement, true);
    assert_eq!(
        tree.boundaries.entries[12].termination,
        BoundaryTermination::SingleLineSuite
    );
}

#[test]
fn the_last_nested_python_body_contributes_to_its_parent_span() {
    use lignin_lang_python::PythonLanguage;
    let mut text =
        "def first():\n    pass\n\ndef outer():\n    def inner():\n        return 42\n".to_owned();
    let old = PythonLanguage::parse_file(&text, None);
    let next = edit::<PythonLanguage>(&mut text, &old, "first", "renamed", false);
    let outer = next
        .boundaries
        .entries
        .iter()
        .find(|e| !e.subtree.arena.externals.is_empty())
        .unwrap();
    assert_eq!(outer.tight_range.end().0 as usize, text.trim_end().len());
    let inner = &outer.subtree.arena.externals[0];
    assert!(
        old.boundaries
            .entries
            .iter()
            .any(|e| Arc::ptr_eq(&e.subtree.arena, &inner.arena))
    );
}

#[test]
fn inserting_a_typedef_invalidates_a_context_free_declaration_list() {
    fn check<L: StaticSyntaxLanguage>() {
        let mut source = (0..32)
            .map(|i| format!("int f{i}(void) {{ return sizeof(T); }}\n"))
            .collect::<String>();
        let original = L::parse_file(&source, None);
        let renamed = edit::<L>(&mut source, &original, "int f15", "int middle", true);
        let next = edit::<L>(
            &mut source,
            &renamed,
            "int middle",
            "typedef int T;\nint middle",
            false,
        );
        assert!(next.diagnostics.is_empty());
        assert!(next.boundaries.list.is_none());
        let reverted = edit::<L>(&mut source, &next, "typedef int T;\n", "", false);
        assert!(reverted.boundaries.list.is_some());
    }
    check::<lignin_lang_c::CLanguage>();
    check::<lignin_lang_cpp::CppLanguage>();
}

#[test]
fn incremental_declarations_preserve_bodies() {
    fn check<L: StaticSyntaxLanguage>(prefix: &str, item: &str, suffix: &str) {
        let mut source = prefix.to_owned();
        for i in 0..32 {
            source.push_str(&item.replace("$id", &i.to_string()));
        }
        source.push_str(suffix);
        let original = L::parse_file(&source, None);
        assert!(original.diagnostics.is_empty());
        let updated = edit::<L>(&mut source, &original, "f16", "renamed", true);
        let reverted = edit::<L>(&mut source, &updated, "renamed", "f16", true);
        assert_eq!(
            original.live_root.arena.structural_digest,
            reverted.live_root.arena.structural_digest
        );
    }
    check::<lignin_lang_typescript::TypescriptLanguage>(
        "",
        "function f$id<T>(x:T) { return g<T>(x); }\n",
        "",
    );
    check::<lignin_lang_tsx::TsxLanguage>(
        "",
        "function f$id(x: T) { return <UI.Row>{x}</UI.Row>; }\n",
        "",
    );
    check::<lignin_lang_csharp::CsharpLanguage>("class C {\n", "int f$id(int x) => x + 1;\n", "}");
    check::<lignin_lang_bash::BashLanguage>("", "f$id() { echo $1; }\n", "");
    check::<lignin_lang_ruby::RubyLanguage>("", "def f$id(x)\n  x + 1\nend\n", "");
    check::<lignin_lang_php::PhpLanguage>("<?php\n", "function f$id($x) { return $x + 1; }\n", "");
    check::<lignin_lang_julia::JuliaLanguage>("", "function f$id(x)\n  x + 1\nend\n", "");
    check::<lignin_lang_ql::QlLanguage>("", "int f$id(int x) { result = x + 1 }\n", "");
    check::<lignin_lang_ql_dbscheme::QlDbschemeLanguage>("", "f$id(int x: int ref);\n", "");
    check::<lignin_lang_jsdoc::JsdocLanguage>("/**\n", " * @param {number} f$id\n", " */");
    check::<lignin_lang_regex::RegexLanguage>("start", "|f$id[a-z]+", "$");
    check::<lignin_lang_embedded_template::EmbeddedTemplateLanguage>("", "<%= f$id %>\n", "");
    check::<lignin_lang_ocaml::OcamlLanguage>("", "let f$id x = x + 1\n", "");
    check::<lignin_lang_scala::ScalaLanguage>("", "def f$id(x: Int) = x + 1\n", "");
    check::<lignin_lang_haskell::HaskellLanguage>("", "f$id x = x + 1\n", "");
    check::<lignin_lang_verilog::VerilogLanguage>("", "module f$id; wire x; endmodule\n", "");
    check::<lignin_lang_agda::AgdaLanguage>("", "f$id x = x\n", "");
    check::<lignin_lang_fluent::FluentLanguage>("", "f$id = Hello, { $name }!\n", "");
}
