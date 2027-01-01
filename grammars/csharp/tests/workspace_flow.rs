#![cfg(feature = "workspace")]

use lignin_base::{BoundaryId, FileId, TextRange, TextSize};
use lignin_db::{BodyAnalysis, DatalogSession, RootKind, VfsPath, Workspace, WorkspaceSnapshot};
use lignin_lang_csharp::{CsharpLanguage, executable_bodies};
use lignin_ql::{active_predicate_names, parse_ligq, plan_active_predicates};
use lignin_sem::{
    Opcode,
    flow::{Nullness, Target},
};
use std::sync::Arc;

fn method(snap: &WorkspaceSnapshot, file: FileId, index: usize) -> BoundaryId {
    let tree = snap.tree(file).unwrap();
    assert!(
        tree.diagnostics.is_empty(),
        "{:?}",
        tree.diagnostics.first()
    );
    executable_bodies(file, tree)[index].id.boundary
}

fn receiver(body: &BodyAnalysis, method: &str) -> Nullness {
    body.ssa
        .instructions
        .iter()
        .find_map(|(&site, i)| match &i.op {
            Opcode::Call { name, .. } if name == method => Some(body.flow.dereferences[&site]),
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing call to {method}"))
}

#[test]
fn projected_sites_follow_conditional_symbols_and_retract_a_removed_entry() {
    use lignin_ql::{
        CanonicalPredicateSet, IncrementalFactSource, RevisionToken, SessionAgnosticFactSink,
        pred_key,
    };
    let mut ws = Workspace::new();
    let lang = ws.register::<CsharpLanguage>().unwrap();
    ws.register_preprocess_hook(Arc::new(lignin_lang_csharp::CsharpPreprocessor::default()));
    let source = "#define OTHER\nusing System.Diagnostics;\nDebug.Assert(Check());\nWork();";
    let file = ws.add_file(
        VfsPath::new("program.cs"),
        RootKind::Workspace,
        lang,
        source,
    );
    let active =
        CanonicalPredicateSet([pred_key("cfg_node_syntax", 2), pred_key("ssa_call", 2)].into());
    let check = |snap: &WorkspaceSnapshot, since, calls| {
        let a = snap.analyze_body(file, BoundaryId::ROOT).unwrap();
        let mut sink = SessionAgnosticFactSink::default();
        lignin_ql::project_cfg_facts(&a.ssa.cfg, &active, &mut sink);
        lignin_ql::project_flow_facts(&a.ssa, &a.flow, &active, &mut sink);
        let expected = sink.finalize();
        let batch = snap.pull_dirty_slices(since, &active);
        assert_eq!(batch.slices.len(), 2);
        for (_, boundary, slice) in batch.slices {
            assert_eq!(boundary, BoundaryId::ROOT);
            assert_eq!(slice.rows, expected[&slice.predicate].rows);
        }
        assert_eq!(expected[&pred_key("ssa_call", 2)].rows.len(), calls);
        batch.revision
    };
    let old = ws.snapshot();
    let before = check(&old, RevisionToken(0), 1);
    let update = |ws: &mut Workspace, text: &str| {
        assert_eq!(
            ws.add_file(VfsPath::new("program.cs"), RootKind::Workspace, lang, text),
            file
        );
    };
    update(&mut ws, &source.replace("OTHER", "DEBUG"));
    let after = check(&ws.snapshot(), before, 3);
    check(&old, RevisionToken(0), 1);
    update(&mut ws, "class C {}");
    let snap = ws.snapshot();
    assert!(snap.ssa(file, BoundaryId::ROOT).is_none());
    let batch = snap.pull_dirty_slices(after, &active);
    assert_eq!(batch.slices.len(), 2);
    assert!(batch.slices.iter().all(|(_, _, s)| s.rows.is_empty()));
}

#[test]
fn conditional_calls_skip_receiver_and_arguments_using_the_callers_symbols() {
    let check = |source: &str, symbols: &[&str], expected: Nullness| {
        let mut ws = Workspace::new();
        let lang = ws.register::<CsharpLanguage>().unwrap();
        ws.register_preprocess_hook(Arc::new(lignin_lang_csharp::CsharpPreprocessor::new(
            symbols.iter().copied(),
        )));
        let file = ws.add_file(VfsPath::new("log.cs"), RootKind::Workspace, lang, source);
        let snap = ws.snapshot();
        let a = snap.analyze_body(file, method(&snap, file, 0)).unwrap();
        assert_eq!(receiver(&a, "Use"), expected, "{source} {symbols:?}");
        if expected == Nullness::Maybe {
            assert!(!a.ssa.instructions.values().any(|i| matches!(
                &i.op, Opcode::Call { name, .. } if name != "Use"
            )));
        }
    };
    let src = r#"using System.Diagnostics; class C {
        void Check(string x) { Debug.Assert((x = "ok") != null); x.Use(); }
    }"#;
    check(src, &[], Nullness::Maybe);
    check(src, &["DEBUG"], Nullness::NonNull);
    check(
        &src.replace("Debug.Assert", "Trace.Assert"),
        &["DEBUG"],
        Nullness::Maybe,
    );
    check(
        &src.replace("Debug.Assert", "Trace.Assert"),
        &["TRACE"],
        Nullness::NonNull,
    );
    check(
        &format!("using Debug = Custom.Debug; {src}"),
        &[],
        Nullness::NonNull,
    );
    check(
        &src.replace(
            "using System.Diagnostics;",
            "using Debug = System.Diagnostics.Debug;",
        ),
        &[],
        Nullness::Maybe,
    );
    check(
        &src.replace("using System.Diagnostics;", ""),
        &[],
        Nullness::NonNull,
    );
    check(
        &src.replace("Debug.Assert", "global::System.Diagnostics.Debug.Assert"),
        &[],
        Nullness::Maybe,
    );
    check(&format!("#undef DEBUG\n{src}"), &["DEBUG"], Nullness::Maybe);
    check(&format!("#define DEBUG\n{src}"), &[], Nullness::NonNull);
    check(
        &format!("{src} class Debug {{ public static void Assert(bool b) {{}} }}"),
        &[],
        Nullness::NonNull,
    );
    let local = src.replace("string x", "string x, Logger Debug");
    check(&local, &[], Nullness::NonNull);
    let src = r#"using System.Diagnostics; class C {
        void Check(string x) { Logger().Log(x = "ok"); x.Use(); }
        C Logger() => this;
        [Conditional("VERBOSE"), Conditional("TRACE")] void Log(string value) {}
    }"#;
    check(src, &["DEBUG"], Nullness::Maybe);
    check(src, &["TRACE"], Nullness::NonNull);
    check(src, &["VERBOSE"], Nullness::NonNull);
}

#[test]
fn conditional_bindings_follow_attributes_imports_and_overload_types() {
    let check = |imports: &str, callee: &str, members: &str, flag: &str, expected: Nullness| {
        let code = format!(
            r#"using System.Diagnostics; {imports}
            class C {{ static void M(string x) {{ {callee}((x = "ok") != null); x.Use(); }} {members} }}"#
        );
        let mut ws = Workspace::new();
        let lang = ws.register::<CsharpLanguage>().unwrap();
        ws.register_preprocess_hook(Arc::new(lignin_lang_csharp::CsharpPreprocessor::new([
            flag,
        ])));
        let file = ws.add_file(
            VfsPath::new("conditional.cs"),
            RootKind::Workspace,
            lang,
            &code,
        );
        let snap = ws.snapshot();
        let a = snap.analyze_body(file, method(&snap, file, 0)).unwrap();
        assert_eq!(receiver(&a, "Use"), expected, "{code} with {flag}");
    };
    for (imports, callee, members, flag) in [
        (
            "",
            "F",
            r#"const string Key = "LOG"; [Conditional(Key)] static void F(bool b) {}"#,
            "LOG",
        ),
        (
            "",
            "F",
            "[Conditional(nameof(F))] static void F(bool b) {}",
            "F",
        ),
        (
            "using Only = System.Diagnostics.ConditionalAttribute;",
            "F",
            r#"[Only("LOG")] static void F(bool b) {}"#,
            "LOG",
        ),
        (
            "using static System.Diagnostics.Debug;",
            "Assert",
            "",
            "DEBUG",
        ),
        (
            "",
            "F",
            r#"[Conditional("LOG")] static void F(bool b) {} static void F(object x) {}"#,
            "LOG",
        ),
        (
            "",
            "new A().F",
            r#"class A { [Conditional("LOG")] public void F(bool b) {} }"#,
            "LOG",
        ),
    ] {
        check(imports, callee, members, "OTHER", Nullness::Maybe);
        check(imports, callee, members, flag, Nullness::NonNull);
    }
    check(
        "using static System.Diagnostics.Debug;",
        "Assert",
        "static void Assert(bool b) {}",
        "OTHER",
        Nullness::NonNull,
    );
    check(
        "using Only = Custom.ConditionalAttribute;",
        "F",
        r#"[Only("LOG")] static void F(bool b) {}"#,
        "OTHER",
        Nullness::NonNull,
    );
    check(
        "",
        "F",
        r#"[Conditional("LOG"), Conditional(Unknown)] static void F(bool b) {}"#,
        "OTHER",
        Nullness::NonNull,
    );
}

#[test]
fn conditional_symbols_use_constant_strings_and_framework_members() {
    let check = |source: &str, symbols: &[&str], expected: Nullness| {
        let mut ws = Workspace::new();
        let lang = ws.register::<CsharpLanguage>().unwrap();
        ws.register_preprocess_hook(Arc::new(lignin_lang_csharp::CsharpPreprocessor::new(
            symbols.iter().copied(),
        )));
        let file = ws.add_file(VfsPath::new("Log.cs"), RootKind::Workspace, lang, source);
        let snap = ws.snapshot();
        let a = snap.analyze_body(file, method(&snap, file, 0)).unwrap();
        assert_eq!(receiver(&a, "Use"), expected, "{source} {symbols:?}");
    };
    for expr in [
        r#""FL" + "AG""#,
        r#"@"FLAG""#,
        r#""\u0046LAG""#,
        r#""\U00000046LAG""#,
        r#""\x46LAG""#,
        r#""FL" + (Tail)"#,
        "Flags.Name",
        "Flags.Prefix + Flags.End",
        "Prefix + Prefix + Tail",
    ] {
        let code = format!(
            r#"using System.Diagnostics;
            class C {{
                static void M(string x) {{ F(x = "set"); x.Use(); }}
                const string Prefix="F", Tail="AG";
                class Flags {{
                    public const string Prefix="FL", End=Tail, Name=Prefix + End;
                }}
                [Conditional({expr})] static void F(string x) {{}}
            }}"#
        );
        let flag = if expr == "Prefix + Prefix + Tail" {
            "FFAG"
        } else {
            "FLAG"
        };
        check(&code, &[], Nullness::Maybe);
        check(&code, &[flag], Nullness::NonNull);
    }
    for (imports, callee, flag) in [
        ("using System.Diagnostics;", "Debug.WriteLine", "DEBUG"),
        ("using System.Diagnostics;", "Trace.WriteLine", "TRACE"),
        ("using D = System.Diagnostics.Debug;", "D.Write", "DEBUG"),
        (
            "using static System.Diagnostics.Trace;",
            "TraceInformation",
            "TRACE",
        ),
        ("", "global::System.Diagnostics.Trace.TraceError", "TRACE"),
    ] {
        let code = format!(
            r#"{imports} class C {{ void M(string x) {{ {callee}(x = "set"); x.Use(); }} }}"#
        );
        check(&code, &[], Nullness::Maybe);
        check(&code, &[flag], Nullness::NonNull);
    }
    check(
        r#"using System.Diagnostics; class C {
        void M(string x, Logger Debug) { Debug.WriteLine(x = "set"); x.Use(); }
    }"#,
        &[],
        Nullness::NonNull,
    );
}

#[test]
fn workspace_captures_match_the_live_body_and_invalidate_on_nested_edits() {
    let src = r#"class C { void M(Action done, object x) {
        bool ok = false;
        Action a = () => { done(); ok = true; };
        if (ok) x.Before();
        a();
        if (ok) x.After();
    } }"#;
    let mut ws = Workspace::new();
    let lang = ws.register::<CsharpLanguage>().unwrap();
    let file = ws.add_file(VfsPath::new("capture.cs"), RootKind::Workspace, lang, src);
    let snap = ws.snapshot();
    let bodies = executable_bodies(file, snap.tree(file).unwrap());
    let id = bodies[0].id.boundary;
    let analysis = snap.analyze_body(file, id).unwrap();
    let cfg = &analysis.ssa.cfg;
    assert_eq!(cfg.as_ref(), &bodies[0].cfg());
    let (&site, &nested) = cfg.closures.first_key_value().unwrap();
    assert_eq!(nested, bodies[1].id.boundary);
    assert_eq!(cfg.instructions[&site].inputs.len(), 2);
    let reached = |a: &BodyAnalysis, method: &str| {
        a.ssa.instructions.iter().any(|(n, i)| {
            matches!(&i.op, Opcode::Call { name, .. } if name == method)
                && a.flow.reachable.contains(n)
        })
    };
    assert!(!reached(&analysis, "Before"));
    assert_eq!(receiver(&analysis, "After"), Nullness::Maybe);
    let write = "ok = true;";
    let pos = src.find(write).unwrap() as u32;
    ws.edit_file(
        file,
        TextRange::new(TextSize(pos), TextSize(pos + write.len() as u32)),
        "",
    );
    let next = ws.snapshot();
    let changed = next.analyze_body(file, id).unwrap();
    assert!(!reached(&changed, "After"));
    assert!(reached(&snap.analyze_body(file, id).unwrap(), "After"));
}

#[test]
fn local_calls_select_the_lexical_declaration_and_refresh_captures_after_edits() {
    let src = "class C { void M(object x) { bool ok = false;
        Set(); if (ok) x.Use(); void Set() { ok = true; }
    } void Set() {} }";
    let mut ws = Workspace::new();
    let lang = ws.register::<CsharpLanguage>().unwrap();
    let file = ws.add_file(VfsPath::new("local.cs"), RootKind::Workspace, lang, src);
    let old = ws.snapshot();
    let id = method(&old, file, 0);
    let a = old.analyze_body(file, id).unwrap();
    assert_eq!(
        a.callees.len(),
        1,
        "{:?} {:?}",
        a.ssa.cfg.local_calls,
        a.ssa.bindings.symbols
    );
    assert_eq!(
        a.callees.values().next().unwrap().boundary,
        method(&old, file, 1)
    );
    assert_eq!(receiver(&a, "Use"), Nullness::Maybe);
    let write = "ok = true;";
    let start = src.find(write).unwrap() as u32;
    ws.edit_file(
        file,
        TextRange::new(TextSize(start), TextSize(start + write.len() as u32)),
        "",
    );
    let changed = ws.snapshot().analyze_body(file, id).unwrap();
    assert!(!changed.ssa.instructions.iter().any(|(site, inst)| {
        matches!(&inst.op, Opcode::Call {name, ..} if name == "Use")
            && changed.flow.reachable.contains(site)
    }));
    assert_eq!(
        receiver(&old.analyze_body(file, id).unwrap(), "Use"),
        Nullness::Maybe
    );
}

#[test]
fn top_level_statements_share_one_entry_and_unwind_using_declarations() {
    use lignin_lang_csharp::{CsharpDeclaration, ast::static_token_text as text};
    use lignin_sem::flow::{Calls, FunctionSummary};
    let mut ws = Workspace::new();
    let lang = ws.register::<CsharpLanguage>().unwrap();
    let src = "using R = System.IO.MemoryStream;\nusing var outer = new R();\nvar leak = new R();\nnew R().Dispose();\nreturn;\nvar dead = new R();\nclass C { void F() {} }";
    let file = ws.add_file(VfsPath::new("program.cs"), RootKind::Workspace, lang, src);
    let snap = ws.snapshot();
    let bodies = executable_bodies(file, snap.tree(file).unwrap());
    assert_eq!(bodies.len(), 2);
    assert!(matches!(
        bodies[0].declaration,
        CsharpDeclaration::TopLevel(_)
    ));
    assert_eq!(bodies[1].parent, None);
    let b = snap.ssa(file, BoundaryId::ROOT).unwrap();
    assert_eq!(b.cfg.as_ref(), &bodies[0].cfg());
    let calls: Calls = b
        .instructions
        .iter()
        .filter_map(|(&n, i)| match &i.op {
            Opcode::Alloc { .. } => Some((
                n,
                FunctionSummary {
                    returns_owned: true,
                    ..Default::default()
                },
            )),
            Opcode::Call { name, .. } if name == "Dispose" => Some((
                n,
                FunctionSummary {
                    releases: [Target::Receiver].into(),
                    ..Default::default()
                },
            )),
            _ => None,
        })
        .collect();
    assert_eq!(calls.len(), 4);
    let leaks = b.analyze(&calls).leaks();
    assert_eq!(leaks.len(), 1);
    let local = b.cfg.node_to_local[leaks.first().unwrap()];
    let syntax = bodies[0].nodes().find(|(id, _)| *id == local).unwrap().1;
    assert_eq!(syntax.text(text).trim(), "new R()");
    assert_eq!(
        src[..syntax.text_range().start.0 as usize].lines().count(),
        3
    );
}

#[test]
fn a_callee_edit_retracts_caller_facts_without_changing_pinned_snapshots() {
    let mut ws = Workspace::new();
    let lang = ws.register::<CsharpLanguage>().unwrap();
    let guard = "if (x == null) throw new E();";
    let source = format!("class Checks {{ public static void Check(object x) {{ {guard} }} }}");
    let file = ws.add_file(
        VfsPath::new("checks.cs"),
        RootKind::Workspace,
        lang,
        &source,
    );
    let caller = ws.add_file(
        VfsPath::new("use.cs"),
        RootKind::Workspace,
        lang,
        "class C { void Run(object x){ Checks.Check(x); x.Use(); } int Other()=>1; }",
    );
    let snap = ws.snapshot();
    let run = method(&snap, caller, 0);
    let other = method(&snap, caller, 1);
    let checked = method(&snap, file, 0);
    let original = snap.analyze_body(caller, run).unwrap();
    let independent = snap.analyze_body(caller, other).unwrap();
    assert!(
        original
            .callees
            .values()
            .any(|id| id.file == file && id.boundary == checked),
        "{:?} {:?}",
        original.ssa,
        original.callees
    );
    let signature = snap.function_summary(file, checked).unwrap();
    assert!(signature.throws_if_null.contains(&Target::Argument(0)));
    let program = parse_ligq(
        r#"(query
        (ssa_call ?site "Use")
        (flow_deref ?site "Maybe")
        (cfg_node_syntax ?site ?syntax)
        (emit-diagnostic :kind "possible-null" :node ?syntax))"#,
    )
    .unwrap();
    let head = &program.queries[0].rule.head.predicate;
    let mut session = DatalogSession::run_program(&snap, &program).unwrap();
    assert_eq!(session.engine.relation_len(head), 0);
    let start = source.find(guard).unwrap() as u32;
    ws.edit_file(
        file,
        TextRange::new(
            TextSize::from(start),
            TextSize::from(start + guard.len() as u32),
        ),
        "",
    );
    let next = ws.snapshot();
    let changed = next.analyze_body(caller, run).unwrap();
    assert_eq!(receiver(&changed, "Use"), Nullness::Maybe);
    assert_eq!(
        receiver(&snap.analyze_body(caller, run).unwrap(), "Use"),
        Nullness::NonNull
    );
    assert!(Arc::ptr_eq(
        &independent,
        &next.analyze_body(caller, other).unwrap()
    ));
    session
        .sync_from_snapshot(
            &next,
            &active_predicate_names(&program),
            &plan_active_predicates(&program),
        )
        .unwrap();
    assert_eq!(session.engine.relation_len(head), 1);
    assert_eq!(
        DatalogSession::run_program(&next, &program)
            .unwrap()
            .engine
            .relation_len(head),
        1
    );
}

#[test]
fn scc_fixed_point_propagates_a_guard_through_mutual_recursion() {
    let mut ws = Workspace::new();
    let lang = ws.register::<CsharpLanguage>().unwrap();
    let file = ws.add_file(
        VfsPath::new("cycle.cs"),
        RootKind::Workspace,
        lang,
        r#"
        class C {
            void A(object x, bool stop) {
                if (stop) { if (x == null) throw new E(); }
                else B(x);
            }
            void B(object x) { A(x, true); }
            void Run(object x) { B(x); x.Use(); }
        }
        "#,
    );
    let snap = ws.snapshot();
    let a = snap.analyze_body(file, method(&snap, file, 0)).unwrap();
    let b = snap.analyze_body(file, method(&snap, file, 1)).unwrap();
    assert!(
        a.converged && a.iterations >= 2 && b.iterations == a.iterations,
        "{a:?}"
    );
    assert!(b.flow.summary.throws_if_null.contains(&Target::Argument(0)));
    let run = snap.analyze_body(file, method(&snap, file, 2)).unwrap();
    assert_eq!(receiver(&run, "Use"), Nullness::NonNull);
}

#[test]
fn named_arguments_and_ambiguous_overloads_require_a_unique_target() {
    let mut ws = Workspace::new();
    let lang = ws.register::<CsharpLanguage>().unwrap();
    let file = ws.add_file(
        VfsPath::new("overload.cs"),
        RootKind::Workspace,
        lang,
        r#"
        class C {
            void Check(object a, object b) { if (a == null) throw new E(); }
            void F(int i) {}
            void F(string s) {}
            void Run(object x, object y) {
                Check(b: y, a: x);
                F(Unknown());
                x.Use();
            }
        }
        "#,
    );
    let snap = ws.snapshot();
    let run = snap.analyze_body(file, method(&snap, file, 3)).unwrap();
    assert_eq!(run.callees.len(), 1);
    let site = run.callees.keys().next().unwrap();
    let order = &run.ssa.bindings.argument_orders[&run.ssa.cfg.node_to_local[site]];
    assert_eq!(order.parameter_indices(), [1, 0]);
    assert_eq!(
        run.flow.dereferences.values().copied().collect::<Vec<_>>(),
        [Nullness::NonNull]
    );
}

#[test]
fn omitted_defaults_do_not_shift_named_writebacks_or_fill_required_slots() {
    let mut ws = Workspace::new();
    let lang = ws.register::<CsharpLanguage>().unwrap();
    let file = ws.add_file(
        VfsPath::new("optional.cs"),
        RootKind::Workspace,
        lang,
        r#"
        class C {
            static void Fill(out object first, out object second, bool enabled=true, int tag=1) {
                first = enabled ? new object() : null;
                second = null;
            }
            static object Echo(object x=null) => x;
            void Run() {
                object a, b;
                Fill(second: out b, first: out a);
                a.First();
                Fill(first: out a, enabled: true, second: out b);
                a.Second();
                b.Empty();
            }
            void Invalid() {
                object x;
                Fill(first: out x);
                Fill(second: out x, second: out x);
                Fill(first: out x, second: ref x);
            }
            void Missing() { Echo().Use(); }
        }
        "#,
    );
    let snap = ws.snapshot();
    let run = snap.analyze_body(file, method(&snap, file, 2)).unwrap();
    assert_eq!(run.callees.len(), 2);
    assert_eq!(receiver(&run, "First"), Nullness::NonNull);
    assert_eq!(receiver(&run, "Second"), Nullness::NonNull);
    assert_eq!(receiver(&run, "Empty"), Nullness::Null);
    let invalid = snap.analyze_body(file, method(&snap, file, 3)).unwrap();
    assert!(invalid.callees.is_empty());
    let missing = snap.analyze_body(file, method(&snap, file, 4)).unwrap();
    assert_eq!(receiver(&missing, "Use"), Nullness::Null);
}

#[test]
fn virtual_calls_do_not_inherit_a_specific_implementations_guarantees() {
    let mut ws = Workspace::new();
    let lang = ws.register::<CsharpLanguage>().unwrap();
    let file = ws.add_file(
        VfsPath::new("dispatch.cs"),
        RootKind::Workspace,
        lang,
        r#"
        class Base {
            public virtual void Check(object x) { if (x == null) throw new E(); }
        }
        class Changed : Base { public override void Check(object x) {} }
        class Final : Base {
            public sealed override void Check(object x) { if (x == null) throw new E(); }
        }
        class Caller {
            void Run(Base b, object x, Final f, object y) {
                b.Check(x);
                x.First();
                f.Check(y);
                y.Second();
            }
        }
        "#,
    );
    let snap = ws.snapshot();
    let run = snap.analyze_body(file, method(&snap, file, 3)).unwrap();
    assert_eq!(receiver(&run, "First"), Nullness::Maybe);
    assert_eq!(receiver(&run, "Second"), Nullness::NonNull);
    assert_eq!(run.callees.len(), 1);
}

#[test]
fn field_effects_are_projected_on_the_actual_receiver_and_global_storage() {
    use lignin_sem::flow::{AccessPath, Member};
    let mut ws = Workspace::new();
    let lang = ws.register::<CsharpLanguage>().unwrap();
    let file = ws.add_file(
        VfsPath::new("fields.cs"),
        RootKind::Workspace,
        lang,
        r#"
        class Container {
            object a, b;
            static object shared;
            void Touch(){ a=null; }
            void Shadow(object a){ a=null; }
            static void Clear(){ shared=null; }
            void Run(){
                a=new D(); b=new D(); Touch(); this.b.Kept();
                a=new D(); Shadow(a); a.Unchanged();
                this.a=new D(); Touch(); a.Invalidated();
                shared=new D(); Clear(); shared.Global();
            }
        }
    "#,
    );
    let snap = ws.snapshot();
    let touch = snap.function_summary(file, method(&snap, file, 0)).unwrap();
    assert_eq!(
        touch.writes,
        [AccessPath {
            root: Target::Receiver,
            members: vec![Member::Field("a".into())]
        }]
        .into()
    );
    let shadow = snap.function_summary(file, method(&snap, file, 1)).unwrap();
    assert!(shadow.writes.is_empty());
    let clear = snap.function_summary(file, method(&snap, file, 2)).unwrap();
    assert!(
        clear.is_static && clear.writes.iter().any(|p| p.root == Target::Global),
        "{clear:?}"
    );
    let run = snap.analyze_body(file, method(&snap, file, 3)).unwrap();
    for (name, expected) in [
        ("Kept", Nullness::NonNull),
        ("Unchanged", Nullness::NonNull),
        ("Invalidated", Nullness::Maybe),
        ("Global", Nullness::Maybe),
    ] {
        assert_eq!(receiver(&run, name), expected, "{name}");
    }
}

#[test]
fn bound_contracts_propagate_ownership_through_source_methods() {
    use lignin_base::CanonicalAstId;
    use lignin_sem::flow::{ExternalSummaryProvider, FunctionSummary};
    use lignin_sem::ssa::{Bindings, Symbol};
    use std::collections::BTreeMap;
    struct Provider(BTreeMap<CanonicalAstId, Symbol>);
    impl ExternalSummaryProvider for Provider {
        fn bindings(&self, body: CanonicalAstId, bindings: &mut Bindings) {
            for (id, sym) in &self.0 {
                if id.file == body.file && id.boundary == body.boundary {
                    bindings.symbols.insert(id.local, sym.clone());
                }
            }
        }
        fn summary(&self, symbol: &Symbol) -> Option<FunctionSummary> {
            let mut s = FunctionSummary::default();
            match symbol {
                Symbol::External(id) if id == "ext:1" => {
                    s.returns_owned = true;
                    s.return_null = Nullness::NonNull;
                }
                Symbol::External(id) if id == "ext:2" => {
                    s.releases.insert(Target::Receiver);
                }
                _ => return None,
            }
            Some(s)
        }
    }
    let mut ws = Workspace::new();
    let lang = ws.register::<CsharpLanguage>().unwrap();
    let file = ws.add_file(
        VfsPath::new("factory.cs"),
        RootKind::Workspace,
        lang,
        r#"
        class C {
            R Make() => new R();
            void Close(R r) { r.Free(); }
            void Good() { var r = Make(); Close(r); }
            void Bad() { var r = Make(); }
            void CloseNormally(bool fail, R r) { if (fail) throw null; Close(r); }
            void Recover(bool fail) {
                var r = Make();
                try { CloseNormally(r: r, fail: fail); } catch { Close(r); }
            }
            void CloseOnError(bool fail, R r) { if (fail) { Close(r); throw null; } }
            void Complete(bool fail) { var r = Make(); CloseOnError(r: r, fail: fail); Close(r); }
        }
        "#,
    );
    let before = ws.snapshot();
    let mut bindings = BTreeMap::new();
    for i in [0, 1] {
        let boundary = method(&before, file, i);
        let b = before.ssa(file, boundary).unwrap();
        let site = b
            .instructions
            .iter()
            .find(|(_, i)| i.op.arguments().is_some())
            .unwrap()
            .0;
        bindings.insert(
            CanonicalAstId::new(file, boundary, b.cfg.node_to_local[site]),
            Symbol::External(format!("ext:{}", i + 1)),
        );
    }
    ws.set_external_summary_provider(Some(Arc::new(Provider(bindings))));
    let snap = ws.snapshot();
    let at = |i| snap.analyze_body(file, method(&snap, file, i)).unwrap();
    assert!(at(0).flow.summary.returns_owned);
    assert!(at(1).flow.summary.releases.contains(&Target::Argument(0)));
    assert!(at(2).flow.leaks().is_empty());
    assert_eq!(at(3).flow.leaks().len(), 1);
    assert_eq!(
        at(4).flow.summary.releases_on_return,
        [Target::Argument(1)].into()
    );
    assert!(at(4).flow.summary.releases_on_throw.is_empty());
    assert_eq!(at(5).callees.len(), 3);
    assert!(at(5).flow.leaks().is_empty());
    assert_eq!(
        at(6).flow.summary.releases_on_throw,
        [Target::Argument(1)].into()
    );
    assert!(at(6).flow.summary.releases_on_return.is_empty());
    assert_eq!(at(7).callees.len(), 3);
    assert!(at(7).flow.leaks().is_empty());
    let program = parse_ligq(lignin_ql::STDLIB_MAY_LEAK_LIGQ).unwrap();
    let head = &program.queries[0].rule.head.predicate;
    let mut session = DatalogSession::run_program(&before, &program).unwrap();
    assert_eq!(session.engine.relation_len(head), 0);
    session
        .sync_from_snapshot(
            &snap,
            &active_predicate_names(&program),
            &plan_active_predicates(&program),
        )
        .unwrap();
    assert_eq!(session.engine.relation_len(head), 1);
}

#[test]
fn literal_types_and_return_types_select_only_applicable_calls() {
    let mut ws = Workspace::new();
    let lang = ws.register::<CsharpLanguage>().unwrap();
    let file = ws.add_file(
        VfsPath::new("types.cs"),
        RootKind::Workspace,
        lang,
        r#"
        class Box { public object Get()=>new D(); }
        class Caller {
            Box Make()=>new Box();
            object Choose(int x)=>new D();
            object Choose(string x)=>null;
            void Run(){ var a=Choose(1); a.First(); var b=Make().Get(); b.Second(); }
        }
    "#,
    );
    let snap = ws.snapshot();
    let run = snap.analyze_body(file, method(&snap, file, 4)).unwrap();
    assert_eq!(run.callees.len(), 3);
    for name in ["First", "Second"] {
        assert_eq!(receiver(&run, name), Nullness::NonNull);
    }
}

#[test]
fn query_joins_a_bound_callee_to_its_structured_write_path() {
    let mut ws = Workspace::new();
    let lang = ws.register::<CsharpLanguage>().unwrap();
    ws.add_file(
        VfsPath::new("path.cs"),
        RootKind::Workspace,
        lang,
        "class C { void Set(Box x){x.Rows[3].Item=null;} void Run(Box x){Set(x);} }",
    );
    let program = parse_ligq(
        r#"
(query
    (ssa_target ?site ?method)
    (summary_access ?method "write" 0 ?path)
    (summary_segment ?path 0 "Field" "Rows")
    (summary_index ?path 1 0 "Int" 3)
    (summary_segment ?path 2 "Field" "Item")
    (cfg_node_syntax ?site ?syntax)
    (emit-diagnostic :kind "write" :node ?syntax))
"#,
    )
    .unwrap();
    let session = DatalogSession::run_program(&ws.snapshot(), &program).unwrap();
    assert_eq!(
        session
            .engine
            .relation_len(&program.queries[0].rule.head.predicate),
        1
    );
}

#[test]
fn nested_bodies_resolve_visible_local_functions_and_recursion() {
    let src = r#"class C {
        void M() {
            {
                string Read() { return Make(); }
                Func<string> run = () => Make();
                string Make() => null;
                string Repeat(bool stop) { if (stop) return Make(); return Repeat(true); }
            }
            { Func<string> run = () => Make(); }
        }
        string Make() => "other";
    }"#;
    let mut ws = Workspace::new();
    let lang = ws.register::<CsharpLanguage>().unwrap();
    let file = ws.add_file(VfsPath::new("nested.cs"), RootKind::Workspace, lang, src);
    let snap = ws.snapshot();
    let analyze = |i| snap.analyze_body(file, method(&snap, file, i)).unwrap();
    let local = method(&snap, file, 3);
    for i in [1, 2] {
        let body = analyze(i);
        assert_eq!(body.callees.len(), 1);
        assert_eq!(body.callees.values().next().unwrap().boundary, local);
        assert_eq!(body.flow.summary.return_null, Nullness::Null);
    }
    let recursive = analyze(4);
    assert_eq!(recursive.callees.len(), 2);
    for expected in [local, method(&snap, file, 4)] {
        assert!(
            recursive
                .callees
                .values()
                .any(|callee| callee.boundary == expected)
        );
    }
    let sibling = analyze(5);
    assert_eq!(
        sibling.callees.values().next().unwrap().boundary,
        method(&snap, file, 6)
    );
    assert_eq!(sibling.flow.summary.return_null, Nullness::NonNull);
}

#[test]
fn switch_local_functions_span_sections_and_end_at_the_switch() {
    let src = "class C {
        void M(object x, int i) {
            bool ok = false;
            switch (i) {
                case 0: Enable(); break;
                default: break;
                void Enable() { ok = true; }
            }
            if (ok) x.Use();
            Enable();
        }
        void Enable() {}
    }";
    let mut ws = Workspace::new();
    let lang = ws.register::<CsharpLanguage>().unwrap();
    let file = ws.add_file(VfsPath::new("switch.cs"), RootKind::Workspace, lang, src);
    let snap = ws.snapshot();
    let body = snap.analyze_body(file, method(&snap, file, 0)).unwrap();
    assert_eq!(body.ssa.cfg.local_calls.len(), 1);
    let targets: Vec<_> = body.callees.values().map(|t| t.boundary).collect();
    assert_eq!(targets, [method(&snap, file, 1), method(&snap, file, 2)]);
    assert_eq!(receiver(&body, "Use"), Nullness::Maybe);
}

#[test]
fn event_dispatch_invokes_the_selected_subscribers_only() {
    for (action, reached) in [
        ("b.Fire();", true),
        ("b.Explicit();", true),
        ("b.Forward();", true),
        ("b.Read();", false),
        ("b.Other();", false),
        ("new B().Fire();", false),
        ("", false),
    ] {
        let source = format!(
            "using System; class C {{
                static void M(string s) {{
                    bool ok = false; var b = new B(); b.A += () => ok = true;
                    {action} if (ok) s.Use();
                }}
                class B {{
                    public event Action A; public event Action D;
                    public void Fire() => A();
                    public void Explicit() => this.A();
                    public void Forward() => Fire();
                    public void Read() {{ var x = A; }}
                    public void Other() => D?.Invoke();
                }}
            }}"
        );
        let mut ws = Workspace::new();
        let lang = ws.register::<CsharpLanguage>().unwrap();
        let file = ws.add_file(
            VfsPath::new("Events.cs"),
            RootKind::Workspace,
            lang,
            &source,
        );
        let snap = ws.snapshot();
        let a = snap.analyze_body(file, method(&snap, file, 0)).unwrap();
        let use_site = a
            .ssa
            .instructions
            .iter()
            .find_map(|(&k, i)| {
                matches!(&i.op, Opcode::Call { name, .. } if name == "Use").then_some(k)
            })
            .unwrap();
        assert_eq!(a.flow.reachable.contains(&use_site), reached, "{action}");
    }
}

#[test]
fn callback_summaries_follow_static_events_and_invoked_argument_paths() {
    for (action, reached) in [
        ("B.A += a; B.Fire();", true),
        ("B.A += a; B.A -= a; B.Fire();", false),
        ("B.A += a; B.A += a; B.A -= a; B.Fire();", true),
        ("B.A += a; B.Read(a);", false),
        ("B.Run(new [] { a });", true),
        ("B.Read(a);", false),
        ("B.Call(new B { Handler = a });", true),
        ("B.Call(new B { Handler = () => {} });", false),
    ] {
        let mut ws = Workspace::new();
        let lang = ws.register::<CsharpLanguage>().unwrap();
        let file = ws.add_file(
            VfsPath::new("Use.cs"),
            RootKind::Workspace,
            lang,
            &format!(
                "using System; using B = Lib.Callbacks;
             class C {{ static void M(string s) {{ bool ok = false; Action a = () => ok = true;
                {action} if (ok) s.Use(); }} }}"
            ),
        );
        ws.add_file(
            VfsPath::new("Callbacks.cs"),
            RootKind::Workspace,
            lang,
            "using System; namespace Lib; class Callbacks {
                public static event Action A;
                public Action Handler;
                public static void Fire() => A?.Invoke();
                public static void Run(Action[] items) => items[0]();
                public static void Read(Action item) { var copy = item; }
                public static void Call(Callbacks b) => b.Handler();
            }",
        );
        let snap = ws.snapshot();
        let a = snap.analyze_body(file, method(&snap, file, 0)).unwrap();
        let site = a
            .ssa
            .instructions
            .iter()
            .find_map(|(&k, i)| {
                matches!(&i.op, Opcode::Call { name, .. } if name == "Use").then_some(k)
            })
            .unwrap();
        assert_eq!(a.flow.reachable.contains(&site), reached, "{action}");
    }
}

#[test]
fn partial_event_declarations_participate_in_dispatch_in_either_file_order() {
    for fields_first in [false, true] {
        let mut ws = Workspace::new();
        let lang = ws.register::<CsharpLanguage>().unwrap();
        let file = ws.add_file(
            VfsPath::new("Use.cs"),
            RootKind::Workspace,
            lang,
            "using System; using B = Lib.Callbacks;
             class C {
                static void M(string s) { bool ok = false; B.A += () => ok = true;
                    B.Fire(); if (ok) s.Use(); }
                static void N(string s) { bool ok = false; var b = new B(); b.D += () => ok = true;
                    b.Dispatch(); if (ok) s.Use(); }
             }",
        );
        let mut parts = [
            (
                "Events.cs",
                "using System; namespace Lib; partial class Callbacks {
                public static event Action A; public event Action D;
            }",
            ),
            (
                "Dispatch.cs",
                "namespace Lib { partial class Callbacks {
                public static void Fire() => A();
                public void Dispatch() => D();
            } }",
            ),
        ];
        if !fields_first {
            parts.reverse();
        }
        for (path, text) in parts {
            ws.add_file(VfsPath::new(path), RootKind::Workspace, lang, text);
        }
        let snap = ws.snapshot();
        for i in [0, 2] {
            let a = snap.analyze_body(file, method(&snap, file, i)).unwrap();
            assert_eq!(receiver(&a, "Use"), Nullness::Maybe, "{fields_first} {i}");
        }
    }
}

#[test]
fn workspace_invokes_the_delegate_in_an_implicit_field() {
    let src = "class C { Action Set; void M(object x) {
       bool ok = false; Set = () => ok = true; Set(); if (ok) x.Use();
    } }";
    let mut ws = Workspace::new();
    let lang = ws.register::<CsharpLanguage>().unwrap();
    let file = ws.add_file(VfsPath::new("field.cs"), RootKind::Workspace, lang, src);
    let snap = ws.snapshot();
    let body = snap.analyze_body(file, method(&snap, file, 0)).unwrap();
    assert_eq!(receiver(&body, "Use"), Nullness::Maybe);
}

#[test]
fn source_lookup_obeys_namespace_import_alias_and_static_precedence() {
    for (imports, call, other, expected) in [
        ("using Lib;", "Repo.Make()", "", Some(Nullness::Null)),
        ("using Lib;", "Repo.Make()", "global", Some(Nullness::Null)),
        (
            "using Repo=Lib.Service;",
            "Repo.Make()",
            "global",
            Some(Nullness::Null),
        ),
        ("using static Lib.Repo;", "Make()", "", Some(Nullness::Null)),
        (
            "using static Lib.Repo;",
            "Make()",
            "global",
            Some(Nullness::Null),
        ),
        (
            "using Repo=Lib.Service;",
            "Repo.Make()",
            "nested",
            Some(Nullness::Null),
        ),
        ("using Lib;", "Repo.Make()", "same", Some(Nullness::NonNull)),
        ("using Lib; using Other;", "Repo.Make()", "ambiguous", None),
        ("using Lib;", "Repo.Make()", "empty", None),
        (
            "using L=global::Lib;",
            "L.Repo.Make()",
            "global",
            Some(Nullness::Null),
        ),
        (
            "using Lib;",
            "global::Repo.Make()",
            "global",
            Some(Nullness::NonNull),
        ),
        (
            "using Lib;",
            "Repo.Make()",
            "relative",
            Some(Nullness::NonNull),
        ),
        (
            "using static Lib.Repo; using static Other.Repo;",
            "Make()",
            "ambiguous",
            None,
        ),
    ] {
        let mut ws = Workspace::new();
        let lang = ws.register::<CsharpLanguage>().unwrap();
        let make = ws.add_file(
            VfsPath::new("Make.cs"),
            RootKind::Workspace,
            lang,
            "namespace Lib { public static class Repo { public static string Make()=>null; }
             public static class Service { public static string Make()=>null; } }",
        );
        let safe = r#"public static class Repo { public static string Make() => "safe"; }"#;
        let extra = match other {
            "global" => safe.to_owned(),
            "same" => format!("namespace App; {safe}"),
            "empty" => "namespace App; class Repo {}".to_owned(),
            "nested" => format!("namespace App.More; {safe}"),
            "relative" => format!("namespace App.Lib; {safe}"),
            "ambiguous" => format!("namespace Other; {safe}"),
            _ => String::new(),
        };
        let alt = ws.add_file(VfsPath::new("Other.cs"), RootKind::Workspace, lang, &extra);
        let source = format!(
            "namespace App {{ {imports} class Use {{ static void Run() {{ var s={call}; s.Use(); }} }} }}"
        );
        let file = ws.add_file(VfsPath::new("Use.cs"), RootKind::Workspace, lang, &source);
        let snap = ws.snapshot();
        let a = snap.analyze_body(file, method(&snap, file, 0)).unwrap();
        let target = expected.map(|n| if n == Nullness::Null { make } else { alt });
        assert_eq!(
            a.callees.values().map(|t| t.file).collect::<Vec<_>>(),
            Vec::from_iter(target),
            "{source} {other}"
        );
        assert_eq!(
            receiver(&a, "Use"),
            expected.unwrap_or(Nullness::Maybe),
            "{source} {other}"
        );
    }
}

#[test]
fn nested_imports_can_use_enclosing_aliases_but_not_their_peers() {
    for (imports, call, outer) in [
        ("using R = L.Repo;", "R.Make()", true),
        ("using R = L::Repo;", "R.Make()", true),
        ("using static L.Repo;", "Make()", true),
        ("using L = Lib; using R = L.Repo;", "R.Make()", false),
    ] {
        let mut ws = Workspace::new();
        let lang = ws.register::<CsharpLanguage>().unwrap();
        let alias = if outer { "using L = global::Lib;" } else { "" };
        let file = ws.add_file(
            VfsPath::new("Use.cs"),
            RootKind::Workspace,
            lang,
            &format!(
                "{alias} namespace App {{ {imports} class Use {{ static void Run() {{
                var s={call}; s.Use();
            }} }} }}"
            ),
        );
        ws.add_file(
            VfsPath::new("Make.cs"),
            RootKind::Workspace,
            lang,
            "namespace Lib; class Repo { public static string Make() => null; }",
        );
        let snap = ws.snapshot();
        let a = snap.analyze_body(file, method(&snap, file, 0)).unwrap();
        assert_eq!(a.callees.len(), usize::from(outer), "{alias} {imports}");
        assert_eq!(
            receiver(&a, "Use"),
            if outer {
                Nullness::Null
            } else {
                Nullness::Maybe
            }
        );
    }
}

#[test]
fn import_and_constant_edits_update_callers_without_changing_pinned_snapshots() {
    let mut ws = Workspace::new();
    let lang = ws.register::<CsharpLanguage>().unwrap();
    ws.register_preprocess_hook(Arc::new(lignin_lang_csharp::CsharpPreprocessor::new([
        "TRACE",
    ])));
    let file = ws.add_file(
        VfsPath::new("Use.cs"),
        RootKind::Workspace,
        lang,
        r#"
        namespace App;
        class Use {
            public static void Run() { var x = Repo.Make(); x.Use(); }
            public static void Check(string x) { Log(x = "set"); x.Use(); }
        }"#,
    );
    ws.add_file(
        VfsPath::new("Methods.cs"),
        RootKind::Workspace,
        lang,
        r#"
        namespace Lib {
            public static class First { public static string Make() => null; }
            public static class Other { public static string Make() => "ok"; }
            public static class Record {
                [Conditional(Flags.Name)] public static void Log(string value) {}
            }
        }"#,
    );
    let declarations = r#"
        global using System.Diagnostics;
        global using static Lib.Record;
        global using Repo = Lib.First;
        namespace Lib { public static class Flags { public const string Name = "DEBUG"; } }"#;
    let path = VfsPath::new("Global.cs");
    let globals = ws.add_file(path.clone(), RootKind::Workspace, lang, declarations);
    let check = |snap: &WorkspaceSnapshot, run, log| {
        for (i, expected) in [(0, run), (1, log)] {
            let a = snap.analyze_body(file, method(snap, file, i)).unwrap();
            assert_eq!(receiver(&a, "Use"), expected, "method {i}");
        }
    };
    let old = ws.snapshot();
    check(&old, Nullness::Null, Nullness::Maybe);
    let changed = declarations
        .replace("First", "Other")
        .replace("DEBUG", "TRACE");
    assert_eq!(
        globals,
        ws.add_file(path, RootKind::Workspace, lang, &changed)
    );
    check(&ws.snapshot(), Nullness::NonNull, Nullness::NonNull);
    check(&old, Nullness::Null, Nullness::Maybe);
}

#[test]
fn returned_types_and_using_aliases_belong_to_their_declaring_scope() {
    let mut ws = Workspace::new();
    let lang = ws.register::<CsharpLanguage>().unwrap();
    let file = ws.add_file(
        VfsPath::new("Use.cs"),
        RootKind::Workspace,
        lang,
        r#"
        namespace App {
            using Repo = Lib.Factory;
            class First { string M() { var x = Repo.Get().Make(); x.Use(); return x; } }
        }
        namespace App {
            using Repo = Other.Factory;
            class Second { string M() { var x = Repo.Get().Make(); x.Use(); return x; } }
        }
        class Product { public string Make() => "wrong"; }"#,
    );
    for (ns, result) in [("Lib", "null"), ("Other", r#""ok""#)] {
        let source = format!(
            r#"namespace {ns};
            public class Product {{ public string Make() => {result}; }}
            public class Factory {{ public static Product Get() => new Product(); }}"#
        );
        ws.add_file(
            VfsPath::new(format!("{ns}.cs")),
            RootKind::Workspace,
            lang,
            &source,
        );
    }
    let snap = ws.snapshot();
    for (i, n) in [Nullness::Null, Nullness::NonNull].into_iter().enumerate() {
        let a = snap.analyze_body(file, method(&snap, file, i)).unwrap();
        assert_eq!(a.callees.len(), 2);
        assert_eq!(receiver(&a, "Use"), n);
    }
}

#[test]
fn partial_types_distinguish_block_namespaces_from_file_scoped_namespaces() {
    let mut ws = Workspace::new();
    let lang = ws.register::<CsharpLanguage>().unwrap();
    let helper = ws.add_file(
        VfsPath::new("Make.cs"),
        RootKind::Workspace,
        lang,
        "namespace Demo; partial class C { static string Make() => null; }",
    );
    let caller = ws.add_file(
        VfsPath::new("Use.cs"),
        RootKind::Workspace,
        lang,
        "namespace Demo { partial class C { static int Count() { string s = Make(); return s.Length; } } }",
    );
    ws.add_file(
        VfsPath::new("Other.cs"),
        RootKind::Workspace,
        lang,
        r#"namespace Demo.Demo; class C { public static string Make() => "safe"; }"#,
    );
    let snap = ws.snapshot();
    let body = snap.analyze_body(caller, method(&snap, caller, 0)).unwrap();
    assert_eq!(body.ssa.signature.owner, "Demo.C");
    assert_eq!(body.callees.len(), 1);
    assert_eq!(body.callees.values().next().unwrap().file, helper);
    assert_eq!(
        body.flow.dereferences.values().copied().collect::<Vec<_>>(),
        [Nullness::Null]
    );
}

#[test]
fn block_namespaces_do_not_prefix_sibling_or_global_types() {
    let mut ws = Workspace::new();
    let lang = ws.register::<CsharpLanguage>().unwrap();
    let file = ws.add_file(
        VfsPath::new("Types.cs"),
        RootKind::Workspace,
        lang,
        "namespace A { class C { void M() {} } }
         namespace B { namespace D { class C { void M() {} } } }
         class C { void M() {} }",
    );
    let snap = ws.snapshot();
    for (index, expected) in ["A.C", "B.D.C", "C"].into_iter().enumerate() {
        let body = snap.analyze_body(file, method(&snap, file, index)).unwrap();
        assert_eq!(body.ssa.signature.owner, expected);
    }
}

#[test]
fn operator_dispatch_uses_the_declaration_and_invalidates_only_the_affected_call() {
    let mut ws = Workspace::new();
    let lang = ws.register::<CsharpLanguage>().unwrap();
    let ops = "namespace Domain { public class R {
        public static bool operator ==(R lhs, R rhs) => true;
        public static bool operator !=(R lhs, R rhs) => false;
        public static bool operator ==(R lhs, int rhs) => false;
        public static bool operator !=(R lhs, int rhs) => true;
        public static bool operator ==(int lhs, R rhs) => false;
        public static bool operator !=(int lhs, R rhs) => true;
        public static bool operator ==(R lhs, object rhs) => false;
        public static bool operator !=(R lhs, object rhs) => true;
        public static bool operator ==(object lhs, R rhs) => false;
        public static bool operator !=(object lhs, R rhs) => true;
    }}";
    let library = ws.add_file(VfsPath::new("R.cs"), RootKind::Workspace, lang, ops);
    let client = ws.add_file(
        VfsPath::new("C.cs"),
        RootKind::Workspace,
        lang,
        "using Alias = Domain.R; class C {
            void Check(Alias? v) { if (v != null) Hit(); }
            void Pattern(Alias? v) { if (v is not null) Hit(); }
            void Reversed(Alias? v) { if (null != v) Hit(); }
        }",
    );
    let check = |snap: &WorkspaceSnapshot, expected: bool| {
        let target = method(snap, library, 1);
        for i in 0..3 {
            let a = snap.analyze_body(client, method(snap, client, i)).unwrap();
            let site = |target: &str| {
                a.ssa.instructions.iter().find_map(|(&id, inst)| {
                    matches!(&inst.op,Opcode::Call{name,..} if name==target).then_some(id)
                })
            };
            if i == 1 {
                assert!(site("op_Inequality").is_none());
                assert!(a.flow.reachable.contains(&site("Hit").unwrap()));
            } else {
                let op = site("op_Inequality").expect("overloaded inequality is an actual call");
                let callee = a.callees.get(&op).expect("bound source operator");
                assert_eq!((callee.file, callee.boundary), (library, target));
                assert_eq!(a.calls[&op].return_truth, Some(expected));
                assert_eq!(a.flow.reachable.contains(&site("Hit").unwrap()), expected);
            }
        }
    };
    let before = ws.snapshot();
    check(&before, false);
    let offset = ops.find("false").unwrap() as u32;
    ws.edit_file(
        library,
        TextRange::new(TextSize(offset), TextSize(offset + 5)),
        "true",
    );
    check(&ws.snapshot(), true);
    check(&before, false);
}

#[test]
fn iteration_instantiates_the_pattern_across_files_and_handles_recursive_bases() {
    let mut ws = Workspace::new();
    let lang = ws.register::<CsharpLanguage>().unwrap();
    let defs = "namespace Model {
        public struct Point {}
        public class Bag<K,T> {
            public struct Cursor {
                public T Current {get;}
                public bool MoveNext()=>false;
            }
            public Cursor GetEnumerator() => new Cursor();
        }
        public class Points : Bag<string,Point> {}
        public class Cycle<T> : Cycle<Cycle<T>> {}
    }";
    ws.add_file(VfsPath::new("Bag.cs"), RootKind::Workspace, lang, defs);
    let client = ws.add_file(
        VfsPath::new("C.cs"),
        RootKind::Workspace,
        lang,
        "using Model; class C {
            void Value(Points xs) { foreach (var x in xs) x.Use(); }
            void Reference(Bag<int,string> xs) { foreach (var x in xs) x.Use(); }
            void Invalid(Cycle<int> xs) { foreach (var x in xs) x.Use(); }
        }",
    );
    let snap = ws.snapshot();
    for (i, (expected, null)) in [
        (Some("Model.Point"), Nullness::NonNull),
        (Some("System.String"), Nullness::Maybe),
        (None, Nullness::Maybe),
    ]
    .into_iter()
    .enumerate()
    {
        let a = snap.analyze_body(client, method(&snap, client, i)).unwrap();
        let item = a
            .ssa
            .instructions
            .values()
            .find(|inst| inst.op == Opcode::IterationValue)
            .unwrap();
        assert_eq!(item.ty.as_deref(), expected);
        assert_eq!(receiver(&a, "Use"), null);
    }
}

#[test]
fn enumeration_uses_the_constructed_type_of_each_read_in_a_chain() {
    let mut ws = Workspace::new();
    let lang = ws.register::<CsharpLanguage>().unwrap();
    let defs = "namespace Model {
        public class Cursor<T> { public T Current {get;} public bool MoveNext()=>false; }
        public class Bag<T> { public Cursor<T> GetEnumerator() => new Cursor<T>(); }
        public class Source<T> {
            public Bag<T> Field;
            public Bag<T> Property {get;}
            public static Bag<T> Static => new Bag<T>();
            public Bag<T> Call() => new Bag<T>();
            public Bag<T> Pick(T value) => new Bag<T>();
            public Bag<string> Pick(object value) => new Bag<string>();
        }
        public class Derived<T> : Source<T> {}
        public class Box<T> { public Derived<T> Value {get;} }
    }";
    ws.add_file(VfsPath::new("Bag.cs"), RootKind::Workspace, lang, defs);
    let client = ws.add_file(
        VfsPath::new("Use.cs"),
        RootKind::Workspace,
        lang,
        "using Model; class C {
            void A(Box<int> o) { foreach (var x in o.Value.Field) x.ToString(); }
            void B(Box<string> o) { foreach (var x in o.Value.Property) x.ToString(); }
            void C1(Box<int> o) { var xs = o.Value.Property; foreach (var x in xs) x.ToString(); }
            void D(Box<int> o) { foreach (var x in o.Value.Call()) x.ToString(); }
            void E() { foreach (var x in Source<int>.Static) x.ToString(); }
            void F(Box<int> o, int arg) { foreach (var x in o.Value.Pick(arg)) x.ToString(); }
            void G(Box<int> o, object arg) { foreach (var x in o.Value.Pick(arg)) x.ToString(); }
        }",
    );
    let snap = ws.snapshot();
    for (i, expected) in [
        "System.Int32",
        "System.String",
        "System.Int32",
        "System.Int32",
        "System.Int32",
        "System.Int32",
        "System.String",
    ]
    .into_iter()
    .enumerate()
    {
        let a = snap.analyze_body(client, method(&snap, client, i)).unwrap();
        let item = a
            .ssa
            .instructions
            .values()
            .find(|inst| inst.op == Opcode::IterationValue)
            .unwrap();
        assert_eq!(item.ty.as_deref(), Some(expected), "method {i}");
        assert_eq!(
            receiver(&a, "ToString"),
            if expected == "System.String" {
                Nullness::Maybe
            } else {
                Nullness::NonNull
            }
        );
    }
}

#[test]
fn a_member_edit_rebinds_the_iteration_in_unchanged_callers() {
    let mut ws = Workspace::new();
    let lang = ws.register::<CsharpLanguage>().unwrap();
    let source = "using Item = System.Int32; public class Source { public Item[] Values {get;} }";
    let library = ws.add_file(VfsPath::new("Source.cs"), RootKind::Workspace, lang, source);
    let client = ws.add_file(
        VfsPath::new("Client.cs"),
        RootKind::Workspace,
        lang,
        "using Item = System.String; class C {
            void Run(Source data) {foreach(var x in data.Values) x.ToString();}
        }",
    );
    let check = |snap: &WorkspaceSnapshot, expected| {
        let body = snap.analyze_body(client, method(snap, client, 0)).unwrap();
        assert_eq!(receiver(&body, "ToString"), expected);
    };
    let original = ws.snapshot();
    check(&original, Nullness::NonNull);
    let start = source.find("Int32").unwrap() as u32;
    ws.edit_file(
        library,
        TextRange::new(TextSize(start), TextSize(start + 5)),
        "String",
    );
    check(&ws.snapshot(), Nullness::Maybe);
    check(&original, Nullness::NonNull);
}

#[test]
fn enumeration_looks_up_each_partial_declaration_in_its_own_scope() {
    let mut ws = Workspace::new();
    let lang = ws.register::<CsharpLanguage>().unwrap();
    ws.add_file(
        VfsPath::new("One.cs"),
        RootKind::Workspace,
        lang,
        "using Item = System.String;
         public partial class Bag {
             public Cursor<Item> GetEnumerator(int n = 0) => null;
         }
         public class Cursor<T> {
             public T Current => default(T);
             public bool MoveNext() => false;
         }",
    );
    ws.add_file(
        VfsPath::new("Two.cs"),
        RootKind::Workspace,
        lang,
        "using Item = System.Int32;
         public partial class Bag {
             public Cursor<Item> GetEnumerator() => null;
         }",
    );
    let client = ws.add_file(
        VfsPath::new("Use.cs"),
        RootKind::Workspace,
        lang,
        "class C { void M(Bag xs) { foreach (var x in xs) x.ToString(); } }",
    );
    let snap = ws.snapshot();
    let a = snap.analyze_body(client, method(&snap, client, 0)).unwrap();
    let item = a
        .ssa
        .instructions
        .values()
        .find(|i| i.op == Opcode::IterationValue)
        .unwrap();
    assert_eq!(item.ty.as_deref(), Some("System.Int32"));
    assert_eq!(receiver(&a, "ToString"), Nullness::NonNull);
}

#[test]
fn diagnostic_calls_do_not_export_successful_dereferences_as_proofs() {
    let mut ws = Workspace::new();
    let lang = ws.register::<CsharpLanguage>().unwrap();
    let file = ws.add_file(
        VfsPath::new("guards.cs"),
        RootKind::Workspace,
        lang,
        "class C {
            static object Pass(object v) { v.ToString(); return v; }
            void M(object input) { Pass(input).Use(); }
        }",
    );
    let snap = ws.snapshot();
    let caller = method(&snap, file, 1);
    let diagnostics = snap.analyze_null_diagnostics(file, caller).unwrap();
    let execution = snap.analyze_body(file, caller).unwrap();
    assert!(Arc::ptr_eq(&diagnostics.ssa, &execution.ssa));
    assert_eq!(receiver(&diagnostics, "Use"), Nullness::Maybe);
    assert_eq!(receiver(&execution, "Use"), Nullness::NonNull);
    let helper = method(&snap, file, 0);
    assert_eq!(
        snap.function_summary(file, helper).unwrap().return_null,
        Nullness::NonNull
    );
    assert_eq!(
        snap.analyze_null_diagnostics(file, helper)
            .unwrap()
            .flow
            .summary
            .return_null,
        Nullness::Maybe
    );
}

#[test]
fn each_member_initializer_has_its_own_expression_body_and_binding() {
    use lignin_lang_csharp::CsharpDeclaration;
    let mut ws = Workspace::new();
    let lang = ws.register::<CsharpLanguage>().unwrap();
    let src = r#"class C {
        object first = new object(), second = null;
        static object P { get; } = Make();
        object[] array = { new object() };
        static object Make() => new object();
    }"#;
    let file = ws.add_file(VfsPath::new("init.cs"), RootKind::Workspace, lang, src);
    let snap = ws.snapshot();
    let tree = snap.tree(file).unwrap();
    assert!(tree.diagnostics.is_empty(), "{:?}", tree.diagnostics);
    let bodies = executable_bodies(file, tree);
    assert_eq!(bodies.len(), 5);
    for (index, (is_static, ty, nullness)) in [
        (false, "object", Nullness::NonNull),
        (false, "object", Nullness::Null),
        (true, "object", Nullness::NonNull),
        (false, "object[]", Nullness::NonNull),
    ]
    .into_iter()
    .enumerate()
    {
        let body = &bodies[index];
        assert!(matches!(
            body.declaration,
            CsharpDeclaration::MemberInitializer(_)
        ));
        let analysis = snap.analyze_body(file, body.id.boundary).unwrap();
        assert_eq!(analysis.ssa.signature.is_static, is_static);
        assert_eq!(analysis.ssa.signature.return_type, ty);
        assert_eq!(analysis.flow.summary.return_null, nullness);
        if is_static {
            assert_eq!(
                analysis.callees.values().copied().collect::<Vec<_>>(),
                [bodies[4].id]
            );
        }
    }
}

#[test]
fn a_store_is_relative_to_the_receiver_and_preserves_a_named_argument() {
    use lignin_sem::flow::{FlowConfig, Member, StoredValue, analyze};
    let mut ws = Workspace::new();
    let lang = ws.register::<CsharpLanguage>().unwrap();
    let source = r#"class Box {
        public object Item;
        void Save(bool flag, object value) { Item = value; }
        void Forward(object x) { Save(value: x, flag: true); }
        void Local() { var b = new Box(); b.Forward(new object()); b.Item.Use(); }
        void Publish() { Forward(new object()); }
        Box Create(object v) { var b = new Box(); b.Forward(v); return b; }
        void Replace(bool b, object x) { Item=x; if(b) Item=null; }
    }"#;
    let file = ws.add_file(VfsPath::new("store.cs"), RootKind::Workspace, lang, source);
    let snap = ws.snapshot();
    let analyze_body = |i| snap.analyze_body(file, method(&snap, file, i)).unwrap();
    for (index, base) in [(1, Target::Receiver), (4, Target::Result)] {
        let a = analyze_body(index);
        let summary = &a.flow.summary;
        assert!(summary.captures.is_empty());
        assert_eq!(summary.fresh_result, index == 4);
        assert_eq!(
            summary.stores,
            [StoredValue {
                base,
                member: Member::Field("Item".into()),
                value: Target::Argument(0),
            }]
            .into()
        );
    }
    assert!(analyze_body(5).flow.summary.stores.is_empty());
    assert_eq!(receiver(&analyze_body(2), "Use"), Nullness::NonNull);
    for (i, transfers) in [(2, false), (3, true)] {
        let a = analyze_body(i);
        let mut calls = (*a.calls).clone();
        let allocation = *a
            .ssa
            .instructions
            .iter()
            .find(|(_, inst)| matches!(&inst.op, Opcode::Alloc { ty, .. } if ty == "object"))
            .unwrap()
            .0;
        calls.entry(allocation).or_default().returns_owned = true;
        for transfer_on_store in [false, true] {
            let flow = analyze(
                &a.ssa,
                &calls,
                &FlowConfig {
                    transfer_on_store,
                    ..Default::default()
                },
            );
            assert_eq!(flow.obligations.is_empty(), transfers && transfer_on_store);
        }
    }
}

#[test]
fn overload_selection_uses_constructed_bases_and_never_ranks_by_declaration_order() {
    let mut ws = Workspace::new();
    let lang = ws.register::<CsharpLanguage>().unwrap();
    let file = ws.add_file(
        VfsPath::new("overloads.cs"),
        RootKind::Workspace,
        lang,
        r#"
        interface I<T> {}
        class Base<T> : I<T> {}
        class D : Base<string> {}
        class C {
            void Take(I<int> item) {}
            void Take(I<string> item) {}
            void Exact(I<string> item) {}
            void Exact(D item) {}
            void Neither(D left, I<string> right) {}
            void Neither(I<string> left, D right) {}
            void Use(D x) { Take(x); Exact(x); Neither(x,x); }
        }
    "#,
    );
    let snap = ws.snapshot();
    let a = snap.analyze_body(file, method(&snap, file, 6)).unwrap();
    let callees: std::collections::BTreeSet<_> = a.callees.values().map(|t| t.boundary).collect();
    assert_eq!(
        callees,
        [method(&snap, file, 1), method(&snap, file, 3)].into()
    );
}

#[test]
fn member_lookup_uses_the_declaring_type_before_searching_static_imports() {
    let mut ws = Workspace::new();
    let lang = ws.register::<CsharpLanguage>().unwrap();
    let file = ws.add_file(
        VfsPath::new("Lookup.cs"),
        RootKind::Workspace,
        lang,
        "using static Helpers;
        static class Helpers { public static string Read() => null; }
        class Base<T> { protected string Read() => \"ok\"; }
        class Derived : Base<int> {
            public static string Make() => \"ok\";
            void Run() { Read().ToString(); Box<int>.Make().GetHashCode(); }
        }
        static class Box<T> { public static string Make() => null; }",
    );
    let snap = ws.snapshot();
    let run = snap.analyze_body(file, method(&snap, file, 3)).unwrap();
    let targets: Vec<_> = run.callees.values().map(|t| t.boundary).collect();
    assert_eq!(targets, [method(&snap, file, 1), method(&snap, file, 4)]);
    assert_eq!(receiver(&run, "ToString"), Nullness::NonNull);
    assert_eq!(receiver(&run, "GetHashCode"), Nullness::Null);
}

#[test]
fn separate_constructed_types_have_distinct_static_storage() {
    let mut ws = Workspace::new();
    let lang = ws.register::<CsharpLanguage>().unwrap();
    let source = r#"namespace N {
        class Slot<T> { public static object Value; }
        class C {
            void M() {
                Slot<string>.Value = new object();
                Slot<object>.Value = null;
                var a = Slot<string>.Value;
                var b = N.Slot<object>.Value;
                a.ToString();
                b.GetHashCode();
            }
        }
    }"#;
    let file = ws.add_file(VfsPath::new("slot.cs"), RootKind::Workspace, lang, source);
    let snap = ws.snapshot();
    let a = snap.analyze_body(file, method(&snap, file, 0)).unwrap();
    let types = a
        .ssa
        .instructions
        .values()
        .filter_map(|inst| {
            if let Opcode::TypeReference(owner) = &inst.op {
                Some(owner.as_str())
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    assert_eq!(
        types,
        [
            "N.Slot<System.String>",
            "N.Slot<System.Object>",
            "N.Slot<System.String>",
            "N.Slot<System.Object>"
        ]
    );
    assert_eq!(receiver(&a, "ToString"), Nullness::NonNull);
    assert_eq!(receiver(&a, "GetHashCode"), Nullness::Null);
    assert_eq!(a.flow.dereferences.len(), 2);
}
