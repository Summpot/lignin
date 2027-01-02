//! Gate 3 (`cargo xtask verify-lir`) checks the Rust AOT, Cranelift JIT and Wasmtime backends.
//!
//! For each bundled grammar, all three must preserve the source and agree on structural
//! digests, erased skeletons, canonical AST IDs and diagnostics. The suite covers predicates, actions,
//! `ParserLir` instructions in six groups, seven SIMD scans, Wasm SIMD128 and `LGSM` v3 decoding.
//!
//! Adversarial cases exercise parser recovery and runtime limits.
//!
//! - Rescan after a `with-lex-mode` switch.
//! - Restore `saved_layout_top` when `try` rolls back a misaligned dedent.
//! - Keep `layout_guard` from crossing an outer `def` after an unclosed parenthesis.
//! - Check indentation at line-leading parentheses and `converge-top` on misaligned dedents.
//! - Check deterministic traps when nesting or layout depth exceeds 512 or fuel runs out.

use lignin_base::DiagnosticCode;
use lignin_grammar_ir::{
    AluOp, BoundaryHookOp, CmpOp, CompiledGrammarIr, LexModeAction, LirExpr, LirFunction,
    LirLayoutMetric, LirLayoutRule, LirMisalignPolicy, LirModule, LirStmt, LirType, PeekQuery,
    RecoveryAction, SimdScanOp, assert_lir_well_formed,
};
use lignin_grammar_lower::lower_grammar;
use lignin_lir_cranelift::compile_lir_jit;
use lignin_lir_rust::emit_parser_lir;
use lignin_lir_wasm::emit_wasm_module;
use lignin_std::OwnedSemFactTables;
use lignin_syntax::{LigninFileTree, TrapCode, simd};
use lignin_wasm::parser::run_wasm_module;
use std::path::Path;
use wasmtime::{Engine, Linker, Module, Store};

#[test]
fn peg_verifier_checks_calls_text_indices_and_match_entries() {
    use lignin_base::peg::{Arg, Op};
    use lignin_grammar_ir::runtime::ParserTables;
    let mut lir = build_all_27_ops_module();
    lir.predicates = vec![
        Op::Rule {
            body: 1,
            memo: false,
        },
        Op::Any,
        Op::Call(0, Arg::Empty),
    ];
    lir.functions[0]
        .body
        .insert(0, LirStmt::LocalSet(0, LirExpr::Matches(2)));
    assert_lir_well_formed(&lir).unwrap();
    let tables = ParserTables::from_lir(&lir, None);
    assert_eq!(
        ParserTables::decode(&tables.encode().unwrap())
            .unwrap()
            .predicates,
        lir.predicates
    );
    for invalid in [
        Op::Call(1, Arg::Empty),
        Op::TokText(0, u32::MAX),
        Op::Seq(0, 3),
    ] {
        lir.predicates[1] = invalid;
        assert!(assert_lir_well_formed(&lir).is_err());
        let tables = ParserTables::from_lir(&lir, None);
        assert!(ParserTables::decode(&tables.encode().unwrap()).is_err());
    }
    lir.predicates[1] = Op::Any;
    lir.functions[0].body[0] = LirStmt::LocalSet(0, LirExpr::Matches(1));
    assert!(assert_lir_well_formed(&lir).is_err());
}

#[test]
fn short_circuit_verifier_checks_skipped_operands() {
    for expr in [
        LirExpr::AndThen(Box::new(LirExpr::Const32(0)), Box::new(LirExpr::Const64(1))),
        LirExpr::OrElse(Box::new(LirExpr::Const32(1)), Box::new(LirExpr::Const64(0))),
    ] {
        let mut module = build_all_27_ops_module();
        assert_lir_well_formed(&module).unwrap();
        module.functions[0]
            .body
            .insert(0, LirStmt::LocalSet(0, expr));
        assert!(assert_lir_well_formed(&module).is_err());
    }
}

fn build_all_27_ops_module() -> LirModule {
    LirModule {
        predicates: Vec::new(),
        language_name: "verify27".into(),
        root_func: "main_fn".into(),
        mode_count: 3,
        recovery_delimiters: vec![],
        has_lexical_asi: false,
        asi_token: 0,
        asi_triggers: vec![],
        tables: vec![vec![10, 20, 30, 40]],
        strings: vec!["ab".into(), "ok".into()],
        functions: vec![
            LirFunction {
                name: "main_fn".into(),
                rule_kind: 1,
                params: vec![],
                locals: vec![LirType::U32, LirType::U64, LirType::U32, LirType::U32],
                ret: None,
                body: vec![
                    // Group 1: Const32/64, Alu (Add/Sub/SatSub/And/Or/Xor/Shl/Shr), Cmp, LocalGet/Set, Widen, Trunc
                    LirStmt::LocalSet(
                        0,
                        LirExpr::Alu(
                            AluOp::Add,
                            Box::new(LirExpr::Const32(3)),
                            Box::new(LirExpr::Const32(4)),
                        ),
                    ),
                    LirStmt::LocalSet(
                        0,
                        LirExpr::Alu(
                            AluOp::SatSub,
                            Box::new(LirExpr::LocalGet(0)),
                            Box::new(LirExpr::Const32(100)),
                        ),
                    ),
                    LirStmt::LocalSet(1, LirExpr::Widen(Box::new(LirExpr::Const32(77)))),
                    LirStmt::LocalSet(
                        1,
                        LirExpr::Alu(
                            AluOp::Xor,
                            Box::new(LirExpr::LocalGet(1)),
                            Box::new(LirExpr::Const64(15)),
                        ),
                    ),
                    LirStmt::LocalSet(
                        0,
                        LirExpr::Cmp(
                            CmpOp::Lt,
                            Box::new(LirExpr::Trunc(Box::new(LirExpr::LocalGet(1)))),
                            Box::new(LirExpr::Const32(100)),
                        ),
                    ),
                    // Group 3: SrcByte, SrcSliceEq, TableLoad, ALL 7 SIMD Scan ops
                    LirStmt::LocalSet(0, LirExpr::SrcByte(Box::new(LirExpr::Const32(0)))),
                    LirStmt::LocalSet(
                        0,
                        LirExpr::SrcSliceEq {
                            offset: Box::new(LirExpr::Const32(4)),
                            str_id: 0,
                        },
                    ),
                    LirStmt::LocalSet(
                        0,
                        LirExpr::TableLoad {
                            table_id: 0,
                            index: Box::new(LirExpr::Const32(2)),
                        },
                    ),
                    LirStmt::LocalSet(
                        0,
                        LirExpr::Scan {
                            op: SimdScanOp::AsciiWs,
                            pos: Box::new(LirExpr::Const32(0)),
                        },
                    ),
                    LirStmt::LocalSet(
                        0,
                        LirExpr::Scan {
                            op: SimdScanOp::AsciiWsNl,
                            pos: Box::new(LirExpr::Const32(0)),
                        },
                    ),
                    LirStmt::LocalSet(
                        0,
                        LirExpr::Scan {
                            op: SimdScanOp::AsciiIdent,
                            pos: Box::new(LirExpr::Const32(4)),
                        },
                    ),
                    LirStmt::LocalSet(
                        0,
                        LirExpr::Scan {
                            op: SimdScanOp::AsciiDigits,
                            pos: Box::new(LirExpr::Const32(7)),
                        },
                    ),
                    LirStmt::LocalSet(
                        0,
                        LirExpr::Scan {
                            op: SimdScanOp::UntilByte(b'z'),
                            pos: Box::new(LirExpr::Const32(0)),
                        },
                    ),
                    LirStmt::LocalSet(
                        0,
                        LirExpr::Scan {
                            op: SimdScanOp::UntilAny2(b'x', b'y'),
                            pos: Box::new(LirExpr::Const32(0)),
                        },
                    ),
                    LirStmt::LocalSet(
                        0,
                        LirExpr::Scan {
                            op: SimdScanOp::UntilAny3(b'x', b'y', b'z'),
                            pos: Box::new(LirExpr::Const32(0)),
                        },
                    ),
                    // Group 4: LexModeOp, LexModeRestore, CtxMaskGet/Set, LayoutEnter/Check/Exit
                    LirStmt::LocalSet(3, LirExpr::LexModeOp(LexModeAction::Get)),
                    LirStmt::LexModeSet(2),
                    LirStmt::LocalSet(0, LirExpr::LexModeOp(LexModeAction::ScanCacheLookup)),
                    LirStmt::CtxMaskSet(LirExpr::Const32(3)),
                    LirStmt::LocalSet(0, LirExpr::CtxMaskGet),
                    LirStmt::CtxMaskSet(LirExpr::Const32(0)),
                    LirStmt::LocalSet(
                        0,
                        LirExpr::LayoutEnter {
                            metric: LirLayoutMetric::DualTab8,
                            rule: LirLayoutRule::StrictGreater,
                            open_kind: 98,
                        },
                    ),
                    LirStmt::LocalSet(
                        0,
                        LirExpr::LayoutCheck {
                            misalign: LirMisalignPolicy::ConvergeTop,
                            close_on_table: Some(0),
                        },
                    ),
                    // Group 5: Peek, EmitVirtual, StartNode, EventMark, Precede, ReshapeEvents, Checkpoint, Rollback, EmitMissing, EmitEmpty
                    LirStmt::LocalSet(3, LirExpr::EventMark),
                    LirStmt::StartNode {
                        kind: 1,
                        is_list: false,
                        ctx_hazard: 0,
                    },
                    LirStmt::EmitVirtual {
                        kind: 99,
                        before_trivia: true,
                        threshold_col: u32::MAX,
                    },
                    LirStmt::LocalSet(2, LirExpr::Checkpoint),
                    LirStmt::LexModeSet(1),
                    LirStmt::EmitMissing,
                    LirStmt::Rollback {
                        checkpoint_local: 2,
                    },
                    LirStmt::EmitEmpty,
                    LirStmt::FinishNode,
                    LirStmt::Precede {
                        marker_local: 3,
                        kind: 2,
                    },
                    LirStmt::FinishNode,
                    LirStmt::ReshapeEvents {
                        start_local: 3,
                        op_id: 0,
                    },
                    LirStmt::LayoutExit { close_kind: 97 },
                    // Group 2: Block, Loop, If, Br, BrIf, Switch (dense br_table), Call, CallExpr
                    LirStmt::Block {
                        label: 10,
                        body: vec![
                            LirStmt::BrIf {
                                label: 10,
                                cond: LirExpr::Const32(1),
                            },
                            LirStmt::EmitDiag {
                                code: 1001,
                                msg_id: 1,
                            },
                        ],
                    },
                    LirStmt::Loop {
                        label: 11,
                        body: vec![LirStmt::Br(11)],
                    },
                    LirStmt::LocalSet(
                        0,
                        LirExpr::CallExpr {
                            func_name: "add_one".into(),
                            args: vec![LirExpr::Const32(2)],
                        },
                    ),
                    LirStmt::Switch {
                        scrutinee: LirExpr::LocalGet(0),
                        arms: vec![
                            (
                                1,
                                vec![LirStmt::EmitDiag {
                                    code: 1091,
                                    msg_id: 1,
                                }],
                            ),
                            (
                                2,
                                vec![LirStmt::EmitDiag {
                                    code: 1092,
                                    msg_id: 1,
                                }],
                            ),
                            (
                                3,
                                vec![LirStmt::Call {
                                    func_name: "helper".into(),
                                    args: vec![],
                                }],
                            ),
                            (
                                4,
                                vec![LirStmt::EmitDiag {
                                    code: 1094,
                                    msg_id: 1,
                                }],
                            ),
                        ],
                        default: vec![LirStmt::EmitDiag {
                            code: 1099,
                            msg_id: 1,
                        }],
                    },
                    // Group 6: RecoveryOp, RecoveryContains, BoundaryHook, EmitDiag
                    LirStmt::RecoveryOp(RecoveryAction::Push(5)),
                    LirStmt::LocalSet(
                        0,
                        LirExpr::RecoveryContains {
                            kind_expr: Box::new(LirExpr::Const32(5)),
                        },
                    ),
                    LirStmt::RecoveryOp(RecoveryAction::Pop),
                    LirStmt::BoundaryHook {
                        op: BoundaryHookOp::Enter,
                        rule_id: 1,
                    },
                    LirStmt::BoundaryHook {
                        op: BoundaryHookOp::Exit,
                        rule_id: 1,
                    },
                    LirStmt::EmitDiag {
                        code: 1002,
                        msg_id: 1,
                    },
                    // Skipped operands must not switch modes. Nonzero operands
                    // normalize to 1, while bitwise AND still returns a mask.
                    LirStmt::LocalSet(
                        0,
                        LirExpr::AndThen(
                            Box::new(LirExpr::Const32(0)),
                            Box::new(LirExpr::LexModeOp(LexModeAction::Set(1))),
                        ),
                    ),
                    LirStmt::LocalSet(
                        2,
                        LirExpr::OrElse(
                            Box::new(LirExpr::Const32(4)),
                            Box::new(LirExpr::LexModeOp(LexModeAction::Set(1))),
                        ),
                    ),
                    LirStmt::If {
                        cond: LirExpr::Cmp(
                            CmpOp::Ne,
                            Box::new(LirExpr::OrElse(
                                Box::new(LirExpr::LocalGet(0)),
                                Box::new(LirExpr::AndThen(
                                    Box::new(LirExpr::LocalGet(2)),
                                    Box::new(LirExpr::Alu(
                                        AluOp::And,
                                        Box::new(LirExpr::Const32(6)),
                                        Box::new(LirExpr::Const32(2)),
                                    )),
                                )),
                            )),
                            Box::new(LirExpr::Const32(1)),
                        ),
                        then_body: vec![LirStmt::LexModeSet(0)],
                        else_body: vec![],
                    },
                ],
            },
            LirFunction {
                name: "helper".into(),
                rule_kind: 2,
                params: vec![],
                locals: vec![],
                ret: None,
                body: vec![LirStmt::Return(None)],
            },
            LirFunction {
                name: "add_one".into(),
                rule_kind: 0,
                params: vec![LirType::U32],
                locals: vec![],
                ret: Some(LirType::U32),
                body: vec![LirStmt::Return(Some(LirExpr::Alu(
                    AluOp::Add,
                    Box::new(LirExpr::LocalGet(0)),
                    Box::new(LirExpr::Const32(1)),
                )))],
            },
        ],
    }
}

fn build_layout_overflow_compiled() -> CompiledGrammarIr {
    let g = r#"(grammar layout_ovf
  (lexer
    (mode default
      (trivia WS #rx"[ \t]+" :kind space)
      (trivia NL #rx"\r?\n" :kind newline :newline true)
      (token IDENT #rx"[a-z]+")))
  (node Root (field tok IDENT)))"#;
    let ir = lignin_codegen::decode_codegen(g).expect("decode layout_ovf grammar");
    lower_grammar(g.as_bytes(), &ir)
        .expect("lower layout_ovf grammar")
        .compiled
}

fn build_layout_overflow_module() -> LirModule {
    LirModule {
        predicates: Vec::new(),
        language_name: "layout_ovf".into(),
        root_func: "f".into(),
        mode_count: 1,
        recovery_delimiters: vec![],
        has_lexical_asi: false,
        asi_token: 0,
        asi_triggers: vec![],
        tables: vec![],
        strings: vec![],
        functions: vec![LirFunction {
            name: "f".into(),
            rule_kind: 1,
            params: vec![],
            locals: vec![LirType::U32],
            ret: None,
            body: vec![LirStmt::Loop {
                label: 1,
                body: vec![
                    LirStmt::If {
                        cond: LirExpr::Cmp(
                            CmpOp::Eq,
                            Box::new(LirExpr::Peek(PeekQuery::Kind { lookahead: 0 })),
                            Box::new(LirExpr::Const32(0)),
                        ),
                        then_body: vec![LirStmt::Br(1)],
                        else_body: vec![],
                    },
                    LirStmt::LocalSet(
                        0,
                        LirExpr::LayoutEnter {
                            metric: LirLayoutMetric::DualTab8,
                            rule: LirLayoutRule::StrictGreater,
                            open_kind: 10,
                        },
                    ),
                    LirStmt::If {
                        cond: LirExpr::Cmp(
                            CmpOp::Eq,
                            Box::new(LirExpr::LocalGet(0)),
                            Box::new(LirExpr::Const32(0)),
                        ),
                        then_body: vec![LirStmt::Br(1)],
                        else_body: vec![],
                    },
                    LirStmt::Bump {
                        expected_kind: Some(3),
                        required: false,
                    },
                ],
            }],
        }],
    }
}

fn build_misaligned_rollback_module() -> LirModule {
    LirModule {
        predicates: Vec::new(),
        language_name: "misalign_rb".into(),
        root_func: "f".into(),
        mode_count: 1,
        recovery_delimiters: vec![],
        has_lexical_asi: false,
        asi_token: 0,
        asi_triggers: vec![],
        tables: vec![],
        strings: vec![],
        functions: vec![LirFunction {
            name: "f".into(),
            rule_kind: 1,
            params: vec![],
            locals: vec![LirType::U32, LirType::U32],
            ret: None,
            body: vec![
                LirStmt::LocalSet(
                    0,
                    LirExpr::LayoutEnter {
                        metric: LirLayoutMetric::DualTab8,
                        rule: LirLayoutRule::StrictGreater,
                        open_kind: 10,
                    },
                ),
                LirStmt::Bump {
                    expected_kind: Some(3),
                    required: false,
                },
                LirStmt::LocalSet(
                    0,
                    LirExpr::LayoutEnter {
                        metric: LirLayoutMetric::DualTab8,
                        rule: LirLayoutRule::StrictGreater,
                        open_kind: 10,
                    },
                ),
                LirStmt::Bump {
                    expected_kind: Some(3),
                    required: false,
                },
                LirStmt::LocalSet(1, LirExpr::Checkpoint),
                LirStmt::LocalSet(
                    0,
                    LirExpr::LayoutCheck {
                        misalign: LirMisalignPolicy::ConvergeTop,
                        close_on_table: None,
                    },
                ),
                LirStmt::Rollback {
                    checkpoint_local: 1,
                },
            ],
        }],
    }
}

pub(crate) fn same_identities(a: &LigninFileTree, b: &LigninFileTree) -> bool {
    a.skeleton_ast_ids.local_to_node == b.skeleton_ast_ids.local_to_node
        && a.skeleton_ast_ids.node_to_local == b.skeleton_ast_ids.node_to_local
        && a.boundaries.entries.len() == b.boundaries.entries.len()
        && a.boundaries
            .entries
            .iter()
            .zip(b.boundaries.entries.iter())
            .all(|(x, y)| {
                x.id == y.id
                    && x.rule_id == y.rule_id
                    && x.tight_range == y.tight_range
                    && x.lex_range == y.lex_range
                    && x.ast_ids.boundary == y.ast_ids.boundary
                    && x.ast_ids.node_to_local == y.ast_ids.node_to_local
                    && x.ast_ids.local_to_node == y.ast_ids.local_to_node
                    && x.termination == y.termination
                    && x.entry_state == y.entry_state
                    && x.exit_state == y.exit_state
                    && x.has_member_write == y.has_member_write
                    && x.local_imports == y.local_imports
                    && x.subtree.arena.structural_digest == y.subtree.arena.structural_digest
            })
}

#[test]
fn all_backends_reuse_only_matching_suffix_blocks() {
    use lignin_std::{StaticSyntaxAdapter, SyntaxDriver};
    use lignin_syntax::BoundaryReuseCtx;
    use std::sync::Arc;
    for (grammar, source, syntax) in [
        (
            include_str!("../../grammars/go/go.lig"),
            "package p\nfunc first() { old() }\nfunc second() { self.x = 1; kept() }\n",
            &StaticSyntaxAdapter::<lignin_lang_go::GoLanguage>::default() as &dyn SyntaxDriver,
        ),
        (
            include_str!("../../grammars/python/python.lig"),
            "def first():\n    old()\n\ndef second():\n    import os\n    from ..pkg import x\n    self.x = 1\n    return os.name\n",
            &StaticSyntaxAdapter::<lignin_lang_python::PythonLanguage>::default()
                as &dyn SyntaxDriver,
        ),
    ] {
        let lowered = lignin_codegen::lower_source(grammar, None).unwrap();
        let jit = compile_lir_jit(&lowered.lir, Some(&lowered.compiled)).unwrap();
        let wasm = emit_wasm_module(&lowered.lir, Some(&lowered.compiled)).unwrap();
        let (_, initial) = run_wasm_module(&wasm, source, 2_000_000, None).unwrap();
        assert!(initial.diagnostics.is_empty());
        assert_eq!(initial.boundaries.entries.len(), 2);
        let mut previous = Arc::new(initial);
        let mut text = source.to_owned();
        for (old, new) in [("first", "renamed_first"), ("renamed_first", "f")] {
            let end = (text.find(old).unwrap() + old.len()) as u32;
            let delta = new.len() as isize - old.len() as isize;
            text = text.replacen(old, new, 1);
            let range = lignin_base::TextRange::new(
                lignin_base::TextSize(end - old.len() as u32),
                lignin_base::TextSize(end),
            );
            let reuse = BoundaryReuseCtx::new(&previous, range, delta).unwrap();
            let (host, tree) = run_wasm_module(&wasm, &text, 2_000_000, Some(&reuse)).unwrap();
            assert_eq!(host.rt.reused_boundaries.len(), 1);
            let full = syntax.parse_file(&text, None);
            let rust = syntax.parse_file(&text, Some(&reuse));
            let j = jit.run_with_reuse(&text, Some((&previous.boundaries, end, delta)), 2_000_000);
            for result in [&tree, &rust, &j.tree] {
                assert_eq!(result.live_root.text(|k| syntax.static_token_text(k)), text);
                assert_eq!(result.diagnostics, full.diagnostics);
                assert!(same_identities(result, &full));
                assert_eq!(
                    result.live_root.arena.structural_digest,
                    full.live_root.arena.structural_digest
                );
                assert_eq!(
                    result.erased_skeleton.arena.structural_digest,
                    full.erased_skeleton.arena.structural_digest
                );
                let prev = &previous.boundaries.entries;
                let next = &result.boundaries.entries;
                assert!(!Arc::ptr_eq(&prev[0].subtree.arena, &next[0].subtree.arena));
                assert!(Arc::ptr_eq(&prev[1].subtree.arena, &next[1].subtree.arena));
                assert!(Arc::ptr_eq(&prev[1].ast_ids, &next[1].ast_ids));
            }
            previous = Arc::new(tree);
        }
    }
}

#[test]
fn editing_a_typedef_reclassifies_an_unchanged_function_body() {
    use lignin_base::{TextRange, TextSize};
    use lignin_syntax::BoundaryReuseCtx;
    let grammar = r#"(grammar declarations
        (lexer (mode default (trivia WS #rx" +" :kind space) (token ID #rx"[A-Za-z]+")
            (token LC "{") (token RC "}") (token STAR "*") (token SEMI ";")))
        (predicate Known (:param env symbols) (has env 1))
        (node File (bind ID 1) Function)
        (node Function (@boundary :mode erased :target body :anchor name)
            (field name ID) (field body Body))
        (node Body "{" Statement "}")
        (choice Statement (guard (matches Known (symbols)) Pointer) Product)
        (node Pointer ID "*" ID ";")
        (node Product ID "*" ID ";"))"#;
    let lower = lignin_codegen::lower_source(grammar, None).unwrap();
    let jit = compile_lir_jit(&lower.lir, Some(&lower.compiled)).unwrap();
    let wasm = emit_wasm_module(&lower.lir, Some(&lower.compiled)).unwrap();
    let (_, old) = run_wasm_module(&wasm, "T f { T*x; }", 100_000, None).unwrap();
    assert!(old.diagnostics.is_empty());
    assert!(old.boundaries.entries[0].entry_state.requires_full_parse);
    let source = "U f { T*x; }";
    let reuse = BoundaryReuseCtx::new(&old, TextRange::new(TextSize(0), TextSize(1)), 0).unwrap();
    let (host, tree) = run_wasm_module(&wasm, source, 100_000, Some(&reuse)).unwrap();
    assert!(host.rt.reused_boundaries.is_empty());
    let incremental = jit.run_with_reuse(source, Some((&old.boundaries, 1, 0)), 100_000);
    let fresh = jit.run(source, 100_000);
    assert_ne!(
        old.boundaries.entries[0].subtree.arena.structural_digest,
        fresh.tree.boundaries.entries[0]
            .subtree
            .arena
            .structural_digest
    );
    for parsed in [&tree, &incremental.tree] {
        assert!(parsed.diagnostics.is_empty());
        assert!(same_identities(parsed, &fresh.tree));
        assert_eq!(parsed.live_root.text(|k| jit.static_text(k)), source);
    }
}

pub(super) fn verify_grammar_3targets(
    lang_label: &str,
    grammar_path: &Path,
    aot_parse: fn(&str) -> LigninFileTree,
    aot_events: fn(&str) -> Vec<lignin_syntax::FlatEvent>,
    aot_static_text: fn(u16) -> Option<&'static str>,
    samples: &[(&str, &str)],
) -> bool {
    let mut ok = true;
    let gsrc = crate::read_source(grammar_path);
    let lowered =
        lignin_codegen::lower_source(&gsrc, Some(grammar_path)).expect("link and lower grammar");
    assert_lir_well_formed(&lowered.lir).expect("LIR well-formed");

    let _rust_emitted = emit_parser_lir(&lowered.lir, &lowered.compiled);
    let jit = compile_lir_jit(&lowered.lir, Some(&lowered.compiled)).expect("compile jit");
    let wasm = emit_wasm_module(&lowered.lir, Some(&lowered.compiled)).expect("emit wasm");

    // Verify LGSM v3 semantic table round-trip in emitted .wasm
    {
        let engine = Engine::default();
        let module = Module::new(&engine, &wasm).expect("valid wasm module");
        let mut linker = Linker::new(&engine);
        macro_rules! dummy {
            ($name:expr, $f:expr) => {
                linker.func_wrap("lignin_host", $name, $f).unwrap();
            };
        }
        dummy!("loop_head", |_: i64| -> i64 { -1 });
        dummy!("trap", |_: i32| {});
        dummy!("previous_kind", || -> i32 { 0 });
        dummy!("peek_kind", |_: i32| -> i32 { 0 });
        dummy!("peek_text_eq", |_: i32, _: i32| -> i32 { 0 });
        dummy!("peek_flag", |_: i32, _: i32| -> i32 { 0 });
        dummy!("bump", |_: i32, _: i32| {});
        dummy!("emit_missing", || {});
        dummy!("emit_empty", || {});
        dummy!("ctx_mask_get", || -> i32 { 0 });
        dummy!("ctx_mask_set", |_: i32| {});
        dummy!("event_mark", || -> i32 { 0 });
        dummy!("emit_virtual", |_: i32, _: i32, _: i32| {});
        dummy!("start_node", |_: i32, _: i32, _: i32| -> i32 { 0 });
        dummy!("finish_node", || {});
        dummy!("precede", |_: i32, _: i32| -> i32 { 0 });
        dummy!("peg_matches", |_: i32| -> i32 { 0 });
        dummy!("parse_action", |_: i32, _: i32| {});
        dummy!("checkpoint", || -> i32 { 0 });
        dummy!("try_commit", |_: i32| -> i32 { 0 });
        dummy!("rollback", |_: i32| {});
        dummy!("reshape_events", |_: i32, _: i32| {});
        dummy!("src_byte", |_: i32| -> i32 { 0 });
        dummy!("src_slice_eq", |_: i32, _: i32| -> i32 { 0 });
        dummy!("table_load", |_: i32, _: i32| -> i32 { 0 });
        dummy!("scan_simd", |_: i32,
                             _: i32,
                             _: i32,
                             _: i32,
                             _: i32|
         -> i32 { 0 });
        dummy!("lex_mode_get", || -> i32 { 0 });
        dummy!("lex_mode_set", |_: i32| {});
        dummy!("scan_cache_lookup", || -> i32 { 0 });
        dummy!("layout_enter", |_: i32, _: i32, _: i32| -> i32 { 0 });
        dummy!("layout_check", |_: i32, _: i32| -> i32 { 0 });
        dummy!("layout_exit", |_: i32| {});
        dummy!("recovery_op", |_: i32, _: i32, _: i32| {});
        dummy!("recovery_contains", |_: i32| -> i32 { 0 });
        dummy!("try_reuse_boundary", |_: i32| -> i32 { 0 });
        dummy!("boundary_hook", |_: i32, _: i32| {});
        dummy!("emit_diag", |_: i32, _: i32| {});
        let mut store = Store::new(&engine, ());
        let inst = linker.instantiate(&mut store, &module).unwrap();
        let mem = inst.get_memory(&mut store, "memory").unwrap();
        let ptr = inst
            .get_global(&mut store, "sem_fact_tables_ptr")
            .unwrap()
            .get(&mut store)
            .unwrap_i32() as usize;
        let len = inst
            .get_global(&mut store, "sem_fact_tables_len")
            .unwrap()
            .get(&mut store)
            .unwrap_i32() as usize;
        let data = &mem.data(&store)[ptr..ptr + len];
        let decoded =
            OwnedSemFactTables::decode_lgsm(data).expect("decode LGSM v3 from wasm memory");
        if decoded != lowered.compiled.owned_semantics() {
            eprintln!("verify-lir FAIL LGSM v3 table mismatch on `{lang_label}`");
            ok = false;
        }
        // Also test exported Wasm SIMD128 helpers directly in Wasmtime!
        let test_buf = b"    \t\t  hello_world_1234567890   98765432109876543210!";
        let base = 0usize;
        mem.data_mut(&mut store)[base..base + test_buf.len()].copy_from_slice(test_buf);
        let f_ws = inst
            .get_typed_func::<(i32, i32, i32), i32>(&mut store, "simd_scan_ascii_ws")
            .unwrap();
        let f_id = inst
            .get_typed_func::<(i32, i32, i32), i32>(&mut store, "simd_scan_ascii_ident")
            .unwrap();
        let f_dg = inst
            .get_typed_func::<(i32, i32, i32), i32>(&mut store, "simd_scan_ascii_digits")
            .unwrap();
        let f_ub = inst
            .get_typed_func::<(i32, i32, i32, i32), i32>(&mut store, "simd_scan_until_byte")
            .unwrap();
        let ws_end = f_ws
            .call(&mut store, (0, test_buf.len() as i32, 0))
            .unwrap() as usize;
        let id_end = f_id
            .call(&mut store, (0, test_buf.len() as i32, ws_end as i32))
            .unwrap() as usize;
        let dg_start = f_ws
            .call(&mut store, (0, test_buf.len() as i32, id_end as i32))
            .unwrap() as usize;
        let dg_end = f_dg
            .call(&mut store, (0, test_buf.len() as i32, dg_start as i32))
            .unwrap() as usize;
        let ub_end = f_ub
            .call(&mut store, (0, test_buf.len() as i32, 0, b'!' as i32))
            .unwrap() as usize;
        if ws_end != simd::scan_ascii_ws(test_buf, 0)
            || id_end != simd::scan_ascii_ident(test_buf, ws_end)
            || dg_end != simd::scan_ascii_digits(test_buf, dg_start)
            || ub_end != simd::scan_until_byte(test_buf, 0, b'!')
        {
            eprintln!("verify-lir FAIL Wasm SIMD128 scan helpers mismatch on `{lang_label}`");
            ok = false;
        }
    }

    for &(name, sample) in samples {
        let aot = aot_parse(sample);
        let j = jit.run(sample, 2_000_000);
        let (w_st, w_tree) =
            run_wasm_module(&wasm, sample, 2_000_000, None).expect("execute emitted language pack");

        let aot_txt = aot.live_root.text(aot_static_text);
        let j_txt = j.tree.live_root.text(|k| jit.static_text(k));
        let w_txt = w_tree
            .live_root
            .text(|k| w_st.static_kinds.get(&k).map(String::as_str));
        if !(aot_txt == sample && j_txt == sample && w_txt == sample) {
            eprintln!("verify-lir FAIL lossless round-trip on `{lang_label}/{name}`");
            ok = false;
        }
        let generated = aot_events(sample);
        for (engine, events) in [("JIT", &j.events), ("Wasm", &w_st.rt.events)] {
            if generated != *events {
                let at = generated
                    .iter()
                    .zip(events)
                    .position(|(a, b)| a != b)
                    .unwrap_or(generated.len().min(events.len()));
                eprintln!(
                    "verify-lir FAIL FlatEvent mismatch AOT vs {engine} on `{lang_label}/{name}` at {at}: {:?} vs {:?}",
                    generated.get(at),
                    events.get(at)
                );
                ok = false;
            }
        }
        if aot.live_root.arena.structural_digest != j.tree.live_root.arena.structural_digest
            || aot.live_root.arena.structural_digest != w_tree.live_root.arena.structural_digest
        {
            eprintln!(
                "verify-lir FAIL StructuralDigest128 mismatch on `{lang_label}/{name}`:\n  aot={:?}\n  jit={:?}\n  wasm={:?}",
                aot.live_root.arena.structural_digest,
                j.tree.live_root.arena.structural_digest,
                w_tree.live_root.arena.structural_digest
            );
            ok = false;
        }
        if aot.erased_skeleton.arena.structural_digest
            != j.tree.erased_skeleton.arena.structural_digest
            || aot.erased_skeleton.arena.structural_digest
                != w_tree.erased_skeleton.arena.structural_digest
        {
            eprintln!("verify-lir FAIL erased_skeleton digest mismatch on `{lang_label}/{name}`");
            ok = false;
        }
        if !same_identities(&aot, &j.tree) || !same_identities(&aot, &w_tree) {
            eprintln!(
                "verify-lir FAIL AstId/Boundary mismatch on `{lang_label}/{name}`: ids=({},{},{}), boundaries=({},{},{})",
                aot.skeleton_ast_ids.local_to_node.len(),
                j.tree.skeleton_ast_ids.local_to_node.len(),
                w_tree.skeleton_ast_ids.local_to_node.len(),
                aot.boundaries.entries.len(),
                j.tree.boundaries.entries.len(),
                w_tree.boundaries.entries.len(),
            );
            ok = false;
        }
        if aot.diagnostics.as_ref() != j.diags.as_slice()
            || aot.diagnostics.as_ref() != w_st.diags.as_slice()
        {
            eprintln!(
                "verify-lir FAIL diagnostics on `{lang_label}/{name}`: aot={:?} jit={:?} wasm={:?}",
                aot.diagnostics, j.diags, w_st.diags
            );
            ok = false;
        }
        println!(
            "  [{lang_label}] {name}: nodes={}, boundaries={}, diagnostics={}",
            aot.live_root.arena.nodes.len(),
            aot.boundaries.entries.len(),
            aot.diagnostics.len()
        );
    }
    ok
}

fn verify_fragments(cases: &mut crate::aot_cases::Cases) {
    use lignin_base::RuleId;
    use lignin_syntax::HostRuntime;
    let grammar = r#"(grammar custom
        (recovery-delimiters (BEGIN END) (OPEN CLOSE))
        (lexer (mode default (trivia WS #rx" +" :kind space)
            (token BEGIN "begin") (token END "end") (token OPEN "open") (token CLOSE "close")
            (token SEMI ";") (token ID #rx"[a-z_][a-z_0-9]*")))
        (node File Block Tail)
        (node Block (@recover :until (END) :consume true) BEGIN ID END)
        (node Tail ID ";")
        (node Prefix ID (? (guard (peek ";") ";"))))"#;
    let lower = lignin_codegen::lower_source(grammar, None).unwrap();
    let jit = compile_lir_jit(&lower.lir, Some(&lower.compiled)).unwrap();
    let wasm = emit_wasm_module(&lower.lir, Some(&lower.compiled)).unwrap();
    let source = "begin a bad begin open x close end end after;";
    let fuel = HostRuntime::default_fuel(source.len());
    let j = jit.run(source, fuel);
    let (w, _) = run_wasm_module(&wasm, source, fuel, None).unwrap();
    assert_eq!(j.diags.len(), 1, "{:?}", j.diags);
    let label = "keyword_delimiters";
    cases.push(
        label,
        &lower.lir,
        &lower.compiled,
        source,
        fuel,
        &j,
        &w.rt,
        &w.diags,
    );
    let rule = |name: &str| {
        RuleId(
            lower
                .compiled
                .rules
                .iter()
                .find(|r| r.name == name)
                .unwrap()
                .syntax_kind,
        )
    };
    for (name, input, end) in [
        ("Block", source, source.find(" after").unwrap()),
        ("Prefix", "word next untouched", 4),
    ] {
        let entry = Default::default();
        let id = rule(name);
        let b = jit.run_boundary(id, input, &entry, HostRuntime::default_fuel(input.len()));
        let wb = lignin_wasm::parser::run_boundary(&wasm, id, input, &entry).unwrap();
        assert_eq!(b.new_end.0 as usize, end);
        assert!(b.read_through.0 as usize >= end && (b.read_through.0 as usize) < input.len());
        if name == "Prefix" {
            assert_eq!(b.read_through.0, 9);
        }
        cases.boundary(label, id.0, input, &b, &wb);
    }
    let id = rule("Tail");
    for (src, valid) in [
        ("name;", true),
        ("$?item;", true),
        ("name", false),
        ("name; extra", false),
    ] {
        let sigil = Default::default();
        let j = jit.run_template_fragment(id, src, Some(&sigil));
        let w = lignin_wasm::parser::run_template_fragment(&wasm, id, src, Some(&sigil));
        assert_eq!(j.is_ok(), valid, "{src} {j:?}");
        cases.template(label, id.0, src, format!("{j:?}"), format!("{w:?}"));
    }
}

fn verify_predicates(cases: &mut crate::aot_cases::Cases) {
    // Check the selected kinds as well as equality of all three event streams.
    // The failed candidate must undo its binding before the next guard. The
    // consumed '=' commits the second candidate even though its RHS is missing.
    let transaction = r#"(grammar transaction
        (lexer (mode default (trivia WS #rx" +" :kind space) (token ID #rx"[a-z]+")
            (token ASSIGN "=") (token SEMI ";")))
        (predicate Known (:param env symbols) (has env 1))
        (predicate PlainHead (alt (seq (bind ID 1) "=" (cut) ID)
                                  (seq (not (Known (symbols))) ID ";")))
        (node File (* Entry))
        (choice Entry (try Candidate) (guard (matches PlainHead) Plain) Leaked)
        (node Candidate (bind ID 1) "=" (cut) ID ";")
        (node Plain ID ";")
        (node Leaked ID ";"))"#;
    let mut check = |label: &str,
                     grammar: &str,
                     input: &str,
                     expected: &[(&str, usize)],
                     diagnostics: usize| {
        let lower = lignin_codegen::lower_source(grammar, None).expect("lower PEG case");
        let jit = compile_lir_jit(&lower.lir, Some(&lower.compiled)).expect("compile PEG JIT");
        let wasm = emit_wasm_module(&lower.lir, Some(&lower.compiled)).expect("emit PEG Wasm");
        let fuel = 100_000;
        let j = jit.run(input, fuel);
        let (w, _) = run_wasm_module(&wasm, input, fuel, None).expect("run PEG Wasm");
        assert_eq!(
            j.tree.live_root.text(|k| jit.static_text(k)),
            input,
            "{label}"
        );
        assert_eq!(
            j.tree.diagnostics.len(),
            diagnostics,
            "{label}: {:?}",
            j.tree.diagnostics
        );
        for &(name, count) in expected {
            let kind = lower
                .compiled
                .node_schemas
                .iter()
                .find(|r| r.name == name)
                .unwrap()
                .syntax_kind;
            let found = j
                .tree
                .live_root
                .arena
                .nodes
                .iter()
                .filter(|n| n.kind == kind)
                .count();
            assert_eq!(found, count, "{label}: {name}");
        }
        cases.push(
            label,
            &lower.lir,
            &lower.compiled,
            input,
            fuel,
            &j,
            &w.rt,
            &w.diags,
        );
    };
    check(
        "layout_metrics",
        r#"(grammar test
        (lexer (virtual-token OPEN CLOSE END)
           (mode default (trivia WS #rx"[ \t]+" :kind space) (trivia NL #rx"\n" :kind newline)
            (token A "a") (token B "b") (token C "c")))
        (node File A First B Second C)
        (node First (@layout-block :metric dual-tab8 :open OPEN :close CLOSE) Line)
        (node Second (@layout-block :metric col-1 :open OPEN :close CLOSE) Line)
        (node Line A (virtual END :anchor before-trivia :when (at-layout-close))))"#,
        "a\n\ta\nb\n\ta\nc",
        &[("Line", 2)],
        0,
    );
    check(
        "mode_counted",
        r##"(grammar test
        (lexer (mode default (token R "r") (token HASH "#") (token QUOTE "'") (token X "x"))
           (mode raw (token RAW (delimited :open #rx"r(#*)'" :close #rx"'$1"))))
        (node File R HASH QUOTE X QUOTE HASH (with-lex-mode raw RAW)))"##,
        "r#'x'#r#'x'#",
        &[("File", 1)],
        0,
    );
    check(
        "unicode_categories",
        r#"(grammar test (lexer (mode default
        (token U #rx"\p{Lu}+") (token L #rx"\p{Ll}+") (token D #rx"\p{Nd}+") (token A #rx"\p{L}+")))
        (node File U D L D A))"#,
        "ΑΒ٣λ١中",
        &[("File", 1)],
        0,
    );
    check(
        "peg_transaction",
        transaction,
        "a; b=; c;",
        &[("Candidate", 1), ("Plain", 2), ("Leaked", 0)],
        1,
    );
    check(
        "peg_typedef",
        include_str!("../../examples/peg/typedef.lig"),
        "typedef int T; T *p; { int T; T *x; } T *y; t *z;",
        &[("Pointer", 2), ("Product", 2)],
        0,
    );
    check(
        "peg_generics",
        include_str!("../../examples/peg/generic-call.lig"),
        "f<A.B<C.D<E>,F>>(x); a < b > c;",
        &[("GenericCall", 1), ("Comparison", 1)],
        0,
    );
    // The failed B arm and the C arm visit the same recursive suffix.
    // Recomputing it at every level would exhaust this case's fuel. The
    // input is deep enough to wrap the memo ring more than once.
    let shared = r#"(grammar shared
        (lexer (mode default (token A "a") (token B "b") (token C "c") (token D "d")))
        (predicate Nested (alt D (seq A Nested B) (seq A Nested C)))
        (node File Value)
        (choice Value (guard (matches Nested) Balanced) Other)
        (node Balanced (+ A) D (+ C))
        (node Other (+ A) D (+ C)))"#;
    check(
        "peg_shared_recursion",
        shared,
        &format!("{}d{}", "a".repeat(600), "c".repeat(600)),
        &[("Balanced", 1), ("Other", 0)],
        0,
    );
    let params = r#"(grammar params
        (lexer (mode default (token ID #rx"[A-Za-z]+") (token EQ "=")
           (token OPEN "(") (token CLOSE ")") (token SEMI ";")))
        (predicate Same (:param original text) (same original))
        (predicate Enabled (:param mode scalar) (eq mode 1))
        (node File (+ (Group (text))))
        (node Group (:param outer text) ID "(" (? (Group (text))) ")" (Result outer) ";")
        (choice Result (:param expected text)
            (guard (matches Same expected) (Equal 1)) (Different 0))
        (node Equal (:param mode scalar) (E mode))
        (node Different (:param mode scalar) (E mode))
        (pratt E (:param mode scalar)
            (atom ID) (prec (infix 10 :when (matches Enabled mode) Join "="))))"#;
    check(
        "peg_rule_params",
        params,
        "A(B()b;)A=x;",
        &[("Equal", 1), ("Different", 1), ("Join", 1)],
        0,
    );
    let prefix = r#"(grammar prefix
        (lexer (mode default (token IDENT #rx"[a-z]+") (token LT "<") (token GT ">")))
        (predicate Tag "<" IDENT ">")
        (node File E)
        (node TagExpr "<" IDENT ">")
        (pratt E (atom (guard (matches Tag) TagExpr) IDENT)
            (prec (prefix 20 PrefixExpr "<"))))"#;
    check(
        "peg_guard_before_prefix",
        prefix,
        "<t>",
        &[("TagExpr", 1), ("PrefixExpr", 0)],
        0,
    );
    check(
        "peg_prefix_fallback",
        prefix,
        "<t",
        &[("TagExpr", 0), ("PrefixExpr", 1)],
        0,
    );
    let mandatory = r#"(grammar required
        (lexer (mode default (token A "a") (token B "b")))
        (predicate Head A B)
        (node File (+ (guard (matches Head) Pair)) A)
        (node Pair A B))"#;
    check("peg_required_guard", mandatory, "a", &[("Pair", 0)], 1);
    let tsx = include_str!("../../examples/peg/tsx.lig");
    check(
        "peg_jsx",
        tsx,
        "<Box><Row>value</Row></Box>",
        &[("Element", 2)],
        0,
    );
    check(
        "peg_tsx_arrow",
        tsx,
        "<T,>(arg: T) => arg",
        &[("GenericArrow", 1)],
        0,
    );
    check(
        "peg_jsx_mismatch",
        tsx,
        "<Box></box>",
        &[("Element", 1), ("GenericArrow", 0)],
        1,
    );
}

pub fn run_verify_lir(grammar_path: &Path) -> bool {
    let mut ok = true;
    let root = grammar_path
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .expect("workspace root");

    // 1. Compare each bundled grammar across all three backends.
    let lig_src = crate::read_source(grammar_path);
    ok &= verify_grammar_3targets(
        "lig",
        grammar_path,
        lignin_lang_lig::parse_lig,
        lignin_lang_lig::generated::parser_lir::parse_events,
        lignin_lang_lig::ast::static_token_text,
        &[
            ("lig.lig", lig_src.as_str()),
            (
                "comments+raw_regex",
                "; head\n(node A #rx#\"a\"b\"# \"str\")\n",
            ),
            ("unicode_lex_error", "(example α 123)\n"),
            ("trailing_bogus", "(node A) ) )"),
            ("missing_rparen", "(node A (field x INT)"),
        ],
    );

    ok &= verify_grammar_3targets(
        "python",
        &root.join("grammars/python/python.lig"),
        lignin_lang_python::parse_python,
        lignin_lang_python::generated::parser_lir::parse_events,
        lignin_lang_python::ast::static_token_text,
        &[
            (
                "cover_match",
                "match (x):\n    case _:\n        pass\nmatch(x)\n",
            ),
            ("cover_lhs", "def f(): ...\n\ntype Alias = int\n1 + 2 = 3\n"),
            ("leading_paren", "def f(x):\n    (x)\n    return x\n"),
            (
                "multilevel_dedent_comments",
                "def f():\n    if True:\n        x = 1\n        # inner comment\n    # outer comment\n    y = 2\n",
            ),
            (
                "unclosed_paren_recovery",
                "def f():\n    x = (\n        1 + 2\ndef g():\n    return 3\n",
            ),
            (
                "local_imports",
                "def f(self):\n    import os, sys as runtime\n    from ..pkg.sub import x\n    self.attr = x\n",
            ),
            (
                "soft_keyword_boundaries",
                "match\nvalue = 1\ntype Name = str\nmatch not in xs\nmatch not flag:\n    case _:\n        pass\n",
            ),
            (
                "class_and_soft_kw",
                "class User:\n    def __init__(self, name):\n        self.name = name\nmatch = 1\ncase = 2\n",
            ),
        ],
    );

    ok &= verify_grammar_3targets(
        "go",
        &root.join("grammars/go/go.lig"),
        lignin_lang_go::parse_go,
        lignin_lang_go::generated::parser_lir::parse_events,
        lignin_lang_go::ast::static_token_text,
        &[
            (
                "array_bounds_and_generics",
                "package p\nfunc f(x [sizes[indices[i]]]T) {}\nfunc g(Map[K, Box[T]]) {}\n",
            ),
            (
                "go_cover",
                "package p\nfunc f(a, b int, c [N]byte) { g[A, B](); a[b] = b; 1 + 2 = 3 }\n",
            ),
            (
                "lexical_asi_block_comment_eof",
                "package p\nfunc f() int {\n\tx := 1 /* multi\nline */\n\treturn x\n}",
            ),
            (
                "generics_composite",
                "package p\nfunc f[T any](x T) []T {\n\treturn []T{x}\n}\n",
            ),
            (
                "ordinary_self",
                "package p\ntype T struct { x int }\nfunc f(self *T) {\n    self.x = 1\n}\n",
            ),
            (
                "switch_defer",
                "package p\nfunc g(x int) int {\n\tdefer close()\n\tswitch x {\n\tcase 1:\n\t\tfallthrough\n\tcase 2:\n\t\treturn 20\n\tdefault:\n\t\treturn 0\n\t}\n}\n",
            ),
        ],
    );

    ok &= verify_grammar_3targets(
        "json",
        &root.join("grammars/json/json.lig"),
        lignin_lang_json::parse_json,
        lignin_lang_json::generated::parser_lir::parse_events,
        lignin_lang_json::ast::static_token_text,
        &[
            (
                "documents",
                "// config\n\n{\"x\": [true, null, -0.75e+2]}\n\"\\u0030\"\n",
            ),
            ("malformed", "{\"broken\": [1, 2,]}"),
        ],
    );

    ok &= verify_grammar_3targets(
        "javascript",
        &root.join("grammars/javascript/javascript.lig"),
        lignin_lang_javascript::parse_javascript,
        lignin_lang_javascript::generated::parser_lir::parse_events,
        lignin_lang_javascript::ast::static_token_text,
        &[
            (
                "module",
                "export function f(x) { return x?.child ?? `id-${x}`; }",
            ),
            (
                "line_breaks",
                "\u{feff}let x = 1\n++x\nx\n+ 2 // stop\u{2028}x--",
            ),
            (
                "jsx_and_regexp",
                "const f = s => <p>{/ab+/.test(s) ? s : s / 2}</p>;",
            ),
            ("object_head", "{ [key(a,b)](x,y,z) { return x; } };"),
            ("arrow_cover", "const fn = (x, y,) => (x + y);"),
            (
                "async_arrow",
                "const fn = async (path) => path; async(path); async (re = /[)]/) => re;",
            ),
            ("missing_body", "function broken( { }; function after(){}"),
            ("bad_arrow_binding", "let f = (a, f()) => b;"),
            ("truncated", "const bad = {a: [1, 2"),
        ],
    );

    ok &= verify_grammar_3targets(
        "typescript",
        &root.join("grammars/typescript/typescript.lig"),
        lignin_lang_typescript::parse_typescript,
        lignin_lang_typescript::generated::parser_lir::parse_events,
        lignin_lang_typescript::ast::static_token_text,
        &[
            (
                "generic",
                "export function id<T extends { value: number }>(x: T): T { return x; }",
            ),
            (
                "conditional",
                "type Result<T> = T extends Promise<infer U> ? U : T;",
            ),
            (
                "comparison",
                "const n = f<Map<string, Array<number>>>(a); const ok = a < b && b > c;",
            ),
            ("truncated", "interface T { value: Array<; }"),
        ],
    );

    ok &= verify_grammar_3targets(
        "tsx",
        &root.join("grammars/tsx/tsx.lig"),
        lignin_lang_tsx::parse_tsx,
        lignin_lang_tsx::generated::parser_lir::parse_events,
        lignin_lang_tsx::ast::static_token_text,
        &[
            (
                "element",
                "const View = <T,>(x: T) => <UI.Card><Row data={x}/></UI.Card>;",
            ),
            (
                "fragment",
                "const page = <><Card<number> id={1}/>{user?.name}</>;",
            ),
            ("attribute", "const node = <UI.Row item={<UI.Cell/>} />;"),
            ("mismatch", "const node = <UI.Row></UI.Cell>;"),
            ("missing_close", "const node = <List><Entry/>;"),
        ],
    );

    ok &= verify_grammar_3targets(
        "c",
        &root.join("grammars/c/c.lig"),
        lignin_lang_c::parse_c,
        lignin_lang_c::generated::parser_lir::parse_events,
        lignin_lang_c::ast::static_token_text,
        &[
            ("function", "int sum(int a, int b) { return a + b; }"),
            (
                "annotated_parameters",
                "#define OUT\ntypedef int D; typedef void (*fn_t)(OUT D *result); int next(void) { return 1; }",
            ),
            (
                "recover_items",
                "int broken = ?; int next(void) { return 1; }",
            ),
            (
                "missing_closer",
                "void broken(int x\nint next(void) { return 1; }",
            ),
            (
                "pointer_result",
                "int (*select_op(int op))(int, int) { return op ? add : sub; }",
            ),
            (
                "typedef",
                "typedef int T; void f(void) { T *p; { int T; T *x; } T *y; }",
            ),
            (
                "designators",
                "#include <stdio.h>\ntypedef struct { int a; } S; S items[] = {{.a=1}, {.a=2}};",
            ),
            ("truncated", "int f(void) { return (int) ;"),
        ],
    );

    ok &= verify_grammar_3targets(
        "cpp",
        &root.join("grammars/cpp/cpp.lig"),
        lignin_lang_cpp::parse_cpp,
        lignin_lang_cpp::generated::parser_lir::parse_events,
        lignin_lang_cpp::ast::static_token_text,
        &[
            ("template", "template<typename T> T id(T x) { return x; }"),
            (
                "conditional_default",
                "EXPORT BOOL Recv(__in UINT64 flags\n#ifdef __cplusplus\n= 0\n#endif\n);",
            ),
            (
                "recover_items",
                "namespace N { int bad = ?; int next() {} }",
            ),
            ("missing_closer", "void broken(\nint next() { return 1; }"),
            (
                "angles",
                "void f(int a, int b, int c) { auto n = f<A<B>>(a); bool x = a < b > c; a >>= 1; }",
            ),
            ("raw", "auto f = [] { return R\"tag(x)\"y)tag\"; };"),
            ("truncated", "template<class T> struct S { T value;"),
        ],
    );

    ok &= verify_grammar_3targets(
        "csharp",
        &root.join("grammars/csharp/csharp.lig"),
        lignin_lang_csharp::parse_csharp,
        lignin_lang_csharp::generated::parser_lir::parse_events,
        lignin_lang_csharp::ast::static_token_text,
        &[
            ("record", "public record Box<T>(T Value) where T : class;"),
            (
                "member initializers and products",
                "class C { int x = (v.A * i), y = F(v.B * j); int P { get; set; } = 1; }",
            ),
            (
                "depth recovery before another member",
                &format!(
                    "class C {{ bool M(bool x) => {}x{}; int Other(string s) => s.Length; }}",
                    "!(/*note*/".repeat(700),
                    ")".repeat(700)
                ),
            ),
            (
                "type_queries",
                "class C { T F() => (T)typeof(C); U G() => (U)sizeof(int); }",
            ),
            (
                "clause directives",
                "class C { void M() {\n#region A\nif (a) A();\n#endregion\nelse B();\n#region B\ntry { Cc(); }\n#endregion\ncatch (E e) { D(e); } } }",
            ),
            (
                "accessor directives",
                "class C {\n#region Property\nint Value { get { return x; } set { x = value; }\n#endregion\n} }",
            ),
            (
                "constant and collection initializer",
                r#"switch (k) { case (Access.Read | Access.Write): return new Options { Palette = { { "sea", 8 } } }; }"#,
            ),
            (
                "nested executable bodies",
                "class C { C(): base(0) {} int P { get => Read(); } void M() { using var d = Open(); Action a = () => Use(d); void L() => a(); } }",
            ),
            (
                "recover call in protected block",
                "class C { void M() { try { F(,); } finally { Done(); } } int N() => 3; }",
            ),
            ("raw", r####"var json = $$"""{"id": {{user.Id}}}""";"####),
            (
                "nested raw",
                r####"var s = $"""a { $$$""""b """ {{{user.Id}}} """" } c""";"####,
            ),
            ("short delimiter", r####"var s = $$$"""{{{x}}""";"####),
            (
                "pattern",
                "class C { string Get(object x) => x switch { int i => $\"n={i}\", _ => \"\" }; }",
            ),
            (
                "linq",
                "var q = from p in people where p.Id > 0 select p.Name;",
            ),
            ("truncated", "class C { void M(int n) { return n + ; }"),
        ],
    );

    ok &= verify_grammar_3targets(
        "bash",
        &root.join("grammars/bash/bash.lig"),
        lignin_lang_bash::parse_bash,
        lignin_lang_bash::generated::parser_lir::parse_events,
        lignin_lang_bash::ast::static_token_text,
        &[
            (
                "pipeline",
                "#!/usr/bin/env bash\ngreet() {\n  local name=${1:-guest}\n  printf '%s\\n' \"$name\" | tr a-z A-Z\n}\ngreet \"$USER\"\n",
            ),
            ("heredoc", "cat <<-'END'\n\thello $USER\n\tEND\n"),
            (
                "paired heredocs",
                "cat <<A 3<<'B' # inputs\none\nA\ntwo\nB\n",
            ),
            ("truncated", "if [[ -f $1 ]]; then echo \"$(cat \"$1\")\";"),
        ],
    );

    ok &= verify_grammar_3targets(
        "ruby",
        &root.join("grammars/ruby/ruby.lig"),
        lignin_lang_ruby::parse_ruby,
        lignin_lang_ruby::generated::parser_lir::parse_events,
        lignin_lang_ruby::ast::static_token_text,
        &[
            (
                "class",
                "module Store\n  class Cart\n    def total(items)\n      items.map { |item| item.price }.sum\n    end\n  end\nend",
            ),
            (
                "heredoc",
                "puts <<-ONE.size, <<-TWO.size\nhello\nONE\nworld\nTWO",
            ),
            ("truncated", "def greet(x)\n  \"Hi #{x}\"\n"),
        ],
    );

    ok &= verify_grammar_3targets(
        "php",
        &root.join("grammars/php/php.lig"),
        lignin_lang_php::parse_php,
        lignin_lang_php::generated::parser_lir::parse_events,
        lignin_lang_php::ast::static_token_text,
        &[
            (
                "template",
                "<p><?= $user?->name ?? \"guest\" ?></p>\n<?php function greet(string $name): string { return \"Hello {$name}\"; }",
            ),
            ("nowdoc", "<?php echo <<<'DOC'\nhello\nDOC;"),
            ("truncated", "<?php function f(int $x) { return $x + ;"),
        ],
    );

    ok &= verify_grammar_3targets(
        "julia",
        &root.join("grammars/julia/julia.lig"),
        lignin_lang_julia::parse_julia,
        lignin_lang_julia::generated::parser_lir::parse_events,
        lignin_lang_julia::ast::static_token_text,
        &[
            (
                "dispatch",
                "function twice(x::T) where {T <: Number}\n    return 2x\nend\nvalues = [twice(x) for x in 1:4]",
            ),
            ("interpolation", "s = \"answer: $(f(\"value = $x\"))\""),
            ("string macro", r#"s = r"^\d+$"im"#),
            ("truncated", "struct Point{T}\n    x::T\n"),
        ],
    );

    ok &= verify_grammar_3targets(
        "regex",
        &root.join("grammars/regex/regex.lig"),
        lignin_lang_regex::parse_regex,
        lignin_lang_regex::generated::parser_lir::parse_events,
        lignin_lang_regex::ast::static_token_text,
        &[
            ("groups", "^(?<id>[a-zA-Z_]\\w*)\\s+\\k<id>(?!\\w)$"),
            ("unicode", "(?:\\p{Letter}|[[:digit:]]){1,4}?"),
            ("truncated", "(?<word>[a-z]+"),
        ],
    );

    ok &= verify_grammar_3targets(
        "jsdoc",
        &root.join("grammars/jsdoc/jsdoc.lig"),
        lignin_lang_jsdoc::parse_jsdoc,
        lignin_lang_jsdoc::generated::parser_lir::parse_events,
        lignin_lang_jsdoc::ast::static_token_text,
        &[
            (
                "tag",
                "/** Example {@link User}.\n * @param {{x: number}} [point] - Origin\n * @returns {number}\n */",
            ),
            (
                "example",
                "/** @example\n * ```js\n * greet('世界')\n * ```\n */",
            ),
            ("truncated", "/** @type {{x: number} */"),
        ],
    );

    ok &= verify_grammar_3targets(
        "embedded_template",
        &root.join("grammars/embedded_template/embedded_template.lig"),
        lignin_lang_embedded_template::parse_embedded_template,
        lignin_lang_embedded_template::generated::parser_lir::parse_events,
        lignin_lang_embedded_template::ast::static_token_text,
        &[
            (
                "directives",
                "<div><% if user %><%= user.name -%><% end %></div>",
            ),
            (
                "escaped",
                "<%% literal <%# note %> <%graphql query { id } %>",
            ),
            ("truncated", "<b><%= name"),
        ],
    );

    ok &= verify_grammar_3targets(
        "ql",
        &root.join("grammars/ql/ql.lig"),
        lignin_lang_ql::parse_ql,
        lignin_lang_ql::generated::parser_lir::parse_events,
        lignin_lang_ql::ast::static_token_text,
        &[
            (
                "query",
                "import javascript\nfrom File f where f.getName() = \"app.js\" select f",
            ),
            (
                "predicate",
                "predicate positive(int x) { x > 0 }\nselect count(int x | positive(x) | x)",
            ),
            ("truncated", "from int i where i = select i"),
        ],
    );

    ok &= verify_grammar_3targets(
        "ql_dbscheme",
        &root.join("grammars/ql_dbscheme/ql_dbscheme.lig"),
        lignin_lang_ql_dbscheme::parse_ql_dbscheme,
        lignin_lang_ql_dbscheme::generated::parser_lir::parse_events,
        lignin_lang_ql_dbscheme::ast::static_token_text,
        &[
            (
                "table",
                "items(unique int id: @item, varchar(20) label: string ref);",
            ),
            (
                "types",
                "@file = @source | @header;\ncase @item.kind of 0 = @file | 1 = @folder;",
            ),
            ("truncated", "items(int id: );"),
        ],
    );

    ok &= verify_grammar_3targets(
        "ocaml",
        &root.join("grammars/ocaml/ocaml.lig"),
        lignin_lang_ocaml::parse_ocaml,
        lignin_lang_ocaml::generated::parser_lir::parse_events,
        lignin_lang_ocaml::ast::static_token_text,
        &[
            (
                "patterns",
                "let rec length = function [] -> 0 | _ :: xs -> 1 + length xs",
            ),
            (
                "interface",
                "(* outer (* inner *) *)\ntype 'a t\nval add : 'a -> 'a t -> 'a t\n",
            ),
            (
                "bindings",
                "type a = int and b = string\nlet rec even n = n = 0 || odd (n - 1) and odd n = n <> 0 && even (n - 1)",
            ),
            ("truncated", "let f = function | Some x ->"),
        ],
    );

    ok &= verify_grammar_3targets(
        "scala",
        &root.join("grammars/scala/scala.lig"),
        lignin_lang_scala::parse_scala,
        lignin_lang_scala::generated::parser_lir::parse_events,
        lignin_lang_scala::ast::static_token_text,
        &[
            (
                "enum",
                "enum Color:\n  case Red, Green, Blue\n  def isRed = this == Red\nend Color\nval color = Color.Red\n",
            ),
            (
                "interpolation",
                "object Greeting { def greet(name: String) = s\"Hello, ${name.trim}!\" }",
            ),
            ("truncated", "object A { def f(x: Int) = "),
        ],
    );

    ok &= verify_grammar_3targets(
        "haskell",
        &root.join("grammars/haskell/haskell.lig"),
        lignin_lang_haskell::parse_haskell,
        lignin_lang_haskell::generated::parser_lir::parse_events,
        lignin_lang_haskell::ast::static_token_text,
        &[
            (
                "layout",
                "main = do\n  x <- getLine\n  case x of\n    \"\" -> pure ()\n    s -> putStrLn s\nanswer = 42\n",
            ),
            (
                "module",
                "module Demo (twice) where\ntwice :: Num a => a -> a\ntwice x = x + x\n",
            ),
            ("truncated", "f x = case x of\n  Just a ->"),
        ],
    );

    ok &= verify_grammar_3targets(
        "verilog",
        &root.join("grammars/verilog/verilog.lig"),
        lignin_lang_verilog::parse_verilog,
        lignin_lang_verilog::generated::parser_lir::parse_events,
        lignin_lang_verilog::ast::static_token_text,
        &[
            (
                "clocked",
                "module counter(input logic clk, output logic [7:0] count);\n  always_ff @(posedge clk) count <= count + 1'b1;\nendmodule\n",
            ),
            (
                "ports",
                "module mux(a, b, sel, y); input a, b, sel; output y; assign y = sel ? a : b; endmodule",
            ),
            (
                "primitive",
                "primitive gate2(y, a, b); output y; input a, b; table 0 ? : 0; 1 1 : 1; endtable endprimitive",
            ),
            (
                "truncated",
                "module missing; always_ff @(posedge clk) begin if (en) q <=",
            ),
        ],
    );

    ok &= verify_grammar_3targets(
        "agda",
        &root.join("grammars/agda/agda.lig"),
        lignin_lang_agda::parse_agda,
        lignin_lang_agda::generated::parser_lir::parse_events,
        lignin_lang_agda::ast::static_token_text,
        &[
            (
                "data",
                "data ℕ : Set where\n  zero : ℕ\n  suc : ℕ → ℕ\none = suc zero\n",
            ),
            (
                "implicit",
                "module Demo where\nid : ∀ {A : Set} → A → A\nid x = x\n",
            ),
            ("names", "infixr 5 _∷_\npostulate\n  A B : Set\n"),
            ("truncated", "id : ∀ {A : Set} →"),
        ],
    );

    ok &= verify_grammar_3targets(
        "fluent",
        &root.join("grammars/fluent/fluent.lig"),
        lignin_lang_fluent::parse_fluent,
        lignin_lang_fluent::generated::parser_lir::parse_events,
        lignin_lang_fluent::ast::static_token_text,
        &[
            (
                "select",
                "items = { $n ->\n    [one] One item\n   *[other] { NUMBER($n) } items\n}\n",
            ),
            (
                "attribute",
                "-brand = Lignin\nwelcome = Hello, { $name }!\n    .title = Welcome to { -brand }\n",
            ),
            ("truncated", "items = { $n ->\n   *[other] { $n }"),
        ],
    );

    ok &= verify_grammar_3targets(
        "java",
        &root.join("grammars/java/java.lig"),
        lignin_lang_java::parse_java,
        lignin_lang_java::generated::parser_lir::parse_events,
        lignin_lang_java::ast::static_token_text,
        &[
            (
                "qualified_case",
                "switch (x) { case pkg.Pair<A, B> p -> f(p); default -> g(); }",
            ),
            (
                "yield_operand",
                "yield(x.y(z, 1), value); yield(new Pair<A, B>(a, b));",
            ),
            (
                "class",
                "package org.demo; class C<T> { int f(int a) { return a >>> 2; } }",
            ),
            (
                "generic",
                "record Pair<A, B>(A a, B b) {} List<List<String>> xs = new ArrayList<>();",
            ),
            (
                "switch",
                "int f(int x) { return switch(x) { case 0 -> 1; default -> x >> 2; }; }",
            ),
            (
                "qualified_cast",
                "a.b.c.d.e.F<G<H<I>>>[] x = (a.b.c.d.e.F<G<H<I>>>[]) y;",
            ),
            ("relational", "for (x < y; a.b < c; x++) f(x);"),
            ("truncated", "class C { String f(int x) { return "),
        ],
    );

    ok &= verify_grammar_3targets(
        "html",
        &root.join("grammars/html/html.lig"),
        lignin_lang_html::parse_html,
        lignin_lang_html::generated::parser_lir::parse_events,
        lignin_lang_html::ast::static_token_text,
        &[
            (
                "syntax",
                "<!doctype html><main><p id=\"a\">Hi &amp; welcome<br></p></main>",
            ),
            ("implicit", "<ul><li>one<li><b>two</b></ul>"),
            ("raw", "<script>if (a < 6) x = \"</u>\";</SCRIPT>"),
            ("mismatch", "<div>x</aside>"),
            ("truncated", "<a href=\"x"),
        ],
    );
    ok &= verify_grammar_3targets(
        "css",
        &root.join("grammars/css/css.lig"),
        lignin_lang_css::parse_css,
        lignin_lang_css::generated::parser_lir::parse_events,
        lignin_lang_css::ast::static_token_text,
        &[
            (
                "syntax",
                "a:hover { color: var(--color, #123); margin: 0 1em }",
            ),
            (
                "nesting",
                "@media (width > 30em) { .a { & > b { margin: 1.5rem } } }",
            ),
            (
                "selector",
                "a:nth-child(2n + 1):hover { background: url(/bg.svg); }",
            ),
            ("truncated", "a { width: calc(3px + "),
        ],
    );
    ok &= verify_grammar_3targets(
        "rust",
        &root.join("grammars/rust/rust.lig"),
        lignin_lang_rust::parse_rust,
        lignin_lang_rust::generated::parser_lir::parse_events,
        lignin_lang_rust::ast::static_token_text,
        &[
            (
                "receiver_or_path",
                "type F = fn(self::T, &self::T, &'a mut self::T); fn f(&'a mut self) {}",
            ),
            (
                "syntax",
                "pub fn add<T: Copy>(a: T) -> T { /* nested /* comment */ */ a }",
            ),
            (
                "generics",
                "impl<T: Copy> Point<T> { fn get(&self) -> T { self.0 } }",
            ),
            ("macro", "fn go() { log!(r##\"x\"#\"##, [1, 2]); }"),
            ("statement", "fn f() { if cond { log!() } (n + 1) as u16 }"),
            ("cut", "fn f((a, b): ) {}"),
            ("truncated", "fn f() { let x = match "),
        ],
    );
    // 2. All 27 instructions + ALL 7 SIMD primitives + br_table + Precede/ReshapeEvents + try rollback
    let mut synthetic = crate::aot_cases::Cases::default();
    verify_fragments(&mut synthetic);
    verify_predicates(&mut synthetic);
    let raw = r#"(grammar raw (lexer (mode default (token BYTE #rx"."))) (node File (* BYTE)))"#;
    let byte_grammar = lower_grammar(
        raw.as_bytes(),
        &lignin_codegen::decode_codegen(raw).unwrap(),
    )
    .unwrap()
    .compiled;
    let m27 = build_all_27_ops_module();
    assert_lir_well_formed(&m27).expect("m27 well-formed");
    let jit27 = compile_lir_jit(&m27, Some(&byte_grammar)).expect("jit m27");
    let wasm27 = emit_wasm_module(&m27, Some(&byte_grammar)).expect("wasm m27");
    let j27 = jit27.run("    ab 123 xyz", 10_000);
    let (w27, _) = run_wasm_module(&wasm27, "    ab 123 xyz", 10_000, None)
        .expect("execute emitted language pack");
    synthetic.push(
        "all_27_ops",
        &m27,
        &byte_grammar,
        "    ab 123 xyz",
        10_000,
        &j27,
        &w27.rt,
        &w27.diags,
    );
    if j27.events != w27.rt.events
        || j27.lex_mode != w27.rt.lex_mode
        || j27.lex_mode != 2
        || j27.layout_stack != w27.rt.layout_stack
        || j27.diags.len() != w27.diags.len()
    {
        eprintln!(
            "verify-lir FAIL 27-op parity: jit_mode={} wasm_mode={} events={} vs {} diagnostics={} vs {}",
            j27.lex_mode,
            w27.rt.lex_mode,
            j27.events.len(),
            w27.rt.events.len(),
            j27.diags.len(),
            w27.diags.len(),
        );
        ok = false;
    } else {
        println!(
            "  [27-ops + 7-SIMD + br_table + try-rollback] Cranelift == Wasmtime: OK (events={}, lex_mode={})",
            j27.events.len(),
            j27.lex_mode
        );
    }

    // 3. Adversarial checks: misaligned dedent rollback, with-lex-mode rescan, unclosed paren outer def
    let py_unclosed = "def f():\n    x = (\n        1 + 2\ndef g():\n    return 3\n";
    let py_unc_tree = lignin_lang_python::parse_python(py_unclosed);
    let func_count = py_unc_tree
        .live_root
        .arena
        .nodes
        .iter()
        .filter(|n| n.kind == lignin_lang_python::ast::SyntaxKind::FuncDef as u16)
        .count();
    if func_count < 2 {
        eprintln!("verify-lir FAIL python unclosed paren recovery: func_count={func_count} < 2");
        ok = false;
    }

    let mr_compiled = build_layout_overflow_compiled();
    let mr_mod = build_misaligned_rollback_module();
    let mr_src = " a\n    b\n  c\n";
    let j_mr = compile_lir_jit(&mr_mod, Some(&mr_compiled))
        .unwrap()
        .run(mr_src, 10_000);
    let w_mr_bytes = emit_wasm_module(&mr_mod, Some(&mr_compiled)).unwrap();
    let (w_mr, _) =
        run_wasm_module(&w_mr_bytes, mr_src, 10_000, None).expect("execute emitted language pack");
    synthetic.push(
        "rollback",
        &mr_mod,
        &mr_compiled,
        mr_src,
        10_000,
        &j_mr,
        &w_mr.rt,
        &w_mr.diags,
    );
    if j_mr.layout_stack != w_mr.rt.layout_stack
        || j_mr.layout_stack.last().map(|f| f.col_primary) != Some(4)
    {
        eprintln!(
            "verify-lir FAIL misaligned dedent rollback: jit={:?} wasm={:?}",
            j_mr.layout_stack, w_mr.rt.layout_stack
        );
        ok = false;
    } else {
        println!("  [adversarial:misaligned-dedent-rollback] Cranelift == Wasmtime: OK (top=4)");
    }

    {
        let mode_g = r#"(grammar lexmode_test
  (lexer
    (mode default
      (trivia WS #rx"[ \t]+" :kind space)
      (token SLASH "/")
      (token IDENT #rx"[a-z]+"))
    (mode regex :extends default
      (token REGEX #rx"/[^/]+/")))
  (node Root
    (field a SLASH)
    (field b (with-lex-mode regex REGEX))))"#;
        let mir = lignin_codegen::decode_codegen(mode_g).expect("decode lexmode_test");
        let mlow = lower_grammar(mode_g.as_bytes(), &mir).expect("lower lexmode_test");
        assert_lir_well_formed(&mlow.lir).expect("lexmode_test LIR well-formed");
        let slash_kind = mlow.compiled.token_kind_by_name["SLASH"];
        let regex_kind = mlow.compiled.token_kind_by_name["REGEX"];
        let regex_mode = mlow.compiled.mode_id_by_name["regex"];
        let rescan_mod = LirModule {
            predicates: Vec::new(),
            language_name: "rescan".into(),
            root_func: "f".into(),
            mode_count: 2,
            recovery_delimiters: vec![],
            has_lexical_asi: false,
            asi_token: 0,
            asi_triggers: vec![],
            tables: vec![],
            strings: vec![],
            functions: vec![LirFunction {
                name: "f".into(),
                rule_kind: 1,
                params: vec![],
                locals: vec![LirType::U32],
                ret: None,
                body: vec![
                    LirStmt::LocalSet(0, LirExpr::Peek(PeekQuery::Kind { lookahead: 0 })),
                    LirStmt::If {
                        cond: LirExpr::Cmp(
                            CmpOp::Ne,
                            Box::new(LirExpr::LocalGet(0)),
                            Box::new(LirExpr::Const32(slash_kind as u32)),
                        ),
                        then_body: vec![LirStmt::Trap(9001)],
                        else_body: vec![],
                    },
                    LirStmt::LexModeSet(regex_mode),
                    LirStmt::LocalSet(0, LirExpr::Peek(PeekQuery::Kind { lookahead: 0 })),
                    LirStmt::If {
                        cond: LirExpr::Cmp(
                            CmpOp::Ne,
                            Box::new(LirExpr::LocalGet(0)),
                            Box::new(LirExpr::Const32(regex_kind as u32)),
                        ),
                        then_body: vec![LirStmt::Trap(9002)],
                        else_body: vec![],
                    },
                    LirStmt::Bump {
                        expected_kind: Some(regex_kind),
                        required: true,
                    },
                    LirStmt::LexModeSet(0),
                ],
            }],
        };
        let j_rs = compile_lir_jit(&rescan_mod, Some(&mlow.compiled))
            .unwrap()
            .run("/ab/", 10_000);
        let w_rs_bytes = emit_wasm_module(&rescan_mod, Some(&mlow.compiled)).unwrap();
        let (w_rs, _) = run_wasm_module(&w_rs_bytes, "/ab/", 10_000, None)
            .expect("execute emitted language pack");
        synthetic.push(
            "rescan",
            &rescan_mod,
            &mlow.compiled,
            "/ab/",
            10_000,
            &j_rs,
            &w_rs.rt,
            &w_rs.diags,
        );
        if j_rs.trap.is_some() || w_rs.rt.trap.is_some() || j_rs.events != w_rs.rt.events {
            eprintln!("verify-lir FAIL with-lex-mode rescan");
            ok = false;
        } else {
            println!("  [adversarial:with-lex-mode-rescan] Cranelift == Wasmtime: OK");
        }
    }

    // 4. Deterministic traps: DepthExceeded (> 512), LayoutOverflow (> 512), FuelExhausted
    let ir = lignin_codegen::decode_codegen(&lig_src).expect("decode lig");
    let lowered = lower_grammar(lig_src.as_bytes(), &ir).expect("lower lig");
    let jit = compile_lir_jit(&lowered.lir, Some(&lowered.compiled)).expect("jit lig");
    let wasm = emit_wasm_module(&lowered.lir, Some(&lowered.compiled)).expect("wasm lig");

    let deep = format!("{}{}", "(".repeat(600), ")".repeat(600));
    let aot_deep = lignin_lang_lig::parse_lig(&deep);
    let j_deep = jit.run(&deep, 1_000_000);
    let (w_deep, _) =
        run_wasm_module(&wasm, &deep, 1_000_000, None).expect("execute emitted language pack");
    let aot_has_trap = aot_deep
        .diagnostics
        .iter()
        .any(|d| d.code == DiagnosticCode::TRAP_DEPTH_EXCEEDED);
    if !(aot_has_trap
        && j_deep.trap == Some(TrapCode::DepthExceeded)
        && w_deep.rt.trap == Some(TrapCode::DepthExceeded))
    {
        eprintln!(
            "verify-lir FAIL depth trap: aot={} jit={:?} wasm={:?}",
            aot_has_trap, j_deep.trap, w_deep.rt.trap
        );
        ok = false;
    } else {
        println!("  [trap:depth>512] AOT == Cranelift == Wasmtime: OK (DepthExceeded)");
    }

    let lo_compiled = build_layout_overflow_compiled();
    let lo_mod = build_layout_overflow_module();
    let lo_src: String = (1..=520)
        .map(|i| format!("{}{}", " ".repeat(i), "a\n"))
        .collect();
    let j_lo = compile_lir_jit(&lo_mod, Some(&lo_compiled))
        .unwrap()
        .run(&lo_src, 1_000_000);
    let w_lo_bytes = emit_wasm_module(&lo_mod, Some(&lo_compiled)).unwrap();
    let (w_lo, _) = run_wasm_module(&w_lo_bytes, &lo_src, 1_000_000, None)
        .expect("execute emitted language pack");
    synthetic.push(
        "layout_overflow",
        &lo_mod,
        &lo_compiled,
        &lo_src,
        1_000_000,
        &j_lo,
        &w_lo.rt,
        &w_lo.diags,
    );
    if j_lo.trap != Some(TrapCode::LayoutOverflow)
        || w_lo.rt.trap != Some(TrapCode::LayoutOverflow)
        || j_lo.layout_stack.len() != 512
        || w_lo.rt.layout_stack.len() != 512
    {
        eprintln!("verify-lir FAIL layout overflow trap");
        ok = false;
    } else {
        println!("  [trap:layout>512] Cranelift == Wasmtime: OK (LayoutOverflow, depth=512)");
    }

    // FuelExhausted deterministic trap across Cranelift == Wasmtime
    let fuel_loop = LirModule {
        predicates: Vec::new(),
        language_name: "fuel_trap".into(),
        root_func: "f".into(),
        mode_count: 1,
        recovery_delimiters: vec![],
        has_lexical_asi: false,
        asi_token: 0,
        asi_triggers: vec![],
        tables: vec![],
        strings: vec![],
        functions: vec![LirFunction {
            name: "f".into(),
            rule_kind: 1,
            params: vec![],
            locals: vec![],
            ret: None,
            body: vec![LirStmt::Loop {
                label: 1,
                body: vec![LirStmt::Bump {
                    expected_kind: None,
                    required: false,
                }],
            }],
        }],
    };
    let fuel_src = "a".repeat(128);
    let jf = compile_lir_jit(&fuel_loop, Some(&byte_grammar))
        .unwrap()
        .run(&fuel_src, 32);
    let wf_bytes = emit_wasm_module(&fuel_loop, Some(&byte_grammar)).unwrap();
    let (wf, _) =
        run_wasm_module(&wf_bytes, &fuel_src, 32, None).expect("execute emitted language pack");
    synthetic.push(
        "fuel_exhausted",
        &fuel_loop,
        &byte_grammar,
        &fuel_src,
        32,
        &jf,
        &wf.rt,
        &wf.diags,
    );
    synthetic
        .verify(root)
        .expect("compile and run synthetic AOT modules");
    if jf.trap != Some(TrapCode::FuelExhausted) || wf.rt.trap != Some(TrapCode::FuelExhausted) {
        eprintln!(
            "verify-lir FAIL fuel trap: jit={:?} wasm={:?}",
            jf.trap, wf.rt.trap
        );
        ok = false;
    } else {
        println!("  [trap:fuel-exhausted] Cranelift == Wasmtime: OK (FuelExhausted)");
    }

    if ok {
        println!(
            "verify-lir PASSED (AOT == Cranelift == Wasmtime on all bundled grammars, PEG + 7 SIMD + SIMD128 + LGSM v3 + traps OK)."
        );
    }
    ok
}
