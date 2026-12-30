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
        symbol,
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
