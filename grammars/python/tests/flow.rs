#![cfg(feature = "sem")]

use lignin_base::{BoundaryId, FileId, LocalNodeIndex};
use lignin_lang_python::{PythonDeclaration, executable_bodies, parse_python};
use lignin_sem::{
    CfgEdgeKind, CfgNodeId, Opcode,
    flow::{Calls, Nullness},
    ssa::SsaBody,
};

fn bodies(src: &str) -> Vec<SsaBody> {
    let tree = parse_python(src);
    assert!(tree.diagnostics.is_empty(), "{src} {:?}", tree.diagnostics);
    executable_bodies(FileId(1), &tree)
        .iter()
        .map(|b| b.ssa())
        .collect()
}
fn body(code: &str) -> SsaBody {
    bodies(&format!(
        "def run(x: Optional[T], flag):\n    {}\n",
        code.replace('\n', "\n    ")
    ))
    .remove(0)
}
fn call(b: &SsaBody, method: &str) -> CfgNodeId {
    b.instructions
        .iter()
        .find_map(|(&k, i)| matches!(&i.op,Opcode::Call{name,..} if name==method).then_some(k))
        .unwrap_or_else(|| panic!("missing {method} {:?}", b.instructions))
}

#[test]
fn executable_boundaries_and_signatures() {
    let t = parse_python(
        "start()\nclass C:\n    label: str | None\n    def __init__(self,x: Optional[T]): self.field = x\n    @classmethod\n    def build(cls): return cls()\n    @staticmethod\n    async def run(x: T | None) -> Optional[T]:\n        def inner(): return x\n        return lambda y: inner()\n",
    );
    assert!(t.diagnostics.is_empty(), "{:?}", t.diagnostics);
    let list = executable_bodies(FileId(8), &t);
    assert_eq!(list.len(), 6);
    assert_eq!(list[0].id.boundary, BoundaryId::ROOT);
    assert!(matches!(list[5].declaration, PythonDeclaration::Lambda(_)));
    assert_eq!(list[4].parent, Some(list[3].id));
    assert_eq!(list[5].parent, list[4].parent);
    for b in &list {
        assert_eq!(b.nodes().next().unwrap().0, LocalNodeIndex(0));
        assert!(
            b.cfg()
                .node_to_local
                .values()
                .all(|i| b.nodes().any(|(j, _)| *i == j))
        );
    }
    let sig = list[1].ssa().signature;
    assert!(sig.constructor);
    assert_eq!(sig.fields["field"].ty, "Optional[T]");
    assert_eq!(sig.fields["label"].ty, "str|None");
    assert!(list[2].ssa().signature.is_static);
    let sig = list[3].ssa().signature;
    assert!(sig.is_static);
    assert_eq!(sig.parameters[0].ty, "T|None");
    assert_eq!(sig.return_type, "Optional[T]");
    assert_eq!(list[5].ssa().signature.parameters[0].name, "y");
}

#[test]
fn python_none_guards_and_truthiness() {
    for code in [
        "if x is not None: x.use()",
        "if x is None: return\nx.use()",
        "if not (x is None): x.use()",
        "assert x is not None, 'required'\nx.use()",
        "x is not None and x.use()",
        "x is None or x.use()",
        "if x: x.use()",
        "if (y := x) is not None: y.use()",
        "if flag: return\nelif x is None: return\nelse: x.use()",
        "match x:\n    case None: return\n    case _: x.use()",
        "x.use() if x is not None else None",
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
    let b = body("if not x: x.use()");
    assert_eq!(
        b.analyze(&Calls::new()).dereferences[&call(&b, "use")],
        Nullness::Maybe
    );
}

#[test]
fn assignments_fields_subscripts_tuples_and_literals() {
    for (code, expected) in [
        ("v: T = 1", Nullness::NonNull),
        ("a = v = None", Nullness::Null),
        ("v = ''", Nullness::NonNull),
        ("v = []", Nullness::NonNull),
        ("v = {}", Nullness::NonNull),
        ("v = ()", Nullness::NonNull),
        ("a, v = 1, None\nv, a = a, v", Nullness::NonNull),
        ("a = [1]\na[0] = None\nv = a[0]", Nullness::Null),
        ("a = {'one': 1, 'two': None}\nv = a['two']", Nullness::Null),
        ("v = [] or None", Nullness::Null),
        ("v = 0 and None", Nullness::NonNull),
        ("x.y = None\nv = x.y", Nullness::Null),
        ("v = 1\nv += 2", Nullness::NonNull),
        ("v = None if flag else 's'", Nullness::Maybe),
    ] {
        let b = body(&format!("{code}\nv.use()"));
        let r = b.analyze(&Calls::new());
        assert_eq!(
            r.dereferences.get(&call(&b, "use")),
            Some(&expected),
            "{code} {:?}",
            b.instructions
        );
    }
}

#[test]
fn async_calls_and_index_updates_evaluate_once() {
    let b = bodies("async def f():\n    obj()[index()] += await run(key=value())\n").remove(0);
    let calls: Vec<_> = b
        .instructions
        .values()
        .filter_map(|i| match &i.op {
            Opcode::Call { name, .. } => Some(name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(calls, ["obj", "index", "value", "run"]);
    assert!(b.instructions.values().any(|i| i.op == Opcode::Await));
    assert!(
        matches!(&b.instructions[&call(&b,"run")].op,Opcode::Call{arguments,..} if arguments[0].name.as_deref()==Some("key"))
    );
}

#[test]
fn loops_bypass_else_on_break_and_resume_on_continue() {
    for header in ["while True", "for item in x", "async for item in x"] {
        let b = body(&format!(
            "v = 'ok'\n{header}:\n    if flag: continue\n    break\nelse: v = None\nv.use()"
        ));
        let r = b.analyze(&Calls::new());
        assert_eq!(
            r.dereferences[&call(&b, "use")],
            if header == "while True" {
                Nullness::NonNull
            } else {
                Nullness::Maybe
            }
        );
        if header.starts_with("async") {
            assert!(
                b.instructions
                    .values()
                    .any(|i| matches!(i.op, Opcode::IterationNext { asynchronous: true }))
            );
        }
    }
}

#[test]
fn context_manager_unwinds_on_return_and_exception() {
    for prefix in ["", "async "] {
        let b = body(&format!(
            "{prefix}with open('in') as f:\n    if flag: raise Error()\n    return f.read()"
        ));
        let r = b.analyze(&Calls::new());
        let cleanup: Vec<_> = b
            .instructions
            .iter()
            .filter(|(_, i)| {
                i.op == Opcode::Cleanup {
                    asynchronous: !prefix.is_empty(),
                }
            })
            .map(|(&id, _)| id)
            .collect();
        assert_eq!(cleanup.len(), 2);
        assert!(cleanup.iter().all(|id| r.reachable.contains(id)));
        assert!(
            b.cfg
                .edges
                .iter()
                .filter(|e| e.kind == CfgEdgeKind::UnconditionalCleanup)
                .count()
                >= 2
        );
        assert!(b.instructions.values().any(|i| i.op == Opcode::ScopeEnter));
        assert!(r.leaks().is_empty());
    }
}

#[test]
fn try_else_and_finally_keep_separate_continuations() {
    let b = body(
        "try:\n    raise Error()\nexcept Error as e:\n    e.handled()\nelse:\n    skipped()\nfinally:\n    always()",
    );
    let r = b.analyze(&Calls::new());
    assert_eq!(r.dereferences[&call(&b, "handled")], Nullness::NonNull);
    assert!(
        !b.instructions
            .values()
            .any(|i| matches!(&i.op,Opcode::Call{name,..} if name=="skipped"))
    );
    assert!(r.reachable.contains(&call(&b, "always")));
    let b = body("try: pass\nexcept: return None\nelse: return 1\nfinally: pass");
    assert_eq!(
        b.analyze(&Calls::new()).summary.return_null,
        Nullness::NonNull
    );
}

#[test]
fn lexical_writes_require_invocation() {
    for (action, expected) in [
        ("pass", Nullness::NonNull),
        ("change()", Nullness::Maybe),
        ("cb = change\ncb()", Nullness::Maybe),
        ("cb = lambda: change()\ncb()", Nullness::Maybe),
    ] {
        let b = body(&format!(
            "v = 'safe'\ndef change():\n    nonlocal v\n    v = None\n{action}\nv.use()"
        ));
        assert_eq!(
            b.analyze(&Calls::new()).dereferences[&call(&b, "use")],
            expected,
            "{action} {:?}",
            b.instructions
        );
    }
}

#[test]
fn receiver_binding_follows_the_method_and_closure_scope() {
    let list = bodies(
        "class Box:\n    def run(this):\n        this.value = 'ok'\n        def reset(): this.value = None\n        this.value.before()\n        reset()\n        this.value.after()\n    @staticmethod\n    def f(self): self.test()\n",
    );
    let b = &list[0];
    let r = b.analyze(&Calls::new());
    assert_eq!(r.dereferences[&call(b, "before")], Nullness::NonNull);
    assert_eq!(r.dereferences[&call(b, "after")], Nullness::Maybe);
    let b = &list[2];
    assert_eq!(
        b.analyze(&Calls::new()).dereferences[&call(b, "test")],
        Nullness::Maybe
    );
}

#[test]
fn open_transfers_ownership_only_with_the_stream() {
    let b = body("f = open(x)\nreturn f");
    let r = b.analyze(&Calls::new());
    assert!(r.summary.returns_owned);
    assert!(r.leaks().is_empty());

    let b = body("f = open(x)\nalias = f\nalias.close()");
    assert!(b.analyze(&Calls::new()).leaks().is_empty());

    let b = body("with ((open(x)) as f):\n    f.read()");
    assert!(b.analyze(&Calls::new()).leaks().is_empty());

    let b = body("f = open(x)\nreturn f.name");
    let r = b.analyze(&Calls::new());
    assert!(!r.summary.returns_owned);
    assert_eq!(r.leaks(), [call(&b, "open")].into());
}

#[test]
fn open_is_a_live_stream_and_rebinding_does_not_change_cleanup() {
    let b = body("with open('in') as stream:\n    stream.read()\n    stream = None\nfinished()");
    let r = b.analyze(&Calls::new());
    assert_eq!(r.dereferences[&call(&b, "read")], Nullness::NonNull);
    assert!(r.reachable.contains(&call(&b, "finished")));
    assert!(r.leaks().is_empty());
    assert!(
        b.instructions
            .iter()
            .any(|(id, i)| matches!(i.op, Opcode::Cleanup { .. })
                && r.operands[&(*id, 0)].nullness == Nullness::NonNull)
    );
}

#[test]
fn arithmetic_chains_preserve_left_to_right_evaluation() {
    let code = format!("return first(){} + last()", " + 1".repeat(512));
    let b = body(&code);
    let first = call(&b, "first");
    let last = call(&b, "last");
    let additions = b
        .instructions
        .iter()
        .filter(|(site, i)| {
            **site > first
                && **site < last
                && matches!(i.op, Opcode::Binary(lignin_sem::Binary::Add))
        })
        .count();
    assert_eq!(additions, 512);
}
