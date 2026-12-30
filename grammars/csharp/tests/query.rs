#![cfg(feature = "ql")]

use lignin_base::FileId;
use lignin_lang_csharp::{CsharpLanguage, parse_csharp};
use lignin_ql::{
    BoundaryInternTable, DatalogEngine, STDLIB_MAY_LEAK_LIGQ, SessionAgnosticFactSink,
    StaticQueryLanguage, active_predicate_names, load_slice_into_engine, parse_ligq,
    plan_active_predicates, project_cfg_facts,
    resource::{ResourceEffect, ResourceProjection, project_instruction_resources},
};
use lignin_sem::{BodyCfg, StaticSemanticLanguage};
use lignin_std::StaticSyntaxAdapter;

fn results(body: &str, query: &str, contracts: &[ResourceEffect]) -> usize {
    let source = format!("class C {{ object M(bool ok) {{ {body} }} }}");
    let file = parse_csharp(&source);
    assert!(
        file.diagnostics.is_empty(),
        "{:?} in {body}",
        file.diagnostics.first()
    );
    let b = &file.boundaries.entries[0];
    let kinds = CsharpLanguage::cfg_kinds();
    let cfg = BodyCfg::build_from_green(b.id, &b.subtree, &b.ast_ids, &kinds);
    let mut sink = SessionAgnosticFactSink::default();
    let program = parse_ligq(query).unwrap();
    let active = plan_active_predicates(&program);
    project_cfg_facts(&cfg, &active, &mut sink);
    if contracts.is_empty() {
        ResourceProjection {
            syntax: &StaticSyntaxAdapter::<CsharpLanguage>::default(),
            kinds: &kinds,
            rule: CsharpLanguage::PROJECTION.resources.unwrap(),
        }
        .project(&cfg, &b.subtree, &b.ast_ids, &active, &mut sink);
    } else {
        use lignin_sem::CfgInstruction as Op;
        // The binding fixture supplies one contract per call site in syntax order.
        let calls: std::collections::BTreeSet<_> = cfg
            .instructions
            .iter()
            .filter(|(_, op)| matches!(op, Op::Invoke { .. } | Op::ConstructInstance { .. }))
            .map(|(id, _)| cfg.node_to_local[id])
            .collect();
        assert_eq!(calls.len(), contracts.len(), "{body}");
        let effects: std::collections::BTreeMap<_, _> = calls.into_iter().zip(contracts).collect();
        project_instruction_resources(&cfg, &active, &mut sink, |local, _| *effects[&local]);
    }
    let facts = sink.finalize();
    let mut ids = BoundaryInternTable::new();
    let mut engine = DatalogEngine::new();
    for (key, name) in active_predicate_names(&program) {
        if let Some(slice) = facts.get(&key) {
            assert!(lignin_ql::is_cfg_predicate(key));
            load_slice_into_engine(&mut engine, &mut ids, FileId(1), b.id, &name, slice);
        }
    }
    for rule in program.rules {
        engine.add_rule(rule);
    }
    let head = &program.queries[0].rule;
    engine.add_rule(head.clone());
    engine.evaluate_all().unwrap();
    engine.relation_len(&head.head.predicate)
}

#[test]
fn standard_leak_query_follows_cleanup_exception_and_escape_paths() {
    use ResourceEffect::{OwnedResult as Own, ReleaseReceiver as Release, Unknown};
    let cases: &[(&str, &[ResourceEffect], usize)] = &[
        ("using var stream = Open(); Work();", &[], 0),
        (
            "await using (var stream = Open()) { if(ok) return 1; Work(); }",
            &[],
            0,
        ),
        (
            "using(var a = OpenA()) using(var b = OpenB()) { throw e; }",
            &[],
            0,
        ),
        (
            "var d = new MemoryStream(); d.Dispose();",
            &[Own, Release],
            0,
        ),
        (
            "var d = new System.IO.MemoryStream(); d?.Dispose();",
            &[Own, Release],
            0,
        ),
        (
            "var d = Open(); try { Work(); } finally { d.Close(); }",
            &[Own, Unknown, Release],
            0,
        ),
        ("var d = new FileStream(path); return (d);", &[Own], 0),
        (
            "var d = Open(); try { return d; } finally { throw e; }",
            &[Own],
            1,
        ),
        (
            "var d = Open(); try { return d; } finally { Work(); }",
            &[Own, Unknown],
            1,
        ),
        (
            "var d = Open(); try { return d; } finally { d = null; }",
            &[Own],
            0,
        ),
        (
            "var d = Open(); try { return d; } finally { d.Free(); }",
            &[Own, Release],
            0,
        ),
        (
            "var d = new Handle(); var other = d; other.Free();",
            &[Own, Release],
            0,
        ),
        (
            "var d = new Handle(); using(d) { d = null; Work(); }",
            &[Own, Unknown],
            0,
        ),
        ("var d = new Handle(); this.stream = d;", &[Own], 0),
        ("var d = new System.IO.MemoryStream();", &[Own], 1),
        ("var d = ((Open()));", &[Own], 1),
        (
            "var d = Open(); try { Take((d)); } catch { d.Free(); }",
            &[Own, ResourceEffect::TakeArgument(0), Release],
            0,
        ),
        ("\n#if A\nusing var d = Open();\n#endif\nWork();", &[], 0),
        (
            "var d = File.Open(path); if(ok) d.Dispose();",
            &[Own, Release],
            1,
        ),
        (
            "var d = File.Create(path); Work(); d.Close();",
            &[Own, Unknown, Release],
            1,
        ),
        (
            "var d = new R(); d = new R(); d.Dispose();",
            &[Own, Own, Release],
            1,
        ),
        ("var d = new R(); using(d) { d = new R(); }", &[Own, Own], 1),
        (
            "{ var d = new R(); } { var d = new R(); d.Dispose(); }",
            &[Own, Own, Release],
            1,
        ),
        (
            "var d = File.OpenRead(path); if(ok) return d; return null;",
            &[Own],
            1,
        ),
        ("var d = new MemoryStream();", &[], 0),
        (
            "var d = new MemoryStream(); d.Dispose();",
            &[Own, Unknown],
            1,
        ),
        ("var a = Open(); var b = Open();", &[Unknown, Own], 1),
        (
            "var d = Open(); Take(d);",
            &[Own, ResourceEffect::TakeArgument(0)],
            1,
        ),
        (
            "var d = Open(); try { Take(d); } catch { d.Free(); }",
            &[Own, ResourceEffect::TakeArgument(0), Release],
            0,
        ),
    ];
    for &(body, contracts, count) in cases {
        assert_eq!(
            results(body, STDLIB_MAY_LEAK_LIGQ, contracts),
            count,
            "{body}"
        );
    }
}

#[test]
fn separate_finally_executions_share_source_but_keep_their_destinations() {
    let body = "try { return Work(); } finally { Clean(); }";
    assert!(
        results(
            body,
            r#"
(query
  (cfg_node_syntax ?first ?syntax)
  (cfg_node_syntax ?second ?syntax)
  (cfg_normal_exit ?body ?normal)
  (cfg_exception_exit ?body ?exception)
  (cfg_succ ?first ?completed "Normal")
  (cfg_succ ?completed ?normal "Normal")
  (cfg_succ ?second ?exception "Normal")
  (not (= ?first ?second))
  (emit-diagnostic :kind "cleanup" :node ?syntax))
"#,
            &[]
        ) > 0
    );
}
