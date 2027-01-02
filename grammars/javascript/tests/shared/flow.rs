use super::{Declaration, executable_bodies, parse};
use lignin_base::{BoundaryId, FileId, LocalNodeIndex};
use lignin_sem::{
    CfgEdgeKind, CfgNodeId, Opcode,
    flow::{Calls, FlowConfig, Nullness, Nullness::*, analyze_null_diagnostics},
    ssa::SsaBody,
};

pub(super) fn bodies(src: &str) -> Vec<SsaBody> {
    let t = parse(src);
    assert!(t.diagnostics.is_empty(), "{src} {:?}", t.diagnostics);
    executable_bodies(FileId(1), &t)
        .iter()
        .map(|b| b.ssa())
        .collect()
}
pub(super) fn body(code: &str) -> SsaBody {
    bodies(&format!("function run(x,flag) {{ {code} }}")).remove(0)
}
pub(super) fn calls(b: &SsaBody) -> Vec<&str> {
    b.instructions
        .values()
        .filter_map(|i| match &i.op {
            Opcode::Call { name, .. } => Some(name.as_str()),
            _ => None,
        })
        .collect()
}
fn call(b: &SsaBody, key: &str) -> CfgNodeId {
    b.instructions
        .iter()
        .find_map(|(&k, i)| matches!(&i.op,Opcode::Call{name,..} if name==key).then_some(k))
        .unwrap_or_else(|| panic!("missing {key} among {:?}", calls(b)))
}
pub(super) fn receiver(b: &SsaBody, key: &str) -> Nullness {
    let r = b.analyze(&Calls::new());
    *r.dereferences
        .get(&call(b, key))
        .unwrap_or_else(|| panic!("unreachable {key} {:?}", r.dereferences))
}

#[test]
fn boundaries_preserve_owners_parents_and_local_ids() {
    let src = "start(); function f(){ const g=x=>()=>x; return function h(){return g()}; } class A { field=load(); static { setup(); } constructor(){} get value(){return this.field} set value(v){this.field=v} run(){} } const obj={m(){return null}};";
    let t = parse(src);
    assert!(t.diagnostics.is_empty(), "{:?}", t.diagnostics);
    let list = executable_bodies(FileId(3), &t);
    assert_eq!(list.len(), 12);
    assert_eq!(list[0].id.boundary, BoundaryId::ROOT);
    assert_eq!(list[2].parent, Some(list[1].id));
    assert_eq!(list[3].parent, Some(list[2].id));
    assert_eq!(list[4].parent, list[2].parent);
    assert_eq!(list[2].ssa().signature.parameters[0].name, "x");
    assert!(matches!(
        list[4].declaration,
        Declaration::FunctionExpression(_)
    ));
    assert!(matches!(
        list[5].declaration,
        Declaration::FieldInitializer(_)
    ));
    assert_eq!(calls(&list[5].ssa()), ["load"]);
    assert!(matches!(list[6].declaration, Declaration::StaticBlock(_)));
    assert!(list[7].ssa().signature.constructor);
    assert!(matches!(list[8].declaration, Declaration::Getter(_)));
    assert!(matches!(list[9].declaration, Declaration::Setter(_)));
    assert!(matches!(list[11].declaration, Declaration::ObjectMethod(_)));
    for b in list {
        assert_eq!(b.nodes().next().unwrap().0, LocalNodeIndex(0));
        assert!(
            b.cfg()
                .node_to_local
                .values()
                .all(|i| b.nodes().any(|(j, _)| *i == j))
        );
    }
}

#[test]
fn loose_strict_typeof_and_truthiness_guards() {
    for (code, want) in [
        ("x.use()", Maybe),
        ("if (x == null) return; x.use()", NonNull),
        ("if (null != x) x.use()", NonNull),
        ("if (x === null) x.use()", Null),
        ("if (x === undefined) x.use()", Null),
        ("if (typeof x === 'undefined') x.use()", Null),
        ("if (typeof x !== 'undefined') x.use()", Maybe),
        ("if (x !== null && x !== undefined) x.use()", NonNull),
        (
            "if (x === null || typeof x === 'undefined') return; x.use()",
            NonNull,
        ),
        ("if (x) x.use()", NonNull),
        ("if (!x) x.use()", Maybe),
        ("x && x.use()", NonNull),
        ("x == null || x.use()", NonNull),
        ("x != null ? x.use() : false", NonNull),
        ("x = undefined; if(x !== null) x.use()", Null),
        ("x = null; if(x !== undefined) x.use()", Null),
    ] {
        assert_eq!(receiver(&body(code), "use"), want, "{code}");
    }
}

#[test]
fn independent_null_diagnostics_and_short_circuiting() {
    let b = body(
        "let y=null; y.a; y.b(); y?.[skip()]; y?.c(skipped()).d(); y?.(ignored()); y ??= {}; y.good();",
    );
    let r = analyze_null_diagnostics(&b, &Calls::new(), &FlowConfig::default());
    assert_eq!(r.dereferences.values().filter(|&&n| n == Null).count(), 2);
    assert_eq!(r.dereferences[&call(&b, "good")], NonNull);
    for name in ["skip", "skipped", "c", "d", "ignored"] {
        assert!(!r.reachable.contains(&call(&b, name)), "{name}");
    }
    assert!(b.analyze(&Calls::new()).summary.never_returns);
}

#[test]
fn coalescing_and_logical_operators_return_operands() {
    for (code, want) in [
        ("let y=x??'ok'", NonNull),
        ("let y=x?.name??{}", NonNull),
        ("let y=flag ? null : {}", Maybe),
        ("let y=x||{}", NonNull),
        ("let y=false&&null", NonNull),
        ("let y=0??null", NonNull),
        ("let y; y??='yes'", NonNull),
        ("let y=undefined; y||={}", NonNull),
        ("let y=null; y&&={}", Null),
        ("let y=void side()", Null),
        ("let y=x; if(y==null)y={}", NonNull),
    ] {
        assert_eq!(
            receiver(&body(&format!("{code};y.use();")), "use"),
            want,
            "{code}"
        )
    }
    let b = body("let y={}; y??skip(); y??=skipWrite();");
    let r = b.analyze(&Calls::new());
    for name in ["skip", "skipWrite"] {
        assert!(!r.reachable.contains(&call(&b, name)))
    }
}

#[test]
fn expression_order_and_storage() {
    let b = body(
        "obj()[index()] ??= compute(arg()); const s=`x${first()}${last()}`; new C(make()).method(done());",
    );
    assert_eq!(
        calls(&b),
        [
            "obj", "index", "arg", "compute", "first", "last", "make", "done", "method"
        ]
    );
    for code in [
        "let a={v:null}; a.v.use()",
        "let a=[null]; a[0].use()",
        "let a={};a.v=null; a.v.use()",
        "let {v}= {v:null};v.use()",
    ] {
        assert_eq!(receiver(&body(code), "use"), Null, "{code}");
    }
}

#[test]
fn lexical_writes_are_delayed_until_invocation() {
    for source in [
        "const cb=()=>{x=null;};",
        "const cb=function(){x=undefined;};",
        "function cb(){x=null;}",
    ] {
        let b = body(&format!("x={{}}; {source} x.before();cb();x.after();"));
        assert_eq!(receiver(&b, "before"), NonNull);
        assert_eq!(receiver(&b, "after"), Maybe, "{source}");
    }
    let b = body("x={}; const cb=()=>{let x=null;};cb();x.use();");
    assert_eq!(receiver(&b, "use"), NonNull);
}

#[test]
fn loops_labels_and_switch_fallthrough() {
    for (code, want) in [
        ("x={};while(flag){x=null;break}", Maybe),
        ("x={};do{x=null}while(false)", Null),
        ("x={};for(;;){x=null;break}", Null),
        (
            "x={};outer:for(;;){while(true){break outer}x=null;}",
            NonNull,
        ),
        ("x={};block:{break block;x=null}", NonNull),
        ("x={};switch(1){case 1:break;default:x=null}", NonNull),
        (
            "x={};switch(1){case 1:work();case 2:x=null;break;default:x={}}",
            Null,
        ),
        (
            "x={};switch(2){default:x=null;break;case 2:break;}",
            NonNull,
        ),
        (
            "switch(x){case null:case undefined:return;default:break;}",
            NonNull,
        ),
    ] {
        assert_eq!(
            receiver(&body(&format!("{code} x.use();")), "use"),
            want,
            "{code}"
        );
    }
    for op in ["in", "of"] {
        let b = body(&format!(
            "for(const y {op} items()){{if(y) continue;break;}}"
        ));
        assert_eq!(calls(&b), ["items"]);
        assert!(
            b.instructions
                .values()
                .any(|i| i.op == Opcode::IterationValue)
        );
    }
}

#[test]
fn continue_routes_through_update_and_finally() {
    let b = body(
        "outer:for(let i=0;i<2;step()){try{while(flag){continue outer;}break;}finally{record();}}",
    );
    let r = b.analyze(&Calls::new());
    assert!(r.reachable.contains(&call(&b, "step")));
    assert!(
        b.cfg
            .edges
            .iter()
            .any(|e| e.kind == CfgEdgeKind::UnconditionalCleanup)
    );
    let b = body("try {throw null;} catch(e){e.use();} finally{cleanup();}");
    assert_eq!(receiver(&b, "use"), Null);
    assert!(
        b.analyze(&Calls::new())
            .reachable
            .contains(&call(&b, "cleanup"))
    );
}

#[test]
fn protected_returns_and_resources() {
    for (code, want) in [
        ("try{return null}finally{return 'ok'}", NonNull),
        ("try{throw 0}catch(e){return null}finally{finish()}", Null),
        ("try{throw 0}finally{return null}", Null),
    ] {
        assert_eq!(
            body(code).analyze(&Calls::new()).summary.return_null,
            want,
            "{code}"
        );
    }
    for prefix in ["", "await "] {
        let b = bodies(&format!(
            "async function f(flag){{ {prefix}using r=open(); if(flag)throw 1;return r.use(); }}"
        ))
        .remove(0);
        let cleanups = b
            .instructions
            .values()
            .filter(|i| {
                i.op == Opcode::Cleanup {
                    asynchronous: !prefix.is_empty(),
                }
            })
            .count();
        assert!(cleanups >= 2);
        assert!(
            b.cfg
                .edges
                .iter()
                .any(|e| e.kind == CfgEdgeKind::Exceptional)
        );
        assert!(b.analyze(&Calls::new()).leaks().is_empty());
    }
}

#[test]
fn optional_call_and_computed_key_evaluate_only_on_present_path() {
    let b = body("x?.(arg()); let missing=null; missing?.[side()]?.(skip());");
    assert_eq!(receiver(&b, "x"), NonNull);
    let flow = b.analyze(&Calls::new());
    assert!(flow.reachable.contains(&call(&b, "arg")));
    assert!(!flow.reachable.contains(&call(&b, "side")));
    assert!(!flow.reachable.contains(&call(&b, "skip")));
}

#[test]
fn shadowed_undefined_and_block_scope() {
    let b = body(
        "let y=null; {const undefined='ok'; if(y===undefined)unreachable();undefined.good();} undefined.bad();",
    );
    let r = b.analyze(&Calls::new());
    assert!(!r.reachable.contains(&call(&b, "unreachable")));
    assert_eq!(receiver(&b, "good"), NonNull);
    assert_eq!(receiver(&b, "bad"), Null);
    let b = body("if (flag){var v='ok';} v.use();");
    assert_eq!(receiver(&b, "use"), Maybe);
}

#[test]
fn async_iteration_closes_on_early_exit() {
    let b = bodies("async function f(xs){for await (const x of xs){if(x)break;}}").remove(0);
    let r = b.analyze(&Calls::new());
    for op in [
        Opcode::IterationNext { asynchronous: true },
        Opcode::IterationEnd { asynchronous: true },
    ] {
        assert!(
            b.instructions
                .iter()
                .any(|(id, i)| i.op == op && r.reachable.contains(id)),
            "{op:?}"
        );
    }
}
