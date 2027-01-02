#![cfg(feature = "sem")]

use lignin_base::FileId;
use lignin_lang_java::{JavaDeclaration, executable_bodies, parse_java};
use lignin_sem::{
    Binary, CfgEdgeKind, CfgNodeId, Opcode as Op,
    flow::{Calls, FunctionSummary, Nullness},
    ssa::SsaBody,
};

fn body(code: &str) -> SsaBody {
    let t = parse_java(&format!(
        "class C {{ Object m(Object x, boolean flag, int i) {{ {code} }} }}"
    ));
    assert!(
        t.diagnostics.is_empty(),
        "{code} {:?}",
        t.diagnostics.first()
    );
    executable_bodies(FileId(1), &t)[0].ssa()
}

fn call(b: &SsaBody, name: &str) -> CfgNodeId {
    b.instructions
        .iter()
        .find_map(|(&id, inst)| matches!(&inst.op,Op::Call{name:n,..} if n==name).then_some(id))
        .unwrap_or_else(|| panic!("missing {name}: {:?}", b.instructions))
}

#[test]
fn executable_boundaries_and_nested_owners() {
    let t = parse_java(
        "package p; abstract class C { static { a(); } { b(); } C() {} abstract void skip(); void m(Object x){ Runnable r=()->x.go(); Object o=new Object(){void inner(){}}; } } record R(String s) {R {check(s);}}",
    );
    assert!(t.diagnostics.is_empty(), "{:?}", t.diagnostics.first());
    let bodies = executable_bodies(FileId(1), &t);
    assert_eq!(bodies.len(), 7);
    assert!(matches!(
        bodies[0].declaration,
        JavaDeclaration::StaticInitializer(_)
    ));
    assert!(bodies[0].ssa().signature.is_static);
    assert!(matches!(
        bodies[1].declaration,
        JavaDeclaration::InstanceInitializer(_)
    ));
    assert!(bodies[2].ssa().signature.constructor);
    assert_eq!(bodies[3].ssa().signature.owner, "p.C");
    assert_eq!(bodies[4].parent, Some(bodies[3].id));
    assert_eq!(bodies[5].parent, Some(bodies[3].id));
    assert!(
        bodies[5]
            .ssa()
            .signature
            .owner
            .starts_with("p.C.$anonymous")
    );
    assert_eq!(bodies[6].ssa().signature.parameters[0].name, "s");
    for b in bodies {
        let nodes: std::collections::BTreeMap<_, _> = b.nodes().collect();
        assert!(
            b.cfg()
                .node_to_local
                .values()
                .all(|id| nodes.contains_key(id))
        );
    }
}

#[test]
fn guards_short_circuit_and_patterns() {
    for code in [
        "if(x!=null) x.use();",
        "if(x==null)return null; x.use();",
        "return x!=null && x.use();",
        "return x==null || x.use();",
        "return x==null ? null : x.use();",
        "if(x instanceof Foo) x.use();",
        "if(x instanceof Foo f && flag) f.use();",
        "if(!(x instanceof Foo f)) return null; f.use();",
        "Object y=new Foo(); ((Foo)y).use();",
        "new Foo[3].use();",
        "this.use();",
        "super.use();",
    ] {
        let b = body(code);
        let r = b.analyze(&Calls::new());
        assert_eq!(
            r.dereferences.get(&call(&b, "use")),
            Some(&Nullness::NonNull),
            "{code} {:?}",
            b.instructions
        );
    }
}

#[test]
fn null_and_unreachable_operands() {
    for (code, want) in [
        ("x.use();", Nullness::Maybe),
        ("Object a=null; a.use();", Nullness::Null),
        ("if(x==null)x.use();", Nullness::Null),
    ] {
        let b = body(code);
        assert_eq!(
            b.analyze(&Calls::new()).dereferences[&call(&b, "use")],
            want
        );
    }
    let b = body("return false && x.use();");
    assert!(
        !b.instructions
            .values()
            .any(|i| matches!(i.op, Op::Call { .. }))
    );
}

#[test]
fn assignments_and_heap_locations() {
    let b = body(
        "Foo a=new Foo(); a.field=null; Object[] xs={a}; xs[0].field=new Foo(); a.field.use();",
    );
    assert_eq!(
        b.analyze(&Calls::new()).dereferences[&call(&b, "use")],
        Nullness::NonNull
    );
    let b = body("int[] a=new int[3]; a[i++] += next(); i >>>= 1; return ~i;");
    for op in [Op::IndexAddr, Op::Store, Op::Binary(Binary::UnsignedShr)] {
        assert_eq!(
            b.instructions.values().filter(|i| i.op == op).count(),
            1,
            "{op:?}"
        );
    }
    assert!(
        b.cfg.dominates(
            call(&b, "next"),
            b.instructions
                .iter()
                .find(|(_, i)| i.op == Op::Store)
                .unwrap()
                .0
                .to_owned()
        )
    );
}

#[test]
fn enhanced_for_checks_source_and_indexes_only_arrays() {
    for (ty, indexed) in [("Foo[]", true), ("Iterable<Foo>", false)] {
        let b = body(&format!("{ty} xs=source(); for(var y : xs){{ y.use(); }}"));
        let start = b
            .instructions
            .iter()
            .find(|(_, i)| {
                i.op == Op::IterationStart {
                    asynchronous: false,
                    indexed,
                }
            })
            .unwrap()
            .0;
        assert_eq!(
            b.analyze(&Calls::new()).dereferences[start],
            Nullness::Maybe
        );
        assert_eq!(
            b.type_name(b.instructions[&call(&b, "use")].inputs[0]),
            Some("Foo")
        );
    }
}

#[test]
fn loops_labels_and_fallthrough() {
    let b = body(
        "outer: for(int j=0;j<3;j++){while(flag){if(j==0)continue outer; break outer;} do{step();}while(flag);} switch(i){case 0:x=new Foo();case 1:break;default:return null;} return x;",
    );
    assert_eq!(
        b.cfg
            .roles
            .values()
            .filter(|r| **r == lignin_sem::CfgNodeRole::LoopHeader)
            .count(),
        3
    );
    assert!(
        b.cfg
            .branch_edges
            .iter()
            .any(|edge| edge.kind == lignin_sem::CfgBranchKind::Fallthrough)
    );
    assert!(
        b.analyze(&Calls::new())
            .reachable
            .contains(&call(&b, "step"))
    );
}

#[test]
fn switch_results_and_yields() {
    for code in [
        "return switch(i){case 1,2 -> new Foo();default -> {yield new Bar();}};",
        "return switch(x){case Foo f when flag -> f;default -> new Foo();};",
        "return switch(i){case 1:yield new Foo();default:throw new E();};",
    ] {
        let b = body(code);
        assert_eq!(
            b.analyze(&Calls::new()).summary.return_null,
            Nullness::NonNull,
            "{code} {:?}",
            b.instructions
        );
    }
}

#[test]
fn resource_cleanup_and_exception_routes() {
    let b = body(
        "try(Res a=open();Res b=open()){if(flag)return a;throw new E();} catch(E e){e.use();} finally{finish();}",
    );
    let calls = b
        .instructions
        .iter()
        .filter_map(|(&id, i)| {
            matches!(&i.op,Op::Call{name,..} if name=="open").then_some((
                id,
                FunctionSummary {
                    returns_owned: true,
                    return_null: Nullness::NonNull,
                    ..Default::default()
                },
            ))
        })
        .collect::<Calls>();
    assert_eq!(calls.len(), 2);
    let r = b.analyze(&calls);
    assert!(r.leaks().is_empty(), "{:?}", r.transitions);
    assert_eq!(r.dereferences[&call(&b, "use")], Nullness::NonNull);
    assert!(r.reachable.contains(&call(&b, "close")));
    assert!(r.reachable.contains(&call(&b, "finish")));
    assert!(
        b.cfg
            .edges
            .iter()
            .any(|e| e.kind == CfgEdgeKind::UnconditionalCleanup)
    );
    assert!(
        b.cfg
            .edges
            .iter()
            .any(|e| e.kind == CfgEdgeKind::Exceptional)
    );
    assert!(
        b.instructions
            .values()
            .any(|i| matches!(i.op, Op::Cleanup { .. }))
    );
}

#[test]
fn monitors_and_null_resources() {
    let b = body("synchronized(x){x.use();x=null;return x;}");
    let r = b.analyze(&Calls::new());
    let (&id, enter) = b
        .instructions
        .iter()
        .find(|(_, i)| i.op == Op::MonitorEnter)
        .unwrap();
    assert_eq!(r.dereferences[&id], Nullness::Maybe);
    assert_eq!(r.dereferences[&call(&b, "use")], Nullness::NonNull);
    assert!(
        b.instructions
            .values()
            .any(|i| i.op == Op::MonitorExit && i.inputs == enter.inputs)
    );
    let b = body("Res r=null;try(r){work();}");
    assert!(
        !b.analyze(&Calls::new())
            .reachable
            .contains(&call(&b, "close"))
    );
}

#[test]
fn standalone_static_qualifiers_are_not_receivers() {
    let tree = parse_java(
        "class T { static Object shared; static void run(){} void m() {T.shared=new Object();T.shared.use();T.run();} }",
    );
    let b = executable_bodies(FileId(1), &tree)[1].ssa();
    let r = b.analyze(&Calls::new());
    assert_eq!(r.dereferences[&call(&b, "use")], Nullness::NonNull);
    assert!(!r.dereferences.contains_key(&call(&b, "run")));
    assert_eq!(r.dereferences.len(), 1);
}

#[test]
fn finally_overrides_pending_returns_and_resources_close_in_reverse_order() {
    let b = body("try{return null;}finally{return new Object();}");
    assert_eq!(
        b.analyze(&Calls::new()).summary.return_null,
        Nullness::NonNull
    );
    let b = body("try(Res a=new Res();Res b=new Res()){return x;}");
    let r = b.analyze(&Calls::new());
    let mut normal = vec![b.cfg.entry];
    let mut seen = std::collections::BTreeSet::new();
    let mut order = Vec::new();
    while let Some(node) = normal.pop() {
        if !seen.insert(node) {
            continue;
        }
        if let Some(inst) = b.cfg.instructions.get(&node)
            && matches!(&inst.op,Op::Call{name,..} if name=="close")
            && let lignin_sem::Operand::Local(p) = &inst.inputs[0]
        {
            order.push(p.name.as_str());
        }
        normal.extend(
            b.cfg
                .edges
                .iter()
                .filter(|e| {
                    e.from == node
                        && e.kind != CfgEdgeKind::Exceptional
                        && r.feasible_edges.contains(&(node, e.to))
                })
                .map(|e| e.to),
        );
    }
    assert_eq!(order, ["b", "a"]);
    assert!(r.leaks().is_empty());
}

#[test]
fn switch_default_requires_a_non_null_selector_unless_matched_explicitly() {
    for code in [
        "switch(x){default:x.use();}",
        "switch(x){case null:break;default:x.use();}",
    ] {
        let b = body(code);
        assert_eq!(
            b.analyze(&Calls::new()).dereferences[&call(&b, "use")],
            Nullness::NonNull
        );
    }
    let b = body("switch(x){case null,default -> x.use();}");
    assert_eq!(
        b.analyze(&Calls::new()).dereferences[&call(&b, "use")],
        Nullness::Maybe
    );
}
