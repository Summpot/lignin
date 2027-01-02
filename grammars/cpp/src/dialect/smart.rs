//! Model an empty handle as a missing payload. Tests, get and release
//! operate on that same SSA value, so guards refine the subsequent use.
use super::*;

pub(super) fn payload(ty: &str) -> Option<&str> {
    let (class, args) = ty.trim_end_matches('&').split_once('<')?;
    match class.strip_prefix("std::").unwrap_or(class) {
        "optional" | "unique_ptr" | "shared_ptr" => args.strip_suffix('>')?.split(',').next(),
        _ => None,
    }
}

fn factory(callee: &Node) -> Option<String> {
    let name = spelling(callee);
    let name = name.strip_prefix("std::").unwrap_or(&name);
    let (fun, args) = name.split_once('<')?;
    let ty = match fun {
        "make_unique" => "unique_ptr",
        "make_shared" => "shared_ptr",
        "make_optional" => "optional",
        _ => return None,
    };
    Some(format!("std::{ty}<{args}"))
}

pub(super) fn result_type(lower: &Lower, cfg: &CfgBuilder<'_>, callee: &Node) -> String {
    if let Some(ty) = factory(callee) {
        return ty;
    }
    if let Some((base, _, name)) = member(callee)
        && let Some(ty) = payload(&lower.ty(cfg, &base))
    {
        return match name.as_str() {
            "get" | "release" => format!("{ty}*"),
            "has_value" => "bool".into(),
            "value" => ty.into(),
            _ => String::new(),
        };
    }
    String::new()
}

pub(super) fn initialize(
    lower: &Lower,
    cfg: &mut CfgBuilder<'_>,
    item: &Node,
    ty: &str,
    init: Option<&Node>,
) -> V {
    let Some(init) = init else {
        return cfg.value(item, Op::Const(Constant::Null), []);
    };
    if matches!(kind(init), K::InitList | K::CallArgs) && children(init).is_empty()
        || matches!(spelling(init).as_str(), "nullopt" | "std::nullopt")
    {
        return cfg.value(item, Op::Const(Constant::Null), []);
    }
    lower.expected(cfg, init, !ty.contains("optional<"))
}

pub(super) fn invoke(
    lower: &Lower,
    cfg: &mut CfgBuilder<'_>,
    n: &Node,
    callee: &Node,
    list: &Node,
) -> Option<V> {
    if let Some(ty) = factory(callee) {
        let args = lower.arguments(cfg, list);
        let object = cfg.construct(n, payload(&ty)?.into(), args);
        return Some(typed(cfg, n, Inst::new(Op::Copy, [object]), &ty));
    }
    if kind(callee) == K::InstantiationExpr {
        let ty = spelling(callee);
        if payload(&ty).is_some() {
            return Some(initialize(lower, cfg, n, &ty, Some(list)));
        }
    }
    let (base, op, name) = member(callee)?;
    let owner = lower.ty(cfg, &base);
    let ty = payload(&owner)?;
    if op != "."
        || !matches!(
            name.as_str(),
            "has_value" | "value" | "get" | "release" | "reset" | "emplace"
        )
    {
        return None;
    }
    let dest = lower.location(cfg, &base)?;
    let v = lower.read(cfg, &base, &dest);
    Some(match name.as_str() {
        "has_value" => cfg.value(n, Op::Unary(Unary::Present), [v]),
        "value" => {
            // value() throws bad_optional_access on an empty optional,
            // even in the independent null-diagnostics query.
            let present = cfg.value(n, Op::Unary(Unary::Present), [v.clone()]);
            let (ok, bad) = (cfg.node(None), cfg.node(None));
            cfg.branch_on(n, present, ok, bad);
            cfg.resume(bad);
            cfg.throw_value(n, None);
            cfg.resume(ok);
            typed(cfg, n, Inst::new(Op::Copy, [v]), ty)
        }
        "get" | "release" => {
            if name == "release" {
                let empty = cfg.value(n, Op::Const(Constant::Null), []);
                lower.write(cfg, n, dest, empty);
            }
            typed(cfg, n, Inst::new(Op::Copy, [v]), &format!("{ty}*"))
        }
        _ => {
            let new = if name == "emplace" {
                let args = lower.arguments(cfg, list);
                cfg.construct(n, ty.into(), args)
            } else {
                initialize(lower, cfg, n, &owner, Some(list))
            };
            cfg.value(
                n,
                Op::Cleanup {
                    asynchronous: false,
                },
                [v],
            );
            lower.write(cfg, n, dest, new.clone());
            new
        }
    })
}
