use lignin_base::FileId;
use lignin_bundled::workspace;
use lignin_db::{
    ImportResolution, RootKind, VfsPath, Workspace, WorkspaceSnapshot, file_import_edges_query,
};
use lignin_lang_go::GoLanguage;
use lignin_lang_python::PythonLanguage;

fn edges(ws: &Workspace, snapshot: &WorkspaceSnapshot, file: FileId) -> Vec<ImportResolution> {
    let sk = snapshot.file_skeleton_input(file).unwrap();
    file_import_edges_query(&snapshot.db, sk, ws.workspace_layout_input().unwrap()).to_vec()
}

#[test]
fn same_name_implementations_and_interfaces_stay_in_their_own_language() {
    let mut ws = workspace();
    let go_id = ws.language::<GoLanguage>().unwrap();
    let python_id = ws.language::<PythonLanguage>().unwrap();
    let files = ws.transaction(|tx| {
        tx.set_manifest(VfsPath::new("go.mod"), "module shared\n");
        for (path, lang, src) in [
            ("lib.go", go_id, "package shared\nfunc Open() {}\n"),
            ("cmd/main.go", go_id, "package main\nimport \"shared\"\n"),
            ("shared.py", python_id, "def open(): pass\n"),
            ("shared.pyi", python_id, "def open() -> None: ...\n"),
            ("main.py", python_id, "import shared\n"),
        ] {
            tx.set_file(VfsPath::new(path), RootKind::Workspace, lang, src);
        }
    });
    let snap = ws.snapshot();
    let layout = snap.layout().unwrap();
    let go = layout.module(go_id, "shared").unwrap();
    let py = layout.module(python_id, "shared").unwrap();
    let package = go.implementation.unwrap();
    let implementation = py.implementation.unwrap();
    let stub = py.interface().unwrap();
    assert!(go.interface().is_none());
    assert_eq!(&*layout.units[&package].files, &[files[1]]);
    assert_eq!(&*layout.units[&implementation].files, &[files[3]]);
    assert_eq!(&*layout.units[&stub].files, &[files[4]]);
    assert_eq!(
        edges(&ws, &snap, files[2]),
        [ImportResolution::Unit(package)]
    );
    assert_eq!(
        edges(&ws, &snap, files[5]),
        [ImportResolution::StubShadowed {
            stub_unit: stub,
            impl_unit: Some(implementation),
        }]
    );
}

#[test]
fn only_registered_languages_contribute_project_rules_and_virtual_roots() {
    let mut ws = Workspace::new();
    let go_id = ws.register::<GoLanguage>().unwrap();
    assert!(ws.manifests().contains("go.mod"));
    assert!(!ws.manifests().contains("pyproject.toml"));
    ws.add_file(
        VfsPath::new("main.go"),
        RootKind::Workspace,
        go_id,
        "package main\n",
    );
    ws.discover_virtual_project();
    let snap = ws.snapshot();
    assert_eq!(snap.vfs.files().count(), 1);
    assert_eq!(snap.layout().unwrap().units.len(), 1);
    assert!(snap.layout().unwrap().modules.contains_key(&go_id));
    let mut ws = Workspace::new();
    let python_id = ws.register::<PythonLanguage>().unwrap();
    assert!(!ws.manifests().contains("go.mod"));
    let file = ws.add_file(
        VfsPath::new("app.py"),
        RootKind::Workspace,
        python_id,
        "# coding=latin-1\nimport os\n",
    );
    ws.discover_virtual_project();
    let snap = ws.snapshot();
    assert!(!snap.vfs.allows_rewrite(file));
    assert!(
        snap.layout()
            .unwrap()
            .module(python_id, "os")
            .unwrap()
            .interface()
            .is_some()
    );
    assert!(
        snap.layout()
            .unwrap()
            .units
            .values()
            .all(|u| u.language == python_id)
    );
}

#[test]
fn project_hook_keeps_same_name_units_separate_and_rejects_ambiguous_origins() {
    use lignin_db::{ProjectMapping, Vfs, WorkspaceLayout};
    let mut vfs = Vfs::new();
    let a = vfs.set_file_str(VfsPath::new("one.go"), RootKind::Workspace, "package p\n");
    let b = vfs.set_file_str(VfsPath::new("two.py"), RootKind::Workspace, "pass\n");
    let view = vfs.snapshot();
    let ws = workspace();
    let go_id = ws.language::<GoLanguage>().unwrap();
    let python_id = ws.language::<PythonLanguage>().unwrap();
    let languages = [(a, go_id), (b, python_id)].into();
    let mut layout = WorkspaceLayout::default();
    let mapping = ProjectMapping {
        members: vec![
            ("one.go".into(), "lib".into()),
            ("two.py".into(), "lib".into()),
        ],
        imports: vec![],
    };
    layout
        .apply_project_mapping(&view, &languages, mapping)
        .unwrap();
    for (lang, file) in [(go_id, a), (python_id, b)] {
        let id = layout.module(lang, "lib").unwrap().implementation.unwrap();
        assert_eq!(&*layout.units[&id].files, &[file]);
    }
    let previous = layout.clone();
    let ambiguous = ProjectMapping {
        members: vec![],
        imports: vec![("lib".into(), "import".into(), "target".into())],
    };
    let err = layout
        .apply_project_mapping(&view, &languages, ambiguous)
        .unwrap_err();
    assert!(err.contains("ambiguous origin unit"), "{err}");
    assert_eq!(layout, previous);
}

#[test]
fn packages_relative_paths_and_data_files_coexist() {
    let mut ws = workspace();
    let java_id = ws.language::<lignin_lang_java::JavaLanguage>().unwrap();
    let javascript_id = ws
        .language::<lignin_lang_javascript::JavascriptLanguage>()
        .unwrap();
    let json_id = ws.language::<lignin_lang_json::JsonLanguage>().unwrap();
    let files = ws.transaction(|tx| {
        for (path, lang, src) in [
            (
                "src/lib/math.js",
                javascript_id,
                "export function twice(x) { return x * 2; }",
            ),
            (
                "src/app/main.mjs",
                javascript_id,
                "import {twice as f} from '../lib/math.js'; f(1)",
            ),
            (
                "src/lib/start.jsx",
                javascript_id,
                "import * as math from './math'; <p>{math.twice(1)}</p>",
            ),
            ("src/lib/config.json", json_id, r#"{"x": true}"#),
            (
                "java/a/Tools.java",
                java_id,
                "/* c */ package lib.math; public class Tools {}",
            ),
            (
                "java/a/Item.java",
                java_id,
                "package lib.math; record Item(int x) {}",
            ),
            (
                "java/b/Main.java",
                java_id,
                "package app; import lib.math.Tools; class Main { Tools x; }",
            ),
            (
                "java/b/More.java",
                java_id,
                "package app; import lib.math.*; class More { Item y; }",
            ),
            (
                "java/b/package-info.java",
                java_id,
                "@Tag(value = Tools.class) package app; import lib.math.Tools;",
            ),
        ] {
            tx.set_file(VfsPath::new(path), RootKind::Workspace, lang, src);
        }
    });
    ws.discover_virtual_project();
    let snap = ws.snapshot();
    let layout = snap.layout().unwrap();
    let target = |lang, name| layout.module(lang, name).unwrap().implementation.unwrap();
    let js = target(javascript_id, "src/lib/math.js");
    let java = target(java_id, "lib.math");
    assert_eq!(&*layout.units[&java].files, &files[4..6]);
    assert_eq!(&*layout.units[&target(java_id, "app")].files, &files[6..]);
    assert_eq!(&*layout.units[&js].files, &files[..1]);
    for (index, unit) in [(1, js), (2, js), (6, java), (7, java), (8, java)] {
        assert_eq!(
            edges(&ws, &snap, files[index]),
            [ImportResolution::Unit(unit)],
            "file {index}"
        );
    }
    assert!(edges(&ws, &snap, files[3]).is_empty());
    assert!(layout.module(json_id, "src/lib/config.json").is_some());
    for id in files {
        assert!(
            snap.diagnostics(id).is_empty(),
            "{:?}",
            snap.diagnostics(id)
        );
    }
}

#[test]
fn rust_module_files_and_css_import_paths_are_relative_to_their_own_origins() {
    let mut ws = workspace();
    let rust = ws.language::<lignin_lang_rust::RustLanguage>().unwrap();
    let css = ws.language::<lignin_lang_css::CssLanguage>().unwrap();
    let html = ws.language::<lignin_lang_html::HtmlLanguage>().unwrap();
    for (extension, language) in [("html", html), ("htm", html), ("rs", rust), ("css", css)] {
        assert_eq!(ws.languages().by_extension(extension), Some(language));
    }
    let files = ws.transaction(|tx| {
        for (path, lang, src) in [
            ("src/lib.rs", rust, "pub mod model; mod local { fn f() {} }"),
            ("src/model/mod.rs", rust, "mod util; pub struct User;"),
            ("src/model/util.rs", rust, "use super::User;"),
            ("src/app.rs", rust, "use crate::model::{User as Client};"),
            ("styles/base.css", css, ":root { --ink: blue; }"),
            ("styles/main.css", css, "@import 'base.css' print;"),
            (
                "styles/nested/page.css",
                css,
                "@import url('../base.css?rev=1'); @import 'https://example.org/a.css';",
            ),
            ("home.htm", html, "<main><p>OK</main>"),
            ("src/feature.rs", rust, "use helpers::load;"),
            ("src/feature/helpers.rs", rust, "pub fn load() {}"),
            ("example.rs", rust, "mod support;"),
            ("support.rs", rust, "pub struct Config;"),
            ("styles/colors.css", css, "@IMPORT Url('base.css');"),
            ("styles/fonts.css", css, "@import URL(base.css);"),
        ] {
            tx.set_file(VfsPath::new(path), RootKind::Workspace, lang, src);
        }
    });
    ws.discover_virtual_project();
    let snap = ws.snapshot();
    let layout = snap.layout().unwrap();
    let target = |lang, name| layout.module(lang, name).unwrap().implementation.unwrap();
    let model = target(rust, "src/model");
    let util = target(rust, "src/model/util");
    let base = target(css, "styles/base.css");
    for (index, unit) in [
        (0, model),
        (1, util),
        (2, model),
        (3, model),
        (5, base),
        (6, base),
        (8, target(rust, "src/feature/helpers")),
        (10, target(rust, "support")),
        (12, base),
        (13, base),
    ] {
        assert_eq!(
            edges(&ws, &snap, files[index]),
            [ImportResolution::Unit(unit)],
            "file {index}"
        );
    }
    assert!(edges(&ws, &snap, files[7]).is_empty());
    assert!(layout.module(html, "home.htm").is_some());
}
