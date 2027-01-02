use super::{Language, executable_bodies};
use lignin_base::{BoundaryId, FileId, TextRange, TextSize};
use lignin_db::{BodyAnalysis, DatalogSession, RootKind, VfsPath, Workspace, WorkspaceSnapshot};
use lignin_ql::{active_predicate_names, parse_ligq, plan_active_predicates};
use lignin_sem::{
    Opcode,
    flow::{Member, Nullness, Nullness::*, Target},
};
use lignin_std::StaticSyntaxLanguage;
use std::sync::Arc;

pub(super) fn files(sources: &[(&str, &str)]) -> (Workspace, Vec<FileId>) {
    let mut ws = Workspace::new();
    let lang = ws.register::<Language>().unwrap();
    let ids = sources
        .iter()
        .map(|(stem, src)| {
            let path = format!("{stem}.{}", Language::EXTENSIONS[0]);
            ws.add_file(VfsPath::new(path), RootKind::Workspace, lang, src)
        })
        .collect();
    (ws, ids)
}
fn boundary(snap: &WorkspaceSnapshot, file: FileId, i: usize) -> BoundaryId {
    let t = snap.tree(file).unwrap();
    assert!(t.diagnostics.is_empty(), "{:?}", t.diagnostics);
    executable_bodies(file, t)[i].id.boundary
}
pub(super) fn analyze(snap: &WorkspaceSnapshot, file: FileId, i: usize) -> Arc<BodyAnalysis> {
    snap.analyze_body(file, boundary(snap, file, i)).unwrap()
}
pub(super) fn receiver(a: &BodyAnalysis, key: &str) -> Nullness {
    a.ssa
        .instructions
        .iter()
        .find_map(|(id, i)| match &i.op {
            Opcode::Call { name, .. } if name == key => a.flow.dereferences.get(id).copied(),
            _ => None,
        })
        .unwrap_or_else(|| {
            panic!(
                "missing {key} among {:?} {:?}",
                a.flow.dereferences, a.callees
            )
        })
}

fn edit(ws: &mut Workspace, id: FileId, src: &str, needle: &str, replacement: &str) {
    let at = src.find(needle).unwrap() as u32;
    ws.edit_file(
        id,
        TextRange::new(TextSize(at), TextSize(at + needle.len() as u32)),
        replacement,
    );
}

#[test]
fn callee_guard_edit_retracts_and_reprojects_ql_facts() {
    let guard = "if(x==null) throw 0;";
    let src = "export function check(x){if(x==null) throw 0;}";
    let (mut ws, ids) = files(&[
        ("checks", src),
        (
            "run",
            "import {check as require} from './checks'; function run(x){require(x);x.use();}",
        ),
    ]);
    let before = ws.snapshot();
    let id = boundary(&before, ids[1], 0);
    let a = before.analyze_body(ids[1], id).unwrap();
    assert!(
        a.callees.values().any(|t| t.file == ids[0]),
        "{:?}",
        a.ssa.bindings
    );
    assert_eq!(receiver(&a, "use"), NonNull);
    let program = parse_ligq(
        r#"(query
        (ssa_call ?site "use")
        (cfg_node_syntax ?site ?syntax)
        (flow_deref ?site "Maybe")
        (emit-diagnostic :kind "possible-null" :node ?syntax))"#,
    )
    .unwrap();
    let head = &program.queries[0].rule.head.predicate;
    let mut session = DatalogSession::run_program(&before, &program).unwrap();
    assert_eq!(session.engine.relation_len(head), 0);
    edit(&mut ws, ids[0], src, guard, "");
    let after = ws.snapshot();
    let changed = after.analyze_body(ids[1], id).unwrap();
    assert_eq!(receiver(&changed, "use"), Maybe);
    assert_eq!(
        receiver(&before.analyze_body(ids[1], id).unwrap(), "use"),
        NonNull
    );
    let mut sync = |s: &WorkspaceSnapshot, want| {
        session
            .sync_from_snapshot(
                s,
                &active_predicate_names(&program),
                &plan_active_predicates(&program),
            )
            .unwrap();
        assert_eq!(session.engine.relation_len(head), want);
        assert_eq!(
            DatalogSession::run_program(s, &program)
                .unwrap()
                .engine
                .relation_len(head),
            want
        );
    };
    sync(&after, 1);
    edit(
        &mut ws,
        ids[0],
        &src.replace(guard, ""),
        "}",
        &format!("{guard}}}"),
    );
    sync(&ws.snapshot(), 0);
}

#[test]
fn named_namespace_default_and_export_aliases() {
    let (ws, ids) = files(&[
        (
            "lib",
            "export default function make(){return 'yes'} export function empty(){return null} function local(){return 'ok'} export {local as other};",
        ),
        (
            "use",
            "import build, {empty,other as renamed} from './lib'; import * as ns from './lib'; function run(){build().a();renamed().b();ns.makeMissing();ns.empty().c();} function second(){empty().d();}",
        ),
        ("private", "function empty(){return 'no'}"),
    ]);
    let s = ws.snapshot();
    let a = analyze(&s, ids[1], 0);
    assert_eq!(receiver(&a, "a"), NonNull);
    assert_eq!(receiver(&a, "b"), NonNull);
    assert_eq!(receiver(&a, "c"), Null);
    assert_eq!(receiver(&analyze(&s, ids[1], 1), "d"), Null);
    assert!(a.callees.values().all(|t| t.file == ids[0]));
}

#[test]
fn imports_never_choose_an_ambiguous_or_unexported_target() {
    let (ws, ids) = files(&[
        (
            "one",
            "export function value(){return null} function hidden(){return null}",
        ),
        ("two", "export function value(){return 1}"),
        (
            "caller",
            "import {value} from './one';function run(){value().a(); hidden().b();}",
        ),
    ]);
    let b = analyze(&ws.snapshot(), ids[2], 0);
    assert_eq!(receiver(&b, "a"), Maybe);
    assert_eq!(receiver(&b, "b"), Maybe);
    assert!(b.callees.is_empty());
}

#[test]
fn exported_arrows_default_classes_methods_and_inheritance() {
    let (ws, ids) = files(&[
        (
            "model",
            "export default class Base { constructor(x){this.x=x;} ready(){return 'ok'} static empty(){return null} } export const build=()=> 'ready';",
        ),
        (
            "use",
            "import Parent, {build} from './model'; class Child extends Parent { run(){this.ready().a();} } function run(){build().b();new Child().ready().c();new Parent(1).ready().d();Parent.empty().bad();}",
        ),
    ]);
    let s = ws.snapshot();
    assert_eq!(receiver(&analyze(&s, ids[1], 0), "a"), NonNull);
    let caller = analyze(&s, ids[1], 1);
    for method in ["b", "c", "d"] {
        assert_eq!(
            receiver(&caller, method),
            NonNull,
            "{method} {:?}",
            caller.callees
        );
    }
    assert_eq!(receiver(&caller, "bad"), Null);
    assert!(
        caller
            .callees
            .values()
            .any(|t| t.boundary == boundary(&s, ids[0], 1))
    );
}

#[test]
fn object_methods_and_receiver_mutations() {
    let (ws, ids) = files(&[(
        "local",
        "class Store {clear(){this.x=null;} run(){this.x='ok';this.y='ok';this.clear();this.y.kept();this.x.changed();}} function test(){const obj={get(){return null}}; obj.get().bad();}",
    )]);
    let snap = ws.snapshot();
    let clear = analyze(&snap, ids[0], 0);
    assert!(
        clear
            .flow
            .summary
            .writes
            .iter()
            .any(|p| p.root == Target::Receiver && p.members == [Member::Field("x".into())])
    );
    let run = analyze(&snap, ids[0], 1);
    assert_eq!(receiver(&run, "kept"), NonNull);
    assert_ne!(receiver(&run, "changed"), NonNull);
    assert_eq!(receiver(&analyze(&snap, ids[0], 2), "bad"), Null);
}

#[test]
fn mutually_recursive_component_reaches_fixed_point() {
    let (ws, ids) = files(&[(
        "cycle",
        "function a(x,stop){if(stop){if(x==null)throw 1;}else b(x);} function b(x){a(x,true);} function run(x){b(x);x.use();}",
    )]);
    let snap = ws.snapshot();
    let a = analyze(&snap, ids[0], 0);
    let b = analyze(&snap, ids[0], 1);
    assert!(a.converged && a.iterations >= 2 && b.iterations == a.iterations);
    assert!(b.flow.summary.throws_if_null.contains(&Target::Argument(0)));
    assert_eq!(receiver(&analyze(&snap, ids[0], 2), "use"), NonNull);
}

#[test]
fn callback_forwarding_and_incremental_closure_edits() {
    let src = "function ignore(cb){} function invoke(cb){cb();} function forward(cb){invoke(cb);} function run(){let x='ok';const clear=()=>{x=null;};ignore(clear);x.before();forward(clear);x.after();}";
    let (mut ws, ids) = files(&[("callbacks", src)]);
    let snap = ws.snapshot();
    let entry = boundary(&snap, ids[0], 3);
    let a = snap.analyze_body(ids[0], entry).unwrap();
    assert_eq!(receiver(&a, "before"), NonNull);
    assert_eq!(receiver(&a, "after"), Maybe);
    assert!(
        analyze(&snap, ids[0], 4)
            .ssa
            .bindings
            .context
            .captures
            .contains_key("x")
    );
    edit(&mut ws, ids[0], src, "x=null;", "");
    let next = ws.snapshot();
    assert_eq!(
        receiver(&next.analyze_body(ids[0], entry).unwrap(), "after"),
        NonNull
    );
    assert_eq!(
        receiver(&snap.analyze_body(ids[0], entry).unwrap(), "after"),
        Maybe
    );
}

#[test]
fn module_diagnostics_and_nested_local_guard() {
    let (ws, ids) = files(&[(
        "script",
        "let x=null; x.bad(); x.also(); function run(y){guard(y);y.safe();function guard(z){if(z==null)throw 0;}}",
    )]);
    let snap = ws.snapshot();
    let a = snap
        .analyze_null_diagnostics(ids[0], BoundaryId::ROOT)
        .unwrap();
    for method in ["bad", "also"] {
        assert_eq!(receiver(&a, method), Null);
    }
    assert_eq!(receiver(&analyze(&snap, ids[0], 1), "safe"), NonNull);
}

#[test]
fn direct_closure_results_and_nested_writes() {
    let (ws, ids) = files(&[(
        "local",
        "function run(){let x='ok'; const outer=()=>{const inner=()=>{x=null;}; inner();};outer();x.maybe();const get=function(){return null};get().bad();}",
    )]);
    let b = analyze(&ws.snapshot(), ids[0], 0);
    assert_eq!(receiver(&b, "maybe"), Maybe);
    assert_eq!(receiver(&b, "bad"), Null);
}

#[test]
fn namespace_default_members_and_exported_objects() {
    let (ws, ids) = files(&[
        (
            "lib",
            "export default function make(){return 1;} export const api={empty(){return null}};",
        ),
        (
            "caller",
            "import * as ns from './lib';import {api} from './lib';function run(){ns.default().good();api.empty().bad();}",
        ),
    ]);
    let b = analyze(&ws.snapshot(), ids[1], 0);
    assert_eq!(receiver(&b, "good"), NonNull);
    assert_eq!(receiver(&b, "bad"), Null);
}

#[test]
fn inherited_accessors_super_and_static_fields() {
    let (ws, ids) = files(&[(
        "model",
        "class A { static label='ready'; get current(){return null;} set current(v){this.value=v;} ok(){return 1} } class B extends A {ok(){return null;} run(){super.ok().good(); A.label.text(); this.current=0; this.current.bad();} }",
    )]);
    let snap = ws.snapshot();
    let b = analyze(&snap, ids[0], 5);
    assert_eq!(receiver(&b, "good"), NonNull);
    assert_eq!(receiver(&b, "text"), NonNull);
    assert_eq!(receiver(&b, "bad"), Null);
    assert!(
        b.callees
            .values()
            .any(|id| id.boundary == boundary(&snap, ids[0], 2))
    );
}

#[test]
fn module_function_writes_a_lexical_cell() {
    let (ws, ids) = files(&[(
        "entry",
        "let x={}; function clear(){x=null;} x.before();clear();x.after();",
    )]);
    let b = analyze(&ws.snapshot(), ids[0], 0);
    assert_eq!(receiver(&b, "before"), NonNull);
    assert_eq!(receiver(&b, "after"), Maybe);
}

#[test]
fn recursive_arrow_and_cross_module_factory() {
    let (ws, ids) = files(&[
        (
            "model",
            "class Item { value(){return 'ok'} } export function make(){return new Item()}",
        ),
        (
            "caller",
            "import {make} from './model';const check=(x,stop)=>{if(!stop)check(x,true);else if(x==null)throw 1;};function run(x){check(x,false); x.safe();make().value().good();}",
        ),
    ]);
    let snap = ws.snapshot();
    let check = analyze(&snap, ids[1], 1);
    assert!(check.converged && check.iterations >= 2);
    let b = analyze(&snap, ids[1], 2);
    assert_eq!(receiver(&b, "safe"), NonNull);
    assert_eq!(receiver(&b, "good"), NonNull);
}

#[test]
fn mutable_field_initializer_does_not_override_a_method_write() {
    let (ws, ids) = files(&[(
        "store",
        "class Store {item={}; clear(){this.item=null;} run(){this.item={};this.clear();this.item.use();}}",
    )]);
    let b = analyze(&ws.snapshot(), ids[0], 2);
    assert_eq!(receiver(&b, "use"), Maybe);
}
