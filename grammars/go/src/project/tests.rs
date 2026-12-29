use super::*;
use lignin_db::{ImportRequest, ImportResolution, LigninConfig, Vfs, VfsSnapshot, WorkspaceLayout};
use lignin_std::StaticSyntaxLanguage;

fn discover(vfs: &VfsSnapshot, config: &LigninConfig) -> WorkspaceLayout {
    let lang = GoLanguage::ID;
    let owners = vfs.files().map(|(&id, _)| (id, lang)).collect();
    let mut layout = WorkspaceLayout::default();
    let project = GoLanguage
        .prepare(&ProjectContext {
            root: None,
            config,
            vfs,
            toolchain: &[],
        })
        .unwrap();
    layout.discover(lang, project.as_ref(), vfs, &owners);
    layout
}

#[test]
fn go_layout_hash_follows_owning_module_and_workspace_membership() {
    let mut vfs = Vfs::new();
    for (path, text) in [
        (
            "a/go.mod",
            "module example.com/a\nrequire example.com/dep v1.0.0\n",
        ),
        ("a/lib/lib.go", "package lib"),
        ("a/lib/lib_test.go", "package lib_test"),
        ("a/nested/go.mod", "module example.com/nested\n"),
        ("a/nested/n.go", "package nested"),
        ("b/go.mod", "module example.com/b\n"),
        ("b/main.go", "package main"),
        ("tools/go.work", "use ../a\n"),
    ] {
        vfs.set_file_str(VfsPath::new(path), RootKind::Workspace, text);
    }
    let hashes = |vfs: &Vfs| {
        let layout = discover(&vfs.snapshot(), &LigninConfig::default());
        [
            "example.com/a/lib",
            "example.com/a/lib_test",
            "example.com/nested",
            "example.com/b",
        ]
        .map(|name| {
            let id = layout
                .module(GoLanguage::ID, name)
                .unwrap()
                .implementation
                .unwrap();
            layout.units[&id].unit_layout_hash
        })
    };
    let before = hashes(&vfs);
    vfs.set_file_str(
        VfsPath::new("a/go.mod"),
        RootKind::Workspace,
        "module example.com/a\nrequire example.com/dep v1.1.0\n",
    );
    let after = hashes(&vfs);
    assert_ne!(before[0], after[0]);
    assert_eq!(after[0], after[1]);
    assert_eq!(before[2..], after[2..]);
    vfs.set_file_str(
        VfsPath::new("tools/go.work"),
        RootKind::Workspace,
        "use ../a\nreplace example.com/dep => ../other\n",
    );
    let work = hashes(&vfs);
    assert_ne!(work[0], after[0]);
    assert_eq!(work[2..], after[2..]);
}

#[test]
fn go_internal_segment_guard_and_build_constraints() {
    let mut vfs = Vfs::new();
    vfs.set_file_str(
        VfsPath::new("acme/app/main.go"),
        RootKind::Workspace,
        "package app",
    );
    let f_helper = vfs.set_file_str(
        VfsPath::new("acme/other/internal_helpers/h.go"),
        RootKind::Workspace,
        "package internal_helpers",
    );
    vfs.set_file_str(
        VfsPath::new("acme/other/internal/secret/s.go"),
        RootKind::Workspace,
        "package secret",
    );
    vfs.set_file_str(
        VfsPath::new("acme/app/foo_test.go"),
        RootKind::Workspace,
        "package app_test",
    );
    let snap = vfs.snapshot();
    let config = LigninConfig::from_toml(
        r#"[go]
goos = "linux"
goarch = "amd64"
tags = ["integration"]"#,
    )
    .unwrap();
    let profile = config.settings::<GoConfig>("go").unwrap().profile();
    let layout = discover(&snap, &config);
    let app_uid = layout
        .module(GoLanguage::ID, "acme/app")
        .unwrap()
        .implementation
        .unwrap();
    assert!(layout.module(GoLanguage::ID, "acme/app_test").is_some());

    // Denied: cross-tree internal/
    let denied = layout.resolve_import(
        &GoLanguage,
        &ImportRequest {
            origin_unit: app_uid,
            specifier: "acme/other/internal/secret",
            relative_level: 0,
        },
    );
    assert_eq!(
        denied,
        ImportResolution::Unresolved(UnresolvedReason::AccessDenied)
    );

    // Allowed: `internal_helpers` is NOT an `internal` path segment
    let allowed = layout.resolve_import(
        &GoLanguage,
        &ImportRequest {
            origin_unit: app_uid,
            specifier: "acme/other/internal_helpers",
            relative_level: 0,
        },
    );
    assert!(matches!(allowed, ImportResolution::Unit(_)));
    let _ = f_helper;

    // Recursive-descent //go:build with parens
    assert!(eval_go_build_constraint(
        "(linux || darwin) && !(arm64 || windows)",
        &profile
    ));
    assert!(!eval_go_build_constraint(
        "(linux && arm64) || windows",
        &profile
    ));
    assert!(parse_go_build_directives(
        "//go:build linux && amd64\npackage p\n",
        &profile
    ));
    assert!(!parse_go_build_directives(
        "// +build windows\npackage p\n",
        &profile
    ));
    assert!(matches_go_filename_constraints(
        "net_linux_amd64.go",
        &profile
    ));
    assert!(!matches_go_filename_constraints("net_windows.go", &profile));
}
