#![cfg(feature = "workspace")]
use lignin_lang_tsx::{TsxLanguage as Language, executable_bodies};
#[path = "../../javascript/tests/shared/workspace.rs"]
mod common;

#[test]
fn imported_types_and_nullable_parameters_are_bound_in_their_own_module() {
    use common::{analyze, files, receiver};
    use lignin_sem::flow::Nullness::*;
    let (ws, ids) = files(&[
        (
            "model",
            "export class A { ready():string {return 'ok'} } export function make(): A {return new A()}",
        ),
        (
            "caller",
            "import { A as Model, make } from './model'; function run(x?:Model){ if(x !== undefined) x.ready().one(); make().ready().two(); }",
        ),
    ]);
    let b = analyze(&ws.snapshot(), ids[1], 0);
    for method in ["ready", "one", "two"] {
        assert_eq!(receiver(&b, method), NonNull, "{method}");
    }
}

#[test]
fn jsx_handler_is_a_separate_lexical_body() {
    use common::{analyze, files, receiver};
    use lignin_sem::flow::Nullness::*;
    let (ws, ids) = files(&[(
        "view",
        "function View(x?: User){return <><Panel a={x?.safe()} onClick={()=>x.event()}/><span>{x.bad()}</span></>;}",
    )]);
    let snap = ws.snapshot();
    let outer = analyze(&snap, ids[0], 0);
    let handler = analyze(&snap, ids[0], 1);
    assert_eq!(receiver(&outer, "safe"), NonNull);
    assert_eq!(receiver(&outer, "bad"), Maybe);
    assert_eq!(receiver(&handler, "event"), Maybe);
    assert!(handler.ssa.bindings.context.captures.contains_key("x"));
    // Rendering captures the handler. It does not dispatch the event.
    let target = handler.ssa.cfg.boundary_id;
    assert!(outer.ssa.cfg.closures.values().any(|&b| b == target));
    assert!(!outer.callees.values().any(|t| t.boundary == target));
}

#[test]
fn typed_jsx_component_invokes_only_the_selected_prop() {
    use common::{analyze, files, receiver};
    use lignin_sem::flow::Nullness::*;
    let (ws, ids) = files(&[(
        "render",
        "function Panel(props){props.onRender();return null;} function View(){let x='ok',y='ok';const node=<Panel onClick={()=>{x=null;}} onRender={()=>{y=null;}}/>;x.idle();y.rendered();return node;}",
    )]);
    let b = analyze(&ws.snapshot(), ids[0], 1);
    assert_eq!(receiver(&b, "idle"), NonNull);
    assert_eq!(receiver(&b, "rendered"), Maybe);
}
