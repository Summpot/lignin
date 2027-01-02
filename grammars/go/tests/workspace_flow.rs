#![cfg(feature = "workspace")]
use lignin_base::{BoundaryId, FileId, TextRange, TextSize};
use lignin_db::{BodyAnalysis, DatalogSession, RootKind, VfsPath, Workspace, WorkspaceSnapshot};
use lignin_lang_go::{GoLanguage, executable_bodies};
use lignin_ql::{active_predicate_names, parse_ligq, plan_active_predicates};
use lignin_sem::{
    Opcode,
    flow::{Nullness, Target},
};

fn id(snap: &WorkspaceSnapshot, file: FileId, i: usize) -> BoundaryId {
    let t = snap.tree(file).unwrap();
    assert!(t.diagnostics.is_empty(), "{:?}", t.diagnostics);
    executable_bodies(file, t)[i].id.boundary
}

fn receiver(b: &BodyAnalysis, name: &str) -> Nullness {
    b.ssa
        .instructions
        .iter()
        .find_map(|(site, inst)| match &inst.op {
            Opcode::Call { name: n, .. } if n == name => b.flow.dereferences.get(site).copied(),
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing {name} {:?}", b.ssa.instructions))
}
fn remove(ws: &mut Workspace, file: FileId, src: &str, part: &str) {
    let start = src.find(part).unwrap() as u32;
    ws.edit_file(
        file,
        TextRange::new(TextSize(start), TextSize(start + part.len() as u32)),
        "",
    );
}

#[test]
fn same_package_methods_embedded_fields_and_imported_factories() {
    let mut ws = Workspace::new();
    let lang = ws.register::<GoLanguage>().unwrap();
    let types = ws.add_file(
        VfsPath::new("lib/types.go"),
        RootKind::Workspace,
        lang,
        r#"package lib
        type Inner struct{ P *S }
        type Outer struct{ *Inner }
        type S struct{}
        var Shared = &S{}
        type Reader interface{ Read() *S }"#,
    );
    let lib = ws.add_file(
        VfsPath::new("lib/impl.go"),
        RootKind::Workspace,
        lang,
        r#"package lib
        func (s *S) Read() *S { return s }
        func (v Inner) Value() *S { return v.P }
        func New() *Outer { return &Outer{} }
        func Local(){ Shared.Read(); New().Value() }"#,
    );
    let app = ws.add_file(
        VfsPath::new("app/use.go"),
        RootKind::Workspace,
        lang,
        r#"package app
        import a "demo/lib"
        func Run(o *a.Outer, r a.Reader){
            a.New().Value()
            o.P.Read()
            a.Shared.Read()
            r.Read()
        }"#,
    );
    let s = ws.snapshot();
    assert!(s.tree(types).unwrap().diagnostics.is_empty());
    let local = s.analyze_body(lib, id(&s, lib, 3)).unwrap();
    assert_eq!(
        local.callees.len(),
        3,
        "{:?} {:?}",
        local.callees,
        local.ssa.instructions
    );
    let b = s.analyze_body(app, id(&s, app, 0)).unwrap();
    assert_eq!(
        b.callees.len(),
        4,
        "{:?} {:?} {:?}",
        b.callees,
        b.ssa.instructions,
        b.ssa.bindings
    );
    for i in 0..3 {
        assert!(
            b.callees
                .values()
                .any(|c| c.file == lib && c.boundary == id(&s, lib, i))
        )
    }
    assert!(s.ssa(app, id(&s, app, 0)).is_some());
    assert_eq!(receiver(&b, "Value"), Nullness::NonNull);
}

#[test]
fn cross_file_recursion_converges_and_exports_the_guard() {
    let mut ws = Workspace::new();
    let lang = ws.register::<GoLanguage>().unwrap();
    let f = ws.add_file(
        VfsPath::new("a.go"),
        RootKind::Workspace,
        lang,
        "package p\nfunc A(x *S,stop bool){if stop {if x==nil {panic(1)}} else {B(x)}}",
    );
    let g = ws.add_file(
        VfsPath::new("b.go"),
        RootKind::Workspace,
        lang,
        "package p\nfunc B(x *S){A(x,true)}\nfunc F(x *S){B(x); x.Use()}",
    );
    let s = ws.snapshot();
    let a = s.analyze_body(f, id(&s, f, 0)).unwrap();
    let b = s.analyze_body(g, id(&s, g, 0)).unwrap();
    assert!(
        a.converged && a.iterations >= 2 && b.iterations == a.iterations,
        "{:?} {:?}",
        a.callees,
        b.callees
    );
    assert!(b.flow.summary.throws_if_null.contains(&Target::Argument(0)));
    let run = s.analyze_body(g, id(&s, g, 1)).unwrap();
    assert_eq!(receiver(&run, "Use"), Nullness::NonNull);
}

#[test]
fn guard_edit_retracts_caller_proof_and_refreshes_query() {
    let mut ws = Workspace::new();
    let lang = ws.register::<GoLanguage>().unwrap();
    let src = "package check\ntype T struct{}\nfunc Require(p *T){if p==nil {panic(1)}}";
    let f = ws.add_file(
        VfsPath::new("check/check.go"),
        RootKind::Workspace,
        lang,
        src,
    );
    let g = ws.add_file(
        VfsPath::new("main.go"),
        RootKind::Workspace,
        lang,
        "package main\nimport \"check\"\nfunc F(x *check.T){check.Require(x); x.Use()}",
    );
    let old = ws.snapshot();
    let run = id(&old, g, 0);
    assert_eq!(
        receiver(&old.analyze_body(g, run).unwrap(), "Use"),
        Nullness::NonNull
    );
    let program = parse_ligq(
        r#"(query
       (ssa_call ?site "Use")
       (flow_deref ?site "Maybe")
       (cfg_node_syntax ?site ?syntax)
       (emit-diagnostic :kind "possible-nil" :node ?syntax))"#,
    )
    .unwrap();
    let head = &program.queries[0].rule.head.predicate;
    let mut session = DatalogSession::run_program(&old, &program).unwrap();
    assert_eq!(session.engine.relation_len(head), 0);
    remove(&mut ws, f, src, "if p==nil {panic(1)}");
    let new = ws.snapshot();
    assert_eq!(
        receiver(&new.analyze_null_diagnostics(g, run).unwrap(), "Use"),
        Nullness::Maybe
    );
    assert_eq!(
        receiver(&old.analyze_body(g, run).unwrap(), "Use"),
        Nullness::NonNull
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

#[test]
fn callback_forwarding_tracks_invoked_writers_and_nested_edits() {
    let mut ws = Workspace::new();
    let lang = ws.register::<GoLanguage>().unwrap();
    let src = "package p\nfunc Apply(fn func()){fn()}\nfunc Run(){p:=new(S); set:=func(){p=nil}; p.Before(); Apply(set); p.After()}";
    let f = ws.add_file(VfsPath::new("closure.go"), RootKind::Workspace, lang, src);
    let old = ws.snapshot();
    let run = id(&old, f, 1);
    let b = old.analyze_body(f, run).unwrap();
    assert_eq!(receiver(&b, "Before"), Nullness::NonNull);
    assert_eq!(receiver(&b, "After"), Nullness::Maybe);
    assert_eq!(b.ssa.cfg.closures.values().next(), Some(&id(&old, f, 2)));
    remove(&mut ws, f, src, "p=nil");
    let new = ws.snapshot();
    assert_eq!(
        receiver(&new.analyze_body(f, run).unwrap(), "After"),
        Nullness::NonNull
    );
    assert_eq!(
        receiver(&old.analyze_body(f, run).unwrap(), "After"),
        Nullness::Maybe
    );
}

#[test]
fn named_results_and_receiver_slots_survive_detachment() {
    let mut ws = Workspace::new();
    let lang = ws.register::<GoLanguage>().unwrap();
    let f = ws.add_file(
        VfsPath::new("method.go"),
        RootKind::Workspace,
        lang,
        r#"package p
        type S struct{}
        func (s S) Get() (p *S){ p=new(S); return }
        func (s *S) Next() *S { return s.Get() }"#,
    );
    let s = ws.snapshot();
    let b = s.analyze_body(f, id(&s, f, 1)).unwrap();
    assert_eq!(b.callees.len(), 1);
    assert_eq!(b.flow.summary.return_null, Nullness::NonNull);
}

#[test]
fn method_lookup_keeps_pointer_and_multiple_result_types() {
    let mut ws = Workspace::new();
    let lang = ws.register::<GoLanguage>().unwrap();
    let file = ws.add_file(
        VfsPath::new("types.go"),
        RootKind::Workspace,
        lang,
        r#"package p
type S struct{}
func (s *S) M(){}
func Pair() (*S,error){return new(S),nil}
func F(){var s S; p:=&s; p.M(); x,err:=Pair(); if err!=nil {return}; x.M()}"#,
    );
    let s = ws.snapshot();
    let b = s.analyze_body(file, id(&s, file, 2)).unwrap();
    assert_eq!(
        b.callees.len(),
        3,
        "{:?} {:?} {:?}",
        b.callees,
        b.ssa.bindings,
        b.ssa.instructions
    );
}

#[test]
fn deferred_literal_can_recover_in_the_detached_cfg() {
    let mut ws = Workspace::new();
    let lang = ws.register::<GoLanguage>().unwrap();
    let file = ws.add_file(
        VfsPath::new("recover.go"),
        RootKind::Workspace,
        lang,
        "package p\nfunc F(){defer func(){recover()}(); panic(1)}",
    );
    let s = ws.snapshot();
    let b = s.analyze_body(file, id(&s, file, 0)).unwrap();
    assert!(
        b.flow.reachable.contains(&b.ssa.cfg.normal_exit),
        "{:?}",
        b.ssa.cfg
    );
}

#[test]
fn recover_in_a_named_deferred_function_survives_file_boundaries() {
    let mut ws = Workspace::new();
    let lang = ws.register::<GoLanguage>().unwrap();
    let src = "package p\nfunc catchPanic(){recover()}";
    let f = ws.add_file(VfsPath::new("catch.go"), RootKind::Workspace, lang, src);
    let g = ws.add_file(
        VfsPath::new("main.go"),
        RootKind::Workspace,
        lang,
        "package p\nfunc Run(){defer catchPanic(); panic(1)}",
    );
    let old = ws.snapshot();
    let run = id(&old, g, 0);
    assert!(!old.function_summary(g, run).unwrap().never_returns);
    remove(&mut ws, f, src, "recover()");
    assert!(
        ws.snapshot()
            .function_summary(g, run)
            .unwrap()
            .never_returns
    );
}

#[test]
fn owned_file_tracks_failed_acquisition_and_deferred_cleanup() {
    let mut ws = Workspace::new();
    let lang = ws.register::<GoLanguage>().unwrap();
    let file = ws.add_file(
        VfsPath::new("file.go"),
        RootKind::Workspace,
        lang,
        r#"package p
import "os"
func Safe(path string){f,err:=os.Open(path); if err!=nil {return}; defer f.Close(); panic(1)}
func Leak(path string,b bool){f,err:=os.Open(path); if err!=nil {return}; if b {defer f.Close()}}"#,
    );
    let s = ws.snapshot();
    assert!(
        s.analyze_body(file, id(&s, file, 0))
            .unwrap()
            .flow
            .leaks()
            .is_empty()
    );
    assert_eq!(
        s.analyze_body(file, id(&s, file, 1))
            .unwrap()
            .flow
            .leaks()
            .len(),
        1
    );
}
