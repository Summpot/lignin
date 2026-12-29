use std::collections::BTreeSet;

use lignin_base::{TextRange, TextSize};
use lignin_bundled::{LANGUAGES, by_extension, by_name, extensions, plugin_id, workspace};
use lignin_db::{RootKind, VfsPath};

#[test]
fn language_ids_and_extensions_are_unambiguous() {
    let ws = workspace();
    let mut ids = BTreeSet::new();
    let mut names = BTreeSet::new();
    let mut exts = BTreeSet::new();
    let registered = ws.shared().languages.read();
    let mappings = extensions();
    for lang in LANGUAGES {
        assert!(ids.insert(lang.id));
        assert!(names.insert(lang.name));
        assert_eq!(by_name(lang.name), Some(lang.id));
        let bundle = &registered[&lang.id];
        assert_eq!(bundle.syntax.language_id(), lang.id);
        assert!(bundle.facts.is_some());
        assert_eq!(
            bundle
                .semantic
                .as_ref()
                .unwrap()
                .scope_config()
                .language_name,
            lang.name
        );
        for &ext in lang.extensions {
            assert!(exts.insert(ext));
            assert_eq!(by_extension(ext), Some(lang.id));
            assert_eq!(mappings.get(ext), Some(&lang.id));
        }
    }
    assert_eq!(registered.len(), ids.len());
    assert_eq!(mappings.len(), exts.len());
    assert_eq!(by_extension("pyi"), Some(lignin_bundled::PYTHON));
    assert_eq!(by_extension("unregistered"), None);
    assert_eq!(by_name("unregistered"), None);
    assert!(!ids.contains(&plugin_id(0).unwrap()));
    assert_eq!(plugin_id(1).unwrap().0, plugin_id(0).unwrap().0 + 1);
    assert_eq!(plugin_id(usize::MAX), None);
}

#[test]
fn only_grammars_with_member_writes_invalidate_the_interface() {
    for (path, lang, src) in [
        (
            "pkg/test.go",
            lignin_bundled::GO,
            "package p\ntype T struct { x int }\nfunc f(that, self, this *T) {\n    that.x = 1\n}\n",
        ),
        (
            "pkg/test.py",
            lignin_bundled::PYTHON,
            "class T:\n    def f(self, that, this):\n        before = 0\n        that.x = 1\n        after = 2\n",
        ),
    ] {
        for receiver in ["this", "self"] {
            let mut ws = workspace();
            let id = ws.add_file(VfsPath::new(path), RootKind::Workspace, lang, src);
            let start = src.find("that.x").unwrap() as u32;
            let edit = TextRange::new(TextSize(start), TextSize(start + 4));
            let original_count = ws.parse_count();
            ws.edit_file(id, edit, receiver);
            let snap = ws.snapshot();
            let tree = snap.tree(id).unwrap();
            let expected = lang == lignin_bundled::PYTHON && receiver == "self";
            // A local parse always runs. Only a change to the interface requires a full parse.
            assert_eq!(
                ws.parse_count() - original_count,
                1 + usize::from(expected),
                "{path} {receiver}"
            );
            assert!(tree.diagnostics.is_empty(), "{:?}", tree.diagnostics);
            assert_eq!(tree.boundaries.entries.len(), 1);
            let entry = &tree.boundaries.entries[0];
            assert_eq!(entry.has_member_write, expected, "{path} {receiver}");
            let syntax = ws.shared().languages.read()[&lang].syntax.clone();
            let new_text = src.replace("that.x", &format!("{receiver}.x"));
            let full = syntax.parse_file(&new_text, None);
            assert_eq!(
                entry.has_member_write,
                full.boundaries.entries[0].has_member_write
            );
            assert_eq!(
                tree.live_root.arena.structural_digest,
                full.live_root.arena.structural_digest
            );
            assert_eq!(
                tree.live_root.text(|kind| syntax.static_token_text(kind)),
                new_text
            );
        }
    }
}

#[test]
fn syntax_only_registration_needs_no_semantics() {
    use lignin_lang_go::GoLanguage;
    let bundle = lignin_db::LanguageBundle::syntax_only::<GoLanguage>();
    assert_eq!(bundle.language_id, lignin_bundled::GO);
    assert!(bundle.semantic.is_none() && bundle.facts.is_none());
    let tree = bundle.syntax.parse_file("package p\n", None);
    assert!(tree.diagnostics.is_empty(), "{:?}", tree.diagnostics);
}
