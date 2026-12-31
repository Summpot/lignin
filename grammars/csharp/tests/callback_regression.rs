#![cfg(feature = "workspace")]

//! C# workspace checks for delegate invocation and conditional argument evaluation.
//! Run with the C# workspace feature enabled.
use lignin_base::{FileId, TextRange, TextSize};
use lignin_db::{RootKind, VfsPath, Workspace, WorkspaceSnapshot};
use lignin_lang_csharp::{
    CsharpLanguage, CsharpPreprocessor, ast::static_token_text, executable_bodies,
};
use lignin_sem::{Opcode, flow::Nullness};
use std::sync::Arc;

#[derive(Debug, PartialEq, Eq)]
enum State {
    Unreachable,
    Risk,
    NonNull,
}
use State::*;

fn observe(src: &str, extra: &[(&str, &str)], debug: bool) -> State {
    let mut ws = Workspace::new();
    let lang = ws.register::<CsharpLanguage>().unwrap();
    let defs = ["TRACE"].into_iter().chain(debug.then_some("DEBUG"));
    ws.register_preprocess_hook(Arc::new(CsharpPreprocessor::new(defs)));
    let file = ws.add_file(VfsPath::new("Use.cs"), RootKind::Workspace, lang, src);
    for &(path, text) in extra {
        ws.add_file(VfsPath::new(path), RootKind::Workspace, lang, text);
    }
    target(&ws.snapshot(), file)
}

fn target(snap: &WorkspaceSnapshot, file: FileId) -> State {
    let tree = snap.tree(file).unwrap();
    assert!(
        tree.diagnostics.is_empty(),
        "{:?}",
        tree.diagnostics.first()
    );
    let bodies = executable_bodies(file, tree);
    let b = &bodies[0];
    let a = snap.analyze_body(file, b.id.boundary).unwrap();
    let cfg = &a.ssa.cfg;
    let sites: Vec<_> = cfg
        .instructions
        .iter()
        .filter_map(|(&k, i)| {
            if i.op != Opcode::Load {
                return None;
            }
            let (_, n) = b
                .nodes()
                .find(|(id, _)| *id == cfg.node_to_local[&k])
                .unwrap();
            (n.text(static_token_text).trim() == "s.Length").then_some(k)
        })
        .collect();
    assert_eq!(sites.len(), 1);
    let id = sites[0];
    if !a.flow.reachable.contains(&id) {
        return Unreachable;
    }
    match a.flow.dereferences[&id] {
        Nullness::NonNull => NonNull,
        Nullness::Null | Nullness::Maybe => Risk,
    }
}

fn delegate(code: &str, expected: State) {
    let src = format!(
        r#"using System;
        class C {{
            public static int M(string s) {{
                bool ok = false;
                Action hit = () => ok = true;
                Action idle = () => {{}};
                {code}
                if (ok) return s.Length;
                return -1;
            }}
            class Box {{
                public event Action Changed;
                public void Raise() => Changed?.Invoke();
            }}
        }}"#
    );
    for debug in [false, true] {
        assert_eq!(observe(&src, &[], debug), expected, "{code}, DEBUG={debug}");
    }
}
macro_rules! check {
    ($name:ident, $code:expr, $expected:ident) => {
        #[test]
        fn $name() {
            delegate($code, $expected);
        }
    };
}

check!(
    multicast_in_lambda,
    "Action b=()=>{ var both=idle+hit; both(); }; b();",
    Risk
);
check!(
    conditional_in_lambda,
    "Action b=()=>{ var f=s==null?hit:idle; f(); }; b();",
    Risk
);
check!(
    coalesce_in_lambda,
    "Action b=()=>{ var f=hit??idle; f(); }; b();",
    Risk
);
check!(
    array_in_lambda,
    "Action b=()=>{ Action[] a={idle,hit}; a[1](); }; b();",
    Risk
);
check!(
    tuple_in_lambda,
    "Action b=()=>{ var pair=(idle,hit); pair.hit(); }; b();",
    Risk
);
check!(
    event_in_lambda,
    "var b=new Box(); b.Changed+=hit; Action run=()=>b.Raise(); run();",
    Risk
);
check!(
    event_method_group,
    "var b=new Box(); b.Changed+=hit; Action run=b.Raise; run();",
    Risk
);

check!(
    direct_event,
    "var b=new Box(); b.Changed+=hit; b.Raise();",
    Risk
);
check!(
    live_assignment,
    "Action a=idle; Action b=()=>a(); a=hit; b();",
    Risk
);
check!(
    multicast_duplicate,
    "Action a=idle+hit+idle+hit+idle; a-=hit+idle; a();",
    Risk
);
check!(read_only, "Action b=()=>{var copy=hit;}; b();", Unreachable);
check!(
    replaced,
    "Action a=hit; Action b=()=>a(); a=idle; b();",
    Unreachable
);
check!(
    unsubscribed,
    "var b=new Box(); b.Changed+=idle; b.Changed+=hit; b.Changed-=hit; b.Raise();",
    Unreachable
);
check!(
    other_element,
    "Action[] a={idle,hit}; Action b=()=>a[0](); b();",
    Unreachable
);
check!(
    multicast_remove,
    "Action a=idle+hit+idle; a-=hit+idle; a();",
    Unreachable
);

#[test]
fn interpolated_conditional() {
    let src = r#"using System.Diagnostics;
        class C {
            public static int M(string s) { F((s="ok")!=null); return s.Length; }
            const string Prefix="DE";
            [Conditional($"{Prefix}BUG")] static void F(bool b){}
        }"#;
    assert_eq!(observe(src, &[], true), NonNull);
    assert_eq!(observe(src, &[], false), Risk);
}

#[test]
fn conditional_uses_declaration_alias_and_callers_local_defines() {
    let extra = [
        (
            "F.cs",
            r#"#define FEATURE
namespace Lib {
    using Symbol = Config.Flags;
    public static class Log {
        [System.Diagnostics.Conditional(Symbol.Name)] public static void F(string s) {}
    }
}"#,
        ),
        (
            "Flags.cs",
            r#"namespace Config;
public static class Flags { public const string Name = "FEA"+"TURE"; }"#,
        ),
    ];
    let caller = r#"namespace Use {
        using Symbol = Unrelated;
        class C { static int M(string s){Lib.Log.F(s="ok"); return s.Length;} }
    }
    class Unrelated { public const string Name = "TRACE"; }"#;
    assert_eq!(
        observe(&format!("#undef FEATURE\n{caller}"), &extra, false),
        Risk
    );
    assert_eq!(
        observe(&format!("#define FEATURE\n{caller}"), &extra, false),
        NonNull
    );
}

#[test]
fn known_reader_in_lambda_preserves_capture() {
    let src = r#"using System;
        class C {
            public static int M(string s) {
                bool ok = false;
                Action hit = () => ok = true;
                Action b = () => Read(hit);
                b();
                if (ok) return s.Length;
                return -1;
            }
            static bool Read(Action f) => f != null;
        }"#;
    assert_eq!(observe(src, &[], false), Unreachable);
}

#[test]
fn nested_dispatch_preserves_element_identity_and_assignment_order() {
    for (body, expected) in [
        ("var a=new[]{idle,hit}; a[0]();", Unreachable),
        ("Action[] a=[idle,hit]; a[1]();", Risk),
        ("Action[,] a={{idle,hit}}; a[0,1]();", Risk),
        ("var a=new[]{hit,idle}; a[0]=idle; a[0]();", Unreachable),
        ("var p=(first:idle, second:hit); p.first();", Unreachable),
        ("var p=(first:idle, second:hit); p.Item2();", Risk),
        ("var p=(idle,hit); p.hit=idle; p.Item2();", Unreachable),
        ("var p=(idle,hit); Action a=()=>p.Item2(); a();", Risk),
        ("var a=hit; Action b=()=>a(); a=idle; b();", Unreachable),
        ("var a=idle+hit+idle; a-=hit+idle; a();", Unreachable),
        ("var a=idle+hit+idle+hit+idle; a-=hit+idle; a();", Risk),
        ("(s==null?hit:idle)();", Risk),
    ] {
        delegate(&format!("Action run=()=>{{{body}}}; run();"), expected);
    }
}

#[test]
fn a_method_group_saves_its_receiver_but_reads_subscriptions_at_dispatch() {
    for (body, expected) in [
        ("Action r=b.Raise; b=new Box(); r();", Risk),
        ("Action r=()=>b.Raise(); b=new Box(); r();", Unreachable),
        ("Action r=b.Raise; b.Changed-=hit; r();", Unreachable),
        ("Action r=()=>b.Raise(); b.Changed-=hit; r();", Unreachable),
        (
            "b.Changed-=hit; Action r=b.Raise; b.Changed+=hit; r();",
            Risk,
        ),
        ("Action r=b.Raise;", Unreachable),
        ("var c=new Box(); Action r=c.Raise; r();", Unreachable),
        ("Action r=()=>{Action a=b.Raise; a();}; r();", Risk),
    ] {
        delegate(
            &format!("var b=new Box(); b.Changed+=hit; {body}"),
            expected,
        );
    }
}

#[test]
fn nested_arguments_follow_bound_positions_and_memory_paths() {
    let methods = r#"using System;
        public class Box {
            public Action A;
            public static void Run(Box b) => b.A();
            public static void RunArray(Action[] a) => a[1]();
            public static void Choose(Action a, Action b) => b();
            public static bool Read(Action a) => a != null;
        }"#;
    for (body, expected) in [
        ("Box.Run(new Box{A=hit});", Risk),
        ("Box.RunArray(new[]{idle,hit});", Risk),
        ("Box.RunArray(new[]{hit,idle});", Unreachable),
        ("Box.Choose(b:hit,a:idle);", Risk),
        ("Box.Choose(b:idle,a:hit);", Unreachable),
        ("var copy=hit; Box.Read(copy);", Unreachable),
        ("Box.Read(hit); Box.Choose(idle,hit);", Risk),
        ("Unknown(hit);", Risk),
    ] {
        let src = format!(
            r#"using System; class C {{
            static int M(string s) {{
                bool ok=false; Action hit=()=>ok=true; Action idle=()=>{{}};
                Action run=()=>{{ {body} }}; run();
                if(ok) return s.Length; return -1;
            }}
        }}"#
        );
        assert_eq!(
            observe(&src, &[("Box.cs", methods)], false),
            expected,
            "{body}"
        );
    }
}

#[test]
fn invoking_a_delegate_uses_the_bound_targets_argument_effects() {
    for (code, expected) in [
        ("Action<Action> run=f=>f(); run(hit);", Risk),
        ("Action<Action> run=f=>Read(f); run(hit);", Unreachable),
        (
            "Action<Action> run=f=>{var both=idle+f; both();}; run(hit);",
            Risk,
        ),
        (
            "Action<Action> run=f=>{var pair=(idle,f); pair.f();}; run(hit);",
            Risk,
        ),
        (
            "Action<Action> run=f=>{var a=new[]{idle,f}; a[1]();}; run(hit);",
            Risk,
        ),
        (
            "Action<Action,Action> run=(a,b)=>a(); run(idle,hit);",
            Unreachable,
        ),
        ("Action<Action,Action> run=(a,b)=>b(); run(idle,hit);", Risk),
        (
            "Action<Action,Action> run=(a,b)=>{var pair=(a,b); pair.b();}; run(idle,hit);",
            Risk,
        ),
        (
            "Action<Action,Action> run=(a,b)=>{var pair=(a,b); pair.a();}; run(idle,hit);",
            Unreachable,
        ),
        ("Action<Action> run=Read; run(hit);", Unreachable),
        ("Action<Action> run=Call; run(hit);", Risk),
        ("Action<Action> run=Read; run+=Call; run(hit);", Risk),
    ] {
        let src = format!(
            r#"using System; class C {{
            static int M(string s) {{
                bool ok=false; Action hit=()=>ok=true; Action idle=()=>{{}};
                {code}
                if(ok) return s.Length; return -1;
            }}
            static void Read(Action item) {{ var copy=item; }}
            static void Call(Action item) => item();
        }}"#
        );
        assert_eq!(observe(&src, &[], false), expected, "{code}");
    }
}

#[test]
fn read_only_predicates_do_not_add_dispatch_to_subsequent_calls() {
    let src = r#"using System; class C {
        static bool M(string s) {
            Func<string,bool> matches = item => item.Length == s.Length;
            Work(); Work(); return matches(s);
        }
        static void Work() {}
    }"#;
    let mut ws = Workspace::new();
    let lang = ws.register::<CsharpLanguage>().unwrap();
    let file = ws.add_file(VfsPath::new("Use.cs"), RootKind::Workspace, lang, src);
    let snap = ws.snapshot();
    let tree = snap.tree(file).unwrap();
    assert!(tree.diagnostics.is_empty());
    let body = &executable_bodies(file, tree)[0];
    let analysis = snap.analyze_body(file, body.id.boundary).unwrap();
    let cfg = &analysis.ssa.cfg;
    assert_eq!(cfg.closures.len(), 1);
    assert!(
        !cfg.instructions
            .values()
            .any(|i| matches!(i.op, Opcode::CallbackTargets { .. }))
    );
}

#[test]
fn forwarding_without_local_writes_reaches_the_callers_delegate() {
    for (setup, inner, expected) in [
        ("Forward(hit);", "()=>f()", Risk),
        ("Forward(hit);", "()=>{var copy=f;}", Unreachable),
        ("Changed+=hit; Forward(null);", "()=>Fire()", Risk),
        ("Changed+=hit; Forward(null);", "Fire", Risk),
    ] {
        let src = format!(
            r#"using System; class C {{
            static int M(string s) {{
                bool ok=false; Action hit=()=>ok=true;
                {setup}
                if(ok) return s.Length; return -1;
            }}
            static void Forward(Action f) {{ Action run={inner}; run(); }}
            static event Action Changed;
            static void Fire() => Changed?.Invoke();
        }}"#
        );
        assert_eq!(observe(&src, &[], false), expected, "{inner}");
    }
}

#[test]
fn changing_a_forwarded_event_refreshes_callback_summaries_only_in_the_new_snapshot() {
    for init in ["b.Forward", "()=>b.Forward()"] {
        let src = format!(
            r#"using System; using B=Lib.Box;
            class C {{
                static int M(string s) {{
                    var b=new B(); bool ok=false; b.Changed+=()=>ok=true;
                    Action run={init}; run();
                    if(ok) return s.Length; return -1;
                }}
            }}"#
        );
        let def = r#"using System; namespace Lib;
            public class Box {
                public event Action Changed, Other;
                public void Forward() => Raise();
                void Raise() => Changed?.Invoke();
            }"#;
        let mut ws = Workspace::new();
        let lang = ws.register::<CsharpLanguage>().unwrap();
        let file = ws.add_file(VfsPath::new("Use.cs"), RootKind::Workspace, lang, &src);
        let helper = ws.add_file(VfsPath::new("Box.cs"), RootKind::Workspace, lang, def);
        let old = ws.snapshot();
        assert_eq!(target(&old, file), Risk, "{init}");
        let pos = def.find("Changed?").unwrap() as u32;
        ws.edit_file(
            helper,
            TextRange::new(TextSize(pos), TextSize(pos + 7)),
            "Other",
        );
        assert_eq!(target(&ws.snapshot(), file), Unreachable, "{init}");
        assert_eq!(target(&old, file), Risk, "{init}");
    }
}

#[test]
fn constant_interpolation_uses_the_declaration_scope_and_literal_escaping() {
    let caller = r#"class C { static int M(string s) { Log.F(s="ok"); return s.Length; } }"#;
    for expression in [
        r#"$"{Prefix}{End}""#,
        r#"$@"{Prefix}BUG""#,
        r#"$"\u0044E{End}""#,
        r#"$$"""{{Prefix}}BUG""""#,
        r#"$"{Name}""#,
        r#"$"{nameof(DEBUG)}""#,
    ] {
        let extra = format!(
            r#"using System.Diagnostics;
            class Log {{
                const int DEBUG=1;
                const string Prefix="DE",End="BUG",Name=$"{{Prefix}}{{End}}";
                [Conditional({expression})] public static void F(string s) {{}}
            }}"#
        );
        assert_eq!(
            observe(caller, &[("Log.cs", &extra)], true),
            NonNull,
            "{expression}"
        );
        assert_eq!(
            observe(caller, &[("Log.cs", &extra)], false),
            Risk,
            "{expression}"
        );
    }
}
