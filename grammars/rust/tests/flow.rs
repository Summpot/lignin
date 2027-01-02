#![cfg(feature = "sem")]

use lignin_base::FileId;
use lignin_lang_rust::{RustDeclaration, executable_bodies, parse_rust};
use lignin_sem::{CfgNodeId, Opcode as Op, cfg::ValueReceiver, flow::*, ssa::SsaBody};

fn bodies(src: &str) -> Vec<SsaBody> {
    let t = parse_rust(src);
    assert!(
        t.diagnostics.is_empty(),
        "{src} {:?}",
        t.diagnostics.first()
    );
    executable_bodies(FileId(1), &t)
        .iter()
        .map(|b| b.ssa())
        .collect()
}
fn body(code: &str) -> SsaBody {
    bodies(&format!("fn f(opt:Option<i32>, flag:bool){{ {code} }}")).remove(0)
}
fn call(b: &SsaBody, name: &str) -> CfgNodeId {
    b.instructions
        .iter()
        .find_map(|(&k, i)| matches!(&i.op,Op::Call{name:n,..} if n==name).then_some(k))
        .unwrap_or_else(|| panic!("missing {name}: {:?}", b.instructions))
}

#[test]
fn declarations_and_nested_boundaries() {
    let t = parse_rust(
        "trait T { fn absent(); fn defaulted(&self) {} } struct S; impl T for S { fn absent(){} } impl S { fn new()->Self{S} fn change(&mut self){} } fn f(){fn inner(){} let c=|x|x;}",
    );
    assert!(t.diagnostics.is_empty(), "{:?}", t.diagnostics);
    let b = executable_bodies(FileId(2), &t);
    assert_eq!(b.len(), 7);
    assert_eq!(b[5].parent, Some(b[4].id));
    assert_eq!(b[6].parent, Some(b[4].id));
    assert!(matches!(b[6].declaration, RustDeclaration::Closure(_)));
    assert_eq!(b[6].ssa().signature.parameters[0].name, "x");
    assert!(b[2].ssa().signature.is_static);
    assert!(!b[3].ssa().signature.is_static);
    for body in b {
        let nodes = body
            .nodes()
            .map(|(i, _)| i)
            .collect::<std::collections::BTreeSet<_>>();
        assert!(body.cfg().node_to_local.values().all(|i| nodes.contains(i)));
    }
}

#[test]
fn absent_payload_faults_in_both_queries() {
    for code in [
        "None.unwrap()",
        "None::<i32>.expect(\"missing\")",
        "Err(42).unwrap()",
        "Some(None).unwrap().unwrap()",
    ] {
        let b = body(&format!("{code}; after();"));
        let operations = &b.bindings.context.operations;
        assert!(!operations.optional_constructions.is_empty());
        for r in [
            b.analyze(&Calls::new()),
            analyze_null_diagnostics(&b, &Calls::new(), &FlowConfig::default()),
        ] {
            assert!(
                r.reachable.contains(&b.cfg.exception_exit.unwrap()),
                "{code}"
            );
            assert!(!r.reachable.contains(&call(&b, "after")), "{code}");
            assert!(r.summary.never_returns);
            // The value receiver has storage. It is the operand at the
            // checked address, not the storage, that is absent.
            assert!(b.instructions.iter().any(|(site, inst)| {
                matches!(inst.op, Op::FieldAddr(_))
                    && operations.value_receivers.get(&b.cfg.node_to_local[site])
                        == Some(&ValueReceiver::Unwrap)
                    && r.operands
                        .get(&(*site, 0))
                        .is_some_and(|v| v.nullness == Nullness::Null)
            }));
        }
    }
}

#[test]
fn constructors_and_presence_guards() {
    for code in [
        "Some(opt).unwrap();",
        "Ok(1).expect(\"ok\");",
        "if opt.is_some(){opt.unwrap();}",
        "if !opt.is_none(){opt.unwrap();}",
        "if opt.is_none() || opt.unwrap()>0 {}",
        "if opt.is_some() && opt.unwrap()>0 {}",
        "if let Some(v)=opt {opt.unwrap();}",
        "match opt {Some(v) if flag=>opt.unwrap(),Some(v)=>v,None=>0};",
        "let Some(v)=opt else{return}; opt.unwrap();",
        "while let Some(v)=opt {opt.unwrap();break;}",
    ] {
        let b = body(code);
        let r = b.analyze(&Calls::new());
        assert!(
            !r.reachable.contains(&b.cfg.exception_exit.unwrap()),
            "{code}: {:?}",
            b.instructions
        );
        assert!(r.reachable.contains(&b.cfg.normal_exit), "{code}");
    }
    let b = bodies("fn f(r:Result<i32,E>){ if r.is_err(){return} if r.is_ok(){r.unwrap();} }")
        .remove(0);
    assert!(b.analyze(&Calls::new()).summary.no_throw);
}

#[test]
fn let_else_match_and_try_propagate_the_selected_value() {
    for (code, expected) in [
        (
            "let Some(x)=Some(None) else{return Some(1)}; x",
            Nullness::Null,
        ),
        (
            "match Some(None) { None=>Some(1),Some(inner)=>inner }",
            Nullness::Null,
        ),
        ("let a=None?; Some(a)", Nullness::Null),
        ("let a=Some(1)?; Some(a)", Nullness::NonNull),
        ("let x=opt?; opt.unwrap(); Some(x)", Nullness::Maybe),
        ("let x=Err(1)?; Ok(x)", Nullness::Null),
        ("if flag {{Some(1)}} else {Some(2)}", Nullness::NonNull),
        ("None;", Nullness::NonNull),
    ] {
        let r = body(code).analyze(&Calls::new());
        assert!(r.summary.no_throw, "{code}");
        assert_eq!(r.summary.return_null, expected, "{code}");
    }
}

#[test]
fn loops_labels_and_divergence() {
    for code in [
        "loop {break Some(1)}",
        "'outer: loop {loop {break 'outer Some(1)}}",
        "'out: { if flag {break 'out Some(1)} Some(2) }",
        "if flag {panic!()} else {Some(1)}",
        "while flag {if flag {continue} break;} Some(2)",
    ] {
        let b = body(code);
        let r = b.analyze(&Calls::new());
        assert_eq!(r.summary.return_null, Nullness::NonNull, "{code}");
        assert!(!r.summary.never_returns, "{code}");
    }
    for code in ["panic!();", "unreachable!()", "todo!()", "loop {continue;}"] {
        assert!(
            body(code).analyze(&Calls::new()).summary.never_returns,
            "{code}"
        );
    }
    let b = body("for i in 0..10 { if flag {continue} if i>5 {break} }");
    for op in [
        Op::IterationValue,
        Op::IterationEnd {
            asynchronous: false,
        },
    ] {
        assert!(b.instructions.values().any(|i| i.op == op))
    }
}

#[test]
fn assignments_destructuring_fields_indices_and_references() {
    for code in [
        "let (a,b)=(Some(1),None);b",
        "let mut x=Some(1); let p=&mut x; *p=None; x",
        "let x=None; let p=&x; *p",
        "let mut a=[Some(1),Some(2)]; a[1]=None; a[1]",
        "let mut s=S {x:Some(1)}; s.x=None; s.x",
        "let S{x:v}=S{x:None}; v",
        "let t=(Some(1),None); t.1",
        "match Some(None) {Some(Some(_))=>Some(1),_=>None}",
        "let mut i=1;i+=2;if i==3 {None}else{Some(1)}",
    ] {
        let b = body(code);
        assert_eq!(
            b.analyze(&Calls::new()).summary.return_null,
            Nullness::Null,
            "{code}: {:?}",
            b.instructions
        );
    }
}

#[test]
fn captures_are_live_only_when_invoked() {
    for (invoke, expected) in [("", Nullness::NonNull), ("clear();", Nullness::Maybe)] {
        let b = body(&format!(
            "let mut x=Some(1);let mut clear=||{{x=None;}}; {invoke} x"
        ));
        assert_eq!(b.cfg.closures.len(), 1);
        assert_eq!(b.analyze(&Calls::new()).summary.return_null, expected);
    }
}

#[test]
fn drop_releases_owned_values_once_on_each_exit() {
    for code in [
        "let x=open(); if flag {drop(x);}",
        "let x=open(); if flag {return;} panic!();",
        "loop {let x=open(); break;}",
        "let mut x=open(); x=other();",
    ] {
        let b = body(code);
        let mut calls = Calls::new();
        calls.insert(
            call(&b, "open"),
            FunctionSummary {
                returns_owned: true,
                return_null: Nullness::NonNull,
                ..Default::default()
            },
        );
        let r = b.analyze(&calls);
        assert!(r.leaks().is_empty(), "{code}: {:?}", r.leaks());
        assert!(r.violations.is_empty(), "{code}: {:?}", r.violations);
        assert!(
            b.instructions
                .values()
                .any(|i| matches!(i.op, Op::Cleanup { .. }))
        );
    }
}
