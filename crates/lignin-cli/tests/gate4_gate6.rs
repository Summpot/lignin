//! Spec 10 Gate #4 (Incremental Firewall, Warm Full-Stack Eviction & ExternalDrift Cancel)
//! & Gate #6 (Cross-Process Relocatable DiskCache, Zero-Parse Hydration & Block-Level Anti-Poisoning)

use std::sync::Arc;

use lignin_base::{
    BoundaryId, CanonicalAstId, Digest32, LanguageId, LocalNodeIndex,
};
use lignin_db::{
    CanonicalUnitKey, DiskCache, HydratedPackCache, L1CoreKey, L2BodyFactsKey, LanguageBundle,
    RootKind, VfsPath, Workspace, materialize_green, pack_fact_slice_envelope,
    relocate_fact_slice_envelope,
};
use lignin_lang_go::GoLanguage;
use lignin_lang_python::PythonLanguage;
use lignin_ql::{
    SessionAgnosticFactSlice, SessionAgnosticRow, SessionAgnosticValue, pred_key,
};
use lignin_sem::{CfgSyntaxKinds, StaticSemanticLanguage, TableDrivenSemanticDriver, TypeInterner};
use lignin_std::StaticSyntaxAdapter;
use smallvec::smallvec;

fn make_ws() -> Workspace {
    let mut ws = Workspace::new();
    ws.register_language(LanguageBundle {
        language_id: LanguageId(1),
        syntax: Arc::new(StaticSyntaxAdapter::<PythonLanguage>::default()),
        semantic: Some(Arc::new(TableDrivenSemanticDriver::new(
            *PythonLanguage::sem_fact_tables(),
            PythonLanguage::scope_config().clone(),
        ))),
        facts: Some(Arc::new(lignin_lang_python::fact_projector())),
        cfg_kinds: CfgSyntaxKinds::default(),
    });
    ws.register_language(LanguageBundle {
        language_id: LanguageId(2),
        syntax: Arc::new(StaticSyntaxAdapter::<GoLanguage>::default()),
        semantic: Some(Arc::new(TableDrivenSemanticDriver::new(
            *GoLanguage::sem_fact_tables(),
            GoLanguage::scope_config().clone(),
        ))),
        facts: Some(Arc::new(lignin_lang_go::fact_projector())),
        cfg_kinds: CfgSyntaxKinds::default(),
    });
    ws
}

#[test]
fn gate4_incremental_firewall_warm_eviction_and_external_drift() {
    // 1. Firewall 1: edit inside Go function `foo` body -> zero write to FileSkeletonInput & sibling `bar`
    let go_src = "package p\nfunc foo() {\n\tx := 1\n}\nfunc bar() {\n\ty := 2\n}\n";
    let mut ws = make_ws();
    let fid = ws.add_file(VfsPath::new("pkg/a.go"), RootKind::Workspace, LanguageId(2), go_src);
    let edit_pos = go_src.find("x := 1").unwrap();
    let snap0 = ws.snapshot();
    let bids = snap0.boundary_ids_for_file(fid);
    assert!(bids.len() >= 2, "expected at least 2 Go function boundaries, got {}", bids.len());
    let tree0 = snap0.tree(fid).unwrap();
    let bar_bid = tree0
        .boundaries
        .entries
        .iter()
        .find(|e| !(e.tight_range.start.0 as usize <= edit_pos && edit_pos < e.tight_range.end.0 as usize))
        .expect("must have sibling boundary bar")
        .id;
    drop(snap0); // release Salsa reader snapshot before mutating inputs on the same thread

    let sk_writes_before = ws.skeleton_write_count;
    let bar_writes_before = ws.block_write_counts.get(&(fid, bar_bid)).copied().unwrap_or(0);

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
        ws.block_write_counts.get(&(fid, bar_bid)).copied().unwrap_or(0),
        bar_writes_before,
        "Firewall 1 violated: editing inside foo body must NOT write sibling boundary bar"
    );

    // 2. Warm eviction + O(N) coalesced backfill: materialize K evicted blocks with parse_count == 1
    let mut ws2 = make_ws();
    let py_src = "def f1():\n    return 1\ndef f2():\n    return 2\ndef f3():\n    return 3\n";
    let pfid = ws2.add_file(VfsPath::new("mod/m.py"), RootKind::Workspace, LanguageId(1), py_src);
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
    let after_spans = psnap.resolve_spans(
        &pbids
            .iter()
            .map(|&b| CanonicalAstId::new(pfid, b, LocalNodeIndex(0)))
            .collect::<Vec<_>>(),
    );
    assert_eq!(expected_spans.len(), after_spans.len());

    // 3. Cold-disk ExternalDrift triggers Salsa cooperative cancellation (no panic / no memo pollution)
    let tmp = std::env::temp_dir().join("lignin_gate4_drift.go");
    std::fs::write(&tmp, "package p\nfunc drift() {\n\ta := 1\n}\n").unwrap();
    let mut ws3 = make_ws();
    let dfid = ws3.add_disk_file(&tmp, RootKind::Workspace, LanguageId(2)).unwrap();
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
    ws1.attach_disk_cache(cache.clone());
    let (fa1, hit_a1) = ws1.add_file_hydrated(
        VfsPath::new("a/a.go"),
        RootKind::Workspace,
        LanguageId(2),
        src_a,
        grammar_digest,
        1,
    );
    assert!(!hit_a1);
    let (_fb1, _) = ws1.add_file_hydrated(
        VfsPath::new("b/b.go"),
        RootKind::Workspace,
        LanguageId(2),
        src_b,
        grammar_digest,
        1,
    );
    let (_fc1, _) = ws1.add_file_hydrated(
        VfsPath::new("c/c.go"),
        RootKind::Workspace,
        LanguageId(2),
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
        rows: Box::new([SessionAgnosticRow(smallvec![
            SessionAgnosticValue::CanonicalAst(CanonicalAstId::new(
                fa1,
                BoundaryId(1),
                LocalNodeIndex(2),
            )),
            SessionAgnosticValue::Sym(sym_x),
        ])]),
    });
    let slice_b2 = Arc::new(SessionAgnosticFactSlice {
        predicate: pred,
        rows: Box::new([]),
    });
    let env = pack_fact_slice_envelope(
        &snap1.vfs,
        &ws1.shared().interner,
        &TypeInterner::new(),
        &[(unit_c.clone(), old_c)],
        &[
            (BoundaryId(1), vec![0], slice_b1),
            (BoundaryId(2), vec![], slice_b2),
        ],
    );
    let l1_key = L1CoreKey {
        lignin_version: 1,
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
    let mut ws2 = make_ws();
    ws2.attach_disk_cache(cache.clone());
    ws2.reset_parse_count();
    let (_fc2, hit_c2) = ws2.add_file_hydrated(
        VfsPath::new("c/c.go"),
        RootKind::Workspace,
        LanguageId(2),
        src_c,
        grammar_digest,
        1,
    );
    let (_fb2, hit_b2) = ws2.add_file_hydrated(
        VfsPath::new("b/b.go"),
        RootKind::Workspace,
        LanguageId(2),
        src_b,
        grammar_digest,
        1,
    );
    let (fa2, hit_a2) = ws2.add_file_hydrated(
        VfsPath::new("a/a.go"),
        RootKind::Workspace,
        LanguageId(2),
        src_a,
        grammar_digest,
        1,
    );
    assert!(hit_c2 && hit_b2 && hit_a2, "all 3 files must hit L1CoreKey cache");
    assert_eq!(ws2.parse_count(), 0, "CI hot-start hydration must achieve parse_file == 0");
    assert_ne!(fa1, fa2, "workspaces must assign distinct transient FileIds");

    // Relocate A's FileFactSlicePack via HydratedPackCache
    let loaded_env = cache.get_l2_body_fact_pack(l2_key).unwrap().unwrap();
    let mut types2 = TypeInterner::new();
    let pack = Arc::new(
        relocate_fact_slice_envelope(&loaded_env, &ws2.snapshot().vfs, &ws2.shared().interner, &mut types2)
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
    match &valid_b1.rows[0].0[0] {
        SessionAgnosticValue::CanonicalAst(cid) => assert_eq!(cid.file, fa2),
        other => panic!("unexpected value: {other:?}"),
    }

    drop(ws1);
    drop(ws2);
    drop(cache);
    let _ = std::fs::remove_dir_all(&dir);
}
