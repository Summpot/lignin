use super::*;
use lignin_base::LanguageId;
use lignin_db::{ImportRequest, ImportResolution, LigninConfig, Vfs, VfsSnapshot, WorkspaceLayout};

fn discover(vfs: &VfsSnapshot, config: &LigninConfig) -> (LanguageId, WorkspaceLayout) {
    let lang = lignin_db::Workspace::new()
        .register::<PythonLanguage>()
        .unwrap();
    let owners = vfs.files().map(|(&id, _)| (id, lang)).collect();
    let mut layout = WorkspaceLayout::default();
    let project = PythonLanguage
        .prepare(&ProjectContext {
            root: None,
            config,
            vfs,
            toolchain: &[],
        })
        .unwrap();
    layout.discover(lang, project.as_ref(), vfs, &owners);
    (lang, layout)
}

#[test]
fn python_pep561_four_tier_and_lignin_toml() {
    let mut vfs = Vfs::new();
    vfs.set_file_str(VfsPath::new("pkg/mod_a.py"), RootKind::Workspace, "");
    vfs.set_file_str(VfsPath::new("pkg/mod_a.pyi"), RootKind::Workspace, "");
    vfs.set_file_str(VfsPath::new("os.pyi"), RootKind::Stdlib, "");
    vfs.set_file_str(
        VfsPath::new("pkg/__init__.py"),
        RootKind::Workspace,
        "__all__ = [\"mod_a\"]\n",
    );
    let snap = vfs.snapshot();
    let (lang, layout) = discover(&snap, &LigninConfig::default());
    let module = layout.module(lang, "pkg.mod_a").unwrap();
    let impl_uid = module.implementation.unwrap();
    let stub_uid = module.interface().unwrap();
    let res = layout.resolve_import(
        &PythonLanguage,
        &ImportRequest {
            origin_unit: impl_uid,
            specifier: "pkg.mod_a",
            relative_level: 0,
        },
    );
    assert_eq!(
        res,
        ImportResolution::StubShadowed {
            stub_unit: stub_uid,
            impl_unit: Some(impl_uid),
        }
    );

    let os_res = layout.resolve_import(
        &PythonLanguage,
        &ImportRequest {
            origin_unit: impl_uid,
            specifier: "os",
            relative_level: 0,
        },
    );
    assert!(matches!(
        os_res,
        ImportResolution::StubShadowed {
            impl_unit: None,
            ..
        }
    ));

    let id = layout.module(lang, "pkg").unwrap().implementation.unwrap();
    let text = snap.text(layout.units[&id].files[0]).unwrap();
    assert_eq!(
        PythonLanguage.explicit_exports(&text).as_deref(),
        Some(&["mod_a".into()][..])
    );

    let cfg = LigninConfig::from_toml(
        r#"
roots = ["src"]
[python]
extra_paths = ["deps"]
[[plugins]]
name = "myhook"
kind = "tier_b"
path = "plugins/myhook.wasm"
"#,
    )
    .unwrap();
    assert_eq!(cfg.roots, vec!["src"]);
    assert_eq!(
        cfg.settings::<PythonConfig>("python").unwrap().extra_paths,
        vec!["deps"]
    );
    assert_eq!(cfg.plugins[0].name, "myhook");
}

#[test]
fn encoding_declarations_are_checked_only_in_the_header() {
    assert_eq!(
        PythonLanguage.encoding(b"# -*- coding: latin-1 -*-\nx = 1\n"),
        SourceEncoding::Latin1
    );
    assert_eq!(
        PythonLanguage.encoding(b"#!/bin/python\n# coding=cp1252\n"),
        SourceEncoding::Latin1
    );
    assert_eq!(
        PythonLanguage.encoding(b"x = 1\n# coding=cp1252\n"),
        SourceEncoding::Utf8
    );
}
