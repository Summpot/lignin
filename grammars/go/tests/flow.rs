#![cfg(feature = "sem")]
use lignin_base::FileId;
use lignin_lang_go::{GoDeclaration, executable_bodies, parse_go};
use lignin_sem::{
    CfgBranchKind, CfgEdgeKind, CfgNodeId, Opcode,
    flow::{Calls, FlowConfig, Nullness, analyze, analyze_null_diagnostics},
    ssa::SsaBody,
};

fn body(src: &str) -> SsaBody {
    let t = parse_go(&format!("package p\n{src}\n"));
    assert!(t.diagnostics.is_empty(), "{:?}", t.diagnostics);
    executable_bodies(FileId(1), &t)[0].ssa()
}

fn calls(b: &SsaBody, name: &str) -> Vec<CfgNodeId> {
    b.instructions
        .iter()
        .filter_map(|(&k, i)| matches!(&i.op,Opcode::Call{name:n,..} if n==name).then_some(k))
        .collect()
}

#[test]
fn declarations_and_nested_boundaries() {
    let t = parse_go(
        "package p\nfunc init(){}\nfunc f()\nfunc (r *T) M(x,y int){ g:=func(){f()}; g() }\nfunc init(){}",
    );
    let b = executable_bodies(FileId(2), &t);
    assert_eq!(b.len(), 4);
    assert!(matches!(b[0].declaration, GoDeclaration::Init(_)));
    assert!(matches!(b[1].declaration, GoDeclaration::Method(_)));
    assert!(matches!(b[2].declaration, GoDeclaration::Literal(_)));
    assert_eq!(b[2].parent, Some(b[1].id));
    let m = b[1].ssa();
    assert_eq!(m.signature.owner, "p.T");
    assert_eq!(m.signature.parameters[0].ty, "int");
    assert_eq!(m.cfg.closures.values().next(), Some(&b[2].id.boundary));
    assert!(calls(&m, "f").is_empty());
    assert_eq!(calls(&b[2].ssa(), "f").len(), 1);
    assert!(b[1].nodes().count() > 1);
}

#[test]
fn nil_guards_short_circuit_and_early_return() {
    let b = body(
        "func f(p *S, err error){
            if err != nil { err.Error(); return }
            if p != nil && p.X > 0 { p.Use() }
            if q:=p; q==nil || q.OK() { return }
            p.After()
        }",
    );
    let r = b.analyze(&Calls::new());
    assert_eq!(r.dereferences.len(), 5, "{:?}", b.instructions);
    assert!(
        r.dereferences.values().all(|n| *n == Nullness::NonNull),
        "{:?}",
        r.dereferences
    );
}

#[test]
fn addresses_allocations_and_zero_pointer_diagnostics() {
    let b = body(
        "func f(){
            x:=1; p:=&x; *p=2
            if x!=2 {bad()}
            q:=&S{}; q.Use(); new(S).Read()
            m:=make([]int,1); _=m[0]
            var z *S; _=z.X; _=*z
        }",
    );
    let r = analyze_null_diagnostics(&b, &Calls::new(), &Default::default());
    assert!(!r.reachable.contains(&calls(&b, "bad")[0]));
    assert_eq!(
        r.dereferences
            .values()
            .filter(|n| **n == Nullness::Null)
            .count(),
        2,
        "{:?}",
        r.dereferences
    );
    assert!(!r.dereferences.values().any(|n| *n == Nullness::Maybe));
}

#[test]
fn simultaneous_assignment_and_named_returns() {
    for src in [
        "func f()(p *S){var x *S; y:=new(S); x,y=y,x; p=x; return}",
        "func f()(p *S){return new(S)}",
    ] {
        let b = body(src);
        assert_eq!(
            b.analyze(&Calls::new()).summary.return_null,
            Nullness::NonNull,
            "{:?}",
            b.instructions
        );
    }
    let b = body("func f()(p *S){return}");
    assert_eq!(b.analyze(&Calls::new()).summary.return_null, Nullness::Null);
}

#[test]
fn deferred_receivers_are_frozen_and_both_exits_unwind_in_reverse() {
    let b = body(
        "func f(stop bool){p:=new(S); defer p.First(); defer p.Second(); p=nil; if stop {panic(1)}; return}",
    );
    let r = b.analyze(&Calls::new());
    let first = calls(&b, "First");
    let second = calls(&b, "Second");
    assert_eq!((first.len(), second.len()), (2, 2));
    assert!(r.reachable.contains(&b.cfg.normal_exit));
    assert!(r.reachable.contains(&b.cfg.exception_exit.unwrap()));
    for (a, z) in second.iter().zip(&first) {
        assert_eq!(r.dereferences[a], Nullness::NonNull);
        assert_eq!(r.dereferences[z], Nullness::NonNull);
        let mut seen = std::collections::BTreeSet::from([*a]);
        while !seen.contains(z) {
            let old = seen.len();
            for &(from, to) in &r.feasible_edges {
                if seen.contains(&from) {
                    seen.insert(to);
                }
            }
            assert_ne!(seen.len(), old);
        }
    }
    assert!(
        b.cfg
            .edges
            .iter()
            .filter(|e| e.kind == CfgEdgeKind::UnconditionalCleanup)
            .count()
            >= 4
    );
}

#[test]
fn conditional_defer_and_recovery() {
    let b = body(
        "func f(){ if false {defer skip()}; defer func(){recover()}(); panic(1); unreachable() }",
    );
    let r = b.analyze(&Calls::new());
    assert!(calls(&b, "skip").iter().all(|s| !r.reachable.contains(s)));
    assert!(calls(&b, "unreachable").is_empty());
    assert!(r.reachable.contains(&b.cfg.normal_exit));
}

#[test]
fn loops_labels_and_switch_edges() {
    let b = body(
        "func f(xs []*S,n int){
            outer: for k,v:=range xs {
                if v==nil {continue}
                switch k {
                case 1: v.Use(); fallthrough
                case 2: continue outer
                default: break
                }
            }
            for i:=0;i<n;i++{tick()}
            for n>0 {n--}
            for {break}
            goto done
            skip()
            done: end()
        }",
    );
    assert!(
        b.instructions
            .values()
            .any(|i| i.op == Opcode::IterationValue),
        "{:?}",
        b.instructions
    );
    assert_eq!(
        b.cfg
            .branch_edges
            .iter()
            .filter(|e| e.kind == CfgBranchKind::LoopBack)
            .count(),
        3
    );
    assert!(
        b.cfg
            .branch_edges
            .iter()
            .any(|e| e.kind == CfgBranchKind::Fallthrough)
    );
    assert!(calls(&b, "skip").is_empty());
    assert_eq!(calls(&b, "end").len(), 1);
    assert_eq!(
        b.analyze(&Calls::new()).dereferences[&calls(&b, "Use")[0]],
        Nullness::NonNull
    );
}

#[test]
fn type_cases_comma_ok_select_and_slices() {
    let b = body(
        "func f(x any, ch chan int, a []int){
            v,ok:=x.(*S)
            if ok {use(v)}
            switch w:=x.(type){case *S: w.M(); case nil: empty()}
            select {
            case ch<-len(a): send()
            case k:= <-ch: receive(k)
            default: other()
            }
            switch {case cap(a)>0: a=append(a[:1],1)}
            close(ch)
        }",
    );
    assert_eq!(
        b.instructions
            .values()
            .filter(|i| matches!(i.op, Opcode::TypeTest(_)))
            .count(),
        2
    );
    for name in [
        "use", "M", "empty", "send", "receive", "other", "cap", "len", "append", "close",
    ] {
        assert_eq!(calls(&b, name).len(), 1, "{name}")
    }
    assert_eq!(
        b.analyze(&Calls::new()).dereferences[&calls(&b, "M")[0]],
        Nullness::NonNull
    );
}

#[test]
fn only_invoked_closures_invalidate_captured_cells() {
    let b = body("func f(){p:=new(S); g:=func(){p=nil}; p.Before(); g(); p.After()}");
    let r = b.analyze(&Calls::new());
    assert_eq!(r.dereferences[&calls(&b, "Before")[0]], Nullness::NonNull);
    assert_eq!(r.dereferences[&calls(&b, "After")[0]], Nullness::Maybe);
}

#[test]
fn select_saves_channel_operands_before_choosing_an_arm() {
    let b = body(
        "func f(a []int){select {case sendCh() <- value(): sent(); case a[index()] = <-recvCh(): got(); default: idle()}}",
    );
    let site = |name| calls(&b, name)[0];
    for name in ["sendCh", "value", "recvCh"] {
        assert!(b.cfg.dominates(site(name), site("idle")), "{name}");
    }
    assert!(b.cfg.dominates(site("index"), site("got")));
    assert!(!b.cfg.dominates(site("index"), site("idle")));
}

#[test]
fn explicit_var_address_and_zero_result() {
    let b = body("func f()(ok bool){x:=1; var p *int; p=&x; *p=2; if x==2 {return}; return true}");
    assert_eq!(b.analyze(&Calls::new()).summary.return_truth, Some(false));
}

#[test]
fn a_conditional_registration_stays_live_until_function_exit() {
    let b = body("func f(p *S){if p!=nil {defer p.Close()}; work(); return}");
    let r = b.analyze(&Calls::new());
    let work = calls(&b, "work")[0];
    for close in calls(&b, "Close") {
        assert!(b.cfg.dominates(work, close));
        assert_eq!(r.dereferences[&close], Nullness::NonNull);
    }
}

#[test]
fn nil_pointer_receivers_can_enter_methods() {
    let b = body("type S struct{X int}\nfunc (s *S) F(){if s==nil {empty(); return}; _=s.X}");
    let r = b.analyze(&Calls::new());
    assert!(r.reachable.contains(&calls(&b, "empty")[0]));
    assert_eq!(
        r.dereferences.values().copied().collect::<Vec<_>>(),
        [Nullness::NonNull]
    );
}

#[test]
fn storing_an_open_file_on_the_receiver_transfers_ownership() {
    let b = body(
        "func (r *Reader) Open() {
            f, err := os.Open(path)
            if err != nil { return }
            alias := r
            alias.handle = f
        }",
    );
    assert!(b.analyze(&Calls::new()).leaks().is_empty());
    let strict = FlowConfig {
        transfer_on_store: false,
        ..Default::default()
    };
    assert_eq!(analyze(&b, &Calls::new(), &strict).leaks().len(), 1);
}
