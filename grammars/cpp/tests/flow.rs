#![cfg(feature = "sem")]
use lignin_base::FileId;
use lignin_lang_cpp::{CppDeclaration, executable_bodies, parse_cpp, parse_cpp_written};
use lignin_sem::{
    CfgEdgeKind as Edge, CfgNodeId, Opcode as Op, Operand,
    flow::{
        Calls,
        Nullness::{self, *},
        analyze_null_diagnostics,
    },
    ssa::SsaBody,
};

fn bodies(src: &str) -> Vec<SsaBody> {
    let tree = parse_cpp(src);
    assert!(tree.diagnostics.is_empty(), "{src} {:?}", tree.diagnostics);
    executable_bodies(FileId(1), &tree)
        .iter()
        .map(|b| b.ssa())
        .collect()
}
fn body(src: &str) -> SsaBody {
    bodies(src).remove(0)
}
fn derefs(src: &str) -> Vec<Nullness> {
    let b = body(src);
    analyze_null_diagnostics(&b, &Calls::new(), &Default::default())
        .dereferences
        .into_values()
        .collect()
}
fn call(b: &SsaBody, name: &str) -> CfgNodeId {
    b.instructions
        .iter()
        .find_map(|(&k, i)| matches!(&i.op,Op::Call{name:n,..} if n==name).then_some(k))
        .unwrap()
}

#[test]
fn constructors_operators_destructors_and_nested_bodies() {
    let src = "namespace demo { struct S {
        int *p; S(int *x):p(x) { *p; } ~S() { finish(); }
        int operator()() const { return *p; }
        void run(){ auto f=[this](){ return this->p; }; f(); }
        void decl(); S() = delete; }; }";
    let t = parse_cpp(src);
    assert!(t.diagnostics.is_empty(), "{:?}", t.diagnostics);
    let b = executable_bodies(FileId(1), &t);
    assert_eq!(b.len(), 5);
    assert!(matches!(b[0].declaration, CppDeclaration::Constructor(_)));
    assert!(matches!(b[1].declaration, CppDeclaration::Destructor(_)));
    assert!(matches!(b[2].declaration, CppDeclaration::Operator(_)));
    assert!(matches!(b[3].declaration, CppDeclaration::Method(_)));
    assert!(matches!(b[4].declaration, CppDeclaration::Lambda(_)));
    assert_eq!(b[4].parent, Some(b[3].id));
    assert_eq!(b[3].cfg().closures.values().next(), Some(&b[4].id.boundary));
    let ctor = b[0].ssa();
    assert_eq!(ctor.signature.owner, "demo::S");
    assert!(ctor.signature.constructor);
    assert!(ctor.instructions.values().any(|i| i.op == Op::Store));
    assert_eq!(b[2].ssa().signature.name, "operator()");
    let written = "#if 0\nvoid off(){}\n#endif\nvoid on(){}";
    assert_eq!(bodies(written).len(), 1);
    assert_eq!(
        executable_bodies(FileId(1), &parse_cpp_written(written)).len(),
        2
    );
}

#[test]
fn pointer_guards_condition_declarations_and_initializers() {
    assert_eq!(
        derefs(
            "void f(S *p){p->m(); if(p) p->a(); if(!p) p->b(); p && p->c(); !p || p->d();
        p=nullptr; *p; p=NULL; p[1];}"
        ),
        [Maybe, NonNull, Null, NonNull, NonNull, Null, Null]
    );
    assert_eq!(
        derefs(
            "int f(){if(auto* p=get())return *p; if(auto q=get();q!=nullptr)return *q; return 0;}"
        ),
        [NonNull, NonNull]
    );
    assert_eq!(
        derefs("void f(int *p){if(auto* q=p) *q; else *q; *p;}"),
        [NonNull, Null, Maybe]
    );
}

#[test]
fn references_and_this_have_storage() {
    assert_eq!(
        derefs("struct S {int m; void f(const S& a, S &b) {this->m; a.m; b.run();} };"),
        [NonNull, NonNull, NonNull]
    );
    assert_eq!(
        derefs("void f(){int x=1; int *p=&x; int *&r=p; r=nullptr; *p;}").last(),
        Some(&Null)
    );
}

#[test]
fn smart_handles_and_optional_presence() {
    assert_eq!(
        derefs(
            "void f(){auto p=std::make_unique<S>(); p->ok(); S *raw=p.release();
        raw->ok(); p->empty(); p.reset(new S()); p.get()->ok(); p.reset(); *p; }"
        ),
        [NonNull, NonNull, Null, NonNull, Null]
    );
    assert_eq!(
        derefs(
            "void f(std::shared_ptr<S> p){if(p) p->ok(); p=std::make_shared<S>(); *p; p.reset(); p->empty();}"
        ),
        [NonNull, NonNull, Null]
    );
    assert_eq!(
        derefs("void f(std::optional<S> x){if(x.has_value())x->ok(); x.reset(); *x;}"),
        [NonNull, Null]
    );
    let b =
        body("void f(){std::optional<int> x; try { x.value(); bad(); } catch (...) { caught(); }}");
    let r = b.analyze(&Calls::new());
    assert!(r.reachable.contains(&call(&b, "caught")));
    assert!(!r.reachable.contains(&call(&b, "bad")));
}

#[test]
fn try_catch_rethrow_and_function_try_blocks() {
    let b = body(
        "void run(){try {try {throw 1;} catch(int e){throw;} catch(...){throw;}} catch(...) {recover();}}",
    );
    let r = b.analyze(&Calls::new());
    assert!(r.reachable.contains(&call(&b, "recover")));
    assert_eq!(
        b.instructions
            .values()
            .filter(|i| i.op == Op::Throw)
            .count(),
        3
    );
    assert!(b.instructions.values().any(|i| i.op == Op::CaughtException));
    let ctor = body("struct S{int x; S() try :x(get()) {} catch(...) {log();}};");
    assert!(
        ctor.analyze(&Calls::new())
            .reachable
            .contains(&call(&ctor, "log"))
    );
}

fn cleanups_after(b: &SsaBody, start: CfgNodeId) -> Vec<String> {
    let mut names = vec![];
    let mut cur = start;
    for _ in 0..b.cfg.node_count {
        let edges = b
            .cfg
            .edges
            .iter()
            .filter(|e| e.from == cur)
            .collect::<Vec<_>>();
        let [edge] = edges.as_slice() else { break };
        cur = edge.to;
        if let Some(inst) = b.cfg.instructions.get(&cur)
            && matches!(inst.op, Op::Cleanup { .. })
            && let Operand::Local(p) = &inst.inputs[0]
        {
            names.push(p.name.clone());
        }
    }
    names
}

#[test]
fn raii_unwinds_in_reverse_on_each_continuation() {
    for exit in ["return 7;", "throw 42;"] {
        let src = format!(
            "int f(Mutex& m){{Guard a; std::lock_guard<Mutex> b(m); auto c=std::make_unique<int>(); {exit} }}"
        );
        let b = body(&src);
        let start = b
            .cfg
            .instructions
            .iter()
            .find_map(|(&k, i)| matches!(i.op, Op::Return | Op::Throw).then_some(k))
            .unwrap();
        let kind = if exit.starts_with("throw") {
            Edge::Exceptional
        } else {
            Edge::UnconditionalCleanup
        };
        assert!(
            b.cfg
                .edges
                .iter()
                .any(|e| e.from == start && e.kind == kind)
        );
        assert_eq!(
            cleanups_after(&b, start),
            ["c", "b", "a"],
            "{:?}",
            b.cfg.instructions
        );
    }
    let b = body("void f(){while(true){Guard first; Guard second; break;} after();}");
    let r = b.analyze(&Calls::new());
    assert!(r.reachable.contains(&call(&b, "after")));
    let released: Vec<_> = b
        .cfg
        .instructions
        .iter()
        .filter_map(|(id, i)| {
            if matches!(i.op, Op::Cleanup { .. })
                && let Operand::Local(p) = &i.inputs[0]
                && r.reachable.contains(id)
            {
                Some(p.name.as_str())
            } else {
                None
            }
        })
        .collect();
    assert!(released.ends_with(&["second", "first"]), "{released:?}");
}

#[test]
fn loop_update_and_normal_scope_exit_are_ordered() {
    let b = body("void run(){for(int i=0;i<2;++i){Guard a; if(i)continue; step();} done();}");
    let r = b.analyze(&Calls::new());
    assert!(r.reachable.contains(&call(&b, "done")));
    assert!(r.reachable.contains(&call(&b, "step")));
    assert!(
        b.instructions
            .values()
            .any(|i| i.op == Op::Binary(lignin_sem::Binary::Add))
    );
    let b = body("void visit(Items& items){for (auto *p : items){if(p) *p;}}");
    let r = b.analyze(&Calls::new());
    assert!(b.instructions.values().any(|i| i.op == Op::IterationValue));
    assert!(r.dereferences.values().all(|n| *n == NonNull));
    let b = body("void done(){Guard first; Guard second; finish();}");
    let after = b
        .cfg
        .instructions
        .iter()
        .find_map(|(&k, i)| {
            (i.op == Op::CallResult)
                .then_some(k)
                .filter(|_| i.inputs == [Operand::Result(call(&b, "finish"))])
        })
        .unwrap();
    assert_eq!(cleanups_after(&b, after), ["second", "first"]);
}

#[test]
fn writes_to_reference_captures_take_effect_only_at_invocation() {
    for (capture, expected) in [
        ("[&]", Maybe),
        ("[&p]", Maybe),
        ("[=]", NonNull),
        ("[p]", NonNull),
        ("[=,&p]", Maybe),
    ] {
        let src = format!(
            "void f(){{int x; int *p=&x; auto clear={capture}() mutable {{p=nullptr;}}; *p; clear(); *p;}}"
        );
        let b = body(&src);
        let r = analyze_null_diagnostics(&b, &Calls::new(), &Default::default());
        let loads: Vec<_> = r
            .dereferences
            .iter()
            .filter_map(|(id, n)| (b.instructions[id].op == Op::Load).then_some(*n))
            .collect();
        assert_eq!(loads, [NonNull, expected], "{src} {:?}", b.cfg.instructions);
    }
}
