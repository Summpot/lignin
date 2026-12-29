use lignin_base::FileId;
use lignin_bundled::{GO, PYTHON, workspace};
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
    let files = ws.transaction(|tx| {
        tx.set_manifest(VfsPath::new("go.mod"), "module shared\n");
        for (path, lang, src) in [
            ("lib.go", GO, "package shared\nfunc Open() {}\n"),
            ("cmd/main.go", GO, "package main\nimport \"shared\"\n"),
            ("shared.py", PYTHON, "def open(): pass\n"),
            ("shared.pyi", PYTHON, "def open() -> None: ...\n"),
            ("main.py", PYTHON, "import shared\n"),
        ] {
            tx.set_file(VfsPath::new(path), RootKind::Workspace, lang, src);
        }
    });
    let snap = ws.snapshot();
    let layout = snap.layout().unwrap();
    let go = layout.module(GO, "shared").unwrap();
    let py = layout.module(PYTHON, "shared").unwrap();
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
    ws.register_language(lignin_db::LanguageBundle::of::<GoLanguage>());
    assert!(ws.manifests().contains("go.mod"));
    assert!(!ws.manifests().contains("pyproject.toml"));
    ws.add_file(
        VfsPath::new("main.go"),
        RootKind::Workspace,
        GO,
        "package main\n",
    );
    ws.discover_virtual_project();
    let snap = ws.snapshot();
    assert_eq!(snap.vfs.files().count(), 1);
    assert_eq!(snap.layout().unwrap().units.len(), 1);
    assert!(snap.layout().unwrap().modules.contains_key(&GO));
    let mut ws = Workspace::new();
    ws.register_language(lignin_db::LanguageBundle::of::<PythonLanguage>());
    assert!(!ws.manifests().contains("go.mod"));
    let file = ws.add_file(
        VfsPath::new("app.py"),
        RootKind::Workspace,
        PYTHON,
        "# coding=latin-1\nimport os\n",
    );
    ws.discover_virtual_project();
    let snap = ws.snapshot();
    assert!(!snap.vfs.allows_rewrite(file));
    assert!(
        snap.layout()
            .unwrap()
            .module(PYTHON, "os")
            .unwrap()
            .interface()
            .is_some()
    );
    assert!(
        snap.layout()
            .unwrap()
            .units
            .values()
            .all(|u| u.language == PYTHON)
    );
}

#[test]
fn project_hook_keeps_same_name_units_separate_and_rejects_ambiguous_origins() {
    use lignin_db::{ProjectMapping, Vfs, WorkspaceLayout};
    let mut vfs = Vfs::new();
    let a = vfs.set_file_str(VfsPath::new("one.go"), RootKind::Workspace, "package p\n");
    let b = vfs.set_file_str(VfsPath::new("two.py"), RootKind::Workspace, "pass\n");
    let view = vfs.snapshot();
    let languages = [(a, GO), (b, PYTHON)].into();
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
    for (lang, file) in [(GO, a), (PYTHON, b)] {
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
