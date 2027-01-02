//! Nullish values share one nullness lattice in the solver. Keep a second
//! boolean in SSA for strict comparisons, so excluding undefined still leaves
//! null (and vice versa). Loose equality and ?? need only the presence test.
use super::*;

pub(super) fn choose(
    cfg: &mut CfgBuilder<'_>,
    n: &Node,
    test: impl FnOnce(&mut CfgBuilder<'_>, Id, Id),
    yes: impl FnOnce(&mut CfgBuilder<'_>) -> V,
    no: impl FnOnce(&mut CfgBuilder<'_>) -> V,
) -> V {
    let result = cfg.temporary("choice".into());
    cfg.if_else(
        test,
        |c| {
            let v = yes(c);
            c.assign(n, result.clone(), v);
        },
        |c| {
            let v = no(c);
            c.assign(n, result.clone(), v);
        },
    );
    cfg.value(n, Op::Copy, [V::Local(result)])
}

fn inner(n: &Node) -> Node {
    let mut node = n.clone();
    while matches!(kind(&node), K::ParenExpr | K::ExprList) {
        let parts = children(&node);
        let [one] = parts.as_slice() else { break };
        node = one.clone();
    }
    node
}

fn literal(cfg: &CfgBuilder<'_>, n: &Node) -> Option<bool> {
    match kind(n) {
        K::LiteralExpr if spelling(n) == "null" => Some(false),
        K::NameExpr if spelling(n) == "undefined" && builtin_undefined(cfg, n) => Some(true),
        K::UnaryExpr if token(n, 0).as_deref() == Some("void") => Some(true),
        _ => None,
    }
}

fn discriminator(place: &CfgPlace) -> CfgPlace {
    CfgPlace {
        name: format!("<undefined:{}>", place.name),
        ..place.clone()
    }
}

fn tag_value(cfg: &CfgBuilder<'_>, n: &Node) -> Inst {
    let n = inner(n);
    let known = literal(cfg, &n).or_else(|| {
        if kind(&n) == K::NameExpr && cfg.place(spelling(&n)).declaration.is_some() {
            return None;
        }
        let ty = &bound_type(cfg, &n)?.name;
        match (
            ty.split('|').any(|t| t == "null"),
            ty.split('|').any(|t| matches!(t, "undefined" | "void")),
        ) {
            (true, false) => Some(false),
            (false, true) => Some(true),
            _ => None,
        }
    });
    if let Some(b) = known {
        Inst::new(Op::Const(Constant::Bool(b)), [])
    } else if kind(&n) == K::NameExpr {
        Inst::new(
            Op::Copy,
            [V::Local(discriminator(&cfg.place(spelling(&n))))],
        )
    } else {
        Inst::new(Op::Unknown, [])
    }
}

pub(super) fn save_tag(cfg: &mut CfgBuilder<'_>, n: &Node, place: &CfgPlace, rhs: Option<&Node>) {
    let value = if let Some(rhs) = rhs {
        tag_value(cfg, rhs)
    } else {
        Inst::new(Op::Const(Constant::Bool(true)), [])
    };
    cfg.emit(n, value.bind(discriminator(place)));
}

pub(super) struct Comparison {
    subject: Node,
    undefined: Option<bool>,
    equal: bool,
}

pub(super) fn null_comparison(cfg: &CfgBuilder<'_>, n: &Node) -> Option<Comparison> {
    let op = token(n, 1)?;
    let equal = op.starts_with('=');
    let a = inner(&slot(n, 0)?);
    let b = inner(&slot(n, 2)?);
    for (value, key) in [(&a, &b), (&b, &a)] {
        if let Some(undefined) = literal(cfg, key) {
            // void e still evaluates e, even in a null comparison.
            if kind(key) == K::UnaryExpr {
                return None;
            }
            return Some(Comparison {
                subject: value.clone(),
                undefined: (op.len() == 3).then_some(undefined),
                equal,
            });
        }
        if kind(value) == K::UnaryExpr
            && token(value, 0).as_deref() == Some("typeof")
            && kind(key) == K::LiteralExpr
            && unquote(&spelling(key)) == "undefined"
        {
            return Some(Comparison {
                subject: first(value)?,
                undefined: Some(true),
                equal,
            });
        }
    }
    None
}

fn null_test(cfg: &mut CfgBuilder<'_>, n: &Node, v: V, undefined: Option<bool>, yes: Id, no: Id) {
    let absent = cfg.value(n, Op::Unary(Unary::IsNull), [v]);
    if let Some(expected) = undefined {
        let check = cfg.node(None);
        cfg.branch_on(n, absent, check, no);
        cfg.resume(check);
        let tag = cfg.emit(n, tag_value(cfg, n)).map_or(V::Unknown, V::Result);
        let (y, f) = if expected { (yes, no) } else { (no, yes) };
        cfg.branch_on(n, tag, y, f)
    } else {
        cfg.branch_on(n, absent, yes, no)
    }
}

pub(in crate::cfg) fn case_test(
    cfg: &mut CfgBuilder<'_>,
    subject: &Node,
    value: V,
    key: &Node,
    yes: Id,
    no: Id,
) {
    let k = inner(key);
    if let Some(tag) = literal(cfg, &k)
        && kind(&k) != K::UnaryExpr
    {
        null_test(cfg, &inner(subject), value, Some(tag), yes, no)
    } else {
        let v = expression(cfg, key);
        let test = cfg.value(key, Op::Binary(Binary::Eq), [value, v]);
        cfg.branch_on(key, test, yes, no);
    }
}

pub(super) fn truth(cfg: &mut CfgBuilder<'_>, n: &Node, v: V, yes: Id, no: Id) {
    let subject = inner(n);
    match kind(&subject) {
        K::LiteralExpr => {
            let s = spelling(&subject);
            let falsy = matches!(s.as_str(), "null" | "false" | "''" | "\"\"" | "0n")
                || s.parse::<f64>() == Ok(0.0);
            cfg.jump(if falsy { no } else { yes });
            return;
        }
        K::ObjectExpr
        | K::ArrayExpr
        | K::ArrowExpr
        | K::FunctionExpr
        | K::ClassExpr
        | K::RegExpLiteral => {
            cfg.jump(yes);
            return;
        }
        K::EqualityExpr | K::RelationalExpr | K::InExpr => {}
        _ => {
            // A falsy value might still be 0, false, NaN or the empty string.
            let check = cfg.node(None);
            let present = cfg.value(n, Op::Unary(Unary::Present), [v.clone()]);
            cfg.branch_on(n, present, check, no);
            cfg.resume(check);
        }
    }
    cfg.branch_on(n, v, yes, no);
}

pub(in crate::cfg) fn condition(cfg: &mut CfgBuilder<'_>, n: &Node, yes: Id, no: Id) {
    match kind(n) {
        K::ExprList | K::ParenExpr if let Some((last, rest)) = children(n).split_last() => {
            for x in rest {
                expression(cfg, x);
            }
            condition(cfg, last, yes, no);
        }
        K::UnaryExpr
            if token(n, 0).as_deref() == Some("!")
                && let Some(x) = first(n) =>
        {
            condition(cfg, &x, no, yes)
        }
        K::AndExpr | K::OrExpr
            if token(n, 1).as_deref() != Some("??")
                && let [lhs, rhs] = children(n).as_slice() =>
        {
            let more = cfg.node(None);
            if kind(n) == K::AndExpr {
                condition(cfg, lhs, more, no)
            } else {
                condition(cfg, lhs, yes, more)
            }
            cfg.resume(more);
            condition(cfg, rhs, yes, no)
        }
        K::EqualityExpr if let Some(test) = null_comparison(cfg, n) => {
            let v = expression(cfg, &test.subject);
            let (y, f) = if test.equal { (yes, no) } else { (no, yes) };
            null_test(cfg, &test.subject, v, test.undefined, y, f)
        }
        _ => {
            let v = expression(cfg, n);
            truth(cfg, n, v, yes, no);
        }
    }
}
