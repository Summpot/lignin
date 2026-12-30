#![cfg(feature = "ql")]

use lignin_base::FileId;
use lignin_lang_csharp::{CsharpLanguage, parse_csharp};
use lignin_ql::{
    BoundaryInternTable, DatalogEngine, STDLIB_MAY_LEAK_LIGQ, SessionAgnosticFactSink,
    active_predicate_names, is_flow_predicate, load_slice_into_engine, parse_ligq,
    plan_active_predicates, project_cfg_facts, project_flow_facts,
};
use lignin_sem::flow::{FunctionSummary, Target};
use lignin_sem::{BodyCfg, StaticSemanticLanguage};

#[derive(Clone, Copy)]
enum Contract {
    Own,
    Release,
    Take(usize),
    Unknown,
}
impl Contract {
    fn summary(self) -> Option<FunctionSummary> {
        let mut s = FunctionSummary::default();
        match self {
            Self::Unknown => return None,
            Self::Own => s.returns_owned = true,
            Self::Release => {
                s.releases.insert(Target::Receiver);
            }
            Self::Take(i) => {
                s.captures.insert(Target::Argument(i));
            }
        }
        Some(s)
    }
}

fn results(body: &str, query: &str, contracts: &[Contract]) -> usize {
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
    let ssa = cfg.into_ssa();
    let sites: std::collections::BTreeSet<_> = ssa
        .instructions
        .iter()
        .filter(|(_, i)| i.op.arguments().is_some())
        .map(|(id, _)| ssa.cfg.node_to_local[id])
        .collect();
    if !contracts.is_empty() {
        assert_eq!(sites.len(), contracts.len(), "{body}");
    }
    let effects: std::collections::BTreeMap<_, _> = sites.into_iter().zip(contracts).collect();
    let calls = ssa
        .instructions
        .iter()
        .filter(|(_, i)| i.op.arguments().is_some())
        .filter_map(|(&id, _)| Some((id, effects.get(&ssa.cfg.node_to_local[&id])?.summary()?)))
        .collect();
    project_flow_facts(&ssa, &ssa.analyze(&calls), &active, &mut sink);
    let facts = sink.finalize();
    let mut ids = BoundaryInternTable::new();
    let mut engine = DatalogEngine::new();
    for (key, name) in active_predicate_names(&program) {
        if let Some(slice) = facts.get(&key) {
            assert!(lignin_ql::is_cfg_predicate(key) || is_flow_predicate(key));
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
    use Contract::{Own, Release, Unknown};
    let cases: &[(&str, &[Contract], usize)] = &[
        (
            "R r=null; if(ok)r=Open(); if(ok)r.Free();",
            &[Own, Release],
            0,
        ),
        (
            "R r=null; if(ok)r=Open(); ok=false; if(ok)r.Free();",
            &[Own, Release],
            1,
        ),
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
            &[Own, Contract::Take(0), Release],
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
        ("var d = Open(); Take(d);", &[Own, Contract::Take(0)], 1),
        (
            "var d = Open(); try { Take(d); } catch { d.Free(); }",
            &[Own, Contract::Take(0), Release],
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

#[test]
fn ssa_value_flow_reaches_the_use_and_keeps_its_refined_operand() {
    let query = r#"
(rule (reaches_value ?x ?y) (ssa_flow ?x ?y))
(rule (reaches_value ?x ?z) (reaches_value ?x ?y) (ssa_flow ?y ?z))
(query
    (ssa_phi ?merged ?edge ?source)
    (reaches_value ?merged ?receiver)
    (ssa_operand ?site 0 ?receiver)
    (ssa_call ?site "Use")
    (flow_null ?site 0 "NonNull")
    (cfg_node_syntax ?site ?syntax)
    (emit-diagnostic :kind "verified" :node ?syntax))
"#;
    assert_eq!(
        results("var x=ok ? new D() : null; if(ok)x.Use();", query, &[]),
        1
    );
    assert_eq!(
        results("var x=ok ? new D() : null; x.Use();", query, &[]),
        0
    );
}

#[test]
fn typestate_transitions_and_summary_relations_bind_to_diagnostic_sites() {
    let query = r#"
(query
    (flow_state ?new ?object "ownership" "owned")
    (flow_state ?done ?object "ownership" "escaped")
    (summary_effect ?body "returns_owned" "result")
    (cfg_node_boundary ?done ?body)
    (cfg_node_syntax ?new ?syntax)
    (emit-diagnostic :kind "returned" :node ?syntax))
"#;
    assert_eq!(
        results("var x=Open(); return x;", query, &[Contract::Own]),
        1
    );
    assert_eq!(
        results("var x=Open(); return x;", query, &[Contract::Unknown]),
        0
    );
}

#[test]
fn feasible_value_flow_uses_the_stored_symbol_and_respects_overwrites() {
    let query = r#"
(query
    (ssa_op ?alloc "Alloc")
    (ssa_result ?alloc ?obj)
    (ssa_op ?load "Load")
    (ssa_result ?load ?read)
    (flow_value ?obj ?read)
    (cfg_node_syntax ?load ?syntax)
    (emit-diagnostic :kind "loaded" :node ?syntax))
"#;
    assert_eq!(
        results("var x=Get(); var y=x; y.F=new D(); Use(x.F);", query, &[]),
        1
    );
    assert_eq!(
        results(
            "var x=Get(); var y=x; y.F=new D(); x.F=null; Use(y.F);",
            query,
            &[]
        ),
        0
    );
}
