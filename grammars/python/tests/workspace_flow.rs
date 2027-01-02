#![cfg(feature = "workspace")]

use lignin_base::{BoundaryId, FileId, TextRange, TextSize};
use lignin_db::{BodyAnalysis, DatalogSession, RootKind, VfsPath, Workspace, WorkspaceSnapshot};
use lignin_lang_python::{PythonLanguage, executable_bodies};
use lignin_ql::{active_predicate_names, parse_ligq, plan_active_predicates};
use lignin_sem::{
    Opcode,
    flow::{Member, Nullness, Target},
};
use std::sync::Arc;

fn files(sources: &[(&str, &str)]) -> (Workspace, Vec<FileId>) {
    let mut ws = Workspace::new();
    let lang = ws.register::<PythonLanguage>().unwrap();
    let ids = sources
        .iter()
        .map(|(path, src)| ws.add_file(VfsPath::new(*path), RootKind::Workspace, lang, src))
        .collect();
    (ws, ids)
}
fn boundary(snap: &WorkspaceSnapshot, file: FileId, i: usize) -> BoundaryId {
    let t = snap.tree(file).unwrap();
    assert!(t.diagnostics.is_empty(), "{:?}", t.diagnostics);
    executable_bodies(file, t)[i].id.boundary
}
fn analyze(snap: &WorkspaceSnapshot, file: FileId, i: usize) -> Arc<BodyAnalysis> {
    snap.analyze_body(file, boundary(snap, file, i)).unwrap()
}
fn receiver(a: &BodyAnalysis, key: &str) -> Nullness {
    a.ssa
        .instructions
        .iter()
        .find_map(|(id, i)| match &i.op {
            Opcode::Call { name, .. } if name == key => a.flow.dereferences.get(id).copied(),
            _ => None,
        })
        .unwrap_or_else(|| {
            panic!(
                "missing {key}: {:?} {:?}",
                a.ssa.instructions, a.flow.dereferences
            )
        })
}

#[test]
fn cross_module_guard_edit_updates_callers_and_ql() {
    let src = "def require(x: Optional[T]):\n    assert x is not None\n";
    let (mut ws, ids) = files(&[
        ("checks.py", src),
        (
            "run.py",
            "from checks import require\ndef run(x: T | None):\n    require(x=x)\n    x.use()\n",
        ),
    ]);
    let (file, caller) = (ids[0], ids[1]);
    let snap = ws.snapshot();
    let id = boundary(&snap, caller, 0);
    let a = snap.analyze_body(caller, id).unwrap();
    assert!(
        a.callees.values().any(|t| t.file == file),
        "{:?} {:?}",
        a.ssa.instructions,
        a.ssa.bindings
    );
    assert_eq!(receiver(&a, "use"), Nullness::NonNull);
    let program = parse_ligq(
        r#"(query
        (ssa_call ?site "use")
        (cfg_node_syntax ?site ?syntax)
        (flow_deref ?site "Maybe")
        (emit-diagnostic :kind "possible-null" :node ?syntax))"#,
    )
    .unwrap();
    let head = &program.queries[0].rule.head.predicate;
    let mut session = DatalogSession::run_program(&snap, &program).unwrap();
    assert_eq!(session.engine.relation_len(head), 0);
    let start = src.find("assert").unwrap() as u32;
    ws.edit_file(
        file,
        TextRange::new(TextSize(start), TextSize(src.len() as u32 - 1)),
        "pass",
    );
    let next = ws.snapshot();
    let changed = next.analyze_body(caller, id).unwrap();
    assert_eq!(receiver(&changed, "use"), Nullness::Maybe);
    assert_eq!(
        receiver(&snap.analyze_body(caller, id).unwrap(), "use"),
        Nullness::NonNull
    );
    session
        .sync_from_snapshot(
            &next,
            &active_predicate_names(&program),
            &plan_active_predicates(&program),
        )
        .unwrap();
    assert_eq!(session.engine.relation_len(head), 1);
    assert_eq!(
        DatalogSession::run_program(&next, &program)
            .unwrap()
            .engine
            .relation_len(head),
        1
    );
}

#[test]
fn module_imports_default_arguments_and_optional_results() {
    let (ws, ids) = files(&[
        (
            "model.py",
            "def choose(x: str | None = None) -> Optional[str]: return x\n",
        ),
        (
            "use.py",
            "import model as m\ndef run():\n    m.choose('abc').good()\n    m.choose().bad()\n",
        ),
    ]);
    let snap = ws.snapshot();
    let a = analyze(&snap, ids[1], 0);
    assert_eq!(
        a.callees.len(),
        2,
        "{:?} {:?}",
        a.ssa.instructions,
        a.ssa.bindings
    );
    assert_eq!(receiver(&a, "good"), Nullness::NonNull);
    assert_eq!(receiver(&a, "bad"), Nullness::Null);
}

#[test]
fn recursive_component_converges() {
    let (ws, ids) = files(&[(
        "cycle.py",
        "def a(x, stop):\n    if stop: assert x is not None\n    else: b(x)\ndef b(x): a(x, True)\ndef run(x):\n    b(x)\n    x.use()\n",
    )]);
    let snap = ws.snapshot();
    let file = ids[0];
    let a = analyze(&snap, file, 0);
    let b = analyze(&snap, file, 1);
    assert!(
        a.converged && a.iterations >= 2 && b.iterations == a.iterations,
        "{:?} {:?}",
        a.callees,
        b.callees
    );
    assert!(b.flow.summary.throws_if_null.contains(&Target::Argument(0)));
    assert_eq!(receiver(&analyze(&snap, file, 2), "use"), Nullness::NonNull);
}

#[test]
fn module_entry_null_diagnostics_continue_after_none_attribute() {
    let (ws, ids) = files(&[("main.py", "x = None\nx.field\nx.bad()\n")]);
    let snap = ws.snapshot();
    let file = ids[0];
    let ssa = snap.ssa(file, BoundaryId::ROOT).unwrap();
    let a = snap
        .analyze_null_diagnostics(file, BoundaryId::ROOT)
        .unwrap();
    let load = ssa
        .instructions
        .iter()
        .find(|(_, i)| i.op == Opcode::Load)
        .unwrap()
        .0;
    assert_eq!(a.flow.dereferences[load], Nullness::Null);
    assert_eq!(receiver(&a, "bad"), Nullness::Null);
}

#[test]
fn callbacks_invalidate_only_invoked_cells() {
    let src = "def ignore(cb): pass\ndef invoke(cb): cb()\ndef run():\n    x = 'ok'\n    def clear():\n        nonlocal x\n        x = None\n    ignore(clear)\n    x.before()\n    invoke(clear)\n    x.after()\n";
    let (ws, ids) = files(&[("callbacks.py", src)]);
    let snap = ws.snapshot();
    let a = analyze(&snap, ids[0], 2);
    assert_eq!(receiver(&a, "before"), Nullness::NonNull);
    assert_eq!(receiver(&a, "after"), Nullness::Maybe);
    let nested = analyze(&snap, ids[0], 3);
    assert!(nested.ssa.bindings.context.captures.contains_key("x"));
}

#[test]
fn inherited_method_field_writes_and_constructor_binding() {
    let src = "class A:\n    other: Optional[str]\n    def __init__(self,x: str): self.value = x\n    def reset(self): self.value = None\nclass B(A):\n    def run(self):\n        self.value = 'yes'\n        self.other = 'yes'\n        self.reset()\n        self.other.good()\n        self.value.bad()\n";
    let (ws, ids) = files(&[
        ("model.py", src),
        (
            "caller.py",
            "from model import A\ndef run():\n    a = A('test')\n    a.reset()\n",
        ),
    ]);
    let snap = ws.snapshot();
    let reset = analyze(&snap, ids[0], 1);
    assert!(
        reset
            .flow
            .summary
            .writes
            .iter()
            .any(|p| p.root == Target::Receiver && p.members == [Member::Field("value".into())])
    );
    let run = analyze(&snap, ids[0], 2);
    assert!(
        run.callees
            .values()
            .any(|t| t.boundary == reset.ssa.cfg.boundary_id),
        "{:?} {:?}",
        run.ssa.instructions,
        run.ssa.bindings
    );
    assert_eq!(receiver(&run, "good"), Nullness::NonNull);
    assert_ne!(receiver(&run, "bad"), Nullness::NonNull);
    let caller = analyze(&snap, ids[1], 0);
    assert_eq!(
        caller.callees.len(),
        2,
        "{:?} {:?}",
        caller.ssa.instructions,
        caller.ssa.bindings
    );
}
#[test]
fn aliases_class_static_and_optional_method_dispatch() {
    let (ws, ids) = files(&[
        (
            "model.py",
            "class Item:\n    @classmethod\n    def build(cls): return Item()\n    @staticmethod\n    def empty(): return None\n    def get(self): return 'a'\ndef make() -> Item | None: return Item()\n",
        ),
        (
            "use.py",
            "import model\nfrom model import make as factory, Item\ndef run(x: Optional[Item]):\n    factory().get().one()\n    model.Item().get().two()\n    x.get().three()\n    Item.build().four()\n    Item.empty().bad()\n",
        ),
    ]);
    let snap = ws.snapshot();
    let a = analyze(&snap, ids[1], 0);
    for method in ["one", "two", "three", "four"] {
        assert_eq!(
            receiver(&a, method),
            Nullness::NonNull,
            "{method} {:?} {:?}",
            a.ssa.instructions,
            a.ssa.bindings
        );
    }
    assert_eq!(receiver(&a, "bad"), Nullness::Null);
}

#[test]
fn nested_capture_and_lambda_edits_refresh_the_outer_body() {
    let src = "def outer(x):\n    def update():\n        nonlocal x\n        x = None\n    cb = lambda: update()\n    assert x is not None\n    cb()\n    x.use()\n";
    let (mut ws, ids) = files(&[("edit.py", src)]);
    let snap = ws.snapshot();
    let file = ids[0];
    let a = analyze(&snap, file, 0);
    assert_eq!(receiver(&a, "use"), Nullness::Maybe);
    let at = src.rfind("update()").unwrap() as u32;
    ws.edit_file(file, TextRange::new(TextSize(at), TextSize(at + 8)), "None");
    let next = ws.snapshot();
    let b = analyze(&next, file, 0);
    assert_eq!(receiver(&b, "use"), Nullness::NonNull);
    assert_eq!(receiver(&analyze(&snap, file, 0), "use"), Nullness::Maybe);
}
