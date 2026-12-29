use std::collections::BTreeSet;

use lignin_base::LanguageKey;
use lignin_base::{TextRange, TextSize};
use lignin_bundled::{LANGUAGES, workspace};
use lignin_db::{RootKind, VfsPath};

#[test]
fn language_ids_and_extensions_are_unambiguous() {
    let ws = workspace();
    let mut ids = BTreeSet::new();
    let mut names = BTreeSet::new();
    let mut exts = BTreeSet::new();
    let registered = ws.languages();
    for lang in LANGUAGES {
        let key = LanguageKey::frontend(lang.name);
        let id = registered.id(&key).unwrap();
        assert!(ids.insert(id));
        assert!(names.insert(lang.name));
        assert_eq!(registered.key(id), &key);
        let bundle = &registered[&id];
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
            assert_eq!(registered.by_extension(ext), Some(id));
        }
    }
    assert_eq!(registered.len(), ids.len());
    assert_eq!(
        registered.by_extension("pyi"),
        ws.language::<lignin_lang_python::PythonLanguage>()
    );
    assert_eq!(registered.by_extension("unregistered"), None);
    assert_eq!(registered.id(&LanguageKey::frontend("unregistered")), None);
}

#[test]
fn only_grammars_with_member_writes_invalidate_the_interface() {
    for (path, python, src) in [
        (
            "pkg/test.go",
            false,
            "package p\ntype T struct { x int }\nfunc f(that, self, this *T) {\n    that.x = 1\n}\n",
        ),
        (
            "pkg/test.py",
            true,
            "class T:\n    def f(self, that, this):\n        before = 0\n        that.x = 1\n        after = 2\n",
        ),
    ] {
        for receiver in ["this", "self"] {
            let mut ws = workspace();
            let lang = ws
                .languages()
                .by_extension(path.rsplit_once('.').unwrap().1)
                .unwrap();
            let id = ws.add_file(VfsPath::new(path), RootKind::Workspace, lang, src);
            let start = src.find("that.x").unwrap() as u32;
            let edit = TextRange::new(TextSize(start), TextSize(start + 4));
            let original_count = ws.parse_count();
            ws.edit_file(id, edit, receiver);
            let snap = ws.snapshot();
            let tree = snap.tree(id).unwrap();
            let expected = python && receiver == "self";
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
            let syntax = ws.shared().languages()[&lang].syntax.clone();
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
    let mut ws = lignin_db::Workspace::new();
    let id = ws.register_syntax::<GoLanguage>().unwrap();
    assert_eq!(Some(id), ws.language::<GoLanguage>());
    let bundle = &ws.languages()[&id];
    assert!(bundle.semantic.is_none() && bundle.facts.is_none());
    let tree = bundle.syntax.parse_file("package p\n", None);
    assert!(tree.diagnostics.is_empty(), "{:?}", tree.diagnostics);
}

#[test]
fn registrations_are_atomic_and_snapshot_forks_keep_their_own_slots() {
    use lignin_db::{LanguageBundle, Workspace};
    use lignin_lang_go::GoLanguage;
    use lignin_lang_python::PythonLanguage;

    let mut ws = Workspace::new();
    let python = ws.register::<PythonLanguage>().unwrap();
    let old = ws.snapshot();
    assert!(ws.register_syntax::<PythonLanguage>().is_err());
    let custom = LanguageKey::plugin("custom");
    assert!(
        ws.register_language(
            custom.clone(),
            &["fresh", "py"],
            LanguageBundle::of::<GoLanguage>()
        )
        .is_err()
    );
    assert_eq!(ws.languages().id(&custom), None);
    assert_eq!(ws.languages().by_extension("fresh"), None);
    assert!(ws.languages()[&python].semantic.is_some());

    let go = ws.register::<GoLanguage>().unwrap();
    let id = ws
        .register_language(
            custom.clone(),
            &["fresh"],
            LanguageBundle::of::<GoLanguage>(),
        )
        .unwrap();
    assert_eq!(ws.shared().languages().by_extension("fresh"), Some(id));
    assert_ne!(id, go);
    assert_eq!(old.languages().len(), 1);
    let mut fork = old.shadow_workspace().unwrap();
    assert_eq!(fork.language::<PythonLanguage>(), Some(python));
    assert!(fork.language::<GoLanguage>().is_none());
    assert!(fork.languages().by_extension("fresh").is_none());
    let fork_id = fork
        .register_language(
            custom.clone(),
            &["custom"],
            LanguageBundle::of::<GoLanguage>(),
        )
        .unwrap();
    assert_ne!(id, fork_id);
    assert_eq!(ws.languages().id(fork.languages().key(fork_id)), Some(id));
    assert_eq!(ws.languages().by_extension("custom"), None);
}
