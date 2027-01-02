#![cfg(feature = "sem")]

use lignin_base::FileId;
use lignin_lang_csharp::{executable_bodies, parse_csharp};
use lignin_sem::{
    ArgumentMode, CfgNodeId as Node, Opcode,
    flow::*,
    ssa::{Slot, SsaBody, Symbol},
};
use std::collections::BTreeSet;

fn bodies(src: &str) -> Vec<SsaBody> {
    let syntax = parse_csharp(src);
    assert!(
        syntax.diagnostics.is_empty(),
        "{:?} in {src}",
        syntax.diagnostics.first()
    );
    executable_bodies(FileId(1), &syntax)
        .into_iter()
        .map(|b| b.ssa())
        .collect()
}
fn body(code: &str) -> SsaBody {
    bodies(&format!(
        "class C {{ object M(object x, object y, bool flag, int i) {{ {code} }} }}"
    ))
    .remove(0)
}
fn call(b: &SsaBody, name: &str) -> Node {
    b.instructions
        .iter()
        .find_map(|(&k, i)| match &i.op {
            Opcode::Call { name: actual, .. } if actual == name => Some(k),
            _ => None,
        })
        .unwrap()
}
fn own() -> FunctionSummary {
    FunctionSummary {
        returns_owned: true,
        return_null: Nullness::NonNull,
        ..Default::default()
    }
}
fn release() -> FunctionSummary {
    FunctionSummary {
        releases: BTreeSet::from([Target::Receiver]),
        ..Default::default()
    }
}

#[test]
fn enumeration_resolves_overloads_independently_of_declaration_order() {
    let zero = "public Cursor<int> GetAsyncEnumerator() => null;";
    let optional = "public Cursor<string> GetAsyncEnumerator(int count = 0) => null;";
    let other = "public Cursor<int> GetAsyncEnumerator(bool cancel = false) => null;";
    let expanded = "public Cursor<int> GetAsyncEnumerator(params int[] args) => null;";
    let both =
        "public Cursor<string> GetAsyncEnumerator(bool b = false, params int[] args) => null;";
    for (a, b, expected) in [
        (zero, optional, Some("System.Int32")),
        (optional, expanded, Some("System.String")),
        (expanded, both, Some("System.Int32")),
        (expanded, "", Some("System.Int32")),
        (optional, other, None),
    ] {
        for declarations in [format!("{a} {b}"), format!("{b} {a}")] {
            let source = format!(
                r#"
                using System.Threading.Tasks;
                class Result : System.Runtime.CompilerServices.INotifyCompletion {{
                    public Result GetAwaiter() => this;
                    public bool IsCompleted => true;
                    public bool GetResult() => false;
                    public void OnCompleted(System.Action callback) {{}}
                }}
                class Cursor<T> {{
                    public T Current => default(T);
                    public Result MoveNextAsync(int index = 0) => new Result();
                    public bool MoveNext() => false;
                }}
                class Bag {{
                    public Cursor<int> GetEnumerator() => null;
                    public Cursor<string> GetEnumerator(bool b = true) => null;
                    {declarations}
                }}
                class Consumer {{
                    async Task M(Bag xs) {{
                        foreach (var i in xs) i.ToString();
                        await foreach (var x in xs) x.ToString();
                    }}
                }}
            "#
            );
            let methods = bodies(&source);
            let types = methods
                .last()
                .unwrap()
                .instructions
                .values()
                .filter(|i| i.op == Opcode::IterationValue)
                .map(|i| i.ty.as_deref())
                .collect::<Vec<_>>();
            assert_eq!(types, [Some("System.Int32"), expected], "{declarations}");
        }
    }
}

#[test]
fn long_expressions_keep_each_operation_in_evaluation_order() {
    let depth = 700;
    let calls = 110;
    let src = format!(
        "class C {{
            C Next;
            int Add(int x) => x{};
            C Read(C x) => x{};
            bool Check(bool x) => x{};
            int Nest(int x) => {}x{};
            int F(int x) => x;
        }}",
        "+1".repeat(depth),
        ".Next".repeat(depth),
        "&&x".repeat(depth),
        "F(".repeat(calls),
        ")".repeat(calls)
    );
    let methods = bodies(&src);
    for (body, op, count) in [
        (&methods[0], Opcode::Binary(lignin_sem::Binary::Add), depth),
        (&methods[1], Opcode::Load, depth),
        (&methods[2], Opcode::Branch, depth + 1),
    ] {
        assert_eq!(
            body.instructions.values().filter(|i| i.op == op).count(),
            count,
            "{op:?}"
        );
    }
    let nested = &methods[3];
    let mut previous = None;
    let mut total = 0;
    for (site, instruction) in &nested.instructions {
        match &instruction.op {
            Opcode::Call { name, .. } if name == "F" => {
                if let Some(result) = previous.take() {
                    assert_eq!(instruction.inputs, [result]);
                }
                total += 1;
            }
            Opcode::CallResult => previous = Some(nested.results[site]),
            _ => {}
        }
    }
    assert_eq!(total, calls);
}

#[test]
fn joined_field_loads_keep_alternative_sources_until_a_strong_write() {
    let b = body(
        "var root = new Box(); if (flag) root.F = new A(); else root.F = new B(); var v = root.F; root.F = null; return root.F;",
    );
    let stores: Vec<_> = b
        .instructions
        .iter()
        .filter_map(|(site, i)| {
            matches!(&i.op, Opcode::Alloc { ty, .. } if ty == "A" || ty == "B")
                .then_some(b.results[site])
        })
        .collect();
    let loads: Vec<_> = b
        .instructions
        .iter()
        .filter_map(|(site, i)| (i.op == Opcode::Load).then_some(b.results[site]))
        .collect();
    assert_eq!(stores.len(), 2);
    assert_eq!(loads.len(), 2);
    for path_budget in [1, 8] {
        let r = analyze(
            &b,
            &Calls::new(),
            &FlowConfig {
                path_budget,
                ..Default::default()
            },
        );
        for &source in &stores {
            assert!(
                r.value_flow.contains(&(source, loads[0])),
                "missing {source:?} at budget {path_budget}"
            );
            assert!(!r.value_flow.contains(&(source, loads[1])));
        }
        assert_eq!(r.summary.return_null, Nullness::Null);
    }
}

#[test]
fn a_field_written_on_one_path_keeps_its_source_without_proving_an_alias() {
    for branch in ["if (flag) x.F = y;", "if (flag) {} else x.F = y;"] {
        let b = body(&format!(
            "if (x == null || y == null) return null; {branch} var z = x.F; x.F = null; return x.F;"
        ));
        let loads: Vec<_> = b
            .instructions
            .iter()
            .filter_map(|(site, i)| (i.op == Opcode::Load).then_some(b.results[site]))
            .collect();
        assert_eq!(loads.len(), 2);
        for path_budget in [1, 8] {
            let r = analyze(
                &b,
                &Calls::new(),
                &FlowConfig {
                    path_budget,
                    parameter_taint: [(1, 4)].into(),
                    ..Default::default()
                },
            );
            let source = b.parameters[1];
            assert!(r.value_flow.contains(&(source, loads[0])), "{branch}");
            assert_eq!(r.values[&loads[0]].nullness, Nullness::Maybe);
            assert_eq!(r.values[&loads[0]].taint, 4);
            assert!(!r.value_flow.contains(&(source, loads[1])));
            assert_eq!(r.values[&loads[1]].taint, 0);
            assert_eq!(r.summary.return_null, Nullness::Null);
        }
    }
}

#[test]
fn builtin_type_names_are_static_qualifiers() {
    let b = body("string.IsNullOrEmpty(x); Use(string.Empty, int.MaxValue); y.M();");
    let result = b.analyze(&Calls::new());
    assert_eq!(
        result.dereferences,
        [(call(&b, "M"), Nullness::Maybe)].into()
    );
    for (owner, name) in [("string", "Empty"), ("int", "MaxValue")] {
        assert!(result.summary.reads.contains(&AccessPath {
            root: Target::Global,
            members: vec![Member::Static {
                owner: owner.into(),
                name: name.into()
            }],
        }));
    }
}

#[test]
fn top_level_alternatives_and_lambdas_have_separate_execution_paths() {
    let code = "#if A\nFirst();\n#else\nSecond();\n#endif\nDone();\nclass C {}";
    let b = bodies(code).remove(0);
    assert!(
        b.analyze(&Calls::new())
            .reachable
            .contains(&call(&b, "Done"))
    );
    assert!(!b.cfg.dominates(call(&b, "First"), call(&b, "Second")));
    assert!(!b.cfg.dominates(call(&b, "Second"), call(&b, "First")));
    assert!(bodies("#if A\nclass C {}\n#else\nclass D {}\n#endif").is_empty());
    let tree = parse_csharp("bool ok = false; Action a = () => ok = true; a(); if (ok) Work();");
    let items = executable_bodies(FileId(1), &tree);
    assert_eq!(items.len(), 2);
    assert_eq!(items[1].parent, Some(items[0].id));
    let b = items[0].ssa();
    assert_eq!(b.cfg.closures.values().next(), Some(&items[1].id.boundary));
    assert!(
        b.analyze(&Calls::new())
            .reachable
            .contains(&call(&b, "Work"))
    );
}

#[test]
fn await_uses_the_bound_get_result_contract() {
    let mut b = body("var r = await x; r.Use();");
    let site = b
        .instructions
        .iter()
        .find(|(_, i)| i.op == Opcode::Await)
        .unwrap()
        .0;
    let target = Symbol::External("Awaiter.GetResult".into());
    b.bindings
        .symbols
        .insert(b.cfg.node_to_local[site], target.clone());
    let provider = std::collections::BTreeMap::from([(target, own())]);
    let r = b.analyze(&b.external_calls(&provider));
    assert_eq!(r.dereferences[&call(&b, "Use")], Nullness::NonNull);
    assert_eq!(r.leaks(), [*site].into());
    assert!(
        r.feasible_edges
            .contains(&(*site, b.cfg.exception_exit.unwrap()))
    );
}

#[test]
fn await_and_interpolation_preserve_dependencies_without_copying_identity() {
    let b = body("if (x == null) return null; var v = await x; v.M();");
    let r = b.analyze(&Calls::new());
    assert_eq!(r.dereferences[&call(&b, "M")], Nullness::Maybe);
    for expr in ["await x", r#"$"k={x}""#, r#"$@"{x}""#, r#"$$"""{{x}}""""#] {
        let b = body(&format!("return {expr};"));
        let r = b.analyze(&Calls::new());
        assert_eq!(r.summary.return_alias, None, "{expr}");
        assert_eq!(r.summary.taint_from, [Target::Argument(0)].into(), "{expr}");
        assert_eq!(
            r.summary.return_null,
            if expr.starts_with('$') {
                Nullness::NonNull
            } else {
                Nullness::Maybe
            },
            "{expr}"
        );
    }
    let b = body(r#"var s = $"key={x}"; if(s != null) x.M();"#);
    assert_eq!(
        b.analyze(&Calls::new()).dereferences[&call(&b, "M")],
        Nullness::Maybe
    );
    let b = body(r#"var s = $"{A(x),3}:{B(y)}"; s.M();"#);
    assert!(b.cfg.dominates(call(&b, "A"), call(&b, "B")));
    assert_eq!(
        b.analyze(&Calls::new()).dereferences[&call(&b, "M")],
        Nullness::NonNull
    );
}

#[test]
fn handlers_and_patterns_define_only_matching_bindings() {
    for code in [
        "try { Work(); } catch(E e) when (e.Accept()) { e.M(); }",
        "if (x is string s) s.M();",
        "if (!(x is string s)) return null; s.M();",
        "if (x is not string s) return null; s.M();",
        "if (x is string s && s.Accept()) s.M();",
        "if (x is {} s) s.M();",
        "if (x is { Name: string s }) s.M();",
        "if (x is Record { Child.Name: string s }) s.M();",
        "if (x is (string s, _)) s.M();",
        "if (x is [string s]) s.M();",
        "switch (x) { case string s when s.Accept(): s.M(); break; default: break; }",
        "return x switch { string s when s.Accept() => s.M(), _ => null };",
    ] {
        let b = body(code);
        let r = b.analyze(&Calls::new());
        assert_eq!(
            r.dereferences.get(&call(&b, "M")),
            Some(&Nullness::NonNull),
            "{code}"
        );
        assert!(
            r.dereferences.values().all(|n| *n == Nullness::NonNull),
            "{code}"
        );
        assert!(r.uninitialized_reads.is_empty(), "{code}");
    }
    let b = body("if (x is string s) return s; throw new E();");
    assert_eq!(
        b.analyze(&Calls::new()).summary.return_alias,
        Some(Target::Argument(0))
    );
    let b = body("try { Work(); } catch(E e) { e=null; e.M(); }");
    assert_eq!(
        b.analyze(&Calls::new()).dereferences[&call(&b, "M")],
        Nullness::Null
    );
    let b = body("if (x is var s) s.M();");
    assert_eq!(
        b.analyze(&Calls::new()).dereferences[&call(&b, "M")],
        Nullness::Maybe
    );
    let b = body("if (x is { Name: string s }) return s; throw new E();");
    let summary = b.analyze(&Calls::new()).summary;
    assert_eq!(summary.return_alias, None);
    assert_eq!(summary.return_null, Nullness::NonNull);
    assert!(summary.reads.contains(&AccessPath {
        root: Target::Argument(0),
        members: vec![Member::Field("Name".into())],
    }));
}

#[test]
fn only_invoked_or_exposed_writers_can_change_a_captured_cell() {
    for (action, reached) in [
        ("", false),
        ("Read(1);", false),
        ("a();", true),
        ("var copy = a; copy();", true),
        ("a.Invoke();", true),
        ("await Task.Run(a);", true),
        ("await Task.Run(() => { ok = true; });", true),
        ("Action b = () => Read(ok); b();", false),
        ("a = () => Read(ok); a();", false),
        ("a(); ok = false;", false),
    ] {
        let b = body(&format!(
            "bool ok = false; Action a = () => {{ ok = true; }}; {action} if (ok) x.M();"
        ));
        let r = b.analyze(&Calls::new());
        assert_eq!(
            r.dereferences.get(&call(&b, "M")),
            reached.then_some(&Nullness::Maybe),
            "{action}"
        );
    }
}

#[test]
fn local_functions_and_stored_callbacks_write_only_their_captured_cells() {
    for (action, reached) in [
        ("void Set() { ok = true; }", false),
        ("Set(); void Set() { ok = true; }", true),
        ("void Set() => ok = true; Action a = Set; a();", true),
        ("void Set() { ok = true; } Task.Run(Set);", true),
        (
            "void Set() { Forward(); } void Forward() { ok = true; } Set();",
            true,
        ),
        (
            "void Set() { ok = true; } Action a = () => Set(); a();",
            true,
        ),
        ("void Set() { if(flag) Set(); } Set();", false),
        ("void Set() { void Inner() { ok = true; } } Set();", false),
        (
            "void Set() { Inner(); void Inner() { ok = true; } } Set();",
            true,
        ),
        ("void Set(bool ok) { ok = true; } Set(false);", false),
        (
            "void Set() { var b = new Box { ok = true }; } Set();",
            false,
        ),
        (
            "{ void Set() { ok = true; } } { void Set() { Read(ok); } Set(); }",
            false,
        ),
        ("var b = new Box(); b.Run = () => ok = true; b.Run();", true),
        (
            "var b = new Box(); b.Run = () => ok = true; b.Run(); ok = false; b.Run();",
            true,
        ),
        (
            "var b = new Box(); b.Run = () => ok = true; b.Read();",
            false,
        ),
        (
            "var b = new Box(); b.Run = () => ok = true; b.Run = () => {}; b.Run();",
            false,
        ),
        ("Action a = () => ok = true; var t = (a, 1); t.a();", true),
        (
            "Action a = () => ok = true; var t = (a, 1); var other = t; other.a = () => {}; t.a();",
            true,
        ),
        (
            "Action a = () => ok = true; var t = (a, 1); var other = t; other.a = () => {}; other.a();",
            false,
        ),
        (
            "Action a = () => ok = true; var t = (fire: a, id: 1); t.Item1();",
            true,
        ),
        (
            "Action a = () => ok = true; (Action fire,int id) t = (a,1); t.fire();",
            true,
        ),
        (
            "Action a = () => ok = true; Action b = () => {}; var t = (a, b); t.b();",
            false,
        ),
        ("Action a = () => (ok, i) = (true, 2); a();", true),
        ("void Set() { ok = true; } Set(); ok = false;", false),
    ] {
        let b = body(&format!("bool ok = false; {action} if (ok) x.Use();"));
        let r = b.analyze(&Calls::new());
        assert_eq!(r.reachable.contains(&call(&b, "Use")), reached, "{action}");
    }
}

#[test]
fn delegate_parameters_have_the_same_receiver_in_cfg_and_ssa() {
    let tree = parse_csharp(
        "class C { int M(System.Action cleanup) { try { return 42; } finally { cleanup(); } } }",
    );
    let bodies = executable_bodies(FileId(1), &tree);
    let cfg = bodies[0].cfg();
    let ssa = bodies[0].ssa();
    assert_eq!(cfg.instructions, ssa.cfg.instructions);
    let invoke = call(&ssa, "Invoke");
    assert!(matches!(
        ssa.instructions[&invoke].op,
        Opcode::Call {
            is_delegate: true,
            ..
        }
    ));
    let receiver = ssa.instructions[&invoke].inputs[0];
    assert_eq!(ssa.canonical(receiver), ssa.parameters[0]);
    let facts = ssa.analyze(&Calls::new());
    assert!(
        facts
            .summary
            .invokes
            .contains(&AccessPath::new(Target::Argument(0)))
    );
}

#[test]
fn invocation_and_iteration_flags_follow_csharp_binding() {
    let b = bodies(
        "class C {
        void Run(C obj, Action action, string s, System.String t, int[,] array, Items items) {
            obj.Invoke(); action.Invoke();
            foreach(var x in s) {} foreach(var x in t) {} foreach(var x in array) {}
            foreach(var x in items) {} await foreach(var x in array) {}
        }
        void Invoke() {}
    }",
    )
    .remove(0);
    let mut calls = Vec::new();
    let mut loops = Vec::new();
    for inst in b.instructions.values() {
        match &inst.op {
            Opcode::Call { is_delegate, .. } => calls.push(*is_delegate),
            Opcode::IterationStart { indexed, .. } => loops.push(*indexed),
            _ => {}
        }
    }
    assert_eq!(calls, [false, true]);
    assert_eq!(loops, [true, true, true, false, false]);
}

#[test]
fn callback_summaries_distinguish_delegate_combinations_from_scalar_operations() {
    let b = body(r#"Log(i - 1); Log("count " + x); Log(x.Length + 1);"#);
    assert!(b.analyze(&Calls::new()).summary.invokes.is_empty());

    let b = bodies("class C { void M(Action f, Action g) { var both = f + g; both(); } }");
    assert_eq!(
        b[0].analyze(&Calls::new()).summary.invokes,
        [
            AccessPath::new(Target::Argument(0)),
            AccessPath::new(Target::Argument(1))
        ]
        .into()
    );
}

#[test]
fn detached_calls_keep_slot_numbers_without_extending_plain_reads() {
    let b = body(
        "bool ok=false; Action a=()=>{}; Action b=()=>ok=true;
         Action run=()=>{var copy=a; b();}; run(); if(ok) x.Use();",
    );
    let indirect = b
        .instructions
        .values()
        .find_map(|i| match &i.op {
            Opcode::CallbackTargets { indirect, .. } => Some(indirect),
            _ => None,
        })
        .unwrap();
    assert_eq!(indirect.len(), 1);
    assert_eq!(indirect[0].slot, 1);
    assert!(
        b.analyze(&Calls::new())
            .reachable
            .contains(&call(&b, "Use"))
    );
}

#[test]
fn callback_targets_follow_live_captures_and_multicast_values() {
    for (code, reaches) in [
        ("Action b = () => a(); b();", true),
        ("Action b = () => a.Invoke(); b.Invoke();", true),
        (
            "Action b = () => a?.Invoke(); Action c = () => b(); c();",
            true,
        ),
        ("Action b = () => a(); a = () => {}; b();", false),
        ("Action b = () => a(); a = () => b(); b();", false),
        ("Action b = () => a();", false),
        ("Action b = () => { var copy = a; }; b();", false),
        (
            "Action b = () => { Action c = () => ok = true; }; b();",
            false,
        ),
        ("Action b = () => { var copy = a; copy(); }; b();", true),
        ("Action b = () => { var f = idle + a; f(); }; b();", true),
        (
            "Action b = () => { var f = flag ? idle : a; f(); }; b();",
            true,
        ),
        ("Action b = () => { var f = a ?? idle; f(); }; b();", true),
        ("Action b = () => { var p = (idle,a); p.a(); }; b();", true),
        (
            "Action b = () => { var p = (idle,a); p.Item1(); }; b();",
            false,
        ),
        (
            "Action b = () => { var list = new[]{idle,a}; list[1](); }; b();",
            true,
        ),
        (
            "Action b = () => { Action[] list = {idle,a}; list[0](); }; b();",
            false,
        ),
        (
            "Action b = () => { var p = (a,idle); var f=p.Item1; f(); }; b();",
            true,
        ),
        ("Action b = () => { var f = idle + a; }; b();", false),
        ("var run = new Action(() => ok = true);", false),
        ("var run = new Action(() => ok = true); run();", true),
        ("Action b = () => Task.Run(a); b();", true),
        ("Action b = () => {}; b += a; b();", true),
        ("Action b = () => {}; var c = a + b; c();", true),
        ("Action b = () => {}; var c = b + a; c();", true),
        ("Action b = () => {}; b += a;", false),
        ("Action b = () => {}; b += a; b = () => {}; b();", false),
        ("Action b = () => {}; b += a; b -= a; b();", false),
        ("Action b = () => {}; b += a; b += a; b -= a; b();", true),
        (
            "Action b = () => {}; Action c = () => b(); b = a; c();",
            true,
        ),
        (
            "var box = new B { A = a }; Action b = () => box.A(); b();",
            true,
        ),
        (
            "var box = new B { A = a }; Action b = () => box.A.Invoke(); b();",
            true,
        ),
        (
            "var box = new B { A = a }; Action b = () => box.A(); box.A = () => {}; b();",
            false,
        ),
        (
            "var box = new B { A = a }; Action b = () => box.Other(); b();",
            false,
        ),
        ("var box = new B { A = a }; box.Read(); box.A();", true),
        (
            "var box = new B { A = a }; box.Read(); box.A = () => {}; box.A();",
            false,
        ),
        ("var box = new B { A = a }; box.Read(); box.Other();", false),
        ("void Run() => a(); Run();", true),
    ] {
        let b = body(&format!(
            "bool ok = false; Action a = () => ok = true; Action idle = () => {{}}; {code} if (ok) x.Use();"
        ));
        let r = b.analyze(&Calls::new());
        assert_eq!(r.reachable.contains(&call(&b, "Use")), reaches, "{code}");
    }
}

#[test]
fn indexed_callbacks_respect_element_selection_and_iteration() {
    for (code, reaches) in [
        ("Action[] jobs = { a }; jobs[0]();", true),
        ("var jobs = new Action[] { a }; jobs[0]();", true),
        ("Action[] jobs = [a]; jobs[0]();", true),
        ("Action[,] jobs = {{a, () => {}}}; jobs[0,0]();", true),
        ("Action[,] jobs = {{a, () => {}}}; jobs[0,1]();", false),
        ("Action[] jobs = { a, () => {} }; jobs[1]();", false),
        ("Action[] jobs = { a, () => {} }; jobs[i]();", true),
        (
            "Action[] jobs = { a }; jobs[0] = () => {}; jobs[0]();",
            false,
        ),
        ("var jobs = new Action[1]; jobs[i] = a; jobs[0]();", true),
        (
            "Action[] jobs = { a }; Action run = () => jobs[0](); run();",
            true,
        ),
        ("foreach (var job in new[] {a}) job();", true),
        (
            "var jobs = new[] {a}; Action run = () => {foreach (var job in jobs) job();}; run();",
            true,
        ),
        ("foreach (var job in new[] {a}) Read(0);", false),
        ("Action[] jobs = { a };", false),
        ("var jobs = new Action[] { a };", false),
    ] {
        let b = body(&format!(
            "bool ok = false; Action a = () => ok = true; {code} if (ok) x.Use();"
        ));
        let r = b.analyze(&Calls::new());
        assert_eq!(r.reachable.contains(&call(&b, "Use")), reaches, "{code}");
    }
}

#[test]
fn callback_member_effects_follow_the_current_capture_and_preserve_sibling_fields() {
    for (action, expected) in [
        ("", Nullness::NonNull),
        ("clear();", Nullness::Maybe),
        ("clear(); alias.Text = new A();", Nullness::NonNull),
        ("box = new Box(); clear();", Nullness::NonNull),
    ] {
        let b = body(&format!(
            "var box = new Box(); var alias = box;
            box.Text = new A(); box.Other = new A(); Action clear = () => box.Text = null;
            {action} alias.Other.Safe(); alias.Text.Use();"
        ));
        let r = b.analyze(&Calls::new());
        assert_eq!(
            r.dereferences[&call(&b, "Safe")],
            Nullness::NonNull,
            "{action}"
        );
        assert_eq!(r.dereferences[&call(&b, "Use")], expected, "{action}");
    }
    let b = body(
        "var box = new Box(); box.Child = new B(); box.Child.Flag = false;
        Action set = () => box.Child.Flag = true; set(); if (box.Child.Flag) x.Use();",
    );
    assert!(
        b.analyze(&Calls::new())
            .reachable
            .contains(&call(&b, "Use"))
    );
    for (field, target) in [
        ("bool ok;", "ok"),
        ("bool ok;", "this.ok"),
        ("static bool ok;", "ok"),
    ] {
        let b = bodies(&format!(
            "class C {{ {field} void M(object x) {{
            ok = false; Action set = () => {target} = true; set(); if (ok) x.Use();
        }} }}"
        ))
        .remove(0);
        assert!(
            b.analyze(&Calls::new())
                .reachable
                .contains(&call(&b, "Use")),
            "{field} {target}"
        );
    }
}

#[test]
fn callback_targets_distinguish_fields_from_method_receivers() {
    for action in [
        "Run = () => ok = true; Run();",
        "this.Run = () => ok = true; Run();",
        "Run = () => ok = true; this.Run();",
    ] {
        let b = bodies(&format!(
            "class C {{ Action Run; void M(object x) {{
            bool ok = false; {action} if(ok) x.Use();
        }} }}"
        ))
        .remove(0);
        assert!(
            b.analyze(&Calls::new())
                .reachable
                .contains(&call(&b, "Use")),
            "{action}"
        );
    }
    let b = body(
        "bool ok = false; Action run = () => ok = true;
        try { Work(run); } catch (Exception ex) { ex.ToString(); }",
    );
    let receiver = b.instructions[&call(&b, "ToString")].inputs[0];
    let caught = b
        .instructions
        .iter()
        .find(|(_, i)| i.op == Opcode::CaughtException)
        .unwrap()
        .0;
    assert_eq!(b.canonical(receiver), b.results[caught]);
}

#[test]
fn captured_tuple_writes_invalidate_the_named_element_only() {
    let b = body(
        "var pair = (ok: false, other: false); Action a = () => pair.ok = true;
        a(); if (pair.other) y.Unrelated(); if (pair.Item1) x.Use();",
    );
    let r = b.analyze(&Calls::new());
    assert!(!r.reachable.contains(&call(&b, "Unrelated")));
    assert!(r.reachable.contains(&call(&b, "Use")));
}

#[test]
fn nested_callback_calls_can_mutate_their_receiver() {
    let b = body(
        "var root = new Box(); root.Child = new B(); root.Other = new A();
        root.Child.Enabled = false; Action run = () => root.Child.Enable();
        run(); root.Other.Safe(); if (root.Child.Enabled) x.Use();",
    );
    let r = b.analyze(&Calls::new());
    assert_eq!(r.dereferences[&call(&b, "Safe")], Nullness::NonNull);
    assert!(r.reachable.contains(&call(&b, "Use")));
}

#[test]
fn deconstruction_saves_addresses_and_all_values_before_writes() {
    for (code, expected) in [
        (
            "x = null; y = new A(); (x, y) = (y, x); return y;",
            Nullness::Null,
        ),
        (
            "x = new A(); (x,i) = ((object)null,1); return x;",
            Nullness::Null,
        ),
        (
            "var (a, (_, z)) = (null, (1, new A())); return z;",
            Nullness::NonNull,
        ),
        (
            "(object a, var z) = (new A(), null); return z;",
            Nullness::Null,
        ),
        (
            "var t = (first: new A(), second: (1, null)); (x, (_,y)) = t; return y;",
            Nullness::Null,
        ),
        (
            "var b = new B(); var old = b; (b,b.F) = (new B(), null); return old.F;",
            Nullness::Null,
        ),
        (
            "x = new A(); try { (x, y) = (null, Fail()); } catch { return x; } throw y;",
            Nullness::NonNull,
        ),
    ] {
        let b = body(code);
        assert_eq!(
            b.analyze(&Calls::new()).summary.return_null,
            expected,
            "{code}"
        );
    }
    let b = body("(A().F, B()[I()]) = (C1(), C2());");
    for [first, second] in [["A", "B"], ["B", "I"], ["I", "C1"], ["C1", "C2"]] {
        assert!(b.cfg.dominates(call(&b, first), call(&b, second)));
    }
}

#[test]
fn managed_references_share_storage_and_rebinding_preserves_other_aliases() {
    for (code, expected) in [
        (
            "x = new A(); ref object r = ref x; r = null; return x;",
            Nullness::Null,
        ),
        (
            "x = null; ref object r = ref x; x = new A(); return r;",
            Nullness::NonNull,
        ),
        (
            "x = new A(); ref object r = ref x; var v = r; r = null; return v;",
            Nullness::NonNull,
        ),
        (
            "x = new A(); ref object r = ref x; ref object s = ref r; r = ref y; s = null; return x;",
            Nullness::Null,
        ),
        (
            "x = new A(); ref object r = ref x; r = ref y; r = null; return x;",
            Nullness::NonNull,
        ),
        (
            "x = new A(); ref object r = ref x; if(flag) r = ref y; r = null; return x;",
            Nullness::Maybe,
        ),
        (
            "x = new A(); ref object r = ref x; if(flag) r = ref y; r = null; if(flag) return x; throw y;",
            Nullness::NonNull,
        ),
        (
            "x = new A(); ref object r = ref (flag ? ref x : ref y); r = null; return x;",
            Nullness::Maybe,
        ),
        (
            "x = null; { ref object r = ref x; r = new A(); } { object r = null; } return x;",
            Nullness::NonNull,
        ),
        (
            "var obj = new A(); ref object r = ref obj.X; var old = obj; obj = new A(); r = null; return old.X;",
            Nullness::Null,
        ),
        (
            "var a = new object[2]; int n = 0; ref object r = ref a[n++]; r = null; return a[0];",
            Nullness::Null,
        ),
        (
            "x = new A(); ref object r = ref x; (r, y) = (null, x); return y;",
            Nullness::NonNull,
        ),
        (
            "x = new A(); ref object r = ref x; Clear(out r); return x;",
            Nullness::Maybe,
        ),
    ] {
        let b = body(code);
        assert_eq!(
            b.analyze(&Calls::new()).summary.return_null,
            expected,
            "{code}"
        );
    }
    let b = body("bool ok = false; ref bool v = ref ok; v = true; if (ok) x.Use();");
    assert!(
        b.analyze(&Calls::new())
            .reachable
            .contains(&call(&b, "Use"))
    );
    let b =
        bodies("class C { object f; object M() { ref object r = ref f; r = null; return f; } }")
            .remove(0);
    assert_eq!(b.analyze(&Calls::new()).summary.return_null, Nullness::Null);
}

#[test]
fn string_keyword_guards_refine_only_the_false_path() {
    for name in ["IsNullOrEmpty", "IsNullOrWhiteSpace"] {
        let b = body(&format!("if(string.{name}(x)) return x; x.Use();"));
        assert_eq!(
            b.analyze(&Calls::new()).dereferences[&call(&b, "Use")],
            Nullness::NonNull
        );
        let alternate = Calls::from([(call(&b, name), FunctionSummary::default())]);
        assert_eq!(
            b.analyze(&alternate).dereferences[&call(&b, "Use")],
            Nullness::Maybe
        );
        let b = body(&format!("if(Other.{name}(x)) return x; x.Use();"));
        assert_eq!(
            b.analyze(&Calls::new()).dereferences[&call(&b, "Use")],
            Nullness::Maybe
        );
    }
}

#[test]
fn lifted_ordering_is_false_on_the_null_conditional_path() {
    for comparison in ["x?.Length > 0", "0 < x?.Length", "x?.Length <= 10"] {
        let b = body(&format!("if ({comparison}) x.Use();"));
        assert_eq!(
            b.analyze(&Calls::new()).dereferences[&call(&b, "Use")],
            Nullness::NonNull
        );
    }
    let b = body("if (x?.Length != 0) x.Use();");
    assert_eq!(
        b.analyze(&Calls::new()).dereferences[&call(&b, "Use")],
        Nullness::Maybe
    );
}

#[test]
fn implicit_entry_failures_reach_handlers_without_running_cleanup() {
    for (code, enter, leave) in [
        (
            "try { lock (x) { x = null; } } catch (ArgumentNullException) { x.Fail(); }",
            "lock",
            "exit",
        ),
        (
            "object[] a = x == null ? null : new object[] { x };
          try { foreach (var item in a) {} } catch (NullReferenceException) { x.Fail(); }",
            "iteration",
            "end",
        ),
    ] {
        let b = body(code);
        let r = b.analyze(&Calls::new());
        assert_eq!(r.dereferences[&call(&b, "Fail")], Nullness::Null, "{code}");
        let start = b
            .instructions
            .iter()
            .find(|(_, i)| matches!(i.op, Opcode::MonitorEnter | Opcode::IterationStart { .. }))
            .expect(enter)
            .0;
        let end = b
            .instructions
            .iter()
            .find(|(_, i)| matches!(i.op, Opcode::MonitorExit | Opcode::IterationEnd { .. }))
            .expect(leave)
            .0;
        assert!(b.cfg.dominates(*start, *end));
        assert!(!b.cfg.dominates(*end, call(&b, "Fail")));
    }
    for code in [
        "lock (null) { x.Fail(); }",
        "foreach(var item in null) { x.Fail(); }",
    ] {
        let b = body(code);
        let r = b.analyze(&Calls::new());
        assert!(r.summary.never_returns);
        assert!(!r.reachable.contains(&call(&b, "Fail")));
        assert!(!b.instructions.iter().any(|(n, i)| matches!(
            i.op,
            Opcode::MonitorExit | Opcode::IterationEnd { .. }
        ) && r.reachable.contains(n)));
    }
}

#[test]
fn implicit_cleanups_survive_jumps_and_do_not_own_user_resources() {
    let b = body("lock (Gate()) { if(flag) return x; Work(); }");
    let gate = call(&b, "Gate");
    let r = b.analyze(&Calls::new());
    let exits: Vec<_> = b
        .instructions
        .iter()
        .filter(|(n, i)| i.op == Opcode::MonitorExit && r.reachable.contains(n))
        .collect();
    assert_eq!(exits.len(), 3);
    for (_, exit) in exits {
        assert_eq!(b.canonical(exit.inputs[0]), b.results[&gate]);
    }
    let b = body("await foreach(var v in Items()) { if(flag) continue; if(i>0) break; return v; }");
    let r = b.analyze(&Calls::new());
    assert_eq!(
        b.instructions
            .values()
            .filter(|i| matches!(&i.op, Opcode::Call { name, .. } if name=="Items"))
            .count(),
        1
    );
    assert!(r.obligations.is_empty());
    assert!(r.transitions.iter().all(|t| t.event.name == "escape"));
    assert!(r.uninitialized_reads.is_empty());
    assert!(b.instructions.iter().any(|(n, i)| matches!(
        i.op,
        Opcode::IterationEnd { asynchronous: true }
    ) && r.reachable.contains(n)));
    let b = bodies("class C{void M(int[] a){if(a==null)return; foreach(var x in a){}}}").remove(0);
    assert!(b.analyze(&Calls::new()).summary.no_throw);
}

#[test]
fn shared_cleanup_releases_only_the_allocations_selected_when_owned() {
    let check = |code: &str, expected: &[usize]| {
        let b = body(code);
        let sites: Vec<_> = b
            .instructions
            .iter()
            .filter_map(|(&id, inst)| {
                matches!(&inst.op, Opcode::Alloc { ty, .. } if ty == "R").then_some(id)
            })
            .collect();
        let calls: Calls = sites.iter().map(|&id| (id, own())).collect();
        for path_budget in [1, 2, 8] {
            let result = analyze(
                &b,
                &calls,
                &FlowConfig {
                    path_budget,
                    ..Default::default()
                },
            );
            let wanted: BTreeSet<_> = expected.iter().map(|&index| sites[index]).collect();
            assert_eq!(result.leaks(), wanted, "budget {path_budget} in {code}");
        }
    };
    for count in [2, 9, 20] {
        let branches = (1..count)
            .map(|i| format!("if (i=={i}) r = new R(); else "))
            .collect::<String>();
        check(
            &format!("R r; {branches} r = new R(); using(r) {{ Work(); }}"),
            &[],
        );
        check(
            &format!(
                "R r; if(flag) {{r = new R(); return x;}} {branches} r = new R(); using(r) {{}}"
            ),
            &[0],
        );
    }
    check(
        "var a = new R(); var b = new R(); var c = flag ? a : b; using(c) {}",
        &[0, 1],
    );
    check(
        "var a = new R(); var b = flag ? a : null; using(b) {}",
        &[0],
    );
    check(
        "R r; try { r = new R(); } catch { r = new R(); } using (r) { Work(); }",
        &[],
    );
    check(
        "R r; if(flag) r = new R(); else r = new R(); if(i>0) return x; using(r) {}",
        &[0, 1],
    );
}

#[test]
fn release_guarantees_follow_the_call_continuation() {
    let summarize = |code: &str| {
        let b = body(code);
        b.analyze(&Calls::from([(call(&b, "Free"), release())]))
            .summary
    };
    let normal = summarize("if (flag) throw new E(); x.Free();");
    let thrown = summarize("if (flag) { x.Free(); throw y; }");
    let always_throws = summarize("x.Free(); throw y;");
    let parameter = Target::Argument(0);
    assert_eq!(normal.releases_on_return, [parameter].into());
    assert!(normal.releases_on_throw.is_empty());
    assert!(thrown.releases_on_return.is_empty());
    assert_eq!(thrown.releases_on_throw, [parameter].into());
    assert!(always_throws.never_returns);
    assert_eq!(always_throws.releases_on_throw, [parameter].into());
    for (code, summary, leak) in [
        ("Close(r);", &normal, true),
        ("try { Close(r); } catch { r.Free(); }", &normal, false),
        ("Close(r); r.Free();", &thrown, false),
        ("try { Close(r); } catch { r.Free(); }", &thrown, true),
        ("Close(r);", &always_throws, false),
    ] {
        let b = body(&format!("var r = Make(); {code}"));
        let mut calls = Calls::from([
            (call(&b, "Make"), own()),
            (call(&b, "Close"), summary.clone()),
        ]);
        if code.contains("Free") {
            calls.insert(call(&b, "Free"), release());
        }
        assert_eq!(!b.analyze(&calls).leaks().is_empty(), leak, "{code}");
    }
}

#[test]
fn a_null_receiver_can_prevent_the_callee_from_releasing_an_argument() {
    let resource = Target::Argument(0);
    for (guard, leak, can_dispatch) in [
        ("", true, true),
        ("x = null;", true, false),
        ("if (x == null) return null;", false, true),
    ] {
        let b = body(&format!("{guard} var r = Make(); x.Close(r); r.Free();"));
        let make = call(&b, "Make");
        for close in [
            FunctionSummary {
                releases_on_throw: [resource].into(),
                ..Default::default()
            },
            FunctionSummary {
                releases: [resource].into(),
                ..Default::default()
            },
        ] {
            let calls = Calls::from([
                (make, own()),
                (call(&b, "Close"), close),
                (call(&b, "Free"), release()),
            ]);
            let result = b.analyze(&calls);
            assert_eq!(result.leaks().contains(&make), leak, "{guard}");
            assert_eq!(
                result
                    .transitions
                    .iter()
                    .any(|t| t.site == call(&b, "Close")),
                can_dispatch,
                "{guard}"
            );
        }
    }
}

#[test]
fn scalar_and_memory_ssa_keep_only_live_merges() {
    let b = body("var v=x; if(flag){v=y; x.F=1;} else {x.F=2;} Use(v,x.F);");
    assert_eq!(b.signature.owner, "C");
    assert_eq!(b.signature.parameters.len(), 4);
    let phis: Vec<_> = b.phis.values().flatten().collect();
    assert_eq!(phis.len(), 2, "{phis:?}");
    assert!(phis.iter().any(|p| p.slot == Slot::Memory));
    assert!(
        phis.iter()
            .any(|p| matches!(&p.slot,Slot::Local(v) if v.name=="v"))
    );
    for phi in phis {
        assert_eq!(phi.incoming.len(), 2);
        for (&pred, arg) in &phi.incoming {
            assert!(
                b.uses[arg]
                    .iter()
                    .any(|u| u.predecessor == Some(pred) && u.result == phi.result)
            );
        }
        assert!(b.uses.contains_key(&phi.result));
    }
}

#[test]
fn symbolic_conditions_and_aliases_observe_the_current_value() {
    use Nullness::*;
    for (code, expected) in [
        ("bool ok=x!=null; if(ok)x.M();", NonNull),
        ("bool ok=x!=null; x=y; if(ok)x.M();", Maybe),
        ("if(x is null)return null; x.M();", NonNull),
        ("bool ok=x==null; if(!ok)x.M();", NonNull),
        ("var z=x; z.F=new D(); x.F.M();", NonNull),
        ("if(x==y){ x.F=new D(); y.F.M(); }", NonNull),
        ("var z=x; z.F.G=new D(); x.F.G.M();", NonNull),
        ("var z=x; z[0]=new D(); z[1]=null; x[0].M();", NonNull),
        ("var z=x; z[0]=new D(); z[i]=null; x[0].M();", Maybe),
        ("x.F=new D(); Unknown(y); x.F.M();", NonNull),
        ("x.F=new D(); Unknown(x); x.F.M();", Maybe),
        ("var z=flag ? new D() : null; if(flag)z.M();", NonNull),
        ("var z=x ?? new D(); z.M();", NonNull),
        ("var z=new D { F=new D() }; z.F.M();", NonNull),
    ] {
        let b = body(code);
        let result = b.analyze(&Calls::new());
        assert_eq!(
            result.dereferences.get(&call(&b, "M")),
            Some(&expected),
            "{code} {:?}",
            b.instructions
        );
    }
}

#[test]
fn out_and_input_contracts_refine_only_the_conditioned_path() {
    let methods = bodies(
        r#"
        class C {
            bool Try(bool ok, out object v) {
                if (ok) { v = new D(); return true; }
                v = null;
                return false;
            }
            bool Valid(object v) => v != null;
            void Guard(object v) { if (v == null) throw new E(); }
            object Select(bool b) { if (b) return new D(); return null; }
        }
        "#,
    );
    let summaries: Vec<_> = methods
        .iter()
        .map(|b| b.analyze(&Calls::new()).summary)
        .collect();
    assert_eq!(methods[0].signature.parameters[1].mode, ArgumentMode::Out);
    assert!(
        summaries[0].conditions.contains(&Conditional {
            condition: Target::Result,
            truth: true,
            subject: Target::Argument(1),
            nullness: Nullness::NonNull
        }),
        "{:?}",
        summaries[0]
    );
    assert!(summaries[2].throws_if_null.contains(&Target::Argument(0)));
    for (code, name, index) in [
        ("if(Try(flag,out var v))v.M();", "Try", 0),
        ("bool b=Valid(x); if(b)x.M();", "Valid", 1),
        ("Guard(x); x.M();", "Guard", 2),
        ("var v=Select(flag); if(flag)v.M();", "Select", 3),
    ] {
        let b = body(code);
        let r = b.analyze(&Calls::from([(call(&b, name), summaries[index].clone())]));
        assert_eq!(
            r.dereferences.get(&call(&b, "M")),
            Some(&Nullness::NonNull),
            "{code} {:?}",
            summaries[index]
        );
    }
}

#[test]
fn correlated_lifetimes_and_saved_cleanup_operands() {
    for (code, count) in [
        ("R r=null; if(flag)r=Open(); if(flag)r.Free();", 0),
        ("R r=null; if(i!=5)r=Open(); if(5!=i)r.Free();", 0),
        ("R r=null; if(i!=5)r=Open(); i=5; if(i!=5)r.Free();", 1),
        (
            "R r=null; if(flag)r=Open(); flag=false; if(flag)r.Free();",
            1,
        ),
        ("var r=Open(); using(r){r=Open();}", 1),
        ("var r=Open(); try{return r;}finally{throw x;}", 1),
        ("var r=Open(); try{return r;}finally{r=null;}", 0),
    ] {
        let b = body(code);
        let calls = b
            .instructions
            .iter()
            .filter_map(|(&n, i)| match &i.op {
                Opcode::Call { name, .. } if name == "Open" => Some((n, own())),
                Opcode::Call { name, .. } if name == "Free" => Some((n, release())),
                _ => None,
            })
            .collect();
        let r = b.analyze(&calls);
        assert_eq!(r.leaks().len(), count, "{code} {:?}", r.transitions);
    }
}

#[test]
fn integer_constraints_taint_initialization_and_loop_widening() {
    let b = body("int z; if(i>=2 && i<7) Use(i+1,z); while(flag){i++;} return i;");
    let config = FlowConfig {
        parameter_taint: [(3, 4)].into(),
        ..Default::default()
    };
    let r = analyze(&b, &Calls::new(), &config);
    let arg = &r.operands[&(call(&b, "Use"), 0)];
    assert_eq!(arg.range, Interval { min: 3, max: 7 });
    assert_eq!(arg.taint, 4);
    assert!(!r.uninitialized_reads.is_empty());
    assert!(!r.merged_at.is_empty());
}

#[test]
fn custom_machine_tracks_bound_field_store_and_receiver_event() {
    let mut b = body("var t=Create(); t.Ready=true; t.Start();");
    let field = b
        .instructions
        .iter()
        .find(|(_, i)| matches!(&i.op, Opcode::FieldAddr(_)))
        .unwrap()
        .0;
    let symbol = Symbol::External("sample:field:1".into());
    b.bindings
        .symbols
        .insert(b.cfg.node_to_local[field], symbol.clone());
    let mut machine = StateMachine {
        initial: "new".into(),
        strict: true,
        ..Default::default()
    };
    machine.transition("new", "enable", "enabled");
    machine.transition("enabled", "begin", "running");
    let mut cfg = FlowConfig::default();
    cfg.machines.insert("task".into(), machine);
    cfg.store_events.insert(
        Member::Bound(symbol),
        vec![StoreEvent {
            value: Some(lignin_sem::Constant::Bool(true)),
            event: Event::new("task", "enable"),
        }],
    );
    let start = FunctionSummary {
        events: [CallEvent {
            target: Target::Receiver,
            event: Event::new("task", "begin"),
            on_attempt: false,
        }]
        .into(),
        ..Default::default()
    };
    let calls = Calls::from([(call(&b, "Start"), start)]);
    let r = analyze(&b, &calls, &cfg);
    assert!(r.violations.is_empty());
    assert!(r.transitions.iter().any(|t| t.state == "running"));
    cfg.store_events.clear();
    assert_eq!(analyze(&b, &calls, &cfg).violations.len(), 1);
}

#[test]
fn ordered_machine_events_cross_a_wrapper_and_conditional_effects_stay_local() {
    let mut machine = StateMachine {
        initial: "idle".into(),
        strict: true,
        ..Default::default()
    };
    machine.transition("idle", "reserve", "reserved");
    machine.transition("reserved", "commit", "ready");
    machine.transition("ready", "use", "done");
    let mut cfg = FlowConfig::default();
    cfg.machines.insert("phase".into(), machine);
    let effect = |name: &str| FunctionSummary {
        events: vec![CallEvent {
            target: Target::Receiver,
            event: Event::new("phase", name),
            on_attempt: false,
        }],
        ..Default::default()
    };
    let wrapper = body("x.A(); x.B();");
    let calls = Calls::from([
        (call(&wrapper, "A"), effect("reserve")),
        (call(&wrapper, "B"), effect("commit")),
    ]);
    let summary = analyze(&wrapper, &calls, &cfg).summary;
    assert_eq!(
        summary
            .events
            .iter()
            .map(|e| e.event.name.as_str())
            .collect::<Vec<_>>(),
        ["reserve", "commit"]
    );
    let caller = body("Prepare(x); x.Use();");
    let calls = Calls::from([
        (call(&caller, "Prepare"), summary),
        (call(&caller, "Use"), effect("use")),
    ]);
    let result = analyze(&caller, &calls, &cfg);
    assert!(result.violations.is_empty());
    assert!(result.transitions.iter().any(|e| e.state == "done"));
    let conditional = body("if(flag)x.A();");
    let calls = Calls::from([(call(&conditional, "A"), effect("reserve"))]);
    assert!(
        analyze(&conditional, &calls, &cfg)
            .summary
            .events
            .is_empty()
    );
}

#[test]
fn diagnostic_continuations_keep_guards_and_do_not_change_execution() {
    for (code, expected) in [
        ("if(x==null)return; if(x==null)x.Use();", 0),
        ("x.Use(); if(x==null)x.Use();", 2),
        ("x=null; x.Use(); y.Use();", 2),
        ("x=null; x.Use(); if(x!=null)y.Use();", 1),
    ] {
        let b = body(code);
        let executable = b.analyze(&Calls::new());
        let diagnostic = analyze_null_diagnostics(&b, &Calls::new(), &FlowConfig::default());
        assert_eq!(diagnostic.dereferences.len(), expected, "{code}");
        assert!(diagnostic.reachable.contains(&b.cfg.normal_exit));
        if code.starts_with("x=null;") {
            assert!(executable.summary.never_returns);
            assert!(!diagnostic.summary.never_returns);
        }
        assert_eq!(executable, b.analyze(&Calls::new()));
    }
}

#[test]
fn only_externally_reachable_containers_transfer_owned_handles() {
    for (code, strict, leaks) in [
        ("var a=new[]{Open()};", false, true),
        (
            "var a=new[]{Open()}; var b=a; b[0].Dispose();",
            false,
            false,
        ),
        ("var a=new[]{Open()}; a[0]=null; return a;", false, true),
        ("var a=new[]{Open()}; return a;", true, false),
        ("var a=new Box(); a.Item=Open();", false, true),
        (
            "var a=new Box(); a.Item=Open(); this.Field=a;",
            false,
            false,
        ),
        ("var a=new Box(); a.Item=Open(); this.Field=a;", true, true),
        (
            "var a=new Box(); a.Next=a; a.Item=Open(); return a;",
            true,
            false,
        ),
        (
            "var a=new Box(); this.Field=a; a.Item=Open();",
            false,
            false,
        ),
        (
            "var a=new Box(); var b=new Box(); b.Item=Open(); a.Next=b; return a;",
            false,
            false,
        ),
        (
            "var a=new[]{Open()}; try { return a; } finally { throw x; }",
            false,
            true,
        ),
    ] {
        let b = body(code);
        let mut calls = Calls::from([(call(&b, "Open"), own())]);
        if code.contains("Dispose") {
            calls.insert(call(&b, "Dispose"), release());
        }
        let r = analyze(
            &b,
            &calls,
            &FlowConfig {
                transfer_on_store: !strict,
                ..Default::default()
            },
        );
        assert_eq!(!r.leaks().is_empty(), leaks, "{code}: {:?}", r.transitions);
        assert!(r.returned_allocations.is_empty(), "{code}");
    }
}

#[test]
fn only_a_live_direct_result_is_a_factory() {
    for (code, delivers) in [
        ("return Open();", true),
        ("var x=Open(); this.Saved=x; return x;", false),
        ("using var x=Open(); return x;", false),
        ("try { return Open(); } finally { throw y; }", false),
    ] {
        let b = body(code);
        let site = call(&b, "Open");
        let flow = b.analyze(&Calls::from([(site, own())]));
        assert_eq!(
            flow.returned_allocations.contains(&site),
            delivers,
            "{code}"
        );
    }
}

#[test]
fn explicit_ownership_sinks_capture_transitive_contents_only_on_success() {
    let b = body("var a=new[]{Open()}; Sink(a);");
    for (captures, no_throw, leaks) in [
        (true, true, false),
        (true, false, true),
        (false, true, true),
    ] {
        let mut sink = FunctionSummary {
            unknown_effects: true,
            no_throw,
            ..Default::default()
        };
        if captures {
            sink.captures.insert(Target::Argument(0));
        }
        let calls = Calls::from([(call(&b, "Open"), own()), (call(&b, "Sink"), sink)]);
        let result = b.analyze(&calls);
        assert_eq!(!result.leaks().is_empty(), leaks, "{captures} {no_throw}");
        if captures && !no_throw {
            assert!(
                result
                    .obligations
                    .iter()
                    .all(|o| Some(o.exit) == b.cfg.exception_exit)
            );
        }
    }
}

#[test]
fn bound_ownership_composes_with_the_implementation_and_its_continuations() {
    let preliminary = body("var r = new R(); Check(); r.Free();");
    let alloc = preliminary
        .instructions
        .iter()
        .find_map(|(&id, inst)| matches!(inst.op, Opcode::Alloc { .. }).then_some(id))
        .unwrap();
    let free = call(&preliminary, "Free");
    let check = call(&preliminary, "Check");
    let mut bindings = preliminary.bindings;
    bindings
        .ownership
        .entry(preliminary.cfg.node_to_local[&alloc])
        .or_default()
        .returns_owned = true;
    bindings
        .ownership
        .entry(preliminary.cfg.node_to_local[&free])
        .or_default()
        .releases
        .insert(Target::Receiver);
    let b = SsaBody::build(preliminary.cfg, preliminary.signature, bindings);
    let safe = FunctionSummary {
        no_throw: true,
        ..Default::default()
    };
    let mut calls = Calls::from([(alloc, safe.clone()), (check, safe.clone()), (free, safe)]);
    let result = b.analyze(&calls);
    assert!(result.leaks().is_empty());
    assert!(result.summary.no_throw);
    assert!(
        result
            .transitions
            .iter()
            .any(|e| e.site == free && e.state == "released")
    );
    calls.remove(&check);
    assert!(b.analyze(&calls).leaks().contains(&alloc));
    calls.get_mut(&alloc).unwrap().never_returns = true;
    assert!(!b.analyze(&calls).reachable.contains(&free));
}

#[test]
fn a_null_only_path_carries_no_argument_obligation() {
    for (code, guaranteed) in [
        ("if (x is not null) x.Free();", true),
        ("if (x == null) return null; x.Free();", true),
        ("if (x != null && flag) x.Free();", false),
        ("if (y == null) return null; x.Free();", false),
        ("if (x != null) return null; x.Free();", false),
    ] {
        let b = body(code);
        let s = b
            .analyze(&Calls::from([(call(&b, "Free"), release())]))
            .summary;
        let arg = Target::Argument(0);
        assert_eq!(
            s.releases.contains(&arg) || s.releases_on_return.contains(&arg),
            guaranteed,
            "{code}"
        );
    }
}

#[test]
fn nullable_value_receivers_have_storage_independent_of_their_payload() {
    for ty in ["var", "int?", "System.Nullable<int>"] {
        let b = bodies(&format!(
            r#"
            class C {{
                void M(int?[] items) {{
                    foreach ({ty} x in items) {{
                        x.ToString();
                        if (!x.HasValue) {{
                            if (x != null) Impossible();
                            x.GetType();
                            AfterBox();
                        }} else {{
                            var item = x.Value;
                            if (x == null) Contradiction();
                            Present();
                        }}
                    }}
                }}
            }}"#
        ))
        .remove(0);
        let r = b.analyze(&Calls::new());
        assert_eq!(
            r.dereferences[&call(&b, "ToString")],
            Nullness::NonNull,
            "{ty}"
        );
        assert_eq!(r.dereferences[&call(&b, "GetType")], Nullness::Null, "{ty}");
        for name in ["Impossible", "AfterBox", "Contradiction"] {
            assert!(!r.reachable.contains(&call(&b, name)), "{ty} {name}");
        }
        assert!(r.reachable.contains(&call(&b, "Present")), "{ty}");
        for (site, inst) in &b.instructions {
            if inst.op == Opcode::Load {
                assert_eq!(r.dereferences[site], Nullness::NonNull, "{ty}");
                assert!(
                    !r.feasible_edges
                        .contains(&(*site, b.cfg.exception_exit.unwrap())),
                    "{ty}"
                );
            }
        }
    }
}

#[test]
fn empty_value_unwrap_throws_even_in_the_null_diagnostic_query() {
    let b =
        bodies("class C { void M(int? x) { if (x.HasValue) return; var y = x.Value; After(); } }")
            .remove(0);
    for r in [
        b.analyze(&Calls::new()),
        analyze_null_diagnostics(&b, &Calls::new(), &FlowConfig::default()),
    ] {
        assert!(!r.reachable.contains(&call(&b, "After")));
        assert!(r.reachable.contains(&b.cfg.exception_exit.unwrap()));
        assert_eq!(r.dereferences.len(), 2);
        assert!(r.dereferences.values().all(|n| *n == Nullness::NonNull));
    }
}

#[test]
fn members_named_like_optional_properties_keep_their_declared_semantics() {
    let b = bodies("class Box { public bool HasValue; public string Value; void M(Box x) { if (x.HasValue) x.Value.ToString(); } }").remove(0);
    let r = b.analyze(&Calls::new());
    assert_eq!(r.dereferences[&call(&b, "ToString")], Nullness::Maybe);
    assert_eq!(
        r.dereferences
            .values()
            .filter(|n| **n == Nullness::Maybe)
            .count(),
        2
    );
}

#[test]
fn assigned_and_merged_slots_keep_their_declared_receiver_types() {
    for decl in ["", "int? y = x;", "var y = x;"] {
        let target = if decl.is_empty() { "x" } else { "y" };
        let b = bodies(&format!(
            r#"
            class C {{
                void M(int? x, bool b) {{
                    {decl}
                    if (b) {target} = null;
                    {target}.ToString();
                    {target} = null;
                    {target}.GetHashCode();
                    {target}.GetType();
                }}
            }}"#
        ))
        .remove(0);
        let r = b.analyze(&Calls::new());
        for name in ["ToString", "GetHashCode"] {
            let site = call(&b, name);
            assert_eq!(
                b.type_name(b.instructions[&site].inputs[0]),
                Some("int?"),
                "{decl}"
            );
            assert_eq!(r.dereferences[&site], Nullness::NonNull);
        }
        assert_eq!(r.dereferences[&call(&b, "GetType")], Nullness::Null);
    }
}

#[test]
fn empty_optional_construction_and_indexed_elements_keep_the_static_type() {
    for decl in [
        "var x = new int?();",
        "var x = new System.Nullable<int>();",
        "int? x = new();",
        "var x = default(int?);",
        "int? x = default;",
    ] {
        let b = bodies(&format!(
            "class C {{void M() {{ {decl} x.ToString(); if (x.HasValue) Never(); x.GetType(); }} }}"
        ))
        .remove(0);
        let r = b.analyze(&Calls::new());
        assert_eq!(
            r.dereferences[&call(&b, "ToString")],
            Nullness::NonNull,
            "{decl}"
        );
        assert!(!r.reachable.contains(&call(&b, "Never")), "{decl}");
        assert_eq!(
            r.dereferences[&call(&b, "GetType")],
            Nullness::Null,
            "{decl}"
        );
        assert!(
            b.instructions
                .values()
                .all(|i| !matches!(i.op, Opcode::Alloc { .. })),
            "{decl}"
        );
    }
    for source in ["items", "new int?[1]"] {
        let b = bodies(&format!("class C {{void M(int?[] items) {{ var a = {source}; var x = a[0]; x.ToString(); if(!x.HasValue) x.GetType(); }} }}")).remove(0);
        let r = b.analyze(&Calls::new());
        assert_eq!(
            r.dereferences[&call(&b, "ToString")],
            Nullness::NonNull,
            "{source}"
        );
        assert_eq!(
            r.dereferences[&call(&b, "GetType")],
            Nullness::Null,
            "{source}"
        );
    }
}

#[test]
fn nested_value_receiver_lookup_preserves_the_generic_owner() {
    let source = r#"
        using static N.Box<int>;
        namespace N {
            class Box<T> {
                public struct Entry { }
                void M(Entry v) { v.ToString(); }
            }
            class Box {
                public class Entry { }
                void M(Entry v) { v.ToString(); }
            }
        }
        class Consumer { void M(Entry v) { v.ToString(); } }
    "#;
    let states = bodies(source)
        .into_iter()
        .map(|b| b.analyze(&Calls::new()).dereferences[&call(&b, "ToString")])
        .collect::<Vec<_>>();
    assert_eq!(
        states,
        [Nullness::NonNull, Nullness::Maybe, Nullness::NonNull]
    );
}
