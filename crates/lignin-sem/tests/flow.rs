//! A minimal instruction frontend independent of any language grammar.
use lignin_base::{BoundaryId, LocalNodeIndex};
use lignin_sem::{
    CfgArgument, CfgBuilder, CfgNodeId, Constant, Opcode, Operand,
    flow::{Calls, FlowConfig, FunctionSummary, Nullness, Target, analyze},
    ssa::{FunctionSignature, Parameter, SsaBody},
};
use lignin_syntax::{HostRuntime, SyntaxNode, TreeSink, TreeSinkConfig};

fn build(lower: impl FnOnce(&mut CfgBuilder<'_>, &SyntaxNode)) -> SsaBody {
    let mut runtime = HostRuntime::new();
    runtime.start_node(1, false, 0);
    runtime.finish_node();
    let tree = TreeSink::build("", &runtime.events, TreeSinkConfig::simple(|_| None));
    let root = SyntaxNode::new_root(tree.subtree.clone());
    let mut b = CfgBuilder::new(&tree.subtree, &tree.ast_ids);
    lower(&mut b, &root);
    let params = ["flag", "x"].map(|name| Parameter {
        name: name.to_owned(),
        ..Default::default()
    });
    SsaBody::build(
        b.finish(BoundaryId::ROOT).into(),
        FunctionSignature {
            parameters: params.into(),
            ..Default::default()
        },
        Default::default(),
    )
}

fn calls(body: &SsaBody) -> Vec<CfgNodeId> {
    body.instructions
        .iter()
        .filter_map(|(&n, i)| i.op.arguments().is_some().then_some(n))
        .collect()
}

#[test]
fn named_and_default_arguments_project_only_supplied_operands() {
    use Target::{Argument, Receiver, Result};
    use lignin_sem::flow::{AccessPath, CallEvent, Conditional, Event};
    let mut signature = build(|_, _| {}).signature;
    signature.parameters[0].default = Some(Constant::Bool(true));
    let named = |name: &str| CfgArgument {
        syntax: LocalNodeIndex(0),
        mode: Default::default(),
        name: Some(name.into()),
    };
    assert!(
        signature
            .argument_order(&[named("x"), named("x")])
            .is_none()
    );
    assert!(signature.argument_order(&[named("missing")]).is_none());
    let order = signature.argument_order(&[named("x")]).unwrap();
    assert_eq!(order.defaults, [(0, Constant::Bool(true))].into());
    let summary = FunctionSummary {
        reads: [AccessPath::new(Argument(0)), AccessPath::new(Argument(1))].into(),
        return_alias: Some(Argument(1)),
        requires_truth: [(Argument(0), true)].into(),
        conditions: [Conditional {
            condition: Result,
            truth: true,
            subject: Argument(1),
            nullness: Nullness::NonNull,
        }]
        .into(),
        releases: [Receiver, Argument(0)].into(),
        releases_on_return: [Argument(1)].into(),
        releases_on_throw: [Argument(0)].into(),
        events: vec![CallEvent {
            target: Argument(0),
            event: Event::new("machine", "advance"),
            on_attempt: false,
        }],
        ..Default::default()
    }
    .for_arguments(&order);
    assert_eq!(summary.reads, [AccessPath::new(Argument(0))].into());
    assert_eq!(summary.return_alias, Some(Argument(0)));
    assert!(summary.requires_truth.is_empty());
    assert_eq!(summary.conditions.first().unwrap().subject, Argument(0));
    assert_eq!(summary.releases, [Receiver].into());
    assert_eq!(summary.releases_on_return, [Argument(0)].into());
    assert!(summary.releases_on_throw.is_empty());
    assert!(summary.events.is_empty());
}

#[test]
fn branch_partitions_can_be_bounded_without_losing_a_possible_obligation() {
    let body = build(|b, n| {
        let flag = Operand::Local(b.place("flag".into()));
        let local = b.declare(n, "v".into());
        let empty = b.value(n, Opcode::Const(Constant::Null), []);
        b.assign(n, local.clone(), empty);
        b.if_else(
            |b, t, f| b.branch_on(n, flag.clone(), t, f),
            |b| {
                let r = b.invoke(n, None, "a".into(), vec![]);
                b.assign(n, local.clone(), r);
            },
            |_| {},
        );
        b.if_else(
            |b, t, f| b.branch_on(n, flag, t, f),
            |_| {},
            |b| {
                b.invoke(n, Some(Operand::Local(local)), "b".into(), vec![]);
            },
        );
    });
    let sites = calls(&body);
    let contracts = Calls::from([
        (
            sites[0],
            FunctionSummary {
                returns_owned: true,
                ..Default::default()
            },
        ),
        (
            sites[1],
            FunctionSummary {
                releases: [Target::Receiver].into(),
                ..Default::default()
            },
        ),
    ]);
    for budget in [1, 8] {
        let result = analyze(
            &body,
            &contracts,
            &FlowConfig {
                path_budget: budget,
                ..Default::default()
            },
        );
        assert!(result.leaks().contains(&sites[0]));
        if budget == 1 {
            assert!(!result.merged_at.is_empty());
        }
    }
}

#[test]
fn summary_preserves_a_return_value_saved_before_cleanup() {
    let body = build(|b, n| {
        let x = Operand::Local(b.place("x".into()));
        let var = b.declare(n, "v".into());
        b.assign(n, var.clone(), x);
        let saved = var.clone();
        let cleanup = n.clone();
        b.protect(Some(n), move |b| {
            let empty = b.value(&cleanup, Opcode::Const(Constant::Null), []);
            b.assign(&cleanup, var.clone(), empty);
        });
        b.return_value(n, Some(Operand::Local(saved)));
    });
    let result = body.analyze(&Calls::new());
    assert_eq!(result.summary.return_alias, Some(Target::Argument(1)));
    assert_eq!(result.summary.return_null, Nullness::Maybe);
    assert!(result.summary.taint_from.contains(&Target::Argument(1)));
}

#[test]
fn repeated_joins_keep_both_continuations_and_their_effects() {
    let body = build(|b, n| {
        let x = Operand::Local(b.place("x".into()));
        for _ in 0..48 {
            let flag = b.invoke(n, None, "test".into(), vec![]);
            b.if_else(
                |b, t, f| b.branch_on(n, flag, t, f),
                |b| {
                    b.invoke(n, Some(x.clone()), "left".into(), vec![]);
                },
                |b| {
                    b.invoke(n, Some(x.clone()), "right".into(), vec![]);
                },
            );
        }
        b.return_value(n, Some(x));
    });
    for path_budget in [1, 8] {
        let result = analyze(
            &body,
            &Calls::new(),
            &FlowConfig {
                path_budget,
                ..Default::default()
            },
        );
        assert_eq!(result.summary.return_alias, Some(Target::Argument(1)));
        assert_eq!(result.summary.return_null, Nullness::NonNull);
        assert!(result.summary.throws_if_null.contains(&Target::Argument(1)));
        assert_eq!(result.dereferences.len(), 96);
        let exit = body.cfg.exception_exit.unwrap();
        for node in calls(&body) {
            assert!(result.feasible_edges.contains(&(node, exit)));
        }
    }
}

#[test]
fn long_effect_chains_do_not_recurse_or_drop_live_inputs() {
    let body = build(|b, n| {
        let x = b.value(n, Opcode::Copy, [Operand::Local(b.place("x".into()))]);
        for _ in 0..1024 {
            b.invoke(n, None, "op".into(), vec![]);
        }
        b.return_value(n, Some(x));
    });
    let result = body.analyze(&Calls::new());
    assert_eq!(result.summary.return_alias, Some(Target::Argument(1)));
    assert_eq!(body.memory.len(), 1024);
    let mut version = None;
    for access in body.memory.values() {
        if let Some(v) = version {
            assert_eq!(access.input, v);
        }
        version = access.output;
    }
}
