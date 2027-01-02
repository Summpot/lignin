#![cfg(feature = "workspace")]

use lignin_base::{BoundaryId, FileId, TextRange, TextSize};
use lignin_db::{BodyAnalysis, DatalogSession, RootKind, VfsPath, Workspace, WorkspaceSnapshot};
use lignin_lang_rust::{RustLanguage, executable_bodies};
use lignin_ql::{active_predicate_names, parse_ligq, plan_active_predicates};
use lignin_sem::{Opcode, flow::Nullness};

fn id(snap: &WorkspaceSnapshot, file: FileId, i: usize) -> BoundaryId {
    let tree = snap.tree(file).unwrap();
    assert!(
        tree.diagnostics.is_empty(),
        "{:?}",
        tree.diagnostics.first()
    );
    executable_bodies(file, tree)[i].id.boundary
}
fn reached(a: &BodyAnalysis, method: &str) -> bool {
    a.ssa.instructions.iter().any(|(n, i)| {
        matches!(&i.op,Opcode::Call{name,..} if name==method) && a.flow.reachable.contains(n)
    })
}

#[test]
fn module_use_summaries_and_query_rows_refresh_on_edit() {
    let mut ws = Workspace::new();
    let lang = ws.register::<RustLanguage>().unwrap();
    let src = "pub fn make()->Option<i32>{Some(1)}";
    let helper = ws.add_file(
        VfsPath::new("src/helper.rs"),
        RootKind::Workspace,
        lang,
        src,
    );
    let main=ws.add_file(VfsPath::new("src/main.rs"),RootKind::Workspace,lang,
        "mod helper; use crate::helper::make; fn main(){let x=make(); x.unwrap(); after();} fn other()->Option<i32>{helper::make()}");
    let snap = ws.snapshot();
    let run = id(&snap, main, 0);
    let make = id(&snap, helper, 0);
    let analysis = snap.analyze_body(main, run).unwrap();
    assert!(
        analysis
            .callees
            .values()
            .any(|id| id.file == helper && id.boundary == make),
        "{:?}",
        analysis.ssa
    );
    assert!(reached(&analysis, "after"));
    assert_eq!(
        snap.function_summary(main, id(&snap, main, 1))
            .unwrap()
            .return_null,
        Nullness::NonNull
    );
    let program = parse_ligq(
        r#"(query
        (ssa_call ?site "after")
        (cfg_node_syntax ?site ?syntax)
        (flow_reachable ?site)
        (emit-diagnostic :kind "reached" :node ?syntax))"#,
    )
    .unwrap();
    let head = &program.queries[0].rule.head.predicate;
    let mut session = DatalogSession::run_program(&snap, &program).unwrap();
    assert_eq!(session.engine.relation_len(head), 1);
    let start = src.find("Some").unwrap() as u32;
    ws.edit_file(
        helper,
        TextRange::new(TextSize(start), TextSize(start + 7)),
        "None",
    );
    let next = ws.snapshot();
    assert_eq!(
        next.function_summary(helper, make).unwrap().return_null,
        Nullness::Null
    );
    for a in [
        next.analyze_body(main, run).unwrap(),
        next.analyze_null_diagnostics(main, run).unwrap(),
    ] {
        assert!(!reached(&a, "after"));
        assert!(a.flow.summary.never_returns);
    }
    assert!(reached(&snap.analyze_body(main, run).unwrap(), "after"));
    session
        .sync_from_snapshot(
            &next,
            &active_predicate_names(&program),
            &plan_active_predicates(&program),
        )
        .unwrap();
    assert_eq!(session.engine.relation_len(head), 0);
    assert_eq!(
        DatalogSession::run_program(&next, &program)
            .unwrap()
            .engine
            .relation_len(head),
        0
    );
}

#[test]
fn associated_functions_receivers_and_default_methods() {
    let mut ws = Workspace::new();
    let lang = ws.register::<RustLanguage>().unwrap();
    let lib=ws.add_file(VfsPath::new("src/model.rs"),RootKind::Workspace,lang,
        "pub struct S { x:Option<i32> } pub trait Defaulted { fn fallback(&self)->Option<i32>{None} }
         impl Defaulted for S {}
         impl S { pub fn new()->Self{Self{x:Some(1)}} pub fn get(&self)->Option<i32>{Some(2)}
         pub fn clear(&mut self){self.x=None;} pub fn read(self)->Option<i32>{self.x} }");
    let main = ws.add_file(
        VfsPath::new("src/lib.rs"),
        RootKind::Workspace,
        lang,
        "mod model; use model::{S,Defaulted}; fn f()->Option<i32>{S::new().get()}
         fn g(x:&S)->Option<i32>{x.fallback()} fn h(mut x:S){x.clear();}",
    );
    let snap = ws.snapshot();
    for (i, target, expected) in [(0, 2, Nullness::NonNull), (1, 0, Nullness::Null)] {
        let a = snap.analyze_body(main, id(&snap, main, i)).unwrap();
        assert!(
            a.callees
                .values()
                .any(|t| t.file == lib && t.boundary == id(&snap, lib, target)),
            "{i} {:?} {:?}",
            a.callees,
            a.ssa.instructions
        );
        assert_eq!(a.flow.summary.return_null, expected);
    }
    let h = snap.analyze_body(main, id(&snap, main, 2)).unwrap();
    assert!(h.callees.values().any(|t| t.boundary == id(&snap, lib, 3)));
    let read = snap.ssa(lib, id(&snap, lib, 4)).unwrap();
    assert_eq!(read.signature.fields["x"].ty, "Option<i32>");
    assert!(!read.signature.is_static);
}

#[test]
fn factory_payload_and_field_types_resolve_in_the_defining_module() {
    let mut ws = Workspace::new();
    let lang = ws.register::<RustLanguage>().unwrap();
    let model = ws.add_file(
        VfsPath::new("model.rs"),
        RootKind::Workspace,
        lang,
        "pub struct Boxed { pub inner:Item } pub struct Item;
         impl Item {pub fn read(&self)->Option<i32>{None}}
         pub fn make()->Option<Boxed>{Some(Boxed{inner:Item})}",
    );
    let caller = ws.add_file(
        VfsPath::new("lib.rs"),
        RootKind::Workspace,
        lang,
        "mod model; use model::make; fn f()->Option<i32>{make()?.inner.read()}
         fn g()->Option<i32>{let Some(v)=make() else{return None}; v.inner.read()}",
    );
    let snap = ws.snapshot();
    for i in 0..2 {
        let a = snap.analyze_body(caller, id(&snap, caller, i)).unwrap();
        assert!(
            a.callees
                .values()
                .any(|t| t.file == model && t.boundary == id(&snap, model, 0)),
            "{i} {:?} {:?}",
            a.callees,
            a.ssa.bindings.type_names
        );
        assert_eq!(a.flow.summary.return_null, Nullness::Null);
    }
}

#[test]
fn recursion_converges_and_local_items_bind_before_declaration() {
    let mut ws = Workspace::new();
    let lang = ws.register::<RustLanguage>().unwrap();
    let f = ws.add_file(
        VfsPath::new("lib.rs"),
        RootKind::Workspace,
        lang,
        "fn a(stop:bool)->Option<u8>{if stop {Some(2)}else{b()}} fn b()->Option<u8>{a(true)}
         fn outer()->Option<i32>{let v=inner(); fn inner()->Option<i32>{None} v}",
    );
    let snap = ws.snapshot();
    let a = snap.analyze_body(f, id(&snap, f, 0)).unwrap();
    let b = snap.analyze_body(f, id(&snap, f, 1)).unwrap();
    assert!(a.converged && b.converged && a.iterations >= 2 && a.iterations == b.iterations);
    assert!(a.callees.values().any(|t| t.boundary == id(&snap, f, 1)));
    assert!(b.callees.values().any(|t| t.boundary == id(&snap, f, 0)));
    let outer = snap.analyze_body(f, id(&snap, f, 2)).unwrap();
    assert!(
        outer
            .callees
            .values()
            .any(|t| t.boundary == id(&snap, f, 3))
    );
    assert_eq!(outer.flow.summary.return_null, Nullness::Null);
}

#[test]
fn closure_writes_propagate_through_callback_arguments() {
    let mut ws = Workspace::new();
    let lang = ws.register::<RustLanguage>().unwrap();
    let f=ws.add_file(VfsPath::new("lib.rs"),RootKind::Workspace,lang,
        "fn apply<F:FnMut()>(mut callback:F){callback();} fn ignore<F>(callback:F){}
         fn f(){let mut x=Some(1); let mut clear=||{x=None;}; ignore(clear); if x.is_none(){before();} apply(clear); if x.is_none(){after();}}");
    let snap = ws.snapshot();
    let a = snap.analyze_body(f, id(&snap, f, 2)).unwrap();
    assert_eq!(a.ssa.cfg.closures.len(), 1);
    assert!(!reached(&a, "before"));
    assert!(reached(&a, "after"));
    assert!(
        !snap
            .function_summary(f, id(&snap, f, 0))
            .unwrap()
            .invokes
            .is_empty()
    );
}

#[test]
fn nested_closure_results_and_capture_edits_reach_the_caller() {
    let mut ws = Workspace::new();
    let lang = ws.register::<RustLanguage>().unwrap();
    let src =
        "fn f(){let mut x=Some(0);let mut clear=||{x=None;};clear();if x.is_none(){changed();}}
             fn g()->Option<i32>{let make=||Some(1); make()}";
    let f = ws.add_file(VfsPath::new("lib.rs"), RootKind::Workspace, lang, src);
    let snap = ws.snapshot();
    let outer = id(&snap, f, 0);
    let original = snap.analyze_body(f, outer).unwrap();
    assert!(reached(&original, "changed"));
    let g = snap.analyze_body(f, id(&snap, f, 2)).unwrap();
    assert_eq!(g.flow.summary.return_null, Nullness::NonNull);
    let start = src.find("x=None;").unwrap() as u32;
    ws.edit_file(f, TextRange::new(TextSize(start), TextSize(start + 7)), "");
    let next = ws.snapshot();
    assert!(!reached(&next.analyze_body(f, outer).unwrap(), "changed"));
    assert!(reached(&snap.analyze_body(f, outer).unwrap(), "changed"));
}

#[test]
fn ambiguous_external_modules_are_not_bound_by_file_order() {
    let mut ws = Workspace::new();
    let lang = ws.register::<RustLanguage>().unwrap();
    for (name, src) in [
        ("a.rs", "pub fn read()->Option<i32>{None}"),
        ("b.rs", "pub fn read()->Option<i32>{Some(2)}"),
    ] {
        ws.add_file(VfsPath::new(name), RootKind::Workspace, lang, src);
    }
    let f = ws.add_file(
        VfsPath::new("lib.rs"),
        RootKind::Workspace,
        lang,
        "mod a; mod b; use a::*; use b::*; fn run()->Option<i32>{read()}",
    );
    let snap = ws.snapshot();
    let a = snap.analyze_body(f, id(&snap, f, 0)).unwrap();
    assert!(a.callees.is_empty());
    assert_eq!(a.flow.summary.return_null, Nullness::Maybe)
}

#[test]
fn aliases_inline_modules_and_methods_named_unwrap() {
    let mut ws = Workspace::new();
    let lang = ws.register::<RustLanguage>().unwrap();
    let f = ws.add_file(
        VfsPath::new("lib.rs"),
        RootKind::Workspace,
        lang,
        "mod m {pub fn read()->Option<i32>{Some(1)}} use m::read as fetch;
         struct Custom { unwrap: Option<i32> }
         impl Custom {fn unwrap(&self)->Option<i32>{None}}
         fn via_alias()->Option<i32>{fetch()}
         fn via_method(c:Custom)->Option<i32>{c.unwrap()}
         fn field()->Option<i32>{let c=Custom{unwrap:None};c.unwrap}",
    );
    let snap = ws.snapshot();
    for (i, expected) in [
        (2, Nullness::NonNull),
        (3, Nullness::Null),
        (4, Nullness::Null),
    ] {
        let a = snap.analyze_body(f, id(&snap, f, i)).unwrap();
        assert_eq!(
            a.flow.summary.return_null, expected,
            "{i} {:?} {:?}",
            a.callees, a.ssa.instructions
        );
    }
}
