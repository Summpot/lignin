#![cfg(feature = "sem")]

use lignin_lang_csharp::{CsharpLanguage, parse_csharp};
use lignin_sem::{
    ArgumentMode, Binary, BodyCfg, CfgBranchKind as Branch, CfgEdgeKind as Edge, CfgNodeId as Id,
    Opcode as Op, Operand, StaticSemanticLanguage, Unary,
};
use std::collections::BTreeSet;

fn graphs(src: &str) -> Vec<BodyCfg> {
    let tree = parse_csharp(src);
    assert!(
        tree.diagnostics.is_empty(),
        "{:?} in {src}",
        tree.diagnostics.first()
    );
    assert!(!tree.is_incomplete());
    let kinds = CsharpLanguage::cfg_kinds();
    tree.boundaries
        .entries
        .iter()
        .map(|b| {
            let cfg = BodyCfg::build_from_green(b.id, &b.subtree, &b.ast_ids, &kinds);
            for id in cfg.instructions.keys() {
                assert!(
                    cfg.dom_intervals.contains_key(id),
                    "orphan instruction {id:?} in {src}"
                );
                assert!(b.ast_ids.node_of(cfg.node_to_local[id]).is_some());
            }
            cfg
        })
        .collect()
}

fn method(body: &str) -> BodyCfg {
    let mut result = graphs(&format!(
        "class C {{ int M(string s, bool b) {{ {body} }} }}"
    ));
    assert_eq!(result.len(), 1);
    result.pop().unwrap()
}

fn sites(cfg: &BodyCfg, p: impl Fn(&Op) -> bool) -> Vec<Id> {
    cfg.instructions
        .iter()
        .filter_map(|(&id, op)| p(&op.op).then_some(id))
        .collect()
}

fn one(cfg: &BodyCfg, p: impl Fn(&Op) -> bool) -> Id {
    let matches = sites(cfg, p);
    assert_eq!(matches.len(), 1, "{:?}", cfg.instructions);
    matches[0]
}

fn call(cfg: &BodyCfg, method: &str) -> Id {
    one(
        cfg,
        |op| matches!(op, Op::Call { name, .. } if name == method),
    )
}

#[test]
fn products_lower_member_read_and_multiplication_in_all_value_positions() {
    for expression in ["x.A*i", "(x.A*i)", "F(x.A*i)", "(x.A*i,0)", "(0,x.A*i)"] {
        let cfg = method(&format!("C x = null; int i = 3; return {expression};"));
        let load = one(&cfg, |op| *op == Op::Load);
        let product = one(&cfg, |op| *op == Op::Binary(Binary::Mul));
        assert!(cfg.dominates(load, product));
    }
}

fn matching(cfg: &BodyCfg, p: impl Fn(&lignin_sem::CfgInstruction) -> bool) -> Vec<Id> {
    cfg.instructions
        .iter()
        .filter_map(|(&id, inst)| p(inst).then_some(id))
        .collect()
}

fn guards_for(cfg: &BodyCfg, name: Option<&str>) -> Vec<Id> {
    matching(cfg, |inst| {
        let [Operand::Result(v)] = inst.inputs.as_slice() else {
            return false;
        };
        let test = &cfg.instructions[v];
        inst.op == Op::Branch
            && test.op == Op::Unary(Unary::Present)
            && name
                .is_none_or(|s| matches!(test.inputs.first(),Some(Operand::Local(p)) if p.name==s))
    })
}

fn comparison(cfg: &BodyCfg, op: Binary) -> Id {
    let test = one(cfg, |k| *k == Op::Binary(op));
    matching(cfg, |inst| {
        inst.op == Op::Branch && inst.inputs == [Operand::Result(test)]
    })[0]
}

fn branch(cfg: &BodyCfg, from: Id, k: Branch) -> Id {
    cfg.branch_edges
        .iter()
        .find(|e| e.from == from && e.kind == k)
        .unwrap()
        .to
}

fn exceptional(cfg: &BodyCfg, from: Id) -> Id {
    cfg.edges
        .iter()
        .find(|e| e.from == from && e.kind == Edge::Exceptional)
        .unwrap()
        .to
}

fn reaches(cfg: &BodyCfg, from: Id, to: Id, excluded: &[Id], normal: bool) -> bool {
    let mut stack = vec![from];
    let mut seen = BTreeSet::new();
    while let Some(id) = stack.pop() {
        if excluded.contains(&id) || !seen.insert(id) {
            continue;
        }
        if id == to {
            return true;
        }
        stack.extend(
            cfg.edges
                .iter()
                .filter(|e| e.from == id && (!normal || e.kind != Edge::Exceptional))
                .map(|e| e.to),
        );
    }
    false
}

fn normal(cfg: &BodyCfg, from: Id, to: Id) -> bool {
    reaches(cfg, from, to, &[], true)
}

#[test]
fn catches_only_receive_exceptions_and_do_not_handle_each_other() {
    let g = method("try { A(); } catch { B(); } finally { D(); } After();");
    let (a, b, after) = (call(&g, "A"), call(&g, "B"), call(&g, "After"));
    let ds = sites(&g, |op| matches!(op, Op::Call {name,..} if name == "D"));
    assert!(!normal(&g, a, b));
    assert!(normal(&g, exceptional(&g, a), b));
    assert!(normal(&g, a, after) && normal(&g, b, after));
    assert!(!reaches(&g, a, after, &ds, false));
    assert!(!reaches(&g, exceptional(&g, b), after, &[], false));
    assert!(!reaches(
        &g,
        exceptional(&g, b),
        g.exception_exit.unwrap(),
        &ds,
        false
    ));
}

#[test]
fn return_values_are_evaluated_before_finally_without_resuming_fallthrough() {
    let g = method("try { if (b) return s.Length; A(); } finally { Cleanup(); } After();");
    let ret = one(&g, |op| matches!(op, Op::Return));
    let read = one(
        &g,
        |op| matches!(op, Op::FieldAddr(member) if member == "Length"),
    );
    assert!(g.dominates(read, ret));
    assert!(normal(&g, ret, g.normal_exit));
    assert!(!normal(&g, ret, call(&g, "After")));
    assert!(normal(&g, call(&g, "A"), call(&g, "After")));
    let cleaners = sites(
        &g,
        |op| matches!(op, Op::Call {name,..} if name == "Cleanup"),
    );
    assert!(!reaches(&g, ret, g.virtual_exit, &cleaners, false));
    assert!(cleaners.iter().any(|&id| g.post_dominates(id, ret)));
    assert!(
        cleaners
            .iter()
            .all(|&id| !normal(&g, exceptional(&g, id), g.normal_exit))
    );
}

#[test]
fn throwing_cleanup_replaces_the_pending_return_and_rethrow_exits() {
    let g = method("try { return F(); } finally { throw e; } Dead();");
    assert!(sites(&g, |op| matches!(op, Op::ReturnCompleted)).is_empty());
    assert!(!normal(&g, g.entry, g.normal_exit));
    assert!(!g.dom_intervals.contains_key(&g.normal_exit));
    assert!(g.dom_intervals.contains_key(&g.exception_exit.unwrap()));
    assert!(sites(&g, |op| matches!(op, Op::Call {name,..} if name == "Dead")).is_empty());
    let g = method("try { throw new E(); } catch { throw; } A();");
    assert_eq!(sites(&g, |op| matches!(op, Op::Throw)).len(), 2);
    assert!(sites(&g, |op| matches!(op, Op::Call { .. })).is_empty());
    assert_ne!(g.normal_exit, g.exception_exit.unwrap());
}

#[test]
fn conditional_declarations_live_until_the_containing_block_ends() {
    let g = method(
        "{\n#if A\nusing var a = OpenA();\n#else\nusing var b = OpenB();\n#endif\nWork(); } After();",
    );
    let (a, b) = (call(&g, "OpenA"), call(&g, "OpenB"));
    let (work, after) = (call(&g, "Work"), call(&g, "After"));
    assert!(!normal(&g, a, b) && !normal(&g, b, a));
    for acquisition in [a, b] {
        assert!(normal(&g, acquisition, work));
        assert_eq!(exceptional(&g, acquisition), g.exception_exit.unwrap());
    }
    for name in ["a", "b"] {
        let guards = guards_for(&g, Some(name));
        assert!(!guards.is_empty());
        assert!(guards.iter().all(|&id| !normal(&g, id, work)));
        assert!(!reaches(&g, work, after, &guards, true));
        assert!(!reaches(
            &g,
            exceptional(&g, work),
            g.exception_exit.unwrap(),
            &guards,
            true
        ));
    }
    let mut groups = String::new();
    for i in 0..20 {
        groups.push_str(&format!(
            "\n#if F{i}\nusing var r{i} = Open{i}();\n#endif\n"
        ));
    }
    groups.push_str("Work();");
    let g = method(&groups);
    let work = call(&g, "Work");
    assert!(
        sites(&g, |op| matches!(op, Op::Cleanup { .. }))
            .iter()
            .all(|&id| !normal(&g, id, work))
    );
    assert_eq!(sites(&g, |op| matches!(op, Op::ScopeEnter)).len(), 20);
    assert!(g.node_count < 1000);
}

#[test]
fn filters_fall_through_and_exceptions_from_handlers_bypass_siblings() {
    let g = method("try { Work(); } catch(E e) when (Accept(e)) { A(); } catch { B(); }");
    let (accept, a, b) = (call(&g, "Accept"), call(&g, "A"), call(&g, "B"));
    assert!(normal(&g, exceptional(&g, accept), b));
    assert!(!normal(&g, a, b));
    assert_eq!(exceptional(&g, a), g.exception_exit.unwrap());
    assert!(!normal(&g, g.entry, accept));
}

#[test]
fn using_declarations_register_after_acquisition_and_unwind_in_reverse_order() {
    let g = method("using R a = OpenA(), b = OpenB(); Work(); return 1;");
    let (a, b, work) = (call(&g, "OpenA"), call(&g, "OpenB"), call(&g, "Work"));
    let disposals = |s: &str| {
        matching(&g, |i| {
            matches!(
                i.op,
                Op::Cleanup {
                    asynchronous: false
                }
            ) && matches!(&i.inputs[0],Operand::Local(p) if p.name==s)
        })
    };
    let da = disposals("a");
    let db = disposals("b");
    assert_eq!(exceptional(&g, a), g.exception_exit.unwrap());
    assert!(da.iter().any(|&id| normal(&g, exceptional(&g, b), id)));
    assert!(!db.iter().any(|&id| normal(&g, exceptional(&g, b), id)));
    assert!(!da.iter().chain(&db).any(|&id| normal(&g, id, work)));
    for start in [work, exceptional(&g, work)] {
        let inner = db
            .iter()
            .copied()
            .find(|&id| normal(&g, start, id))
            .unwrap();
        let outer = da
            .iter()
            .copied()
            .find(|&id| normal(&g, inner, id))
            .unwrap();
        assert!(!normal(&g, outer, inner));
        assert!(da.iter().any(|&id| normal(&g, exceptional(&g, inner), id)));
    }
}

#[test]
fn disposal_is_guarded_on_return_and_exception_and_scoped_to_its_block() {
    let g = method("{ await using var d = Open(); if(b) return 1; Work(); } After();");
    let work = call(&g, "Work");
    let ret = one(&g, |i| matches!(i, Op::Return));
    let after = call(&g, "After");
    let guards = guards_for(&g, Some("d"));
    assert!(!reaches(&g, ret, g.normal_exit, &guards, true));
    assert!(!reaches(&g, work, after, &guards, true));
    assert!(!reaches(
        &g,
        exceptional(&g, work),
        g.exception_exit.unwrap(),
        &guards,
        false
    ));
    assert!(!normal(&g, ret, after));
    assert!(!normal(&g, exceptional(&g, work), after));
    for id in guards {
        let dispose = sites(&g, |op| {
            matches!(
                op,
                Op::Cleanup {
                    asynchronous: true,
                    ..
                }
            )
        })
        .into_iter()
        .find(|&d| normal(&g, branch(&g, id, Branch::True), d))
        .unwrap();
        assert!(!normal(&g, branch(&g, id, Branch::False), dispose));
    }
    let g = method("using (d) A(); B();");
    assert!(normal(&g, call(&g, "A"), call(&g, "B")));
    assert!(
        matching(&g, |i| matches!(i.op, Op::Cleanup { .. })
            && matches!(&i.inputs[0],Operand::Local(p) if p.name=="d"))
        .iter()
        .any(|&d| normal(&g, d, call(&g, "B")))
    );
    let g = method("var d = new System.IO.MemoryStream(); Work();");
    assert!(sites(&g, |op| matches!(op, Op::Cleanup { .. })).is_empty());
}

#[test]
fn short_circuit_and_conditional_access_skip_the_entire_right_side() {
    let g = method("if (s != null && s.Length > 0) A(); else B();");
    let test = comparison(&g, Binary::Ne);
    let deref = one(&g, |op| matches!(op, Op::Load));
    assert!(normal(&g, branch(&g, test, Branch::True), deref));
    assert!(!normal(&g, branch(&g, test, Branch::False), deref));
    assert!(!normal(&g, branch(&g, test, Branch::False), call(&g, "A")));
    assert!(normal(&g, branch(&g, test, Branch::False), call(&g, "B")));
    let g = method("if(s == null || Check(s)) return 0; s?.F(A()).G(B());");
    let null = comparison(&g, Binary::Eq);
    assert!(!normal(
        &g,
        branch(&g, null, Branch::True),
        call(&g, "Check")
    ));
    let guard = guards_for(&g, None)[0];
    for method in ["F", "A", "G", "B"] {
        assert!(!normal(
            &g,
            branch(&g, guard, Branch::False),
            call(&g, method)
        ));
        assert!(normal(
            &g,
            branch(&g, guard, Branch::True),
            call(&g, method)
        ));
    }
}

#[test]
fn call_arguments_are_ordered_and_writebacks_require_success() {
    let g = method("Get().F(first: A(), ref s, out var v, B()); Done(v);");
    let f = call(&g, "F");
    let Op::Call { arguments, .. } = &g.instructions[&f].op else {
        unreachable!()
    };
    assert_eq!(arguments[0].name.as_deref(), Some("first"));
    assert_eq!(arguments[1].mode, ArgumentMode::Ref);
    assert_eq!(arguments[2].mode, ArgumentMode::Out);
    let returned = matching(&g, |i| {
        i.op == Op::CallResult && i.inputs == [Operand::Result(f)]
    })[0];
    let writes = sites(&g, |op| matches!(op, Op::WriteBack(_)));
    assert_eq!(writes.len(), 2);
    let order = [
        call(&g, "Get"),
        call(&g, "A"),
        call(&g, "B"),
        f,
        returned,
        writes[0],
        writes[1],
        call(&g, "Done"),
    ];
    for pair in order.windows(2) {
        assert!(g.dominates(pair[0], pair[1]));
    }
    assert!(!reaches(&g, exceptional(&g, f), returned, &[], false));
}

#[test]
fn switch_labels_share_sections_and_break_targets_the_switch() {
    let g = method("switch(Read()) { case 0: case 1: A(); break; default: B(); break; } D();");
    let (read, a, b, d) = (
        call(&g, "Read"),
        call(&g, "A"),
        call(&g, "B"),
        call(&g, "D"),
    );
    assert!(normal(&g, read, a) && normal(&g, read, b));
    assert!(normal(&g, a, d) && normal(&g, b, d));
    assert!(!normal(&g, a, b) && !normal(&g, b, a));
    assert!(!reaches(&g, read, d, &[a, b], true));
    let g = method("switch(n){ case 1: A(); goto default; default: B(); break; }");
    assert!(normal(&g, call(&g, "A"), call(&g, "B")));
}

#[test]
fn break_continue_and_goto_unwind_only_regions_they_leave() {
    for transfer in ["continue", "break", "goto outside"] {
        let g = method(&format!(
            "while (b) {{ try {{ A(); {transfer}; }} finally {{ Clean(); }} }} outside: D();"
        ));
        let a = call(&g, "A");
        let d = call(&g, "D");
        let cleaners = sites(&g, |op| matches!(op,Op::Call{name,..} if name=="Clean"));
        assert!(normal(&g, a, d));
        assert!(!reaches(&g, a, d, &cleaners, true));
    }
    let g = method("try { while (b) { A(); break; } B(); } finally { Clean(); }");
    assert!(normal(&g, call(&g, "A"), call(&g, "B")));
    assert!(
        !sites(&g, |op| matches!(op,Op::Call{name,..} if name=="Clean"))
            .iter()
            .any(|&c| normal(&g, c, call(&g, "B")))
    );
}

#[test]
fn labels_preserve_live_resources_and_backward_jumps_reach_skipped_blocks() {
    let g = method("using var d = Open(); goto end; start: A(); return 1; end: B(); goto start;");
    let a = call(&g, "A");
    let b = call(&g, "B");
    assert!(normal(&g, b, a));
    assert!(g.dominates(b, a));
    let guards = guards_for(&g, None);
    assert!(
        !guards
            .iter()
            .any(|&id| normal(&g, id, a) || normal(&g, id, b))
    );
    assert!(!reaches(&g, a, g.normal_exit, &guards, true));
    let g = method("\n#if F\nusing var d = Open();\n#endif\ngoto end; end: Finish();");
    let finish = call(&g, "Finish");
    let guards = guards_for(&g, None);
    assert!(!guards.iter().any(|&id| normal(&g, id, finish)));
    assert!(!reaches(&g, finish, g.normal_exit, &guards, true));
    let g = method("start: ; using var d = Open(); Work(); if (b) goto start;");
    let guards = guards_for(&g, None);
    let (work, open) = (call(&g, "Work"), call(&g, "Open"));
    assert!(normal(&g, work, open));
    assert!(!reaches(&g, work, open, &guards, true));
    let g = method("return 1; unused: Never();");
    assert!(sites(&g, |op| matches!(op, Op::Call { .. })).is_empty());
}

#[test]
fn catch_variables_are_scoped_to_filter_and_handler() {
    let g = method("try { Work(); } catch(E e) when (Check(e)) { A(e); } catch(E e) { B(e); }");
    let place = |name| {
        let Operand::Result(v) = g.instructions[&call(&g, name)].inputs[0] else {
            unreachable!()
        };
        let Operand::Local(p) = &g.instructions[&v].inputs[0] else {
            unreachable!()
        };
        p.declaration.unwrap()
    };
    assert_eq!(place("Check"), place("A"));
    assert_ne!(place("A"), place("B"));
}

#[test]
fn lambdas_capture_without_executing_and_methods_have_distinct_boundaries() {
    let all = graphs(
        "class C { public C() { A(); } public int Count { get { return F(); } } void M(int p) { int x = 1; System.Action a = () => { Use(x, p); }; void L(){ Local(); } B(); } }",
    );
    assert_eq!(all.len(), 5);
    assert_eq!(
        all.iter()
            .map(|g| g.boundary_id)
            .collect::<BTreeSet<_>>()
            .len(),
        5
    );
    for (cfg, name) in all.iter().zip(["A", "F", "B", "Use", "Local"]) {
        call(cfg, name);
        assert_eq!(sites(cfg, |op| matches!(op, Op::Call { .. })).len(), 1);
    }
    let capture = one(&all[2], |op| matches!(op, Op::Capture));
    let places: Vec<_> = all[2].instructions[&capture]
        .inputs
        .iter()
        .map(|v| match v {
            Operand::Local(p) => p,
            _ => unreachable!(),
        })
        .collect();
    assert_eq!(
        places.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
        ["p", "x"]
    );
    assert!(places[1].declaration.is_some());
}

#[test]
fn structural_targets_share_the_source_origin_without_relying_on_numbering() {
    use lignin_sem::CfgNodeRole as Role;
    let cfg =
        method("for(int i=0;i<10;i++){ switch (i) {case 1: continue; default: break;} } return 0;");
    let role = |r| {
        let ids = cfg
            .roles
            .iter()
            .filter(|(_, v)| **v == r)
            .map(|(&id, _)| id)
            .collect::<Vec<_>>();
        assert_eq!(ids.len(), 1);
        ids[0]
    };
    let header = role(Role::LoopHeader);
    for marker in [Role::LoopBody, Role::LoopUpdate, Role::LoopExit] {
        assert_eq!(cfg.node_to_local[&header], cfg.node_to_local[&role(marker)]);
    }
    let switch = one(&cfg, |op| matches!(op, Op::Switch));
    assert_eq!(
        cfg.node_to_local[&switch],
        cfg.node_to_local[&role(Role::SwitchJoin)]
    );
    assert_ne!(cfg.node_to_local[&switch], cfg.node_to_local[&header]);
}

#[test]
fn prefix_operations_keep_their_own_sites() {
    let src = format!("return {}1{};", "~(/*level*/".repeat(110), ")".repeat(110));
    let g = method(&src);
    let inversions = sites(&g, |op| matches!(op, Op::Unary(Unary::Complement)));
    let origins: BTreeSet<_> = inversions.iter().map(|id| g.node_to_local[id]).collect();
    assert_eq!(origins.len(), 110);
    assert!(
        inversions
            .windows(2)
            .all(|pair| g.dominates(pair[0], pair[1]))
    );
}
