//! Gate 4 checks incremental invalidation, eviction and cancellation on external changes.
//! Gate 6 checks cache relocation between processes, loading without reparsing and validation of
//! transitive dependencies per block.

use std::sync::Arc;

use lignin_base::{BoundaryId, CanonicalAstId, Digest32, LocalNodeIndex};
use lignin_db::{
    CanonicalUnitKey, DiskCache, HydratedPackCache, L1CoreKey, L2BodyFactsKey, RootKind, VfsPath,
    Workspace, materialize_green, pack_fact_slice_envelope, relocate_fact_slice_envelope,
};
use lignin_lang_go::GoLanguage;
use lignin_lang_python::PythonLanguage;
use lignin_ql::{SessionAgnosticFactSlice, SessionAgnosticRow, SessionAgnosticValue, pred_key};
use lignin_sem::TypeInterner;
use smallvec::smallvec;

fn make_ws() -> Workspace {
    let mut ws = Workspace::new();
    ws.register::<PythonLanguage>().unwrap();
    ws.register::<GoLanguage>().unwrap();
    ws
}

#[test]
fn gate4_incremental_firewall_warm_eviction_and_external_drift() {
    // 1. Firewall 1: edit inside Go function `foo` body -> zero write to FileSkeletonInput & sibling `bar`
    let go_src = "package p\nfunc foo() {\n\tx := 1\n}\nfunc bar() {\n\ty := 2\n}\n";
    let mut ws = make_ws();
    let go_id = ws.language::<GoLanguage>().unwrap();
    let fid = ws.add_file(VfsPath::new("pkg/a.go"), RootKind::Workspace, go_id, go_src);
    let edit_pos = go_src.find("x := 1").unwrap();
    let snap0 = ws.snapshot();
    let bids = snap0.boundary_ids_for_file(fid);
    assert!(
        bids.len() >= 2,
        "expected at least 2 Go function boundaries, got {}",
        bids.len()
    );
    let tree0 = snap0.tree(fid).unwrap();
    let bar_bid = tree0
        .boundaries
        .entries
        .iter()
        .find(|e| {
            !(e.tight_range.start.0 as usize <= edit_pos && edit_pos < e.tight_range.end.0 as usize)
        })
        .expect("must have sibling boundary bar")
        .id;
    drop(snap0); // release Salsa reader snapshot before mutating inputs on the same thread

    let sk_writes_before = ws.skeleton_write_count;
    let bar_writes_before = ws
        .block_write_counts
        .get(&(fid, bar_bid))
        .copied()
        .unwrap_or(0);

    ws.edit_file(
        fid,
        lignin_base::TextRange::new(
            lignin_base::TextSize(edit_pos as u32),
            lignin_base::TextSize((edit_pos + 6) as u32),
        ),
        "x := 42",
    );
    assert_eq!(
        ws.skeleton_write_count, sk_writes_before,
        "Firewall 1 violated: editing inside foo body must NOT write FileSkeletonInput"
    );
    assert_eq!(
        ws.block_write_counts
            .get(&(fid, bar_bid))
            .copied()
            .unwrap_or(0),
        bar_writes_before,
        "Firewall 1 violated: editing inside foo body must NOT write sibling boundary bar"
    );

    // 2. Warm eviction + O(N) coalesced backfill: materialize K evicted blocks with parse_count == 1
    let mut ws2 = make_ws();
    let python_id = ws2.language::<PythonLanguage>().unwrap();
    let py_src = "def f1():\n    return 1\ndef f2():\n    return 2\ndef f3():\n    return 3\n";
    let pfid = ws2.add_file(
        VfsPath::new("mod/m.py"),
        RootKind::Workspace,
        python_id,
        py_src,
    );
    let psnap = ws2.snapshot();
    let pbids = psnap.boundary_ids_for_file(pfid);
    assert!(pbids.len() >= 2, "expected multiple Python boundaries");
    let expected_spans = psnap.resolve_spans(
        &pbids
            .iter()
            .map(|&b| CanonicalAstId::new(pfid, b, LocalNodeIndex(0)))
            .collect::<Vec<_>>(),
    );

    // Evict live tree + all LRU handles (keep text Hot/pinned)
    ws2.evict_file_to_warm(pfid, false);
    ws2.reset_parse_count();
    let psnap_warm = ws2.snapshot();
    for &b in &pbids {
        let blk = psnap_warm.boundary_block_input(pfid, b).unwrap();
        let _ = materialize_green(&psnap_warm.db, blk.subtree(&psnap_warm.db));
    }
    assert_eq!(
        ws2.parse_count(),
        1,
        "coalesced backfill must reparse the evicted file exactly ONCE for all K blocks"
    );
    let after_spans = psnap_warm.resolve_spans(
        &pbids
            .iter()
            .map(|&b| CanonicalAstId::new(pfid, b, LocalNodeIndex(0)))
            .collect::<Vec<_>>(),
    );
    assert_eq!(expected_spans, after_spans);
    assert_eq!(ws2.parse_count(), 1);

    // 3. Cold-disk ExternalDrift triggers Salsa cooperative cancellation (no panic / no memo pollution)
    let tmp = std::env::temp_dir().join("lignin_gate4_drift.go");
    std::fs::write(&tmp, "package p\nfunc drift() {\n\ta := 1\n}\n").unwrap();
    let mut ws3 = make_ws();
    let go_id = ws3.language::<GoLanguage>().unwrap();
    let dfid = ws3.add_disk_file(&tmp, RootKind::Workspace, go_id).unwrap();
    let dsnap_before = ws3.snapshot();
    let dbid = dsnap_before.boundary_ids_for_file(dfid)[0];
    // Evict BOTH arena handles and text so rematerialize must read from disk
    ws3.evict_file_to_warm(dfid, true);
    // Externally mutate the file on disk!
    std::fs::write(&tmp, "package p\nfunc drift() {\n\ta := 999\n}\n").unwrap();

    let dsnap_old = ws3.snapshot();
    let blk = dsnap_old.boundary_block_input(dfid, dbid).unwrap();
    let handle = blk.subtree(&dsnap_old.db).clone();
    let cancelled = lignin_db::Cancelled::catch(std::panic::AssertUnwindSafe(|| {
        materialize_green(&dsnap_old.db, &handle)
    }));
    assert!(
        cancelled.is_err(),
        "ExternalDrift on evicted cold file MUST trigger salsa::Cancelled unwind"
    );
    let _ = std::fs::remove_file(&tmp);
}

#[test]
fn gate6_relocatable_disk_cache_zero_parse_and_block_isolation() {
    let dir = std::env::temp_dir().join("lignin_gate6_cache");
    let db_path = dir.join("cache.redb");
    let _ = std::fs::remove_file(&db_path);
    let cache = Arc::new(DiskCache::open(&db_path).unwrap());

    let src_a = "package a\nfunc fa() {\n\tx := 1\n}\nfunc fb() {\n\ty := 2\n}\n";
    let src_b = "package b\nfunc gb() {}\n";
    let src_c = "package c\nfunc gc() {}\n";
    let grammar_digest = Digest32([0xAA; 32]);

    // Workspace 1: insert order (A, B, C)
    let mut ws1 = make_ws();
    let go_id = ws1.language::<GoLanguage>().unwrap();
    ws1.attach_disk_cache(cache.clone());
    let (fa1, hit_a1) = ws1.add_file_hydrated(
        VfsPath::new("a/a.go"),
        RootKind::Workspace,
        go_id,
        src_a,
        grammar_digest,
        1,
    );
    assert!(!hit_a1);
    let (_fb1, _) = ws1.add_file_hydrated(
        VfsPath::new("b/b.go"),
        RootKind::Workspace,
        go_id,
        src_b,
        grammar_digest,
        1,
    );
    let (_fc1, _) = ws1.add_file_hydrated(
        VfsPath::new("c/c.go"),
        RootKind::Workspace,
        go_id,
        src_c,
        grammar_digest,
        1,
    );

    let snap1 = ws1.snapshot();
    let unit_c = CanonicalUnitKey("c".into());
    let old_c = Digest32([1; 32]);
    let new_c = Digest32([2; 32]);
    let pred = pred_key("node_kind", 2);
    let sym_x = ws1.shared().interner.intern("dep_sym");
    let slice_b1 = Arc::new(SessionAgnosticFactSlice {
        predicate: pred,
        rows: vec![SessionAgnosticRow(smallvec![
            SessionAgnosticValue::CanonicalAst(CanonicalAstId::new(
                fa1,
                BoundaryId(1),
                LocalNodeIndex(2),
            )),
            SessionAgnosticValue::Sym(sym_x),
        ])]
        .into(),
    });
    let slice_b2 = Arc::new(SessionAgnosticFactSlice {
        predicate: pred,
        rows: Default::default(),
    });
    let env = pack_fact_slice_envelope(
        &snap1.vfs,
        ws1.languages(),
        &ws1.shared().interner,
        &TypeInterner::new(),
        &[(unit_c.clone(), old_c)],
        &[
            (BoundaryId(1), vec![0], slice_b1),
            (BoundaryId(2), vec![], slice_b2),
        ],
    )
    .unwrap();
    let l1_key = L1CoreKey {
        lignin_version: 1,
        language_digest: ws1.languages().key(go_id).digest(),
        grammar_digest,
        syntax_target_hash: 0,
        file_content_hash: snap1.vfs.entry(fa1).unwrap().content_hash,
    };
    let l2_key = L2BodyFactsKey {
        file_l1_core_hash: l1_key.hash32(),
        own_scc_interface_hash: Digest32([0; 32]),
        body_imported_interfaces_hash: Digest32([0; 32]),
        unit_layout_hash: 0,
        tier_b_plugin_digest: Digest32([0; 32]),
        macro_context_hash: Digest32([0; 32]),
        predicate_key: pred,
    };
    cache.put_l2_body_fact_pack(l2_key, &env).unwrap();

    // Workspace 2: reversed insert order (C, B, A) sharing same DiskCache -> zero-parse hydration!
    let mut ws2 = Workspace::new();
    let other_go = ws2.register::<GoLanguage>().unwrap();
    ws2.register::<PythonLanguage>().unwrap();
    assert_ne!(go_id, other_go);
    let go_id = other_go;
    ws2.attach_disk_cache(cache.clone());
    ws2.reset_parse_count();
    let (_fc2, hit_c2) = ws2.add_file_hydrated(
        VfsPath::new("c/c.go"),
        RootKind::Workspace,
        go_id,
        src_c,
        grammar_digest,
        1,
    );
    let (_fb2, hit_b2) = ws2.add_file_hydrated(
        VfsPath::new("b/b.go"),
        RootKind::Workspace,
        go_id,
        src_b,
        grammar_digest,
        1,
    );
    let (fa2, hit_a2) = ws2.add_file_hydrated(
        VfsPath::new("a/a.go"),
        RootKind::Workspace,
        go_id,
        src_a,
        grammar_digest,
        1,
    );
    assert!(
        hit_c2 && hit_b2 && hit_a2,
        "all 3 files must hit L1CoreKey cache"
    );
    assert_eq!(
        ws2.parse_count(),
        0,
        "CI hot-start hydration must achieve parse_file == 0"
    );
    assert_ne!(
        fa1, fa2,
        "workspaces must assign distinct transient FileIds"
    );

    // A provider with the same grammar and source must not hydrate this frontend's header.
    let alias = ws2
        .register_language(
            lignin_base::LanguageKey::plugin("other"),
            &["altgo"],
            lignin_db::LanguageBundle::of::<GoLanguage>(),
        )
        .unwrap();
    let (_, alias_hit) = ws2.add_file_hydrated(
        VfsPath::new("other.altgo"),
        RootKind::Workspace,
        alias,
        src_a,
        grammar_digest,
        1,
    );
    assert!(!alias_hit);

    // Relocate A's FileFactSlicePack via HydratedPackCache
    let loaded_env = cache.get_l2_body_fact_pack(l2_key).unwrap().unwrap();
    let types2 = TypeInterner::new();
    let pack = Arc::new(
        relocate_fact_slice_envelope(
            &loaded_env,
            &ws2.snapshot().vfs,
            ws2.languages(),
            &ws2.shared().interner,
            &types2,
        )
        .unwrap(),
    );
    let hcache = HydratedPackCache::new(16);
    hcache.insert(l2_key.pack_key(), pack.clone());
    let cached_pack = hcache.get(&l2_key.pack_key()).unwrap();

    // Mutate C's SCC digest -> ONLY Block 1 (dep_scc_indices=[0]) invalidates; Block 2 stays VALID!
    assert!(!cached_pack.validate_block(BoundaryId(1), |u| (u == &unit_c).then_some(new_c)));
    assert!(cached_pack.validate_block(BoundaryId(2), |u| (u == &unit_c).then_some(new_c)));

    // Verify relocated CanonicalAstId points to Workspace 2's FileId for A
    let valid_b1 = cached_pack
        .get_validated_block(BoundaryId(1), |u| (u == &unit_c).then_some(old_c))
        .unwrap();
    match &valid_b1.rows.iter().next().unwrap()[0] {
        SessionAgnosticValue::CanonicalAst(cid) => assert_eq!(cid.file, fa2),
        other => panic!("unexpected value: {other:?}"),
    }

    drop(ws1);
    drop(ws2);
    drop(cache);
    let _ = std::fs::remove_dir_all(&dir);
}

fn edit(
    ws: &mut Workspace,
    file: lignin_base::FileId,
    before: &str,
    from: &str,
    to: &str,
) -> String {
    use lignin_base::{TextRange, TextSize};
    let pos = before.rfind(from).unwrap();
    let range = TextRange::new(TextSize(pos as u32), TextSize((pos + from.len()) as u32));
    ws.edit_file(file, range, to);
    let mut result = before.to_string();
    result.replace_range(pos..pos + from.len(), to);
    result
}

fn assert_matches_full(ws: &Workspace, file: lignin_base::FileId, src: &str, go: bool) {
    let snap = ws.snapshot();
    let tree = snap.tree(file).unwrap();
    let full = if go {
        lignin_lang_go::parse_go(src)
    } else {
        lignin_lang_python::parse_python(src)
    };
    let lookup = if go {
        lignin_lang_go::ast::static_token_text
    } else {
        lignin_lang_python::ast::static_token_text
    };
    assert_eq!(tree.live_root.text(lookup), src);
    assert_eq!(tree.diagnostics, full.diagnostics, "{src:?}");
    assert_eq!(tree.skeleton_ast_ids, full.skeleton_ast_ids, "{src:?}");
    assert_eq!(
        tree.live_root.arena.structural_digest,
        full.live_root.arena.structural_digest
    );
    assert_eq!(
        tree.erased_skeleton.arena.structural_digest,
        full.erased_skeleton.arena.structural_digest
    );
    assert_eq!(tree.boundaries.entries.len(), full.boundaries.entries.len());
    for (a, b) in tree
        .boundaries
        .entries
        .iter()
        .zip(full.boundaries.entries.iter())
    {
        assert_eq!(
            (a.id, a.tight_range, a.lex_range),
            (b.id, b.tight_range, b.lex_range)
        );
        assert_eq!(a.ast_ids, b.ast_ids, "{src:?}");
        assert_eq!(a.entry_state, b.entry_state, "{src:?}");
        assert_eq!(a.exit_state, b.exit_state, "{src:?}");
        assert_eq!(a.termination, b.termination, "{src:?}");
        assert_eq!(a.local_imports, b.local_imports, "{src:?}");
        assert_eq!(a.has_member_write, b.has_member_write, "{src:?}");
        assert_eq!(
            a.subtree.arena.structural_digest, b.subtree.arena.structural_digest,
            "{src:?}"
        );
        let input = snap.boundary_block_input(file, a.id).unwrap();
        assert_eq!(
            input.subtree(&snap.db).digest,
            b.subtree.arena.structural_digest
        );
    }
    let blocks = snap.boundary_ids_for_file(file);
    assert!(
        blocks
            .iter()
            .all(|id| *id == BoundaryId::ROOT || full.boundaries.find_by_id(*id).is_some())
    );
}

#[test]
fn gate4_single_edits_match_complete_reparse() {
    use lignin_base::{TextRange, TextSize};
    for (go, src) in [
        (
            false,
            "def f(x):\n    return x + 1\n\ndef g(y):\n    return y + 2\n",
        ),
        (
            false,
            "class C:\n    def f(self, x):\n        self.a = x\n        return self.a\n    def g(self):\n        return self.f(1)\n\ndef h():\n    return 3\n",
        ),
        (
            false,
            "def f(x):\n    def nested():\n        return x\n    return nested()\n\ndef g():\n    return 1\n",
        ),
        (
            false,
            "def f(x):\n    if x:\n        return 2\n        # comment\n    # outer\n    return 3\n# end\ndef g():\n    pass\n",
        ),
        (
            true,
            "package p\nfunc f(x int) int { return x + 1 }\nfunc g(y int) int { return y + 2 }\n",
        ),
        (
            true,
            "package p\ntype T struct { A int }\nfunc (t *T) F() int { return t.A }\nfunc (t *T) G() int { return t.F() }\n",
        ),
        (
            false,
            "def f(x):\n    import m\n    return m.f(x)\n\ndef b(y):\n    return y\n",
        ),
        (
            false,
            "def café(x):\r\n    # 注释\r\n    return 'α' + x\r\n\r\ndef f():\r\n    pass\r\n",
        ),
        (
            true,
            "package p\r\nfunc 甲() { println(\"🌱\") }\r\nfunc 乙() { 甲() }\r\n",
        ),
    ] {
        let mut ws = make_ws();
        let lang = ws
            .languages()
            .by_extension(if go { "go" } else { "py" })
            .unwrap();
        let path = VfsPath::new(if go { "test.go" } else { "test.py" });
        for pos in src
            .char_indices()
            .map(|(i, _)| i)
            .chain(std::iter::once(src.len()))
        {
            for (replace, text) in [
                (false, "x"),
                (false, " "),
                (false, "("),
                (false, "\n"),
                (false, "#"),
                (false, "α"),
                (true, ""),
                (true, "Y"),
                (true, "12"),
            ] {
                let end = if replace {
                    let Some(c) = src[pos..].chars().next() else {
                        continue;
                    };
                    pos + c.len_utf8()
                } else {
                    pos
                };
                if &src[pos..end] == text {
                    continue;
                }
                let id = ws.add_file(path.clone(), RootKind::Workspace, lang, src);
                let mut expected = src.to_owned();
                expected.replace_range(pos..end, text);
                ws.edit_file(
                    id,
                    TextRange::new(TextSize(pos as u32), TextSize(end as u32)),
                    text,
                );
                assert_matches_full(&ws, id, &expected, go);
            }
        }
    }
}

#[test]
fn incremental_live_tree_matches_full_across_repeated_edits_and_deletions() {
    for (go, source, body) in [
        (
            true,
            "package p\nfunc a() {\n\tx := 1\n}\nfunc b() {\n\tx := 1\n}\n",
            "func b() {\n\tx := 345\n}\n",
        ),
        (
            false,
            "def a():\n    return 1\ndef b():\n    return 1\n",
            "def b():\n    return 345\n",
        ),
    ] {
        let mut ws = make_ws();
        let file = ws.add_file(
            VfsPath::new("memory"),
            RootKind::Workspace,
            ws.languages()
                .by_extension(if go { "go" } else { "py" })
                .unwrap(),
            source,
        );
        let mut text = source.to_owned();
        for (old, new) in [
            ("1", "23"),
            ("23", "345"),
            (body, ""),
            ("1", "678"),
            ("a", "other"),
        ] {
            text = edit(&mut ws, file, &text, old, new);
            assert_matches_full(&ws, file, &text, go);
        }
    }
}

#[test]
fn nested_and_malformed_edits_preserve_boundary_identity_and_diagnostics() {
    let mut ws = make_ws();
    let python_id = ws.language::<PythonLanguage>().unwrap();
    let mut text =
        "def outer(x):\n    def inner():\n        return x\n    return inner()\n".to_string();
    let file = ws.add_file(VfsPath::new("m.py"), RootKind::Workspace, python_id, &text);
    for (old, new) in [
        ("return x", "return x+1"),
        ("outer", "another"),
        ("x+1", "x+)"),
        ("x+)", "x+2"),
        ("def another", "def extra():\n    pass\ndef another"),
    ] {
        text = edit(&mut ws, file, &text, old, new);
        assert_matches_full(&ws, file, &text, false);
    }
}

#[test]
fn lossy_disk_files_are_read_only_and_rematerialize_with_registered_language() {
    let tmp = std::env::temp_dir().join(format!("lignin-lossy-{}.py", std::process::id()));
    std::fs::write(&tmp, b"# coding: latin-1\nname = 'caf\xe9'\n").unwrap();
    let mut ws = make_ws();
    let python_id = ws.language::<PythonLanguage>().unwrap();
    let file = ws
        .add_disk_file(&tmp, RootKind::Workspace, python_id)
        .unwrap();
    assert!(!ws.snapshot().vfs.allows_rewrite(file));
    ws.evict_file_to_warm(file, true);
    let snap = ws.snapshot();
    let tree = materialize_green(&snap.db, snap.skeleton_handle(file).unwrap());
    assert!(
        tree.text(lignin_lang_python::ast::static_token_text)
            .contains("café")
    );
    std::fs::remove_file(tmp).unwrap();
}

#[test]
fn session_retracts_deleted_boundaries_and_hydrates_without_parsing() {
    let root = std::env::temp_dir().join(format!("lignin-session-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let path = root.join("example.py");
    let src = "def a():\n    return fn()\n\ndef b():\n    return fn()\n";
    std::fs::write(&path, src).unwrap();
    let prog = lignin_ql::parse_ligq(
        r#"(query (match ?n (CallExpr callee: "fn")) (emit-diagnostic :kind "hit" :node ?n))"#,
    )
    .unwrap();
    let name = &prog.queries[0].rule.head.predicate;
    let names = lignin_ql::active_predicate_names(&prog);
    let active = lignin_ql::CanonicalPredicateSet(names.keys().copied().collect());
    for cold in [true, false] {
        let mut ws = make_ws();
        let python_id = ws.language::<PythonLanguage>().unwrap();
        ws.attach_disk_cache(Arc::new(DiskCache::open(&root.join("cache.redb")).unwrap()));
        let fid = ws
            .add_disk_file(&path, RootKind::Workspace, python_id)
            .unwrap();
        let first = ws.snapshot();
        let mut session = lignin_db::DatalogSession::run_program(&first, &prog).unwrap();
        assert_eq!(session.engine.relation(name).len(), 2);
        if !cold {
            assert_eq!(ws.parse_count(), 0);
        }
        ws.edit_file(
            fid,
            lignin_base::TextRange::new(
                lignin_base::TextSize(0),
                lignin_base::TextSize(src.find("def b").unwrap() as u32),
            ),
            "",
        );
        session
            .sync_from_snapshot(&ws.snapshot(), &names, &active)
            .unwrap();
        assert_eq!(session.engine.relation(name).len(), 1);
        assert_eq!(first.vfs.text(fid).unwrap().as_ref(), src);
        assert!(ws.remove_file(fid));
        session
            .sync_from_snapshot(&ws.snapshot(), &names, &active)
            .unwrap();
        assert!(session.engine.relation(name).is_empty());
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn project_scc_is_stable_across_file_order_and_body_edits() {
    fn build(reverse: bool) -> (Workspace, lignin_base::FileId) {
        let mut ws = Workspace::new();
        if reverse {
            ws.register::<GoLanguage>().unwrap();
        }
        let python_id = ws.register::<PythonLanguage>().unwrap();
        let mut files = [
            ("a.py", "import b\ndef a():\n    return 1\n"),
            ("b.py", "import a\ndef b():\n    return 2\n"),
        ];
        if reverse {
            files.reverse();
        }
        let mut first = None;
        for (file, src) in files {
            let fid = ws.add_file(VfsPath::new(file), RootKind::Workspace, python_id, src);
            if file == "a.py" {
                first = Some(fid);
            }
        }
        ws.discover_virtual_project();
        (ws, first.unwrap())
    }
    let (mut ws, f) = build(false);
    let digest = |ws: &Workspace| {
        let result = ws
            .snapshot()
            .scc_interfaces()
            .into_iter()
            .find(|r| r.key.0.len() == 2)
            .expect("mutually importing modules");
        assert!(result.converged);
        result.interface_digest
    };
    let initial = digest(&ws);
    assert_eq!(initial, digest(&build(true).0));
    let idx = ws.snapshot().vfs.text(f).unwrap().find('1').unwrap() as u32;
    ws.edit_file(
        f,
        lignin_base::TextRange::new(lignin_base::TextSize(idx), lignin_base::TextSize(idx + 1)),
        "3333",
    );
    assert_eq!(initial, digest(&ws));
    ws.edit_file(
        f,
        lignin_base::TextRange::new(lignin_base::TextSize(13), lignin_base::TextSize(14)),
        "renamed",
    );
    assert_ne!(initial, digest(&ws));
}

#[test]
fn active_snapshots_reuse_trees_and_concurrent_cold_reads_share_a_parse() {
    let mut ws = make_ws();
    let python_id = ws.language::<PythonLanguage>().unwrap();
    let source = (0..32)
        .map(|n| format!("def f{n}():\n    return {n}\n"))
        .collect::<String>();
    let fid = ws.add_file(
        VfsPath::new("pkg/parallel.py"),
        RootKind::Workspace,
        python_id,
        &source,
    );
    let hot = ws.snapshot();
    let ids = hot.boundary_ids_for_file(fid);
    assert_eq!(ids.len(), 33);
    ws.reset_parse_count();
    ws.evict_file_to_warm(fid, false);
    for &id in &ids {
        let handle = hot.boundary_block_input(fid, id).unwrap().subtree(&hot.db);
        assert_eq!(
            materialize_green(&hot.db, handle).arena.structural_digest,
            handle.digest
        );
    }
    assert_eq!(ws.parse_count(), 0);
    for _ in 0..2 {
        ws.evict_file_to_warm(fid, false);
        ws.reset_parse_count();
        let warm = ws.snapshot();
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for group in ids[1..].chunks_exact(4) {
                let snapshot = warm.clone();
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    for &id in group {
                        let handle = snapshot
                            .boundary_block_input(fid, id)
                            .unwrap()
                            .subtree(&snapshot.db);
                        assert_eq!(
                            materialize_green(&snapshot.db, handle)
                                .arena
                                .structural_digest,
                            handle.digest
                        );
                    }
                });
            }
        });
        assert_eq!(ws.parse_count(), 1);
    }
}

#[test]
fn sparse_interface_summaries_exclude_strings_comparisons_and_nested_imports() {
    use lignin_sem::{BuiltinTypeKind, UnresolvedTypeHint};
    let mut ws = lignin_bundled::workspace();
    let python_id = ws.language::<PythonLanguage>().unwrap();
    let source = "class Example:\n    def run(self):\n        self.value = 42\n        self.label: str = 'x'\n        import os, sys as runtime\n        def nested():\n            from ..pkg import thing\n        return self.value\n    def compare(self):\n        # self.ignored = 0\n        text = 'self.fake = 0'\n        return self.value == 1\n";
    let fid = ws.add_file(
        VfsPath::new("pkg/example.py"),
        RootKind::Workspace,
        python_id,
        source,
    );
    let snap = ws.snapshot();
    let tree = snap.tree(fid).unwrap();
    assert!(tree.diagnostics.is_empty(), "{:?}", tree.diagnostics);
    assert_eq!(tree.boundaries.entries.len(), 3);
    let entries = &tree.boundaries.entries;
    assert_eq!(entries.iter().filter(|b| b.has_member_write).count(), 1);
    let active = entries.iter().find(|b| b.has_member_write).unwrap();
    assert_eq!(
        active
            .local_imports
            .iter()
            .map(|i| i.specifier.as_ref())
            .collect::<Vec<&str>>(),
        ["os", "sys"]
    );
    assert!(entries.iter().any(|e| {
        e.local_imports
            .iter()
            .any(|i| i.relative_level == 2 && i.specifier.as_ref() == "pkg")
    }));
    let block = snap.boundary_block_input(fid, active.id).unwrap();
    let summary = lignin_db::boundary_interface_summary(&snap.db, block)
        .as_ref()
        .unwrap();
    assert_eq!(summary.contributions.len(), 2, "{summary:?}");
    assert_eq!(
        summary.contributions[0].rhs_hint,
        UnresolvedTypeHint::BuiltinLiteral(BuiltinTypeKind::Int)
    );
    assert_eq!(
        summary.contributions[1].rhs_hint,
        UnresolvedTypeHint::ExplicitAnnotation("str".into())
    );
}

#[test]
fn transitive_interface_edits_only_revisit_local_importers() {
    use lignin_ql::{CanonicalPredicateSet, IncrementalFactSource, RevisionToken};
    let root = std::env::temp_dir().join(format!("lignin-deps-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let mut ws = lignin_bundled::workspace();
    let python_id = ws.language::<PythonLanguage>().unwrap();
    ws.attach_disk_cache(Arc::new(DiskCache::open(&root.join("cache.redb")).unwrap()));
    let mut add = |file: &str, src: &str| {
        ws.add_file_hydrated(
            VfsPath::new(file),
            RootKind::Workspace,
            python_id,
            src,
            Digest32([1; 32]),
            77,
        )
        .0
    };
    let a = add(
        "a.py",
        "def use():\n    import b\n    return b.get()\ndef stable(i):\n    return i\n",
    );
    add("b.py", "import c\ndef get():\n    return c.Item()\n");
    let source = "class Item:\n    def initialize(self):\n        self.key = 42\n";
    let c = add("c.py", source);
    ws.discover_virtual_project();
    let snap = ws.snapshot();
    let entries = &snap.tree(a).unwrap().boundaries.entries;
    let dependent = entries
        .iter()
        .find(|e| !e.local_imports.is_empty())
        .unwrap()
        .id;
    let stable = entries
        .iter()
        .find(|e| e.local_imports.is_empty())
        .unwrap()
        .id;
    let active = CanonicalPredicateSet([pred_key("resolves_to", 2)].into());
    let for_a = |batch: lignin_ql::DirtySliceBatch| {
        batch
            .slices
            .into_iter()
            .filter(|(file, _, _)| *file == a)
            .map(|(_, bid, s)| (bid, s))
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let full = |ws: &Workspace| for_a(ws.snapshot().pull_dirty_slices(RevisionToken(0), &active));
    let _ = full(&ws);
    let warm = full(&ws);
    assert!(warm.contains_key(&stable) && warm.contains_key(&dependent));
    assert!(
        snap.pull_dirty_slices(snap.revision, &active)
            .slices
            .is_empty()
    );
    edit(&mut ws, c, source, "key", "name");
    let delta = ws.snapshot().pull_dirty_slices(snap.revision, &active);
    assert!(!delta.full);
    let affected = for_a(delta);
    assert_eq!(affected.keys().copied().collect::<Vec<_>>(), [dependent]);
    let changed = full(&ws);
    assert!(Arc::ptr_eq(&warm[&stable], &changed[&stable]));
    assert!(!Arc::ptr_eq(&warm[&dependent], &changed[&dependent]));
    assert!(Arc::ptr_eq(&changed[&dependent], &full(&ws)[&dependent]));
    drop(snap);
    drop(ws);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn incremental_query_retracts_empty_slices_and_resets_after_history_expiry() {
    use lignin_ql::IncrementalFactSource;
    let mut ws = lignin_bundled::workspace();
    let python_id = ws.language::<PythonLanguage>().unwrap();
    let src = "def a():\n    return read()\ndef b():\n    return read()\n";
    let file = ws.add_file(VfsPath::new("x.py"), RootKind::Workspace, python_id, src);
    let prog = lignin_ql::parse_ligq(
        r#"(query (match ?n (CallExpr)) (emit-diagnostic :kind "hit" :node ?n))"#,
    )
    .unwrap();
    let name = &prog.queries[0].rule.head.predicate;
    let names = lignin_ql::active_predicate_names(&prog);
    let active = lignin_ql::CanonicalPredicateSet(names.keys().copied().collect());
    let mut session = lignin_db::DatalogSession::run_program(&ws.snapshot(), &prog).unwrap();
    assert_eq!(session.engine.relation(name).len(), 2);
    let current = edit(&mut ws, file, src, "read()", "value");
    let delta = ws
        .snapshot()
        .pull_dirty_slices(session.last_revision, &active);
    assert!(!delta.full);
    assert_eq!(delta.slices.len(), active.0.len());
    session
        .sync_from_snapshot(&ws.snapshot(), &names, &active)
        .unwrap();
    assert_eq!(session.engine.relation(name).len(), 1);
    let mut current = edit(&mut ws, file, &current, "read()", "value");
    for _ in 0..130 {
        let (from, to) = if current.contains("value") {
            ("value", "apple")
        } else {
            ("apple", "value")
        };
        current = edit(&mut ws, file, &current, from, to);
    }
    assert!(
        ws.snapshot()
            .pull_dirty_slices(session.last_revision, &active)
            .full
    );
    session
        .sync_from_snapshot(&ws.snapshot(), &names, &active)
        .unwrap();
    assert!(session.engine.relation(name).is_empty());
}

#[test]
fn incremental_edits_keep_outer_comments_and_boundaries_in_the_correct_scope() {
    use lignin_base::{TextRange, TextSize};
    for src in [
        "def f():\n    x = 1\n    return 2\n",
        "class C:\n    def f(self, x):\n        self.a = x\n        return self.a\n    def g(self):\n        return self.f(1)\n\ndef h():\n    return 3\n",
        "def f(x):\n    if x:\n        return 2\n        # comment\n    # outer\n    return 3\n# end\ndef g():\n    pass\n",
        "def f(x):\n    import m\n    return m.f(x)\n\ndef b(y):\n    return y\n",
    ] {
        let mut ws = lignin_bundled::workspace();
        let python_id = ws.language::<PythonLanguage>().unwrap();
        for pos in 0..src.len() {
            for (len, replacement) in [(0, "#"), (1, ""), (0, "\n"), (0, " ")] {
                let file =
                    ws.add_file(VfsPath::new("main.py"), RootKind::Workspace, python_id, src);
                let mut edited = src.to_owned();
                edited.replace_range(pos..pos + len, replacement);
                let range = TextRange::new(TextSize(pos as u32), TextSize((pos + len) as u32));
                ws.edit_file(file, range, replacement);
                assert_matches_full(&ws, file, &edited, false);
            }
        }
    }
}

#[test]
fn interface_cycles_publish_usable_graphs_and_warn_at_limit() {
    for size in [2, 8, 9, 15] {
        let mut ws = lignin_bundled::workspace();
        let python_id = ws.language::<PythonLanguage>().unwrap();
        let files = (0..size)
            .map(|i| {
                ws.add_file(
                    VfsPath::new(&format!("part{i}.py")),
                    RootKind::Workspace,
                    python_id,
                    &format!(
                        "import part{}\ndef func{i}():\n    return {i}\n",
                        (i + 1) % size
                    ),
                )
            })
            .collect::<Vec<_>>();
        ws.discover_virtual_project();
        let snapshot = ws.snapshot();
        let groups = snapshot.scc_interfaces();
        let group = groups.iter().find(|g| g.key.0.len() == size).unwrap();
        assert_eq!(group.iterations, size.min(lignin_db::MAX_CYCLE_ITERS));
        assert_eq!(group.converged, size <= lignin_db::MAX_CYCLE_ITERS);
        for f in files {
            let graph = snapshot.module_interface(f).unwrap();
            assert!(Arc::ptr_eq(&group.modules[&f], &graph));
            assert_eq!(graph.stub_entry_scopes.len(), 1);
            let warnings = snapshot.diagnostics(f);
            assert_eq!(
                warnings
                    .iter()
                    .filter(|d| d.code == lignin_base::DiagnosticCode::INTERFACE_CYCLE
                        && d.severity == lignin_base::Severity::Warning)
                    .count(),
                usize::from(!group.converged)
            );
        }
    }
}

#[test]
fn sparse_member_summary_survives_relocation_and_stops_unrelated_edits() {
    let root = std::env::temp_dir().join(format!("lignin-sparse-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let source =
        "class Example:\n    def __init__(self):\n        self.value = 42\n        local = 1\n";
    let mut previous = None;
    for warm in [false, true] {
        let mut ws = Workspace::new();
        if warm {
            ws.register::<GoLanguage>().unwrap();
        }
        let python_id = ws.register::<PythonLanguage>().unwrap();
        ws.attach_disk_cache(Arc::new(DiskCache::open(&root.join("cache.redb")).unwrap()));
        if warm {
            ws.add_file(
                VfsPath::new("other.py"),
                RootKind::Workspace,
                python_id,
                "class Other: pass\n",
            );
        }
        let (f, hit) = ws.add_file_hydrated(
            VfsPath::new("example.py"),
            RootKind::Workspace,
            python_id,
            source,
            Digest32([7; 32]),
            16,
        );
        assert_eq!(hit, warm);
        ws.reset_parse_count();
        ws.discover_virtual_project();
        let snap = ws.snapshot();
        let graph = snap.module_interface(f).unwrap();
        let builtins: std::collections::BTreeSet<_> = graph
            .graph
            .decls
            .values()
            .map(|decl| decl.canonical_ast_id.file)
            .filter(|file| file.is_builtin())
            .collect();
        assert_eq!(builtins, [lignin_base::FileId::builtins(python_id)].into());
        assert_eq!(graph.stub_entry_scopes.len(), 1);
        assert!(graph.graph.decls.values().any(
            |d| d.canonical_ast_id.file == f && d.canonical_ast_id.boundary != BoundaryId::ROOT
        ));
        if let Some(old) = previous {
            assert_eq!(old, graph.interface_digest);
            assert!(warm);
            assert!(snap.tree(f).is_none());
            assert_eq!(
                ws.parse_count(),
                0,
                "interface should relocate without parsing"
            );
        } else {
            previous = Some(graph.interface_digest);
            let replace = |ws: &mut Workspace, old: &str, new: &str| {
                let i = source.find(old).unwrap() as u32;
                ws.edit_file(
                    f,
                    lignin_base::TextRange::new(
                        lignin_base::TextSize(i),
                        lignin_base::TextSize(i + old.len() as u32),
                    ),
                    new,
                );
                ws.snapshot().module_interface(f).unwrap().interface_digest
            };
            assert_eq!(replace(&mut ws, "1", "2"), graph.interface_digest);
            assert_ne!(replace(&mut ws, "value", "other"), graph.interface_digest);
        }
    }
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn batch_edits_reuse_hot_boundaries_and_publish_once() {
    let mut ws = make_ws();
    let python_id = ws.language::<PythonLanguage>().unwrap();
    let source = "def read():\n    value = '一'\n    return value\n\ndef other():\n    return 3\n";
    let files = ws.transaction(|tx| {
        for i in 0..6 {
            tx.set_file(
                VfsPath::new(&format!("{i}.py")),
                RootKind::Workspace,
                python_id,
                source,
            );
        }
    });
    let old = ws.snapshot();
    let rev = ws.revision();
    let count = ws.skeleton_write_count;
    ws.reset_parse_count();
    let new = source.replace('一', "二七");
    let applied = ws.transaction(|tx| {
        for i in 0..5 {
            let path = VfsPath::new(&format!("{i}.py"));
            tx.set_file(path.clone(), RootKind::Workspace, python_id, "invalid []");
            tx.set_file(path, RootKind::Workspace, python_id, &new);
        }
        tx.set_file(VfsPath::new("5.py"), RootKind::Workspace, python_id, source);
    });
    assert_eq!(applied.len(), 11);
    assert_eq!(ws.revision().0, rev.0 + 1);
    assert_eq!(ws.parse_count(), 5);
    assert_eq!(ws.skeleton_write_count, count);
    for (i, &file) in files.iter().enumerate() {
        assert_eq!(&*old.vfs.text(file).unwrap(), source);
        assert_matches_full(&ws, file, if i == 5 { source } else { &new }, false);
    }
    drop(old);
    ws.transaction(|tx| {
        tx.remove_file(files[5]);
        tx.set_file(
            VfsPath::new("0.py"),
            RootKind::Workspace,
            python_id,
            source.replace("read", "load"),
        );
    });
    assert!(ws.snapshot().tree(files[5]).is_none());
    assert_matches_full(&ws, files[0], &source.replace("read", "load"), false);
}

#[test]
fn idle_interner_rollover_pins_snapshots_and_refreshes_datalog() {
    let mut ws = lignin_bundled::workspace();
    let python_id = ws.language::<PythonLanguage>().unwrap();
    let src = "def a():\n    return read()\n";
    let file = ws.add_file(VfsPath::new("m.py"), RootKind::Workspace, python_id, src);
    let prog = lignin_ql::parse_ligq(
        r#"(query (match ?n (CallExpr)) (emit-diagnostic :kind "hit" :node ?n))"#,
    )
    .unwrap();
    let names = lignin_ql::active_predicate_names(&prog);
    let active = lignin_ql::CanonicalPredicateSet(names.keys().copied().collect());
    let predicate = &prog.queries[0].rule.head.predicate;
    let original = ws.snapshot();
    let mut session = lignin_db::DatalogSession::run_program(&original, &prog).unwrap();
    let old = ws.shared().clone();
    let discarded = "unused".repeat(4096);
    let token = old.interner.intern(&discarded);
    ws.set_interner_soft_limit(4096);
    let changed = edit(&mut ws, file, src, "read()", "value");
    assert!(!Arc::ptr_eq(&old, ws.shared()));
    assert_eq!(&*old.interner.resolve(token), discarded);
    assert!(ws.interned_bytes() < 4096);
    assert_eq!(&*original.vfs.text(file).unwrap(), src);
    assert_matches_full(&ws, file, &changed, false);
    session
        .sync_from_snapshot(&ws.snapshot(), &names, &active)
        .unwrap();
    assert!(session.engine.relation(predicate).is_empty());
    session
        .sync_from_snapshot(&original, &names, &active)
        .unwrap();
    assert_eq!(session.engine.relation(predicate).len(), 1);
}

#[test]
fn project_manifests_refresh_in_one_revision_and_virtual_roots_are_read_only() {
    let mut ws = lignin_bundled::workspace();
    let go_id = ws.language::<GoLanguage>().unwrap();
    let python_id = ws.language::<PythonLanguage>().unwrap();
    let lig_id = ws.language::<lignin_lang_lig::LigLanguage>().unwrap();
    let entries = ws.transaction(|tx| {
        tx.set_manifest(VfsPath::new("go.mod"), "module old.test\n");
        tx.set_file(
            VfsPath::new("p/p.go"),
            RootKind::Workspace,
            go_id,
            "package p\nfunc Main() {}\n",
        );
        tx.set_file(
            VfsPath::new("app.py"),
            RootKind::Workspace,
            python_id,
            "from os import getenv\n",
        );
    });
    let before = ws.snapshot();
    let layout = before.layout().unwrap();
    assert!(layout.module(go_id, "old.test/p").is_some());
    for module in ["std/layout", "std/traits"] {
        let unit = &layout.units[&layout
            .module(lig_id, module)
            .unwrap()
            .implementation
            .unwrap()];
        assert_eq!(unit.files.len(), 1);
        assert!(before.vfs.text(unit.files[0]).unwrap().contains("(grammar"));
        assert!(!before.vfs.allows_rewrite(unit.files[0]));
    }
    let os = layout.units[&layout.module(python_id, "os").unwrap().interface().unwrap()].files[0];
    assert!(before.file_skeleton_input(os).is_some());
    let unused = layout.units[&layout
        .module(python_id, "asyncio")
        .unwrap()
        .interface()
        .unwrap()]
        .files[0];
    assert!(before.file_skeleton_input(unused).is_none());
    let rev = ws.revision();
    let writes = ws.skeleton_write_count;
    ws.transaction(|tx| tx.set_manifest(VfsPath::new("go.mod"), "module new.test\n"));
    let after = ws.snapshot();
    assert_eq!(ws.revision().0, rev.0 + 1);
    assert_eq!(ws.skeleton_write_count, writes);
    let next = after.layout().unwrap();
    assert!(next.module(go_id, "old.test/p").is_none());
    assert_eq!(
        &*next.units[&next
            .module(go_id, "new.test/p")
            .unwrap()
            .implementation
            .unwrap()]
            .files,
        &entries[1..2]
    );
    assert!(layout.module(go_id, "old.test/p").is_some());
}

#[cfg(feature = "jit")]
#[test]
fn dynamic_grammar_uses_its_own_boundary_rules_and_semantic_summary() {
    let source = include_str!("../../../grammars/python/python.lig")
        .replace("(grammar python", "(grammar custom")
        .replace(":receiver self", ":receiver owner");
    let mut ws = lignin_bundled::workspace();
    let lang = ws.register_dynamic_lig_grammar(&source).unwrap();
    let file = ws.add_file(
        VfsPath::new("pkg/receiver.custom"),
        RootKind::Workspace,
        lang,
        "def f(owner):\n    owner.x = 1\n\ndef g(self):\n    self.x = 1\n",
    );
    let snap = ws.snapshot();
    let tree = snap.tree(file).unwrap();
    assert!(tree.diagnostics.is_empty(), "{:?}", tree.diagnostics);
    let [owner, other] = &*tree.boundaries.entries else {
        panic!("expected two functions")
    };
    assert!(owner.has_member_write);
    assert!(!other.has_member_write);
    let block = snap.boundary_block_input(file, owner.id).unwrap();
    let summary = lignin_db::boundary_interface_summary(&snap.db, block)
        .as_ref()
        .unwrap();
    assert_eq!(summary.contributions.len(), 1);
}

#[cfg(feature = "jit")]
#[test]
fn dynamic_grammars_keep_their_project_rules_under_custom_extensions() {
    let mut ws = make_ws();
    let python_id = ws.language::<PythonLanguage>().unwrap();
    let dynamic_go = ws
        .register_dynamic_lig_grammar(include_str!("../../../grammars/go/go.lig"))
        .unwrap();
    let dynamic_python = ws
        .register_dynamic_lig_grammar(include_str!("../../../grammars/python/python.lig"))
        .unwrap();
    let files = ws.transaction(|tx| {
        tx.set_manifest(VfsPath::new("go.mod"), "module sample\n");
        for (path, lang, src) in [
            ("lib.altgo", dynamic_go, "package sample\nfunc Open() {}\n"),
            (
                "lib_test.altgo",
                dynamic_go,
                "package sample\nfunc TestOpen() {}\n",
            ),
            ("sample.altpy", dynamic_python, "import os\n"),
            ("sample.py", python_id, "import os\n"),
        ] {
            tx.set_file(VfsPath::new(path), RootKind::Workspace, lang, src);
        }
    });
    let snap = ws.snapshot();
    let layout = snap.layout().unwrap();
    let unit = |lang| {
        &layout.units[&layout
            .module(lang, "sample")
            .unwrap()
            .implementation
            .unwrap()]
    };
    assert_eq!(&*unit(dynamic_go).files, &[files[1]]);
    assert_eq!(&*unit(dynamic_go).overlay_files, &[files[2]]);
    assert_eq!(&*unit(dynamic_python).files, &[files[3]]);
    assert_eq!(&*unit(python_id).files, &[files[4]]);
    for (file, language) in [(files[3], dynamic_python), (files[4], python_id)] {
        let interface = snap.module_interface(file).unwrap();
        let builtins: std::collections::BTreeSet<_> = interface
            .graph
            .decls
            .values()
            .map(|decl| decl.canonical_ast_id.file)
            .filter(|file| file.is_builtin())
            .collect();
        assert_eq!(builtins, [lignin_base::FileId::builtins(language)].into());
    }
    let stub = |lang| layout.module(lang, "os").unwrap().interface().unwrap();
    assert_ne!(stub(dynamic_python), stub(python_id));
    assert_ne!(
        layout.units[&stub(dynamic_python)].files,
        layout.units[&stub(python_id)].files
    );
}

#[cfg(feature = "jit")]
#[test]
fn dynamic_grammar_uses_declared_pratt_guards_and_line_continuation() {
    let source = r#"(grammar custom
        (lexer (mode default
            (trivia NL #rx"\r?\n" :kind newline :newline true)
            (token A "a") (token IN "in") (token PLUS "+") (token COMMA ",")))
        (node File
            (Expr :no-in true) ","
            (Expr :stop true) "+" A ","
            (Expr :multiline true) ","
            Expr "+" A)
        (pratt Expr
            (:ctx (no-in bool false) (stop bool false) (multiline bool false))
            (:line-continuation multiline)
            (atom A)
            (prec (infix 20 Join IN) (infix 40 :unless stop Add PLUS))))"#;
    let mut ws = Workspace::new();
    let lang = ws.register_dynamic_lig_grammar(source).unwrap();
    // Only the explicit stop flag and the last newline leave '+' for File.
    let file = ws.add_file(
        VfsPath::new("one.custom"),
        RootKind::Workspace,
        lang,
        "aina,a+a,a\n+a,a\n+a",
    );
    ws.discover_virtual_project();
    let snapshot = ws.snapshot();
    let tree = snapshot.tree(file).unwrap();
    assert!(tree.diagnostics.is_empty(), "{:?}", tree.diagnostics);
    assert!(!tree.is_incomplete());
    let layout = snapshot.layout().unwrap();
    let id = layout
        .module(lang, "one.custom")
        .unwrap()
        .implementation
        .unwrap();
    assert_eq!(&*layout.units[&id].files, &[file]);
}
