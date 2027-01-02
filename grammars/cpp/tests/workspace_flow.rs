#![cfg(feature = "workspace")]
use lignin_base::{BoundaryId, FileId, TextRange, TextSize};
use lignin_db::{BodyAnalysis, DatalogSession, RootKind, VfsPath, Workspace, WorkspaceSnapshot};
use lignin_lang_cpp::{CppLanguage, executable_bodies};
use lignin_ql::{active_predicate_names, parse_ligq, plan_active_predicates};
use lignin_sem::flow::{Nullness::*, Target};

fn files(sources: &[&str]) -> (Workspace, Vec<FileId>) {
    let mut ws = Workspace::new();
    let lang = ws.register::<CppLanguage>().unwrap();
    let ids = sources
        .iter()
        .enumerate()
        .map(|(i, src)| {
            ws.add_file(
                VfsPath::new(format!("{i}.cpp")),
                RootKind::Workspace,
                lang,
                src,
            )
        })
        .collect();
    (ws, ids)
}
fn id(s: &WorkspaceSnapshot, f: FileId, i: usize) -> BoundaryId {
    let t = s.tree(f).unwrap();
    assert!(t.diagnostics.is_empty(), "{:?}", t.diagnostics);
    executable_bodies(f, t)[i].id.boundary
}
fn analyze(s: &WorkspaceSnapshot, f: FileId, i: usize) -> std::sync::Arc<BodyAnalysis> {
    s.analyze_body(f, id(s, f, i)).unwrap()
}

#[test]
fn reference_to_pointer_writes_back_to_the_callers_slot() {
    let (ws, f) = files(&[
        "void reset(int *&p){p=nullptr;}",
        "void run(int *p){reset(p); *p;}",
    ]);
    let s = ws.snapshot();
    let a = analyze(&s, f[1], 0);
    assert_eq!(a.callees.len(), 1);
    assert_eq!(
        a.flow.dereferences.values().last(),
        Some(&Null),
        "{:?}",
        a.ssa.instructions
    );
}

#[test]
fn callable_objects_bind_their_call_operator() {
    let (ws, f) = files(&[
        "struct Factory { int *operator()(int n) const {return nullptr;} };",
        "int run(Factory& f){return *f(3);}",
    ]);
    let s = ws.snapshot();
    let a = analyze(&s, f[1], 0);
    assert!(
        a.callees.values().any(|id| id.file == f[0]),
        "{:?} {:?}",
        a.ssa.bindings,
        a.ssa.instructions
    );
    assert_eq!(a.flow.dereferences.values().last(), Some(&Null));
}

#[test]
fn namespaces_imports_overloads_and_static_methods() {
    let (ws, f) = files(&[
        "namespace api { int *get(int n){return nullptr;} int *get(double n){return new int;}
            int *get(){return new int;} struct Box{ static int *read(); }; }",
        "int *api::Box::read(){return nullptr;}",
        "using namespace api; void run(){*api::get(1); *get(2.0); *get(); *api::Box::read();}",
    ]);
    let s = ws.snapshot();
    let a = s.analyze_null_diagnostics(f[2], id(&s, f[2], 0)).unwrap();
    assert_eq!(
        a.callees.len(),
        4,
        "{:?} {:?}",
        a.ssa.bindings,
        a.ssa.instructions
    );
    assert!(a.callees.values().any(|c| c.file == f[1]));
    assert_eq!(
        a.flow.dereferences.values().copied().collect::<Vec<_>>(),
        [Null, NonNull, NonNull, Null]
    );
}

#[test]
fn out_of_line_methods_inheritance_and_receiver_fields() {
    let (ws, f) = files(&[
        "namespace lib {struct Base { int *read(); }; struct Child: public Base {}; struct Holder {Child *c;};}",
        "int *lib::Base::read(){return nullptr;}",
        "void run(lib::Holder& h){ if (h.c) *h.c->read(); }",
    ]);
    let s = ws.snapshot();
    let a = analyze(&s, f[2], 0);
    assert!(
        a.callees.values().any(|target| target.file == f[1]),
        "{:?} {:?}",
        a.ssa.bindings,
        a.ssa.instructions
    );
    assert_eq!(a.flow.dereferences.values().last(), Some(&Null));
}

#[test]
fn local_imports_do_not_leak_and_constructor_stores_reach_callers() {
    let (ws, f) = files(&[
        "namespace lib { int *read(){return nullptr;} struct S{int *ptr; S(int *p) : ptr(p) {} }; }",
        "void run(){using namespace lib; int x; S s(&x); *s.ptr; *read();} void other(){read();}",
    ]);
    let s = ws.snapshot();
    let a = analyze(&s, f[1], 0);
    assert_eq!(
        a.callees.len(),
        2,
        "{:?} {:?}",
        a.ssa.bindings,
        a.ssa.instructions
    );
    assert_eq!(
        a.flow.dereferences.values().copied().collect::<Vec<_>>(),
        [NonNull, NonNull, Null]
    );
    assert!(analyze(&s, f[1], 1).callees.is_empty());
}

#[test]
fn editing_a_lambda_invalidates_its_enclosing_call() {
    let src = "int f(){int x; int *p=&x; auto clear=[&](){p=nullptr;}; clear(); return *p;}";
    let (mut ws, f) = files(&[src]);
    let old = ws.snapshot();
    let before = analyze(&old, f[0], 0);
    assert_eq!(before.flow.dereferences.values().last(), Some(&Maybe));
    let start = src.find("p=nullptr;").unwrap() as u32;
    ws.edit_file(
        f[0],
        TextRange::new(TextSize(start), TextSize(start + 10)),
        "",
    );
    let new = ws.snapshot();
    let after = analyze(&new, f[0], 0);
    assert_eq!(after.flow.dereferences.values().last(), Some(&NonNull));
    assert_eq!(before.flow.dereferences.values().last(), Some(&Maybe));
}

#[test]
fn recursive_component_refines_callers() {
    let (ws, f) = files(&[
        "namespace n {void a(int *p,bool stop){if(stop){if(!p)throw 1;}else b(p);}}",
        "namespace n {void b(int *p){a(p,true);}} void run(int *p){n::b(p); *p;}",
    ]);
    let s = ws.snapshot();
    let a = analyze(&s, f[0], 0);
    let b = analyze(&s, f[1], 0);
    assert!(
        a.converged && a.iterations >= 2 && b.iterations == a.iterations,
        "{:?} {:?}",
        a.callees,
        b.callees
    );
    assert!(b.flow.summary.throws_if_null.contains(&Target::Argument(0)));
    assert_eq!(
        analyze(&s, f[1], 1).flow.dereferences.values().next(),
        Some(&NonNull)
    );
}

#[test]
fn lambda_calls_propagate_only_invoked_writers() {
    let (ws, f) = files(&[
        "void apply(Callback fn){fn();} void ignore(Callback fn){}",
        "void run(){ int x; int *p=&x; auto clear=[&](){p=nullptr;}; ignore(clear); *p; apply(clear); *p; }",
    ]);
    let s = ws.snapshot();
    let a = analyze(&s, f[1], 0);
    assert!(
        analyze(&s, f[0], 0)
            .flow
            .summary
            .invokes
            .iter()
            .any(|p| p.root == Target::Argument(0))
    );
    let lambda = s.ssa(f[1], id(&s, f[1], 1)).unwrap();
    assert!(lambda.bindings.context.captures.contains_key("p"));
    assert_eq!(
        a.flow.dereferences.values().copied().collect::<Vec<_>>(),
        [NonNull, Maybe],
        "{:?} {:?}",
        a.ssa.bindings,
        a.ssa.instructions
    );
}

#[test]
fn edits_retract_caller_proofs_and_update_projected_facts() {
    let source = "namespace n { void check(int *p){if(!p)throw 1;} }";
    let guard = "if(!p)throw 1;";
    let (mut ws, f) = files(&[source, "int run(int *x){n::check(x);return *x;}"]);
    let old = ws.snapshot();
    let run = id(&old, f[1], 0);
    let old_result = analyze(&old, f[1], 0);
    assert_eq!(old_result.flow.dereferences.values().next(), Some(&NonNull));
    let program = parse_ligq(
        r#"(query
        (ssa_op ?site "Load")
        (flow_deref ?site "Maybe")
        (cfg_node_syntax ?site ?syntax)
        (emit-diagnostic :kind "possible-null" :node ?syntax))"#,
    )
    .unwrap();
    let head = &program.queries[0].rule.head.predicate;
    let mut session = DatalogSession::run_program(&old, &program).unwrap();
    assert_eq!(session.engine.relation_len(head), 0);
    let start = source.find(guard).unwrap() as u32;
    ws.edit_file(
        f[0],
        TextRange::new(TextSize(start), TextSize(start + guard.len() as u32)),
        "",
    );
    let new = ws.snapshot();
    assert_eq!(
        new.analyze_body(f[1], run)
            .unwrap()
            .flow
            .dereferences
            .values()
            .next(),
        Some(&Maybe)
    );
    assert_eq!(
        old.analyze_body(f[1], run)
            .unwrap()
            .flow
            .dereferences
            .values()
            .next(),
        Some(&NonNull)
    );
    session
        .sync_from_snapshot(
            &new,
            &active_predicate_names(&program),
            &plan_active_predicates(&program),
        )
        .unwrap();
    assert_eq!(session.engine.relation_len(head), 1);
    assert_eq!(
        DatalogSession::run_program(&new, &program)
            .unwrap()
            .engine
            .relation_len(head),
        1
    );
}
