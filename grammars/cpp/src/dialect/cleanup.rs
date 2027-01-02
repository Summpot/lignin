use super::*;

/// A function-try-block covers the member initializer list as well. A throw
/// from a handler (including a rethrow) targets the enclosing handler chain.
pub(super) fn try_statement(lower: &Lower, cfg: &mut CfgBuilder<'_>, n: &Node) {
    cfg.try_catch(
        |c| {
            if kind(n) == K::Initializers {
                for member in children(n).iter().filter(|v| kind(v) == K::MemberInit) {
                    let (Some(name), Some(args)) = (slot(member, 2), slot(member, 3)) else {
                        continue;
                    };
                    let name = spelling(&name);
                    let target = c.value(member, Op::FieldAddr(name.clone()), [V::Receiver]);
                    let value = if children(&args).len() == 1 {
                        lower.expr(c, &args)
                    } else {
                        let args = lower.arguments(c, &args);
                        c.construct(member, name, args)
                    };
                    c.value(member, Op::Store, [target, value]);
                }
            }
            if let Some(block) = child(n, K::Block) {
                lower.statement(c, &block);
            }
        },
        children(n)
            .into_iter()
            .filter(|c| kind(c) == K::CatchClause),
        |c, clause, next| {
            let Some(param) = child(clause, K::Param).and_then(|p| child(&p, K::Parameter)) else {
                // catch (...) has no type filter and ends dispatch.
                return;
            };
            let matched = c.node(Some(clause));
            let exception = c.value(clause, Op::CaughtException, []);
            let ty = child(&param, K::Type)
                .map(|t| base_type(&t))
                .unwrap_or_default();
            let test = c.value(clause, Op::TypeTest(ty.clone()), [exception.clone()]);
            c.branch_on(clause, test, matched, next);
            c.resume(matched);
            if let Some(name) = ast::Parameter::cast(param.clone()).and_then(|p| p.name()) {
                let p = c.declare(&param, name.text(text).to_owned());
                typed(c, &param, Inst::new(Op::Copy, [exception]).bind(p), &ty);
            }
        },
        |c, clause| {
            if let Some(block) = child(&clause, K::Block) {
                lower.statement(c, &block);
            }
            if kind(n) == K::Initializers {
                c.throw_value(&clause, None);
            }
        },
    );
}
