#![cfg(feature = "pe")]

use lignin_base::FileId;
use lignin_lang_csharp::{
    executable_bodies, parse_csharp,
    pe::{PeContracts, PeMethod},
};
use lignin_sem::{
    ArgumentMode, Opcode,
    flow::{Conditional, Nullness, Target},
};
use std::{fs, path::PathBuf, process::Command};

fn method<'a>(pe: &'a PeContracts, owner: &str, name: &str, count: usize) -> &'a PeMethod {
    let mut found = pe.methods().filter(|m| {
        m.signature.owner == owner
            && m.signature.name == name
            && m.signature.parameters.len() == count
    });
    let first = found
        .next()
        .unwrap_or_else(|| panic!("{owner}.{name}/{count}"));
    assert!(found.next().is_none());
    first
}

#[test]
fn rejects_non_managed_images() {
    assert!(PeContracts::from_bytes(b"not an assembly").is_err());
}

fn sdk() -> Option<(PathBuf, PathBuf)> {
    let list = Command::new("dotnet").arg("--list-sdks").output().ok()?;
    let text = String::from_utf8_lossy(&list.stdout);
    for line in text.lines().rev() {
        let (version, root) = line.split_once(" [")?;
        let root = PathBuf::from(root.strip_suffix(']')?);
        let major = version.split('.').next()?;
        let compiler = root.join(version).join("Roslyn/bincore/csc.dll");
        let packs = root.parent()?.join("packs/Microsoft.NETCore.App.Ref");
        for pack in fs::read_dir(packs).ok()?.flatten() {
            let lib = pack
                .path()
                .join(format!("ref/net{major}.0/System.Runtime.dll"));
            if compiler.is_file() && lib.is_file() {
                return Some((compiler, lib));
            }
        }
    }
    None
}

#[test]
fn reference_assembly_annotations_and_interface_slots() {
    let Some((compiler, runtime)) = sdk() else {
        eprintln!("No .NET SDK and matching reference pack installed");
        return;
    };
    let dir = std::env::temp_dir().join(format!(
        "lignin-pe-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let framework = PeContracts::from_bytes(&fs::read(&runtime).unwrap()).unwrap();
    for owner in [
        "System.IO.Stream",
        "System.IO.TextWriter",
        "System.IO.BinaryWriter",
    ] {
        assert!(
            method(&framework, owner, "Close", 0)
                .summary
                .releases
                .contains(&Target::Receiver),
            "{owner}"
        );
    }
    fs::create_dir(&dir).unwrap();
    let source = r#"
#nullable enable
using System;
using System.Diagnostics.CodeAnalysis;
public sealed class Handle : IDisposable {
    public void Dispose() {}
    public void Dispose(int i) {}
    public void Close() {}
}
public class Split : IDisposable, IAsyncDisposable {
    void IDisposable.Dispose() {}
    public virtual void Dispose() {}
    public System.Threading.Tasks.ValueTask DisposeAsync() => default;
    public void Guard([DoesNotReturnIf(false)] bool enabled = true, [NotNull] object? value = null) {
        if (!enabled || value == null) throw new Exception();
    }
}
public class Direct : IDisposable { public virtual void Dispose() {} }
public class Override : Direct { public override void Dispose() {} }
public class Hidden : Direct { public new virtual void Dispose() {} }
public class HiddenOverride : Hidden { public override void Dispose() {} }
public class Reimplemented : Hidden, IDisposable { public new void Dispose() {} }
public sealed class Similar {
    public void Dispose() {}
    [System.Diagnostics.Conditional("LOGGING"), System.Diagnostics.Conditional("TESTING")]
    public static void Log(object value) {}
    [DoesNotReturn] public static void Stop() => throw new Exception();
    public static bool Try([NotNullWhen(true)] out object? value) { value=new object(); return true; }
    public static void Assert([DoesNotReturnIf(false)] bool flag) { if(!flag) Stop(); }
}
"#;
    fs::write(dir.join("Sample.cs"), source).unwrap();
    let built = Command::new("dotnet")
        .current_dir(&dir)
        .arg(compiler)
        .args([
            "-nologo",
            "-noconfig",
            "-nostdlib",
            "-t:library",
            "-out:Sample.dll",
        ])
        .arg(format!("-r:{}", runtime.display()))
        .arg("Sample.cs")
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "{} {}",
        String::from_utf8_lossy(&built.stdout),
        String::from_utf8_lossy(&built.stderr)
    );
    let bytes = fs::read(dir.join("Sample.dll")).unwrap();
    fs::remove_dir_all(&dir).unwrap();
    let pe = PeContracts::from_bytes(&bytes).unwrap();
    check_disposal_slots(&pe);
    check_omitted_argument(&pe);
    assert_eq!(
        method(&pe, "Similar", "Log", 1)
            .signature
            .conditional_symbols,
        ["LOGGING".into(), "TESTING".into()].into()
    );
    #[cfg(feature = "workspace")]
    check_conditional_call(&pe);
    let ctor = method(&pe, "Handle", ".ctor", 0);
    let dispose = method(&pe, "Handle", "Dispose", 0);
    assert!(ctor.summary.returns_owned);
    assert!(dispose.summary.releases.contains(&Target::Receiver));
    assert!(
        method(&pe, "Handle", "Close", 0)
            .summary
            .releases
            .is_empty()
    );
    assert!(
        method(&pe, "Handle", "Dispose", 1)
            .summary
            .releases
            .is_empty()
    );
    assert!(
        method(&pe, "Similar", "Dispose", 0)
            .summary
            .releases
            .is_empty()
    );
    assert!(!method(&pe, "Similar", ".ctor", 0).summary.returns_owned);
    assert!(method(&pe, "Similar", "Stop", 0).summary.never_returns);
    assert_eq!(
        method(&pe, "Similar", "Assert", 1)
            .summary
            .requires_truth
            .get(&Target::Argument(0)),
        Some(&true)
    );
    let try_get = method(&pe, "Similar", "Try", 1);
    assert_eq!(try_get.signature.parameters[0].mode, ArgumentMode::Out);
    assert!(try_get.summary.conditions.contains(&Conditional {
        condition: Target::Result,
        truth: true,
        subject: Target::Argument(0),
        nullness: Nullness::NonNull
    }));
    let tree = parse_csharp(
        "class C{void M(){var h=new Handle();h.Dispose();if(Similar.Try(out var x)) x.Use(); Similar.Stop(); Dead();}}",
    );
    let mut b = executable_bodies(FileId(1), &tree)[0].ssa();
    let mut dead = None;
    let mut use_site = None;
    for (&id, inst) in &b.instructions {
        let sym = match &inst.op {
            Opcode::Alloc { .. } => &ctor.symbol,
            Opcode::Call { name, .. } => match name.as_str() {
                "Dispose" => &dispose.symbol,
                "Try" => &try_get.symbol,
                "Stop" => &method(&pe, "Similar", "Stop", 0).symbol,
                "Use" => {
                    use_site = Some(id);
                    continue;
                }
                "Dead" => {
                    dead = Some(id);
                    continue;
                }
                _ => continue,
            },
            _ => continue,
        };
        b.bindings
            .symbols
            .insert(b.cfg.node_to_local[&id], sym.clone());
    }
    let flow = b.analyze(&b.external_calls(&pe));
    assert!(flow.leaks().is_empty());
    assert_eq!(flow.dereferences[&use_site.unwrap()], Nullness::NonNull);
    assert!(!flow.reachable.contains(&dead.unwrap()));
    let bcl = PeContracts::from_bytes(&fs::read(runtime).unwrap()).unwrap();
    let is_empty = method(&bcl, "System.String", "IsNullOrEmpty", 1);
    assert!(is_empty.summary.conditions.contains(&Conditional {
        condition: Target::Result,
        truth: false,
        subject: Target::Argument(0),
        nullness: Nullness::NonNull
    }));
}

#[cfg(feature = "workspace")]
fn check_conditional_call(pe: &PeContracts) {
    use lignin_base::CanonicalAstId;
    use lignin_db::{RootKind, VfsPath, Workspace};
    use lignin_lang_csharp::{CsharpLanguage, CsharpPreprocessor};
    use std::sync::Arc;
    let target = method(pe, "Similar", "Log", 1).symbol.clone();
    for (symbol, expected) in [("TRACE", Nullness::Maybe), ("TESTING", Nullness::NonNull)] {
        let mut ws = Workspace::new();
        let lang = ws.register::<CsharpLanguage>().unwrap();
        ws.register_preprocess_hook(Arc::new(CsharpPreprocessor::new([symbol])));
        let file = ws.add_file(
            VfsPath::new("program.cs"),
            RootKind::Workspace,
            lang,
            "class C { void M(object x) { Similar.Log(x = new object()); x.Use(); } }",
        );
        let initial = ws.snapshot();
        let body = &executable_bodies(file, initial.tree(file).unwrap())[0];
        let cfg = body.cfg();
        let site = cfg
            .instructions
            .iter()
            .find(|(_, i)| matches!(&i.op, Opcode::Call { name, .. } if name == "Log"))
            .unwrap()
            .0;
        let mut provider = pe.clone();
        assert!(provider.bind_site(
            CanonicalAstId::new(file, body.id.boundary, cfg.node_to_local[site]),
            target.clone()
        ));
        ws.set_external_summary_provider(Some(Arc::new(provider)));
        let analysis = ws.snapshot().analyze_body(file, body.id.boundary).unwrap();
        assert_eq!(
            analysis
                .flow
                .dereferences
                .values()
                .copied()
                .collect::<Vec<_>>(),
            [expected]
        );
        assert_eq!(
            analysis
                .ssa
                .instructions
                .values()
                .any(|i| matches!(i.op, Opcode::Alloc { .. })),
            symbol == "TESTING"
        );
    }
}

fn check_disposal_slots(pe: &PeContracts) {
    for (owner, name, releases) in [
        ("Split", "System.IDisposable.Dispose", true),
        ("Split", "Dispose", false),
        ("Split", "DisposeAsync", true),
        ("Direct", "Dispose", true),
        ("Override", "Dispose", true),
        ("Hidden", "Dispose", false),
        ("HiddenOverride", "Dispose", false),
        ("Reimplemented", "Dispose", true),
    ] {
        let summary = &method(pe, owner, name, 0).summary;
        assert_eq!(
            summary.releases.contains(&Target::Receiver),
            releases,
            "{owner}.{name}"
        );
        assert!(method(pe, owner, ".ctor", 0).summary.returns_owned);
    }
}

fn check_omitted_argument(pe: &PeContracts) {
    let tree =
        parse_csharp("class C { void Run(Split s, object x) { s.Guard(value: x); x.Use(); } }");
    let mut body = executable_bodies(FileId(1), &tree)[0].ssa();
    let mut sites = body
        .instructions
        .iter()
        .filter_map(|(&id, inst)| matches!(&inst.op, Opcode::Call { .. }).then_some(id));
    let guard = sites.next().unwrap();
    let access = sites.next().unwrap();
    body.bindings.symbols.insert(
        body.cfg.node_to_local[&guard],
        method(pe, "Split", "Guard", 2).symbol.clone(),
    );
    let calls = body.external_calls(pe);
    assert!(calls[&guard].requires_truth.is_empty());
    assert_eq!(
        calls[&guard].ensures,
        [(Target::Argument(0), Nullness::NonNull)].into()
    );
    let flow = body.analyze(&calls);
    assert_eq!(flow.dereferences[&access], Nullness::NonNull);
}

#[cfg(feature = "workspace")]
#[test]
fn bound_bcl_conditions_cross_wrappers_and_stay_local_to_the_bound_site() {
    use lignin_base::CanonicalAstId;
    use lignin_db::{DatalogSession, RootKind, VfsPath, Workspace};
    use lignin_lang_csharp::CsharpLanguage;
    use lignin_ql::{active_predicate_names, parse_ligq, plan_active_predicates};
    use std::sync::Arc;

    let Some((_, runtime)) = sdk() else {
        return;
    };
    let mut pe = PeContracts::from_bytes(&fs::read(runtime).unwrap()).unwrap();
    let target = method(&pe, "System.String", "IsNullOrEmpty", 1)
        .symbol
        .clone();
    let mut ws = Workspace::new();
    let lang = ws.register::<CsharpLanguage>().unwrap();
    let [first, second] = ["A", "B"].map(|name| {
        let source = format!(
            r#"
            using System;
            class {name} {{
                static bool Blank(string s) => String.IsNullOrEmpty(s);
                void Read(string data) {{ if (!Blank(data)) data.Trim(); }}
            }}"#
        );
        ws.add_file(
            VfsPath::new(format!("{name}.cs")),
            RootKind::Workspace,
            lang,
            &source,
        )
    });
    let initial = ws.snapshot();
    let site = |file| {
        let boundary = executable_bodies(file, initial.tree(file).unwrap())[0]
            .id
            .boundary;
        let ssa = initial.ssa(file, boundary).unwrap();
        let (call, _) = ssa
            .instructions
            .iter()
            .find(|(_, i)| matches!(i.op, Opcode::Call { .. }))
            .unwrap();
        CanonicalAstId::new(file, boundary, ssa.cfg.node_to_local[call])
    };
    let a = site(first);
    let b = site(second);
    assert_eq!((a.boundary, a.local), (b.boundary, b.local));
    assert!(pe.bind_site(a, target));

    let query = parse_ligq(
        r#"(query
        (ssa_call ?site "Trim")
        (flow_deref ?site "Maybe")
        (cfg_node_syntax ?site ?syntax)
        (emit-diagnostic :kind "possible-null" :node ?syntax))"#,
    )
    .unwrap();
    let head = &query.queries[0].rule.head.predicate;
    let mut session = DatalogSession::run_program(&initial, &query).unwrap();
    assert_eq!(session.engine.relation_len(head), 2);
    let mut sync = |snap| {
        session
            .sync_from_snapshot(
                snap,
                &active_predicate_names(&query),
                &plan_active_predicates(&query),
            )
            .unwrap();
        session.engine.relation_len(head)
    };
    ws.set_external_summary_provider(Some(Arc::new(pe)));
    let bound = ws.snapshot();
    assert_eq!(sync(&bound), 1);
    ws.set_external_summary_provider(None);
    assert_eq!(sync(&ws.snapshot()), 2);
    assert!(
        !bound
            .function_summary(first, a.boundary)
            .unwrap()
            .conditions
            .is_empty()
    );
    assert!(
        bound
            .function_summary(second, b.boundary)
            .unwrap()
            .conditions
            .is_empty()
    );
}
