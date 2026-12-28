//! Gate 8 checks the Tier B sandbox, static fuel instrumentation, WebAssembly language packs and
//! JavaScript hooks. Gate 9 stresses concurrent cycles, recursive polymorphic functors and
//! cancellation on external changes.

use std::sync::Arc;
use std::time::Instant;

use lignin_base::{BoundaryId, DeclId, LanguageId};
use lignin_db::{
    LanguageBundle, RootKind, Workspace, condense_sccs, materialize_green, resolve_scc_interfaces,
};
use lignin_lang_go::GoLanguage;
use lignin_ql::{
    Atom, CoreRule, DatalogEngine, EngineDiagnostic, FactTuple, FactValue, FunctorCall, Term,
};
use lignin_sem::{
    CfgSyntaxKinds, HookResolution, LocalSemanticView, MemberResolutionHook, ScopeGraph,
    ScopeLanguageConfig, StaticSemanticLanguage, TableDrivenSemanticDriver, TypeTerm,
};
use lignin_std::StaticSyntaxAdapter;
use lignin_wasm::{
    BridgedMemberHook, BridgedTypeHook, FuelInstrumentConfig, JsHookBridge, SandboxConfig,
    WasmHostSession, WasmtimeSandbox, compute_tier_b_plugin_digest, inspect_wasm_language_pack,
    instrument_wasm_fuel, run_instrumented_without_engine_fuel, verify_plugin_sha256,
};
use sha2::{Digest, Sha256};
use smallvec::smallvec;
use wasm_encoder::{
    BlockType, CodeSection, ExportKind, ExportSection, Function, FunctionSection, Instruction,
    MemorySection, MemoryType, Module, TypeSection, ValType,
};

fn build_resolve_member_wasm(kind: &str) -> Vec<u8> {
    let mut m = Module::new();
    let mut types = TypeSection::new();
    types
        .ty()
        .function([ValType::I32, ValType::I32], [ValType::I32]);
    m.section(&types);

    let mut funcs = FunctionSection::new();
    funcs.function(0);
    m.section(&funcs);

    if kind == "oob" || kind == "membomb" {
        let mut mems = MemorySection::new();
        mems.memory(MemoryType {
            minimum: 1,
            maximum: if kind == "oob" { Some(1) } else { Some(4096) },
            memory64: false,
            shared: false,
            page_size_log2: None,
        });
        m.section(&mems);
    }

    let mut exports = ExportSection::new();
    exports.export("resolve_member", ExportKind::Func, 0);
    m.section(&exports);

    let mut code = CodeSection::new();
    let mut f = Function::new([]);
    match kind {
        "benign" => {
            f.instruction(&Instruction::I32Const(42));
            f.instruction(&Instruction::End);
        }
        "infinite" => {
            f.instruction(&Instruction::Loop(BlockType::Empty));
            f.instruction(&Instruction::Br(0));
            f.instruction(&Instruction::End);
            f.instruction(&Instruction::I32Const(0));
            f.instruction(&Instruction::End);
        }
        "oob" => {
            f.instruction(&Instruction::I32Const(0x100000));
            f.instruction(&Instruction::I32Load(wasm_encoder::MemArg {
                offset: 0,
                align: 2,
                target: wasm_encoder::MemArgTarget::Memory(0),
                ordering: None,
            }));
            f.instruction(&Instruction::End);
        }
        "membomb" => {
            // Request 1,024 pages (64 MiB). Trap if the limiter makes `memory.grow` return -1.
            f.instruction(&Instruction::I32Const(1024));
            f.instruction(&Instruction::MemoryGrow(0));
            f.instruction(&Instruction::I32Const(-1));
            f.instruction(&Instruction::I32Eq);
            f.instruction(&Instruction::If(BlockType::Empty));
            f.instruction(&Instruction::Unreachable);
            f.instruction(&Instruction::End);
            f.instruction(&Instruction::I32Const(1));
            f.instruction(&Instruction::End);
        }
        _ => unreachable!(),
    }
    code.function(&f);
    m.section(&code);
    m.finish()
}

fn member_component(kind: &str) -> Vec<u8> {
    let source = include_str!("../../lignin-wasm/tests/fixtures/member-loop.wat");
    let body = match kind {
        "infinite" => return source.as_bytes().to_vec(),
        "benign" => {
            r#"
          (i32.store (i32.const 0) (i32.eq (i32.load8_u (local.get 6)) (i32.const 70)))
          (i32.store (i32.const 4) (i32.const 32))
          (i32.store (i32.const 8) (i32.const 1))
          (i32.store (i32.const 32) (i32.const 42))"#
        }
        "oob" => "(drop (i32.load (i32.const 100000)))",
        "membomb" => {
            "(if (i32.eq (memory.grow (i32.const 1024)) (i32.const -1)) (then unreachable))"
        }
        _ => unreachable!(),
    };
    source
        .replace("(loop $forever (br $forever))", body)
        .into_bytes()
}

#[test]
fn gate8_native_wasmtime_sandbox_fuel_oob_and_sha256_pin() {
    let benign = member_component("benign");
    let infinite = member_component("infinite");
    let oob = member_component("oob");

    // SHA-256 pinning & cache key digest penetration
    let mut h = Sha256::new();
    h.update(&benign);
    let expected_hex = format!("{:x}", h.finalize());
    assert!(verify_plugin_sha256(&benign, &expected_hex).is_ok());
    assert!(verify_plugin_sha256(&infinite, &expected_hex).is_err());
    assert_ne!(
        compute_tier_b_plugin_digest(&[&benign]),
        compute_tier_b_plugin_digest(&[&infinite])
    );

    let sandbox = WasmtimeSandbox::new(SandboxConfig {
        fuel_budget: 20_000,
        max_memory_bytes: 1024 * 1024,
    })
    .unwrap();
    let sg = ScopeGraph::new();
    let cfg = ScopeLanguageConfig::go();
    let view = LocalSemanticView {
        control: &lignin_sem::HookControl::default(),
        graph: &sg,
        cfg: &cfg,
    };

    // Benign plugin succeeds
    let h_ok = sandbox.load_member_hook("ok", &benign).unwrap();
    assert_eq!(
        h_ok.resolve_member(&view, &TypeTerm::Dynamic, &[], "Foo"),
        HookResolution::Resolved(vec![DeclId(42)])
    );

    assert_eq!(
        h_ok.resolve_member(&view, &TypeTerm::Dynamic, &[], "Bar"),
        HookResolution::Fallback
    );

    // Infinite loop traps via engine Fuel cleanly and rapidly
    let h_inf = sandbox.load_member_hook("inf", &infinite).unwrap();
    let t0 = Instant::now();
    let res_inf = h_inf.resolve_member(&view, &TypeTerm::Dynamic, &[], "Foo");
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert!(
        matches!(res_inf, HookResolution::PluginFault(_)),
        "expected PluginFault for infinite loop, got {res_inf:?}"
    );
    assert!(
        elapsed_ms < 50.0,
        "fuel fuse took too long: {elapsed_ms:.2} ms"
    );

    // OOB memory access traps cleanly without crashing host
    let h_oob = sandbox.load_member_hook("oob", &oob).unwrap();
    let res_oob = h_oob.resolve_member(&view, &TypeTerm::Dynamic, &[], "Foo");
    assert!(matches!(res_oob, HookResolution::PluginFault(_)));

    // Memory bomb denied by Store::limiter (max_memory_bytes = 1 MiB) -> PluginFault
    let membomb = member_component("membomb");
    let h_bomb = sandbox.load_member_hook("membomb", &membomb).unwrap();
    let res_bomb = h_bomb.resolve_member(&view, &TypeTerm::Dynamic, &[], "Foo");
    assert!(
        matches!(res_bomb, HookResolution::PluginFault(_)),
        "expected ResourceLimiter to deny 64 MiB memory.grow, got {res_bomb:?}"
    );

    // Epoch cancellation should stop a running infinite loop within 2 ms.
    let cancel_sandbox = WasmtimeSandbox::new(SandboxConfig {
        fuel_budget: 1_000_000_000,
        max_memory_bytes: 1024 * 1024,
    })
    .unwrap();
    let cancel_handle = view.control.clone();
    let h_live = Arc::new(
        cancel_sandbox
            .load_member_hook("live_cancel", &infinite)
            .unwrap(),
    );
    let cancel_clone = cancel_handle.clone();
    let cancel_start = Arc::new(std::sync::Mutex::new(None::<Instant>));
    let cancel_start_w = Arc::clone(&cancel_start);
    let killer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(5));
        *cancel_start_w.lock().unwrap() = Some(Instant::now());
        cancel_clone.cancel();
    });
    let res_cancel = h_live.resolve_member(&view, &TypeTerm::Dynamic, &[], "Foo");
    let abort_ms = cancel_start
        .lock()
        .unwrap()
        .map(|t| t.elapsed().as_secs_f64() * 1000.0)
        .unwrap_or(0.0);
    killer.join().unwrap();
    assert!(matches!(res_cancel, HookResolution::PluginFault(_)));
    assert!(abort_ms <= 10.0, "epoch cancel took {abort_ms:.3} ms");
}

#[test]
fn gate8_static_fuel_instrumentation_traps_without_engine_fuel() {
    let benign = build_resolve_member_wasm("benign");
    let infinite = build_resolve_member_wasm("infinite");

    // trusted_uninstrumented skips instrumentation verbatim
    let raw = instrument_wasm_fuel(
        &benign,
        FuelInstrumentConfig {
            fuel_budget: 10,
            trusted_uninstrumented: true,
        },
    )
    .unwrap();
    assert_eq!(raw, benign);

    // Instrumented benign still returns 42
    let inst_ok = instrument_wasm_fuel(
        &benign,
        FuelInstrumentConfig {
            fuel_budget: 100,
            trusted_uninstrumented: false,
        },
    )
    .unwrap();
    assert_eq!(
        run_instrumented_without_engine_fuel(&inst_ok, "resolve_member"),
        Ok(42)
    );

    // Instrumented infinite loop traps with engine Fuel DISABLED!
    let inst_inf = instrument_wasm_fuel(
        &infinite,
        FuelInstrumentConfig {
            fuel_budget: 2_000,
            trusted_uninstrumented: false,
        },
    )
    .unwrap();
    let t0 = Instant::now();
    let res = run_instrumented_without_engine_fuel(&inst_inf, "resolve_member");
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert!(
        res.is_err(),
        "statically instrumented infinite loop must trap without engine fuel"
    );
    assert!(
        elapsed_ms < 50.0,
        "static fuel trap took too long: {elapsed_ms:.2} ms"
    );
}

struct MockJsBridge {
    should_trap: bool,
}

impl JsHookBridge for MockJsBridge {
    fn invoke_member_hook(
        &self,
        _plugin_name: &str,
        request: &[u8],
    ) -> Result<Option<Vec<u32>>, String> {
        if self.should_trap {
            Err("unreachable (static fuel exhausted)".into())
        } else if request[..16] == TypeTerm::Dynamic.digest128().0
            && request[16..20] == 4u32.to_le_bytes()
            && &request[20..24] == b"Open"
        {
            Ok(Some(vec![77, 88]))
        } else {
            Ok(None)
        }
    }

    fn invoke_type_hook(
        &self,
        _plugin_name: &str,
        term_bytes: &[u8],
    ) -> Result<Option<Vec<u8>>, String> {
        let count = u32::from_le_bytes(term_bytes[..4].try_into().unwrap()) as usize;
        Ok(Some(term_bytes[..4 + count * 12].to_vec()))
    }
}

#[test]
fn gate8_wasm32_language_pack_typeshed_and_sync_js_hook_bridge() {
    let lig_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("grammars/lig/lig.lig");
    let tmp_wasm = std::env::temp_dir().join("lignin_gate8_lig.wasm");
    lignin_codegen::compile_codegen_wasm_to_file(&lig_path, &tmp_wasm).unwrap();
    let wasm_bytes = std::fs::read(&tmp_wasm).unwrap();
    let _ = std::fs::remove_file(&tmp_wasm);

    let info = inspect_wasm_language_pack(&wasm_bytes).unwrap();
    assert!(info.has_lgsm_sem_tables);
    assert!(!info.exported_functions.is_empty());
    let sem = info
        .sem_tables
        .as_ref()
        .expect("LGSM v2 OwnedSemFactTables must decode from compiled .wasm pack");
    assert_eq!(sem.language_name, "lig");
    assert!(!sem.trait_impls.is_empty());

    let mut host = WasmHostSession::new();
    assert!(host.typeshed_stubs.len() >= 16);
    assert!(host.typeshed_stubs.contains_key("builtins.pyi"));
    assert!(host.typeshed_stubs.contains_key("os.pyi"));
    assert!(host.typeshed_stubs.contains_key("io.pyi"));
    assert!(host.typeshed_stubs.contains_key("asyncio.pyi"));
    host.register_language_pack("lig", &wasm_bytes).unwrap();

    let sg = ScopeGraph::new();
    let cfg = ScopeLanguageConfig::python();
    let view = LocalSemanticView {
        control: &lignin_sem::HookControl::default(),
        graph: &sg,
        cfg: &cfg,
    };

    let ok_hook = BridgedMemberHook {
        plugin_name: "js_ok".into(),
        bridge: MockJsBridge { should_trap: false },
    };
    assert_eq!(
        ok_hook.resolve_member(&view, &TypeTerm::Dynamic, &[], "Open"),
        HookResolution::Resolved(vec![DeclId(77), DeclId(88)])
    );
    assert_eq!(
        ok_hook.resolve_member(&view, &TypeTerm::Dynamic, &[], "Other"),
        HookResolution::Fallback
    );
    use lignin_sem::{TypeReductionHook, WrapperKind};
    let nested = TypeTerm::Callable {
        params: vec![TypeTerm::Nominal {
            type_decl: DeclId(7),
            args: vec![TypeTerm::TypeParam(DeclId(42))].into(),
        }]
        .into(),
        ret: Box::new(TypeTerm::Wrapper {
            kind: WrapperKind::Optional,
            inner: Box::new(TypeTerm::Dynamic),
        }),
    };
    let context = lignin_sem::TypeReductionContext {
        control: &Default::default(),
        interfaces: &[],
    };
    let echo = BridgedTypeHook {
        plugin_name: "echo".into(),
        bridge: MockJsBridge { should_trap: false },
    };
    assert_eq!(echo.reduce_type(&nested, &context).unwrap(), nested);

    let trap_hook = BridgedMemberHook {
        plugin_name: "js_trap".into(),
        bridge: MockJsBridge { should_trap: true },
    };
    assert!(matches!(
        trap_hook.resolve_member(&view, &TypeTerm::Dynamic, &[], "Open"),
        HookResolution::PluginFault(_)
    ));
}

#[test]
fn gate9_multithreaded_15_node_cycle_scc_determinism() {
    use lignin_base::{Digest32, UnitId};
    use std::collections::{BTreeMap, BTreeSet};

    let mut edges: BTreeMap<UnitId, BTreeSet<UnitId>> = BTreeMap::new();
    for i in 0..15u32 {
        let mut s = BTreeSet::new();
        s.insert(UnitId((i + 1) % 15));
        edges.insert(UnitId(i), s);
    }

    let results: Vec<_> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..8u32)
            .map(|shift| {
                let edges_ref = &edges;
                scope.spawn(move || {
                    let units: Vec<UnitId> = (0..15u32).map(|i| UnitId((i + shift) % 15)).collect();
                    let sccs = condense_sccs(&units, edges_ref);
                    assert_eq!(sccs.len(), 1);
                    let res = resolve_scc_interfaces(&sccs[0], |u, prev| {
                        let mut h = Sha256::new();
                        h.update(u.0.to_le_bytes());
                        let next_u = UnitId((u.0 + 1) % 15);
                        h.update(prev[&next_u].0);
                        let out = h.finalize();
                        let mut d = [0u8; 32];
                        d.copy_from_slice(&out);
                        Digest32(d)
                    });
                    (sccs[0].clone(), res.interface_digest)
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });

    for pair in results.windows(2) {
        assert_eq!(pair[0], pair[1]);
    }
}

#[test]
fn gate9_polymorphic_recursive_functor_canonical_order_and_recovery() {
    let make_eng = || {
        let mut eng = DatalogEngine::new();
        eng.max_functor_new_terms_per_scc_eval = 5;
        eng.register_functor(
            "wrap",
            Arc::new(|args| match args.first() {
                Some(FactValue::Int(n)) if *n < 100 => Some(FactValue::Int(n + 1)),
                _ => None,
            }),
        );
        eng.set_canonical_key_fn(Arc::new(|v| match v {
            FactValue::Int(n) => (*n).to_be_bytes().to_vec(),
            _ => vec![],
        }));
        eng.add_rule(CoreRule::new(
            Atom {
                predicate: "flow".into(),
                terms: vec![Term::Var("?t".into())],
            },
            vec![Atom {
                predicate: "seed".into(),
                terms: vec![Term::Var("?t".into())],
            }],
            vec![],
        ));
        let mut rec = CoreRule::new(
            Atom {
                predicate: "flow".into(),
                terms: vec![Term::Var("?next".into())],
            },
            vec![
                Atom {
                    predicate: "flow".into(),
                    terms: vec![Term::Var("?cur".into())],
                },
                Atom {
                    predicate: "active_cycle".into(),
                    terms: vec![Term::Const(FactValue::Int(1))],
                },
            ],
            vec![],
        );
        rec.functors.push(FunctorCall {
            name: "wrap".into(),
            args: vec![Term::Var("?cur".into())],
            out_var: "?next".into(),
        });
        eng.add_rule(rec);
        eng
    };

    let mut e1 = make_eng();
    let mut e2 = make_eng();
    for x in [1i64, 2, 3] {
        e1.insert_edb("seed", FactTuple(smallvec![FactValue::Int(x)]));
    }
    for x in [3i64, 1, 2] {
        e2.insert_edb("seed", FactTuple(smallvec![FactValue::Int(x)]));
    }
    e1.insert_edb("active_cycle", FactTuple(smallvec![FactValue::Int(1)]));
    e2.insert_edb("active_cycle", FactTuple(smallvec![FactValue::Int(1)]));
    e1.evaluate_all().unwrap();
    e2.evaluate_all().unwrap();

    assert_eq!(e1.relation("flow"), e2.relation("flow"));
    assert!(e1.scc_state("flow").unwrap().was_budget_exceeded);
    assert!(matches!(
        e1.diagnostics.first(),
        Some(EngineDiagnostic::TypeFlowBudgetExceeded { limit: 5, .. })
    ));

    // Removing the bad cycle edge triggers clean recompute because was_budget_exceeded == true
    e1.apply_delta(
        &[],
        &[(
            "active_cycle".into(),
            FactTuple(smallvec![FactValue::Int(1)]),
        )],
    )
    .unwrap();
    assert!(e1.scc_state("flow").unwrap().last_fallback_used);
    assert!(!e1.scc_state("flow").unwrap().was_budget_exceeded);
    assert_eq!(e1.relation("flow").len(), 3);
}

#[test]
fn gate9_multithreaded_external_drift_cancel_retry() {
    let tmp = std::env::temp_dir().join("lignin_gate9_drift_stress.go");
    for round in 0..10u32 {
        let initial = format!("package p\nfunc r{round}() {{\n\ta := {round}\n}}\n");
        let mutated = format!(
            "package p\nfunc r{round}() {{\n\ta := {}\n}}\n",
            round + 1000
        );
        std::fs::write(&tmp, &initial).unwrap();

        let mut ws = Workspace::new();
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
        let fid = ws
            .add_disk_file(&tmp, RootKind::Workspace, LanguageId(2))
            .unwrap();
        let snap0 = ws.snapshot();
        let bid = *snap0
            .boundary_ids_for_file(fid)
            .first()
            .unwrap_or(&BoundaryId::ROOT);
        let handle = snap0
            .boundary_block_input(fid, bid)
            .unwrap()
            .subtree(&snap0.db)
            .clone();
        drop(snap0);
        ws.evict_file_to_warm(fid, true);
        std::fs::write(&tmp, &mutated).unwrap();

        let snap_old = ws.snapshot();
        let res = lignin_db::Cancelled::catch(std::panic::AssertUnwindSafe(|| {
            materialize_green(&snap_old.db, &handle)
        }));
        drop(snap_old);
        assert!(res.is_err(), "round {round} must cancel on ExternalDrift");

        // Retry at new revision succeeds with exact mutated source
        let fid2 = ws
            .add_disk_file(&tmp, RootKind::Workspace, LanguageId(2))
            .unwrap();
        assert_eq!(
            ws.snapshot().vfs.text(fid2).as_deref(),
            Some(mutated.as_str())
        );
    }
    let _ = std::fs::remove_file(&tmp);
}

#[test]
fn cli_member_hook_fault_is_local_to_the_access() {
    let dir = std::env::temp_dir().join(format!("lignin-plugin-cli-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("hook.wasm"), member_component("infinite")).unwrap();
    std::fs::write(
        dir.join("lignin.toml"),
        "[[plugins]]\nname='member'\nkind='tier_b'\npath='hook.wasm'\nhook='member'\n",
    )
    .unwrap();
    std::fs::write(dir.join("x.py"), "def use(x):\n    return x.foo()\n").unwrap();
    std::fs::write(dir.join("ok.py"), "def healthy():\n    return 1\n").unwrap();
    std::fs::write(
        dir.join("fault.ligq"),
        r#"
(query (plugin_fault ?node ?message) (emit-diagnostic :kind "fault" :node ?node))
(query (match ?f (FunctionDecl name: "healthy")) (emit-diagnostic :kind "healthy" :node ?f))"#,
    )
    .unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_lignin"))
        .current_dir(&dir)
        .args(["query", "fault.ligq", "."])
        .output()
        .unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        stdout.contains("2 hits")
            && stdout.contains("ok.py:1:1: [healthy]")
            && stdout.contains("x.py:2:12: [fault]"),
        "{stdout}"
    );
}

#[test]
fn preprocessor_projects_original_lines_survives_eviction_and_blocks_rewrites() {
    struct StripHeader;
    impl lignin_sem::PreprocessSourceHook for StripHeader {
        fn preprocess(
            &self,
            source: &str,
        ) -> Result<lignin_sem::PreprocessedSource, lignin_base::Diagnostic> {
            Ok(lignin_sem::PreprocessedSource {
                text: Arc::from(source.split_once('\n').unwrap().1),
                line_map: Box::new([(0, 1)]),
                allows_rewrite: false,
            })
        }
    }
    let raw = "!header\n\ndef f(x):\n    return use(x)\n";
    let mut ws = lignin_ffi::builtin_workspace();
    ws.register_preprocess_hook(Arc::new(StripHeader));
    let fid = ws.add_file(
        lignin_db::VfsPath::new("source.py"),
        RootKind::Workspace,
        LanguageId(1),
        raw,
    );
    let snap = ws.snapshot();
    assert_eq!(snap.vfs.text(fid).unwrap().as_ref(), raw);
    assert!(!snap.vfs.allows_rewrite(fid));
    assert!(snap.diagnostics(fid).is_empty());
    let prog = lignin_ql::parse_ligq(
        r#"(query (match ?n (CallExpr)) (emit-diagnostic :kind "hit" :node ?n))"#,
    )
    .unwrap();
    let session = lignin_db::DatalogSession::run_program(&snap, &prog).unwrap();
    let hits = session
        .engine
        .relation(&prog.queries[0].rule.head.predicate);
    let FactValue::Ast(key) = hits.first().unwrap().0[0] else {
        panic!()
    };
    let id = session.bridge.interns.resolve_canonical(key).unwrap();
    assert_eq!(snap.resolve_spans(&[id])[0].line_col.line, 3);
    ws.evict_file_to_warm(fid, false);
    assert_eq!(ws.snapshot().resolve_spans(&[id])[0].line_col.line, 3);
    ws.edit_file(
        fid,
        lignin_base::TextRange::empty(lignin_base::TextSize(0)),
        "oops",
    );
    assert_eq!(ws.snapshot().vfs.text(fid).unwrap().as_ref(), raw);
}

#[test]
fn macro_overlay_has_source_locations_without_mutating_the_raw_cst() {
    use lignin_lang_python::ast as py;
    use lignin_syntax::{GreenSubtree, SyntaxNode};
    struct Expand(GreenSubtree);
    impl lignin_sem::MacroExpansionHook for Expand {
        fn expand_macro(
            &self,
            _call: &GreenSubtree,
            _syntax: &dyn lignin_std::SyntaxDriver,
            _control: &lignin_sem::HookControl,
        ) -> Result<lignin_sem::MacroExpansionOutput, lignin_base::Diagnostic> {
            Ok(lignin_sem::MacroExpansionOutput {
                virtual_arena: self.0.clone(),
                expansion_map: Default::default(),
            })
        }
    }
    let generated = lignin_lang_python::parse_python("generated(10)\n");
    let mut stack = vec![SyntaxNode::new_root(generated.live_root)];
    let replacement = loop {
        let node = stack.pop().unwrap();
        if node.kind() == py::SyntaxKind::CallExpr as u16 {
            break node.green().clone();
        }
        stack.extend(node.children(py::static_token_text));
    };
    let mut ws = lignin_ffi::builtin_workspace();
    ws.register_macro_hook(Arc::new(Expand(replacement)));
    let raw = "def f():\n    return macro()\n";
    let file = ws.add_file(
        lignin_db::VfsPath::new("macro.py"),
        RootKind::Workspace,
        LanguageId(1),
        raw,
    );
    let snap = ws.snapshot();
    let program=lignin_ql::parse_ligq(r#"(query (match ?n (CallExpr callee: "generated")) (emit-diagnostic :kind "macro" :node ?n))"#).unwrap();
    let session = lignin_db::DatalogSession::run_program(&snap, &program).unwrap();
    let hits = session
        .engine
        .relation(&program.queries[0].rule.head.predicate);
    assert_eq!(hits.len(), 1);
    let FactValue::Ast(key) = hits.first().unwrap().0[0] else {
        panic!()
    };
    let id = session.bridge.interns.resolve_canonical(key).unwrap();
    let position = snap.resolve_spans(&[id])[0].line_col;
    assert_eq!((position.line, position.col), (1, 11));
    let expansion = snap.expansion(file, id.boundary).unwrap();
    assert!(expansion.map.is_macro_synthesized(id));
    let entry = expansion.map.lookup(id).unwrap();
    assert!(
        expansion
            .map
            .expanded_at(entry.call_site)
            .any(|expanded| expanded == id)
    );
    let rewrite = lignin_ql::parse_ligq(
        r#"(rewrite edit (when (match ?n (CallExpr))) (replace ?n "changed()"))"#,
    )
    .unwrap();
    let result = lignin_ffi::rewrite::plan(
        &mut ws,
        &[(file, "macro.py".into(), LanguageId(1))],
        &rewrite,
    );
    assert!(result.err().unwrap().contains("macro"));
    assert_eq!(
        snap.tree(file)
            .unwrap()
            .live_root
            .text(py::static_token_text),
        raw
    );
}

#[test]
fn wit_source_and_macro_components_return_real_fragments() {
    use lignin_sem::PreprocessSourceHook;
    let sandbox = WasmtimeSandbox::new(Default::default()).unwrap();
    let preprocessor=br#"(component
      (core module $m
        (memory (export "memory") 1 1)
        (func (export "alloc") (param i32 i32 i32 i32) (result i32) i32.const 128)
        (func (export "strip") (param $ptr i32) (param $len i32) (result i32)
          (i32.store (i32.const 0) (i32.add (local.get $ptr) (i32.const 2)))
          (i32.store (i32.const 4) (i32.sub (local.get $len) (i32.const 2)))
          (i32.store (i32.const 8) (i32.const 32))
          (i32.store (i32.const 12) (i32.const 1))
          (i32.store (i32.const 36) (i32.const 1))
          i32.const 0))
      (core instance $i (instantiate $m))
      (func (export "preprocess") (param "source" string) (result (tuple string (list (tuple u32 u32))))
        (canon lift (core func $i "strip") (memory (core memory $i "memory")) (realloc (core func $i "alloc")))))"#;
    let pre = sandbox.load_preprocess_hook("strip", preprocessor).unwrap();
    let source = pre.preprocess("!\nmacro()\n").unwrap();
    assert_eq!(&*source.text, "macro()\n");
    assert_eq!(&*source.line_map, &[(0, 1)]);
    assert!(!source.allows_rewrite);
    let expander = format!(
        r#"(component
      (core module $m
        (memory (export "memory") 1 1)
        (data (i32.const 64) "generated(10)")
        (func (export "alloc") (param i32 i32 i32 i32) (result i32) i32.const 128)
        (func (export "expand") (param $ptr i32) (param i32) (result i32)
          (i32.store (i32.const 0) (i32.eq (i32.load8_u (local.get $ptr)) (i32.const 109)))
          (i32.store (i32.const 4) (i32.const {}))
          (i32.store (i32.const 8) (i32.const 64))
          (i32.store (i32.const 12) (i32.const 13))
          i32.const 0))
      (core instance $i (instantiate $m))
      (func (export "expand-macro") (param "call" string) (result (option (tuple u16 string)))
        (canon lift (core func $i "expand") (memory (core memory $i "memory")) (realloc (core func $i "alloc")))))"#,
        lignin_lang_python::ast::SyntaxKind::Expr as u16
    );
    let hook = sandbox
        .load_macro_hook("expand", expander.as_bytes())
        .unwrap();
    let mut ws = lignin_ffi::builtin_workspace();
    ws.register_preprocess_hook(Arc::new(pre));
    ws.register_macro_hook(Arc::new(hook));
    let file = ws.add_file(
        lignin_db::VfsPath::new("program.py"),
        RootKind::Workspace,
        LanguageId(1),
        "!\nmacro()\nother()\n",
    );
    let snap = ws.snapshot();
    let query=lignin_ql::parse_ligq(r#"(query (match ?site (CallExpr callee: "generated")) (emit-diagnostic :kind "expansion" :node ?site))"#).unwrap();
    let session = lignin_db::DatalogSession::run_program(&snap, &query).unwrap();
    let rows = session
        .engine
        .relation(&query.queries[0].rule.head.predicate);
    assert_eq!(
        rows.len(),
        1,
        "{:?}",
        snap.expansion(file, BoundaryId::ROOT)
    );
    let FactValue::Ast(key) = rows.iter().next().unwrap().0[0] else {
        panic!()
    };
    let id = session.bridge.interns.resolve_canonical(key).unwrap();
    assert_eq!(snap.resolve_spans(&[id])[0].line_col.line, 1);
    assert_eq!(&*snap.vfs.text(file).unwrap(), "!\nmacro()\nother()\n");
}

#[test]
fn wit_type_reduction_checks_the_complete_nested_term() {
    use lignin_sem::{TypeReductionHook, WrapperKind};
    let sandbox = WasmtimeSandbox::new(Default::default()).unwrap();
    let component = r#"(component
      (core module $m
        (memory (export "memory") 1 1)
        (func (export "alloc") (param i32 i32 i32 i32) (result i32) i32.const 128)
        (func (export "reduce") (param i32 i32 i32 i32) (result i32)
          (i32.store (i32.const 0) (i32.const 1))
          (i32.store (i32.const 4) (local.get 0))
          (i32.store (i32.const 8) (local.get 1))
          (i32.store offset=4 (local.get 0) (i32.const 42))
          i32.const 0))
      (core instance $i (instantiate $m))
      (func (export "reduce-type") (param "term" (list (tuple u8 u32 u32))) (param "interfaces" (list (list (tuple u32 u32 u32))))
        (result (option (list (tuple u8 u32 u32))))
        (canon lift (core func $i "reduce") (memory (core memory $i "memory")) (realloc (core func $i "alloc")))))"#;
    let hook = sandbox
        .load_type_hook("type", component.as_bytes())
        .unwrap();
    let make = |id| TypeTerm::Callable {
        params: vec![TypeTerm::Nominal {
            type_decl: DeclId(3),
            args: vec![TypeTerm::TypeParam(DeclId(id))].into(),
        }]
        .into(),
        ret: Box::new(TypeTerm::Wrapper {
            kind: WrapperKind::Optional,
            inner: Box::new(TypeTerm::Dynamic),
        }),
    };
    let context = lignin_sem::TypeReductionContext {
        control: &Default::default(),
        interfaces: &[],
    };
    assert_eq!(hook.reduce_type(&make(4), &context).unwrap(), make(42));
    assert!(hook.reduce_type(&TypeTerm::Dynamic, &context).is_err());
}

#[test]
fn gate8_workspace_hooks_receive_receiver_arguments_and_module_interfaces() {
    use lignin_ql::{CanonicalPredicateSet, IncrementalFactSource, RevisionToken, pred_key};
    #[derive(Default)]
    struct Capture(std::sync::Mutex<Vec<(String, TypeTerm, Vec<TypeTerm>)>>);
    impl MemberResolutionHook for Capture {
        fn resolve_member(
            &self,
            _: &LocalSemanticView<'_>,
            recv: &TypeTerm,
            args: &[TypeTerm],
            name: &str,
        ) -> HookResolution {
            self.0
                .lock()
                .unwrap()
                .push((name.to_owned(), recv.clone(), args.to_vec()));
            HookResolution::Fallback
        }
    }
    impl lignin_sem::TypeReductionHook for Capture {
        fn reduce_type(
            &self,
            ty: &TypeTerm,
            ctx: &lignin_sem::TypeReductionContext<'_>,
        ) -> Result<TypeTerm, lignin_base::Diagnostic> {
            assert!(!ctx.interfaces.is_empty());
            assert!(!ctx.control.is_cancelled());
            Ok(ty.clone())
        }
    }
    let mut ws = lignin_ffi::builtin_workspace();
    let capture = Arc::new(Capture::default());
    ws.register_member_hook(capture.clone());
    ws.register_type_hook(capture.clone());
    ws.add_file(lignin_db::VfsPath::new("types.py"),RootKind::Workspace,LanguageId(1),
        "class User:\n    pass\nclass Other:\n    pass\ndef f(x: User, y: Other):\n    x.foo(y, x)\n    x.bar(x, y)\n");
    ws.discover_virtual_project();
    let active = CanonicalPredicateSet(
        [
            pred_key("plugin_fault", 2),
            pred_key("resolves_to", 2),
            pred_key("local_type_of", 2),
        ]
        .into(),
    );
    let _ = ws.snapshot().pull_dirty_slices(RevisionToken(0), &active);
    let mut seen = capture.0.lock().unwrap();
    seen.sort_by_key(|r| r.0.clone());
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert_eq!(seen[0].0, "bar");
    assert_eq!(seen[1].0, "foo");
    assert!(matches!(seen[0].1, TypeTerm::Nominal { .. }), "{seen:?}");
    assert_eq!(seen[0].2.len(), 2, "{seen:?}");
    assert_eq!(seen[0].1, seen[0].2[0]);
    assert!(matches!(seen[0].2[1], TypeTerm::Nominal { .. }), "{seen:?}");
    assert_ne!(seen[0].1, seen[0].2[1]);
    assert_eq!(seen[1].2, vec![seen[0].2[1].clone(), seen[0].1.clone()]);
}

#[test]
fn gate8_cancel_running_workspace_plugin_and_retry_without_fault_rows() {
    use lignin_ql::{CanonicalPredicateSet, IncrementalFactSource, RevisionToken, pred_key};
    struct Started(std::sync::mpsc::Sender<()>);
    impl MemberResolutionHook for Started {
        fn resolve_member(
            &self,
            _: &LocalSemanticView<'_>,
            _: &TypeTerm,
            _: &[TypeTerm],
            _: &str,
        ) -> HookResolution {
            self.0.send(()).unwrap();
            HookResolution::Fallback
        }
    }
    let sandbox = WasmtimeSandbox::new(SandboxConfig {
        fuel_budget: 5_000_000_000,
        max_memory_bytes: 1024 * 1024,
    })
    .unwrap();
    let mut ws = lignin_ffi::builtin_workspace();
    let (tx, rx) = std::sync::mpsc::channel();
    ws.register_member_hook(Arc::new(Started(tx)));
    ws.register_member_hook(Arc::new(
        sandbox
            .load_member_hook("loop", &member_component("infinite"))
            .unwrap(),
    ));
    let path = lignin_db::VfsPath::new("loop.py");
    ws.add_file(
        path.clone(),
        RootKind::Workspace,
        LanguageId(1),
        "def f(x):\n    x.spin()\n",
    );
    ws.add_file(
        lignin_db::VfsPath::new("other.py"),
        RootKind::Workspace,
        LanguageId(1),
        "ok = 1\n",
    );
    let active = CanonicalPredicateSet([pred_key("plugin_fault", 2)].into());
    let snap = ws.snapshot();
    let signal = snap.cancel_handle();
    let independent = snap.clone();
    let killer = std::thread::spawn(move || {
        rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        signal.cancel();
    });
    let result = lignin_db::Cancelled::catch(std::panic::AssertUnwindSafe(|| {
        snap.pull_dirty_slices(RevisionToken(0), &active)
    }));
    killer.join().unwrap();
    assert!(
        result.is_err(),
        "a cancelled query must not persist a plugin fault"
    );
    assert!(!independent.cancel_handle().is_cancelled());
    ws.add_file(
        path,
        RootKind::Workspace,
        LanguageId(1),
        "def f(x):\n    pass\n",
    );
    let retry = ws.snapshot().pull_dirty_slices(RevisionToken(0), &active);
    assert!(retry.slices.iter().all(|(_, _, s)| s.rows.is_empty()));
}

#[test]
fn gate9_concurrent_module_queries_share_a_bounded_workspace_cycle() {
    use lignin_ql::{
        CanonicalPredicateSet, IncrementalFactSource, RevisionToken, SessionAgnosticValue as V,
        pred_key,
    };
    let mut ws = lignin_ffi::builtin_workspace();
    let files = (0..15)
        .map(|i| {
            let next = (i + 1) % 15;
            ws.add_file(
                lignin_db::VfsPath::new(format!("part{i}.py")),
                RootKind::Workspace,
                LanguageId(1),
                &format!(
                    "from part{next} import func{next}\ndef func{i}():\n    return func{next}()\n"
                ),
            )
        })
        .collect::<Vec<_>>();
    ws.discover_virtual_project();
    let snap = ws.snapshot();
    let ready = Arc::new(std::sync::Barrier::new(8));
    let runs = std::thread::scope(|scope| {
        let workers = (0..8)
            .map(|start| {
                let snap = snap.clone();
                let files = &files;
                let ready = ready.clone();
                scope.spawn(move || {
                    ready.wait();
                    let mut modules = std::collections::BTreeMap::new();
                    for i in 0..15 {
                        let file = files[(i * 7 + start * 11) % 15];
                        let interface = snap.module_interface(file).unwrap();
                        assert!(!interface.graph.decls.is_empty());
                        assert!(
                            snap.diagnostics(file)
                                .iter()
                                .any(|d| d.code == lignin_base::DiagnosticCode::INTERFACE_CYCLE)
                        );
                        modules.insert(file, interface.interface_digest);
                    }
                    let scc = snap
                        .scc_interfaces()
                        .into_iter()
                        .find(|r| r.key.0.len() == 15)
                        .unwrap();
                    assert!(!scc.converged);
                    assert_eq!(scc.iterations, lignin_db::MAX_CYCLE_ITERS);
                    let active = CanonicalPredicateSet([pred_key("call_target", 2)].into());
                    let batch = snap.pull_dirty_slices(RevisionToken(0), &active);
                    let mut calls = std::collections::BTreeSet::new();
                    for (_, _, slice) in batch.slices {
                        for row in slice.rows.iter() {
                            if let [V::CanonicalAst(call), V::CanonicalAst(target)] = row {
                                calls.insert((call.file, target.file));
                            }
                        }
                    }
                    for (i, &file) in files.iter().enumerate() {
                        assert!(
                            calls.contains(&(file, files[(i + 1) % files.len()])),
                            "{calls:?}"
                        );
                    }
                    (modules, scc.interface_digest, calls)
                })
            })
            .collect::<Vec<_>>();
        workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect::<Vec<_>>()
    });
    for pair in runs.windows(2) {
        assert_eq!(pair[0], pair[1]);
    }
}

#[test]
fn gate9_real_type_terms_have_canonical_order_and_recover_on_both_deltas() {
    use lignin_base::{CanonicalUnitKey, LocalNodeIndex, SessionAstId};
    use lignin_sem::TypeInterner;
    fn evaluate(order: usize) -> Vec<[u8; 16]> {
        let types = Arc::new(TypeInterner::new());
        let decl = |i| {
            types.declaration((
                CanonicalUnitKey::new("pkg.Box"),
                BoundaryId::ROOT,
                LocalNodeIndex(i),
            ))
        };
        let leaf = |i| TypeTerm::Nominal {
            type_decl: decl(i),
            args: Box::new([]),
        };
        for i in 0..6 {
            let _ = leaf(((i + order) % 6) as u32);
        }
        let wrap = |inner| TypeTerm::Nominal {
            type_decl: decl(0),
            args: vec![inner].into(),
        };
        let seed = |i| FactTuple(smallvec![FactValue::Type(types.intern(wrap(leaf(i))))]);
        let mut engine = DatalogEngine::new();
        let member = SessionAstId(7);
        let mut inputs = lignin_ql::SemanticTypeInputs::default();
        inputs.member_types.insert(
            member,
            (
                wrap(TypeTerm::Wrapper {
                    kind: lignin_sem::WrapperKind::Optional,
                    inner: Box::new(TypeTerm::TypeParam(decl(1))),
                }),
                vec![decl(1)],
            ),
        );
        engine.register_sem_type_functors(types.clone(), inputs);
        engine.max_functor_new_terms_per_scc_eval = 5;
        let atom = |name: &str, var: &str| Atom {
            predicate: name.into(),
            terms: vec![Term::Var(var.into())],
        };
        engine.add_rule(CoreRule::new(
            atom("flow", "?t"),
            vec![atom("seed", "?t")],
            vec![],
        ));
        let mut recursive = CoreRule::new(
            atom("flow", "?new"),
            vec![
                atom("flow", "?old"),
                Atom {
                    predicate: "enabled".into(),
                    terms: vec![Term::Const(FactValue::Int(1))],
                },
            ],
            vec![],
        );
        recursive.functors.push(FunctorCall {
            name: "subst_member_type".into(),
            args: vec![
                Term::Const(FactValue::Ast(member)),
                Term::Var("?old".into()),
            ],
            out_var: "?new".into(),
        });
        engine.add_rule(recursive);
        for i in 0..3 {
            engine.insert_edb("seed", seed(2 + ((i + order) % 3) as u32));
        }
        let enabled = FactTuple(smallvec![FactValue::Int(1)]);
        engine.insert_edb("enabled", enabled.clone());
        engine.evaluate_all().unwrap();
        let canonical = |engine: &DatalogEngine| {
            let mut rows = engine
                .relation("flow")
                .into_iter()
                .map(|row| {
                    let FactValue::Type(t) = row.0[0] else {
                        panic!("not a type")
                    };
                    types.digest(t).unwrap().0
                })
                .collect::<Vec<_>>();
            rows.sort();
            rows
        };
        assert!(engine.scc_state("flow").unwrap().was_budget_exceeded);
        let mut digests = canonical(&engine);
        assert!(digests.len() > 3);
        engine
            .apply_delta(&[("seed".into(), seed(5))], &[])
            .unwrap();
        assert!(engine.scc_state("flow").unwrap().last_fallback_used);
        assert!(engine.scc_state("flow").unwrap().was_budget_exceeded);
        digests.extend(canonical(&engine));
        engine
            .apply_delta(&[], &[("enabled".into(), enabled)])
            .unwrap();
        let state = engine.scc_state("flow").unwrap();
        assert!(state.last_fallback_used && !state.was_budget_exceeded);
        assert!(engine.diagnostics.is_empty());
        assert_eq!(engine.relation("flow"), engine.relation("seed"));
        digests
    }
    let runs = std::thread::scope(|scope| {
        let workers = (0..6)
            .map(|order| scope.spawn(move || evaluate(order)))
            .collect::<Vec<_>>();
        workers
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect::<Vec<_>>()
    });
    for pair in runs.windows(2) {
        assert_eq!(pair[0], pair[1]);
    }
}
