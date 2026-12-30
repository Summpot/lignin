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
    assert_eq!(
        run.flow.dereferences.values().copied().collect::<Vec<_>>(),
        [Nullness::NonNull]
    );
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
