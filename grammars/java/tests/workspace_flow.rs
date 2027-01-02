#![cfg(feature = "workspace")]

use lignin_base::{BoundaryId, FileId, TextRange, TextSize};
use lignin_db::{BodyAnalysis, RootKind, VfsPath, Workspace, WorkspaceSnapshot};
use lignin_lang_java::{JavaLanguage, executable_bodies};
use lignin_sem::{
    Opcode as Op,
    flow::{AccessPath, Nullness, Target},
};
use std::sync::Arc;

fn workspace(src: &str, extra: &[(&str, &str)]) -> (Workspace, FileId) {
    let mut ws = Workspace::new();
    let lang = ws.register::<JavaLanguage>().unwrap();
    let file = ws.add_file(VfsPath::new("C.java"), RootKind::Workspace, lang, src);
    for &(path, text) in extra {
        ws.add_file(VfsPath::new(path), RootKind::Workspace, lang, text);
    }
    (ws, file)
}

fn boundary(s: &WorkspaceSnapshot, f: FileId, i: usize) -> BoundaryId {
    let t = s.tree(f).unwrap();
    assert!(t.diagnostics.is_empty(), "{:?}", t.diagnostics.first());
    executable_bodies(f, t)[i].id.boundary
}

fn analyze(s: &WorkspaceSnapshot, f: FileId, i: usize) -> Arc<BodyAnalysis> {
    s.analyze_body(f, boundary(s, f, i)).unwrap()
}

fn receiver(a: &BodyAnalysis, name: &str) -> Nullness {
    a.ssa
        .instructions
        .iter()
        .find_map(|(id, i)| match &i.op {
            Op::Call { name: n, .. } if n == name => a.flow.dereferences.get(id).copied(),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no reachable receiver for {name}: {:?}", a.ssa.instructions))
}

#[test]
fn packages_imports_overloads_and_chained_return_types() {
    let api = r#"package lib;
        public class Api {
            public static Object get(Object x){return null;}
            public static Object get(String s){return new Object();}
            public static Object get(int n){return null;}
            public static Box make(){return new Box();}
        }"#;
    let box_src = "package lib; public class Box { public Object read(){return new Object();} }";
    for (imports, qualifier) in [
        ("import lib.Api;", "Api."),
        ("import lib.*;", "Api."),
        ("", "lib.Api."),
        ("import static lib.Api.get;import static lib.Api.make;", ""),
        ("import static lib.Api.*;", ""),
    ] {
        let src = format!(
            r#"package client; {imports} class C {{
            void m(){{ {qualifier}get("a").text(); {qualifier}make().read().value(); {qualifier}get(2).bad(); }}
            void n(){{ {qualifier}get(null).specific(); }}
        }}"#
        );
        let (ws, f) = workspace(&src, &[("Api.java", api), ("Box.java", box_src)]);
        let s = ws.snapshot();
        let a = analyze(&s, f, 0);
        assert_eq!(
            a.callees.len(),
            4,
            "{src} {:?} {:?}",
            a.ssa.bindings,
            a.ssa.instructions
        );
        assert_eq!(receiver(&a, "text"), Nullness::NonNull);
        assert_eq!(receiver(&a, "value"), Nullness::NonNull);
        assert_eq!(receiver(&a, "bad"), Nullness::Null);
        assert_eq!(receiver(&analyze(&s, f, 1), "specific"), Nullness::NonNull);
    }
}

#[test]
fn constructors_fields_inheritance_and_interfaces() {
    let (ws, f) = workspace(
        r#"package p; import lib.*;
        class C extends Base implements Mark {
            void run(){ Box b=new Box("s"); b.value.use(); inherited().ok(); pick(this).check(); }
            Object pick(Mark m){ return new Object(); }
            Object pick(Object x){ return null; }
            void viaField(Holder h){ h.box.read().bad(); }
        }"#,
        &[
            (
                "Base.java",
                "package lib; public class Base { public Object inherited(){return new Object();} }",
            ),
            ("Mark.java", "package lib; public interface Mark {}"),
            (
                "Box.java",
                "package lib; public class Box { public Object value; public Box(String x){ this.value=x; } public Object read(){return null;} }",
            ),
            (
                "Holder.java",
                "package lib; public class Holder { public Box box; }",
            ),
        ],
    );
    let s = ws.snapshot();
    let a = analyze(&s, f, 0);
    assert_eq!(a.callees.len(), 3, "{:?}", a.ssa.bindings);
    for name in ["use", "ok", "check"] {
        assert_eq!(receiver(&a, name), Nullness::NonNull, "{name}")
    }
    assert_eq!(receiver(&analyze(&s, f, 3), "bad"), Nullness::Null);
}

#[test]
fn static_storage_is_shared_only_by_its_declaring_type() {
    let (ws, f) = workspace(
        r#"package p; import lib.Box; import static lib.Box.shared;
        class C {
            void set(){Box.shared=new Object();shared.use();}
            void read(){shared=null;Box.shared.bad();}
            void store(){Box.shared=new Object();Box.clear();Box.shared.empty();}
        }"#,
        &[(
            "Box.java",
            "package lib; public class Box { public static Object shared; public static void clear(){shared=null;} }",
        )],
    );
    let s = ws.snapshot();
    assert_eq!(receiver(&analyze(&s, f, 0), "use"), Nullness::NonNull);
    assert_eq!(receiver(&analyze(&s, f, 1), "bad"), Nullness::Null);
    let store = analyze(&s, f, 2);
    assert_eq!(store.callees.len(), 1);
    assert_eq!(receiver(&store, "empty"), Nullness::Maybe);
}

#[test]
fn recursive_guard_converges_and_diagnostics_continue_after_a_fault() {
    let (ws, f) = workspace(
        r#"class C {
        void a(Object x,boolean stop){if(stop){if(x==null)throw new E();}else b(x);}
        void b(Object x){a(x,true);}
        void run(Object x){b(x);x.use();}
        void check(Object x){Object y=null;y.first();x.second();if(x!=null)x.safe();}
    }"#,
        &[],
    );
    let s = ws.snapshot();
    let a = analyze(&s, f, 0);
    let b = analyze(&s, f, 1);
    assert!(a.converged && a.iterations >= 2 && b.iterations == a.iterations);
    assert!(b.flow.summary.throws_if_null.contains(&Target::Argument(0)));
    assert_eq!(receiver(&analyze(&s, f, 2), "use"), Nullness::NonNull);
    let d = s.analyze_null_diagnostics(f, boundary(&s, f, 3)).unwrap();
    assert_eq!(receiver(&d, "first"), Nullness::Null);
    assert_eq!(receiver(&d, "second"), Nullness::Maybe);
    assert_eq!(receiver(&d, "safe"), Nullness::NonNull);
}

#[test]
fn lambdas_capture_lexical_inputs_and_forward_callbacks() {
    let (ws, f) = workspace(
        r#"class C {
        void run(Runnable task){task.run();}
        void forward(Runnable outer){Runnable fn=()->outer.run();run(fn);}
        void ignored(Runnable outer){Runnable fn=()->outer.run();}
        void reference(Runnable outer){run(outer::run);}
    }"#,
        &[],
    );
    let s = ws.snapshot();
    let a = analyze(&s, f, 1);
    let (&site, &nested) = a.ssa.cfg.closures.first_key_value().unwrap();
    assert_eq!(nested, boundary(&s, f, 2));
    assert_eq!(a.ssa.instructions[&site].inputs.len(), 1);
    assert!(
        s.ssa(f, nested)
            .unwrap()
            .bindings
            .context
            .captures
            .contains_key("outer")
    );
    let invokes = |i| {
        analyze(&s, f, i)
            .flow
            .summary
            .invokes
            .contains(&AccessPath::new(Target::Argument(0)))
    };
    assert!(invokes(0));
    assert!(invokes(1));
    assert!(!invokes(3));
    assert!(invokes(5));
}

#[test]
fn array_return_type_drives_iteration_in_another_package() {
    let (ws, f) = workspace(
        "package a; import b.Api; class C {void m(){for(var x: Api.all()){x.read().use();}}}",
        &[
            (
                "Api.java",
                "package b; public class Api { public static Box[] all(){return new Box[4];} }",
            ),
            (
                "Box.java",
                "package b; public class Box { public Object read(){return new Object();} }",
            ),
        ],
    );
    let s = ws.snapshot();
    let a = analyze(&s, f, 0);
    assert!(
        a.ssa
            .instructions
            .values()
            .any(|i| matches!(i.op, Op::IterationStart { indexed: true, .. }))
    );
    assert_eq!(receiver(&a, "use"), Nullness::NonNull);
}

#[test]
fn ql_slices_and_caller_summaries_follow_incremental_edits() {
    use lignin_ql::{
        CanonicalPredicateSet, IncrementalFactSource, RevisionToken, SessionAgnosticFactSink,
        pred_key,
    };
    let src = "class C { Object make(){return null;} void run(){make().use();} }";
    let (mut ws, f) = workspace(src, &[]);
    let old = ws.snapshot();
    let id = boundary(&old, f, 1);
    let active =
        CanonicalPredicateSet([pred_key("ssa_call", 2), pred_key("cfg_node_syntax", 2)].into());
    let check = |s: &WorkspaceSnapshot, revision, want| {
        let a = s.analyze_body(f, id).unwrap();
        assert_eq!(receiver(&a, "use"), want);
        let mut sink = SessionAgnosticFactSink::default();
        lignin_ql::project_cfg_facts(&a.ssa.cfg, &active, &mut sink);
        lignin_ql::project_flow_facts(&a.ssa, &a.flow, &active, &mut sink);
        let expected = sink.finalize();
        assert_eq!(expected[&pred_key("ssa_call", 2)].rows.len(), 2);
        let batch = s.pull_dirty_slices(revision, &active);
        let mut seen = 0;
        for (_, boundary, slice) in batch.slices {
            if boundary == id {
                assert_eq!(slice.rows, expected[&slice.predicate].rows);
                seen += 1;
            }
        }
        if revision == RevisionToken(0) {
            assert_eq!(seen, 2)
        }
        batch.revision
    };
    let rev = check(&old, RevisionToken(0), Nullness::Null);
    let start = src.find("null").unwrap() as u32;
    ws.edit_file(
        f,
        TextRange::new(TextSize(start), TextSize(start + 4)),
        "new Foo()",
    );
    let changed = ws.snapshot();
    assert_eq!(boundary(&changed, f, 1), id);
    check(&changed, rev, Nullness::NonNull);
    check(&old, RevisionToken(0), Nullness::Null);
}

#[test]
fn inherited_overloads_super_and_constructed_return_types() {
    let (ws, f) = workspace(
        r#"package p; import lib.*;
        class C extends Base {
            Object pick(int n){return null;}
            Object result(){return super.result();}
            void test(Holder<Foo> holder){pick("a").a();result().b();holder.get().read().c();}
        }"#,
        &[
            (
                "Base.java",
                r#"package lib; public class Base {
            public Object pick(String s){return new Object();}
            public Object result(){return new Object();}
        }"#,
            ),
            (
                "Holder.java",
                "package lib; public class Holder<T> { public T get(){return value;} T value; }",
            ),
            (
                "Foo.java",
                "package lib; public class Foo { public Object read(){return null;} }",
            ),
        ],
    );
    let s = ws.snapshot();
    let a = analyze(&s, f, 2);
    assert_eq!(receiver(&a, "a"), Nullness::NonNull);
    assert_eq!(receiver(&a, "b"), Nullness::NonNull);
    assert_eq!(receiver(&a, "c"), Nullness::Null);
}

#[test]
fn nested_callback_edit_invalidates_only_the_new_snapshot() {
    let src = "interface Work { void execute(); } class C { void m(Work w){ Work r=()->{w.execute();}; r.execute(); } }";
    let (mut ws, f) = workspace(src, &[]);
    let old = ws.snapshot();
    let invokes = |s: &WorkspaceSnapshot| {
        analyze(s, f, 0)
            .flow
            .summary
            .invokes
            .contains(&AccessPath::new(Target::Argument(0)))
    };
    assert!(invokes(&old));
    let pos = src.find("w.execute();").unwrap() as u32;
    ws.edit_file(f, TextRange::new(TextSize(pos), TextSize(pos + 12)), "");
    let new = ws.snapshot();
    assert_eq!(boundary(&old, f, 0), boundary(&new, f, 0));
    assert!(!invokes(&new));
    assert!(invokes(&old));
}
