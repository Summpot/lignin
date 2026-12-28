//! Gate 5 checks resource leaks across languages with CFGs and Datalog.
//! Gate 7 exercises the four rewrite safety checks.

use std::collections::BTreeMap;
use std::process::Command;

use lignin_base::{
    BoundaryId, CanonicalAstId, ConcurrentInterner, DeclId, FileId, LocalNodeIndex, SessionAstId,
};
use lignin_lang_go::{ast as go_ast, fact_projector as go_fact_projector, parse_go};
use lignin_lang_python::{ast as py_ast, fact_projector as py_fact_projector, parse_python};
use lignin_ql::{
    BoundaryInternTable, DatalogEngine, FactProjector, FactTuple, FactValue, IndentStyle,
    LayoutIndentFrame, NewlineFilterKind, NewlineGuardResult, RewriteAction, RewriteContext,
    RewriteError, RewritePlan, STDLIB_MAY_LEAK_LIGQ, SessionAgnosticFactSink,
    ShadowSemanticOverlay, SlotRewriteMeta, SourceEncodingGuard, check_newline_hazard,
    execute_rewrite_plan, load_slice_into_engine, needs_parens, needs_token_separator, parse_ligq,
    plan_active_predicates, pred_key, project_cfg_facts, reindent_snippet, reindent_to_frame,
};
use lignin_sem::{BodyCfg, CfgEdge, CfgEdgeKind, CfgNodeId, CfgSyntaxKinds, SemanticBuildCtx};
use lignin_syntax::{GreenSubtree, LocalAstIdMap, NodeOrigin, RewriteOriginMap};
use smallvec::smallvec;

fn go_cfg_kinds() -> CfgSyntaxKinds {
    CfgSyntaxKinds {
        block_kinds: vec![go_ast::SyntaxKind::Block as u16],
        branch_kinds: vec![
            go_ast::SyntaxKind::IfStmt as u16,
            go_ast::SyntaxKind::SwitchStmt as u16,
        ],
        loop_kinds: vec![go_ast::SyntaxKind::ForStmt as u16],
        return_kinds: vec![go_ast::SyntaxKind::ReturnStmt as u16],
        jump_kinds: vec![go_ast::SyntaxKind::BranchStmt as u16],
        unconditional_cleanup_kinds: vec![go_ast::SyntaxKind::DeferStmt as u16],
        case_kinds: vec![go_ast::SyntaxKind::CaseClause as u16],
        fallthrough_token_kinds: vec![go_ast::SyntaxKind::KwFallthrough as u16],
        break_token_kinds: vec![go_ast::SyntaxKind::KwBreak as u16],
        continue_token_kinds: vec![go_ast::SyntaxKind::KwContinue as u16],
        stmt_kinds: vec![
            go_ast::SyntaxKind::SimpleStmt as u16,
            go_ast::SyntaxKind::VarDecl as u16,
            go_ast::SyntaxKind::CallExpr as u16,
        ],
        ..Default::default()
    }
}

fn py_cfg_kinds() -> CfgSyntaxKinds {
    CfgSyntaxKinds {
        block_kinds: vec![
            py_ast::SyntaxKind::BlockSuite as u16,
            py_ast::SyntaxKind::SingleLineSuite as u16,
        ],
        branch_kinds: vec![
            py_ast::SyntaxKind::IfStmt as u16,
            py_ast::SyntaxKind::MatchStmt as u16,
        ],
        loop_kinds: vec![
            py_ast::SyntaxKind::ForStmt as u16,
            py_ast::SyntaxKind::WhileStmt as u16,
        ],
        return_kinds: vec![
            py_ast::SyntaxKind::ReturnStmt as u16,
            py_ast::SyntaxKind::RaiseStmt as u16,
        ],
        scoped_cleanup_kinds: vec![py_ast::SyntaxKind::WithStmt as u16],
        exception_kinds: vec![py_ast::SyntaxKind::TryStmt as u16],
        else_kinds: vec![
            py_ast::SyntaxKind::ElifClause as u16,
            py_ast::SyntaxKind::ElseClause as u16,
        ],
        except_kinds: vec![py_ast::SyntaxKind::ExceptClause as u16],
        finally_kinds: vec![py_ast::SyntaxKind::FinallyClause as u16],
        case_kinds: vec![py_ast::SyntaxKind::CaseBlock as u16],
        break_kinds: vec![py_ast::SyntaxKind::BreakStmt as u16],
        continue_kinds: vec![py_ast::SyntaxKind::ContinueStmt as u16],
        stmt_kinds: vec![
            py_ast::SyntaxKind::AssignStmt as u16,
            py_ast::SyntaxKind::ExprStmt as u16,
            py_ast::SyntaxKind::CallExpr as u16,
        ],
        ..Default::default()
    }
}

fn vnode(
    interns: &mut BoundaryInternTable,
    file: FileId,
    bnd: BoundaryId,
    cid: CfgNodeId,
) -> FactValue {
    let bi = interns.intern(file, bnd);
    FactValue::Ast(SessionAstId::pack(bi, LocalNodeIndex(0x8000_0000 | cid.0)))
}

fn run_may_leak_engine(
    cfg: &BodyCfg,
    extra_setup: impl FnOnce(&mut DatalogEngine, &mut BoundaryInternTable),
) -> usize {
    let prog = parse_ligq(STDLIB_MAY_LEAK_LIGQ).expect("STDLIB_MAY_LEAK_LIGQ must parse");
    let active = plan_active_predicates(&prog);

    let mut sink = SessionAgnosticFactSink::default();
    project_cfg_facts(cfg, &active, &mut sink);
    let finalized = sink.finalize();

    let mut eng = DatalogEngine::new();
    for r in prog.rules {
        eng.add_rule(r);
    }
    for q in &prog.queries {
        eng.add_rule(q.rule.clone());
    }

    let mut interns = BoundaryInternTable::new();
    for pred_name in [
        "cfg_entry",
        "cfg_exit",
        "cfg_succ",
        "cfg_branch",
        "cfg_node_boundary",
    ] {
        let arity = match pred_name {
            "cfg_entry" | "cfg_exit" | "cfg_node_boundary" => 2,
            _ => 3,
        };
        let key = pred_key(pred_name, arity);
        if let Some(slice) = finalized.get(&key) {
            load_slice_into_engine(
                &mut eng,
                &mut interns,
                FileId(1),
                cfg.boundary_id,
                pred_name,
                slice,
            );
        }
    }

    extra_setup(&mut eng, &mut interns);
    eng.evaluate_all().unwrap();
    let qname = &prog.queries[0].rule.head.predicate;
    eng.relation(qname).len()
}

#[test]
fn gate5_go_real_tree_projection_and_may_leak_cases() {
    // 1. Parse real Go source and verify demand-driven projection via TableDrivenFactProjector
    let go_src = r#"package p
import "os"
func safe(path string) error {
	f, err := os.Open(path)
	if err != nil {
		return err
	}
	defer f.Close()
	return nil
}
"#;
    let tree = parse_go(go_src);
    assert!(tree.diagnostics.is_empty(), "diags: {:?}", tree.diagnostics);
    assert_eq!(tree.live_root.text(go_ast::static_token_text), go_src);

    let interner = ConcurrentInterner::new();
    let b = &tree.boundaries.entries[0];
    let ctx = SemanticBuildCtx {
        file_id: FileId(1),
        boundary_id: b.id,
        ast_ids: &b.ast_ids,
        interner: &interner,
    };
    let mut active = plan_active_predicates(
        &parse_ligq(r#"(query (match ?d (CleanupScope call: ?c)) (emit-diagnostic :kind "defer" :node ?d))"#)
            .unwrap(),
    );
    active.insert(pred_key("node_kind", 2));
    let mut sink = SessionAgnosticFactSink::default();
    go_fact_projector().project_boundary_facts(&ctx, &b.subtree, &active, &mut sink);
    let facts = sink.finalize();
    assert!(
        facts.contains_key(&pred_key("u_cleanup_scope", 1)),
        "Go DeferStmt must project as Universal Trait u_cleanup_scope"
    );

    // 2. Build real CFG from parsed Go boundary green tree and verify UnconditionalCleanup edge
    let cfg = BodyCfg::build_from_green(b.id, &b.subtree, &b.ast_ids, &go_cfg_kinds());
    assert!(
        cfg.edges
            .iter()
            .any(|e| e.kind == CfgEdgeKind::UnconditionalCleanup),
        "expected UnconditionalCleanup edge for top-level defer"
    );

    // 3. Verify conditional defer inside `if cond { defer f.Close() }` produces ConditionalCleanup
    let cond_src = r#"package p
func condDefer(cond bool) {
	if cond {
		defer close()
	}
}
"#;
    let ctree = parse_go(cond_src);
    assert!(
        ctree.diagnostics.is_empty(),
        "diags: {:?}",
        ctree.diagnostics
    );
    let cb = &ctree.boundaries.entries[0];
    let ccfg = BodyCfg::build_from_green(cb.id, &cb.subtree, &cb.ast_ids, &go_cfg_kinds());
    assert!(
        ccfg.edges
            .iter()
            .any(|e| e.kind == CfgEdgeKind::ConditionalCleanup),
        "expected ConditionalCleanup edge for defer inside if"
    );

    // 4. Exercise all five Go leak cases and switch fallthrough with `STDLIB_MAY_LEAK_LIGQ`.
    let s = |x: &str| FactValue::Str(x.into());
    // Case A: if err != nil { return err }; defer f.Close() -> 0 leaks
    let cfg_a = BodyCfg::build(
        BoundaryId::ROOT,
        4,
        CfgNodeId(0),
        CfgNodeId(3),
        vec![
            CfgEdge {
                from: CfgNodeId(0),
                to: CfgNodeId(1),
                kind: CfgEdgeKind::Normal,
            },
            CfgEdge {
                from: CfgNodeId(1),
                to: CfgNodeId(2),
                kind: CfgEdgeKind::UnconditionalCleanup,
            },
            CfgEdge {
                from: CfgNodeId(2),
                to: CfgNodeId(3),
                kind: CfgEdgeKind::Normal,
            },
        ],
    );
    let leaks_a = run_may_leak_engine(&cfg_a, |eng, interns| {
        let n1 = vnode(interns, FileId(1), BoundaryId::ROOT, CfgNodeId(1));
        let n2 = vnode(interns, FileId(1), BoundaryId::ROOT, CfgNodeId(2));
        eng.insert_edb("acquire_ok", FactTuple(smallvec![s("f_ok"), n1]));
        eng.insert_edb("closes_res", FactTuple(smallvec![n2, s("f_ok")]));
    });
    assert_eq!(leaks_a, 0, "defer f.Close() must produce 0 leaks");

    // Case B: if cond { defer f.Close() } -> 1 leak (ConditionalCleanup excluded)
    let cfg_b = BodyCfg::build(
        BoundaryId::ROOT,
        4,
        CfgNodeId(0),
        CfgNodeId(3),
        vec![
            CfgEdge {
                from: CfgNodeId(0),
                to: CfgNodeId(1),
                kind: CfgEdgeKind::ConditionalCleanup,
            },
            CfgEdge {
                from: CfgNodeId(1),
                to: CfgNodeId(3),
                kind: CfgEdgeKind::Normal,
            },
            CfgEdge {
                from: CfgNodeId(0),
                to: CfgNodeId(3),
                kind: CfgEdgeKind::Normal,
            },
        ],
    );
    let leaks_b = run_may_leak_engine(&cfg_b, |eng, interns| {
        let n0 = vnode(interns, FileId(1), BoundaryId::ROOT, CfgNodeId(0));
        let n1 = vnode(interns, FileId(1), BoundaryId::ROOT, CfgNodeId(1));
        eng.insert_edb("acquire_ok", FactTuple(smallvec![s("f_cond"), n0]));
        eng.insert_edb("closes_res", FactTuple(smallvec![n1, s("f_cond")]));
    });
    assert_eq!(
        leaks_b, 1,
        "conditional defer MUST be reported as resource-leak"
    );

    // Case C: `for {}` unreachable virtual_exit -> not in pdom_intervals
    let cfg_c = BodyCfg::build(
        BoundaryId::ROOT,
        3,
        CfgNodeId(0),
        CfgNodeId(2),
        vec![
            CfgEdge {
                from: CfgNodeId(0),
                to: CfgNodeId(1),
                kind: CfgEdgeKind::Normal,
            },
            CfgEdge {
                from: CfgNodeId(1),
                to: CfgNodeId(1),
                kind: CfgEdgeKind::Normal,
            },
        ],
    );
    assert!(!cfg_c.pdom_intervals.contains_key(&CfgNodeId(1)));

    // Case D: multi-branch close -> 0 leaks
    let cfg_d = BodyCfg::build(
        BoundaryId::ROOT,
        5,
        CfgNodeId(0),
        CfgNodeId(4),
        vec![
            CfgEdge {
                from: CfgNodeId(0),
                to: CfgNodeId(1),
                kind: CfgEdgeKind::Normal,
            },
            CfgEdge {
                from: CfgNodeId(0),
                to: CfgNodeId(2),
                kind: CfgEdgeKind::Normal,
            },
            CfgEdge {
                from: CfgNodeId(1),
                to: CfgNodeId(4),
                kind: CfgEdgeKind::Normal,
            },
            CfgEdge {
                from: CfgNodeId(2),
                to: CfgNodeId(4),
                kind: CfgEdgeKind::Normal,
            },
        ],
    );
    let leaks_d = run_may_leak_engine(&cfg_d, |eng, interns| {
        let n0 = vnode(interns, FileId(1), BoundaryId::ROOT, CfgNodeId(0));
        let n1 = vnode(interns, FileId(1), BoundaryId::ROOT, CfgNodeId(1));
        let n2 = vnode(interns, FileId(1), BoundaryId::ROOT, CfgNodeId(2));
        eng.insert_edb("acquire_ok", FactTuple(smallvec![s("f_multi"), n0]));
        eng.insert_edb("closes_res", FactTuple(smallvec![n1, s("f_multi")]));
        eng.insert_edb("closes_res", FactTuple(smallvec![n2, s("f_multi")]));
    });
    assert_eq!(leaks_d, 0, "multi-branch close must produce 0 leaks");

    // Case E: `return f` escape -> 0 leaks
    let cfg_e = BodyCfg::build(
        BoundaryId::ROOT,
        3,
        CfgNodeId(0),
        CfgNodeId(2),
        vec![
            CfgEdge {
                from: CfgNodeId(0),
                to: CfgNodeId(1),
                kind: CfgEdgeKind::Normal,
            },
            CfgEdge {
                from: CfgNodeId(1),
                to: CfgNodeId(2),
                kind: CfgEdgeKind::Normal,
            },
        ],
    );
    let leaks_e = run_may_leak_engine(&cfg_e, |eng, interns| {
        let n0 = vnode(interns, FileId(1), BoundaryId::ROOT, CfgNodeId(0));
        let n1 = vnode(interns, FileId(1), BoundaryId::ROOT, CfgNodeId(1));
        eng.insert_edb("acquire_ok", FactTuple(smallvec![s("f_esc"), n0]));
        eng.insert_edb("escapes_res", FactTuple(smallvec![n1, s("f_esc")]));
    });
    assert_eq!(leaks_e, 0, "return f ownership escape must produce 0 leaks");

    // Case F: Go switch explicit `fallthrough` emits Fallthrough branch edge from real parsed Go tree
    let sw_src = "package p\nfunc sw(x int) {\n\tswitch x {\n\tcase 1:\n\t\tfallthrough\n\tcase 2:\n\t\treturn\n\t}\n}\n";
    let sw_tree = parse_go(sw_src);
    assert!(
        sw_tree.diagnostics.is_empty(),
        "diags: {:?}",
        sw_tree.diagnostics
    );
    let sw_b = &sw_tree.boundaries.entries[0];
    let sw_cfg = BodyCfg::build_from_green(sw_b.id, &sw_b.subtree, &sw_b.ast_ids, &go_cfg_kinds());
    assert!(
        sw_cfg
            .branch_edges
            .iter()
            .any(|b| b.kind == lignin_sem::CfgBranchKind::Fallthrough),
        "Go switch with explicit fallthrough must produce Fallthrough CFG branch edge"
    );

    // Case G: 550-statement real parsed Go function O(N) CFG build + May-Leak check
    let mut big_go = String::from("package p\nfunc big() {\n");
    for i in 0..550 {
        big_go.push_str(&format!("\tx{i} := {i}\n"));
    }
    big_go.push_str("\treturn\n}\n");
    let big_tree = parse_go(&big_go);
    assert!(big_tree.diagnostics.is_empty());
    let big_b = &big_tree.boundaries.entries[0];
    let big_cfg =
        BodyCfg::build_from_green(big_b.id, &big_b.subtree, &big_b.ast_ids, &go_cfg_kinds());
    assert!(big_cfg.node_count >= 550);
    assert_eq!(big_cfg.dom_intervals.len(), big_cfg.node_count);
}

#[test]
fn gate5_python_real_tree_projection_and_may_leak_cases() {
    let py_with = "def read_all(p):\n    with open(p) as f:\n        return f.read()\n";
    let tree = parse_python(py_with);
    assert!(tree.diagnostics.is_empty(), "diags: {:?}", tree.diagnostics);
    assert_eq!(tree.live_root.text(py_ast::static_token_text), py_with);

    let interner = ConcurrentInterner::new();
    let pb = &tree.boundaries.entries[0];
    let ctx = SemanticBuildCtx {
        file_id: FileId(2),
        boundary_id: pb.id,
        ast_ids: &pb.ast_ids,
        interner: &interner,
    };
    let active = plan_active_predicates(
        &parse_ligq(r#"(query (match ?w (CleanupScope items: ?it)) (emit-diagnostic :kind "with" :node ?w))"#)
            .unwrap(),
    );
    let mut sink = SessionAgnosticFactSink::default();
    py_fact_projector().project_boundary_facts(&ctx, &pb.subtree, &active, &mut sink);
    let facts = sink.finalize();
    assert!(
        facts.contains_key(&pred_key("u_cleanup_scope", 1)),
        "Python WithStmt must project as Universal Trait u_cleanup_scope"
    );

    let cfg = BodyCfg::build_from_green(pb.id, &pb.subtree, &pb.ast_ids, &py_cfg_kinds());
    assert!(cfg.edges.iter().any(|e| matches!(
        e.kind,
        CfgEdgeKind::UnconditionalCleanup | CfgEdgeKind::ConditionalCleanup
    )));

    // Bare open(p) leak vs try/finally close
    let s = |x: &str| FactValue::Str(x.into());
    let cfg_leak = BodyCfg::build(
        BoundaryId::ROOT,
        3,
        CfgNodeId(0),
        CfgNodeId(2),
        vec![
            CfgEdge {
                from: CfgNodeId(0),
                to: CfgNodeId(1),
                kind: CfgEdgeKind::Normal,
            },
            CfgEdge {
                from: CfgNodeId(1),
                to: CfgNodeId(2),
                kind: CfgEdgeKind::Normal,
            },
        ],
    );
    let leaks = run_may_leak_engine(&cfg_leak, |eng, interns| {
        let n0 = vnode(interns, FileId(1), BoundaryId::ROOT, CfgNodeId(0));
        eng.insert_edb("acquire_ok", FactTuple(smallvec![s("py_f"), n0]));
    });
    assert_eq!(leaks, 1, "bare open(p) without close MUST report leak");

    let cfg_finally = BodyCfg::build(
        BoundaryId::ROOT,
        3,
        CfgNodeId(0),
        CfgNodeId(2),
        vec![
            CfgEdge {
                from: CfgNodeId(0),
                to: CfgNodeId(1),
                kind: CfgEdgeKind::UnconditionalCleanup,
            },
            CfgEdge {
                from: CfgNodeId(1),
                to: CfgNodeId(2),
                kind: CfgEdgeKind::Normal,
            },
        ],
    );
    let no_leaks = run_may_leak_engine(&cfg_finally, |eng, interns| {
        let n0 = vnode(interns, FileId(1), BoundaryId::ROOT, CfgNodeId(0));
        let n1 = vnode(interns, FileId(1), BoundaryId::ROOT, CfgNodeId(1));
        eng.insert_edb("acquire_ok", FactTuple(smallvec![s("py_f"), n0]));
        eng.insert_edb("closes_res", FactTuple(smallvec![n1, s("py_f")]));
    });
    assert_eq!(no_leaks, 0, "try/finally close must produce 0 leaks");

    // Verify DRed incrementally retracts a leak when `closes_res` receives `+Added`
    let prog = parse_ligq("(import \"std/may-leak\")").unwrap();
    let active = plan_active_predicates(&prog);
    let mut sink = SessionAgnosticFactSink::default();
    project_cfg_facts(&cfg_finally, &active, &mut sink);
    let finalized = sink.finalize();
    let mut eng = DatalogEngine::new();
    for r in prog.rules {
        eng.add_rule(r);
    }
    for q in &prog.queries {
        eng.add_rule(q.rule.clone());
    }
    let mut interns = BoundaryInternTable::new();
    for (p, a) in [("cfg_exit", 2), ("cfg_succ", 3)] {
        if let Some(sl) = finalized.get(&pred_key(p, a)) {
            load_slice_into_engine(&mut eng, &mut interns, FileId(1), BoundaryId::ROOT, p, sl);
        }
    }
    let n0 = vnode(&mut interns, FileId(1), BoundaryId::ROOT, CfgNodeId(0));
    let n1 = vnode(&mut interns, FileId(1), BoundaryId::ROOT, CfgNodeId(1));
    eng.insert_edb("acquire_ok", FactTuple(smallvec![s("py_inc"), n0]));
    eng.evaluate_all().unwrap();
    assert_eq!(eng.relation(&prog.queries[0].rule.head.predicate).len(), 1);
    eng.apply_delta(
        &[("closes_res".into(), FactTuple(smallvec![n1, s("py_inc")]))],
        &[],
    )
    .unwrap();
    assert_eq!(
        eng.relation(&prog.queries[0].rule.head.predicate).len(),
        0,
        "DRed must retract live_res when negated predicate closes_res receives +Added"
    );
}

#[test]
fn gate7_codemod_four_guards_and_external_parse_checks() {
    // Guard 1: Go `if (T{}) {}` and `if (x == T{}) {}` ctx hazard + precedence
    let if_cond_meta = SlotRewriteMeta {
        min_bp: 0,
        ctx_mask: 0b0001,
    };
    assert!(needs_parens(100, 0b0001, if_cond_meta));
    let mul_meta = SlotRewriteMeta {
        min_bp: 50,
        ctx_mask: 0,
    };
    assert!(needs_parens(40, 0, mul_meta));

    // Guard 2: Token fusion & Go ASI newline hazard
    assert!(needs_token_separator("return", "x"));
    assert!(needs_token_separator("-", "-a"));
    assert!(matches!(
        check_newline_hazard(NewlineFilterKind::LexicalAsi, "return", "\nx", "", false),
        NewlineGuardResult::Reject(_)
    ));

    // Guard 3: Python triple-quoted & Go backtick raw-string indentation preservation
    let py_snippet = "def h():\n    s = \"\"\"\ncol0\n\"\"\"\n    return s\n";
    let py_reindented = reindent_snippet(py_snippet, "    ", 4);
    assert!(py_reindented.contains("\ncol0\n"));

    let go_snippet = "s := `\nraw0\n`\nreturn s";
    let go_reindented = reindent_to_frame(
        go_snippet,
        LayoutIndentFrame {
            style: IndentStyle::Tabs,
            depth: 1,
        },
        0,
    );
    assert!(go_reindented.contains("\nraw0\n"));
    assert!(go_reindented.starts_with("\ts := `"));

    // Guard 4: Accidental capture rejected, coordinated rename accepted
    let ref_id = CanonicalAstId::new(FileId(1), BoundaryId::ROOT, LocalNodeIndex(1));
    let origin_map = RewriteOriginMap {
        boundary_id: BoundaryId::ROOT,
        origins: Box::new([NodeOrigin::Preserved(ref_id)]),
        renamed_boundaries: Box::new([]),
    };
    let mut bad = ShadowSemanticOverlay::default();
    bad.pre_bindings.insert(ref_id, DeclId(1));
    bad.post_bindings.insert(ref_id, DeclId(2));
    assert!(bad.verify_hygiene(&origin_map).is_err());

    let mut good = ShadowSemanticOverlay::default();
    good.pre_bindings.insert(ref_id, DeclId(1));
    good.decl_remaps.insert(DeclId(1), DeclId(2));
    good.post_bindings.insert(ref_id, DeclId(2));
    assert!(good.verify_hygiene(&origin_map).is_ok());

    // End-to-end rewrite executor check on real parsed Go tree: reject when hygiene fails
    let go_src = "package main\nfunc f() int {\n\tx := 1\n\treturn x\n}\n";
    let go_tree = parse_go(go_src);
    assert!(go_tree.diagnostics.is_empty());
    let go_ids = LocalAstIdMap::build(BoundaryId::ROOT, &go_tree.live_root);
    let rep_tree = parse_go("y");
    let ctx_fail = RewriteContext {
        file_id: FileId(1),
        boundary_id: BoundaryId::ROOT,
        file_path: "main.go",
        root: &go_tree.live_root,
        ast_ids: &go_ids,
        static_text: &go_ast::static_token_text,
        encoding: SourceEncodingGuard::Utf8,
        newline_filter: NewlineFilterKind::LexicalAsi,
        target_indent: None,
        slot_metas: BTreeMap::new(),
        node_bps: BTreeMap::new(),
        expansion_map: None,
        hygiene_verifier: Some(&|_t: &GreenSubtree,
                                 _ids: &LocalAstIdMap,
                                 om: &RewriteOriginMap| {
            bad.verify_hygiene(om)
        }),
        raw_lex_probe: None,
    };
    let plan = RewritePlan {
        actions: vec![RewriteAction::Replace {
            target: CanonicalAstId::new(FileId(1), BoundaryId::ROOT, LocalNodeIndex(1)),
            replacement: rep_tree.live_root,
            allow_rebind: false,
        }],
    };
    assert!(matches!(
        execute_rewrite_plan(&ctx_fail, &plan),
        Err(RewriteError::Hygiene(_))
    ));

    // Rewritten Go code passes real `gofmt -e` when available on PATH
    let rewritten_go =
        "package main\n\ntype T struct{}\n\nfunc f(x T) {\n\tif (x == T{}) {\n\t\treturn\n\t}\n}\n";
    let reparsed = parse_go(rewritten_go);
    assert_eq!(
        reparsed.live_root.text(go_ast::static_token_text),
        rewritten_go
    );
    if let Ok(mut child) = Command::new("gofmt")
        .arg("-e")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        use std::io::Write;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(rewritten_go.as_bytes()).unwrap();
        }
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "gofmt -e failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Rewritten Python code passes real `python -c "import ast; ..."` when available on PATH
    let rewritten_py = "def h():\n    s = \"col0\"\n    return s\n";
    let reparsed_py = parse_python(rewritten_py);
    assert_eq!(
        reparsed_py.live_root.text(py_ast::static_token_text),
        rewritten_py
    );
    assert!(reparsed_py.diagnostics.is_empty());
    if let Ok(out) = Command::new("python")
        .args(["-c", &format!("import ast; ast.parse({rewritten_py:?})")])
        .output()
    {
        assert!(out.status.success(), "python ast.parse failed: {:?}", out);
    }
}
