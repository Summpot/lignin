//! LigninQL (`.ligq`) S-expression parser, `(match ...)` desugaring and standard rules.

use crate::engine::{
    AggOp, AggregateSpec, Atom, CompareOp, Comparison, CoreRule, FunctorCall, NegatedAtom, Term,
};
use crate::fact::{FactValue, trait_pred_name};

pub const STDLIB_MAY_LEAK_LIGQ: &str = r#"
;; Report resources that can reach an exit or a nonterminating loop while still open.
(rule (live_res ?res ?next)
  (acquire_ok ?res ?acquire_node)
  (cfg_succ ?acquire_node ?next ?edge_kind)
  (not (= ?edge_kind "ConditionalCleanup")))

(rule (live_res ?res ?next)
  (live_res ?res ?curr)
  (not (closes_res ?curr ?res))
  (not (escapes_res ?curr ?res))
  (not (acquire_failed ?curr ?res))
  (cfg_succ ?curr ?next ?edge_kind)
  (not (= ?edge_kind "ConditionalCleanup")))

(rule (leak_endpoint ?exit) (cfg_exit ?boundary ?exit))
(rule (leak_endpoint ?loop) (cfg_nonterminating ?loop))
(query
  (live_res ?res ?exit)
  (leak_endpoint ?exit)
  (not (closes_res ?exit ?res))
  (not (escapes_res ?exit ?res))
  (emit-diagnostic :kind "resource-leak" :node ?res))
"#;

pub const STDLIB_FLOW_TYPE_LIGQ: &str = r#"
;; Propagate individual types, resolve members and apply bounded generic substitutions.
(rule (flow_type_of ?expr ?tid)
  (local_type_of ?expr ?tid)
  (not (type_union_member ?tid _)))

(rule (flow_type_of ?expr ?elem_tid)
  (local_type_of ?expr ?union_tid)
  (type_union_member ?union_tid ?elem_tid))

(rule (flow_type_of ?ref ?tid)
  (resolves_to ?ref ?decl)
  (flow_type_of ?decl ?tid))

(rule (flow_type_of ?param ?tid)
  (call_target ?call ?function)
  (call_argument ?call ?index ?arg)
  (function_parameter ?function ?index ?param)
  (flow_type_of ?arg ?tid))

(rule (flow_member_target ?node ?recv ?member_decl)
  (resolved_member_access ?node ?recv ?member_decl))

(rule (flow_member_target ?node ?recv ?member_decl)
  (unresolved_member_access ?node ?recv ?member_name)
  (flow_type_of ?recv ?recv_tid)
  (type_nominal ?recv_tid ?type_decl)
  (effective_type_member ?type_decl ?member_name ?member_decl "Exact"))

(rule (flow_resolves_to ?node ?member_decl)
  (flow_member_target ?node _ ?member_decl))

(rule (flow_type_of ?node ?member_tid)
  (flow_member_target ?node ?recv ?member_decl)
  (flow_type_of ?recv ?recv_tid)
  (functor subst_member_type ?member_decl ?recv_tid -> ?member_tid))

(rule (flow_type_of ?call ?ret_tid)
  (call_callee ?call ?callee)
  (call_receiver ?call ?recv)
  (flow_type_of ?callee ?callee_tid)
  (flow_type_of ?recv ?recv_tid)
  (functor subst_call_return_type ?callee_tid ?recv_tid ?call -> ?ret_tid))
"#;

pub const STDLIB_CLEANUP_UNUSED_IMPORTS_LIGQ: &str = r#"
;; Remove unused imports after resolving both direct and inferred references.
(rule (import_used ?imp)
  (import_binding ?imp ?binding)
  (resolves_to _ ?binding))

(rule (import_used ?imp)
  (import_binding ?imp ?binding)
  (flow_resolves_to _ ?binding))

(rule (unused_import ?imp)
  (u_import_decl ?imp)
  (import_binding ?imp _)
  (not (import_used ?imp)))

(rewrite cleanup-unused-imports
  (when
    (unused_import ?imp))
  (delete ?imp))
"#;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiagnosticEmission {
    pub kind: String,
    pub node_var: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LigqQuery {
    pub rule: CoreRule,
    pub include_incomplete: bool,
    pub emit: DiagnosticEmission,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TemplateSpec {
    Native {
        lang: String,
        sigil: Option<(String, String)>,
        body: String,
    },
    Var(String),
    SExpr(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RewriteActionSpec {
    Replace {
        target_var: String,
        template: TemplateSpec,
        allow_rebind: bool,
    },
    Delete {
        target_var: String,
    },
    InsertBefore {
        anchor_var: String,
        template: TemplateSpec,
    },
    InsertAfter {
        anchor_var: String,
        template: TemplateSpec,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LigqRewrite {
    pub name: String,
    pub priority: i32,
    pub head_vars: Vec<String>,
    pub when_rule: CoreRule,
    pub actions: Vec<RewriteActionSpec>,
    pub include_incomplete: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PipelineStep {
    Rewrite(String),
    Fixpoint {
        max_iters: usize,
        steps: Vec<PipelineStep>,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LigqProgram {
    pub imports: Vec<String>,
    pub rules: Vec<CoreRule>,
    pub queries: Vec<LigqQuery>,
    pub rewrites: Vec<LigqRewrite>,
    pub pipelines: Vec<Vec<PipelineStep>>,
}

#[derive(Clone, Debug)]
enum Sx {
    List(Vec<Sx>),
    Atom(String),
    Str(String),
}

impl Sx {
    fn to_source(&self) -> String {
        match self {
            Sx::Atom(s) => s.clone(),
            Sx::Str(s) => format!("{s:?}"),
            Sx::List(items) => {
                let inner: Vec<String> = items.iter().map(Sx::to_source).collect();
                format!("({})", inner.join(" "))
            }
        }
    }
}

fn read_sx(src: &str) -> Result<Vec<Sx>, String> {
    let bytes = src.as_bytes();
    let mut pos = 0usize;
    let mut out = Vec::new();
    while pos < bytes.len() {
        skip_ws(bytes, &mut pos);
        if pos >= bytes.len() {
            break;
        }
        out.push(read_one(src, bytes, &mut pos)?);
    }
    Ok(out)
}

fn skip_ws(bytes: &[u8], pos: &mut usize) {
    while *pos < bytes.len() {
        let b = bytes[*pos];
        if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
            *pos += 1;
        } else if b == b';' {
            while *pos < bytes.len() && bytes[*pos] != b'\n' {
                *pos += 1;
            }
        } else {
            break;
        }
    }
}

fn read_one(src: &str, bytes: &[u8], pos: &mut usize) -> Result<Sx, String> {
    skip_ws(bytes, pos);
    let b = *bytes
        .get(*pos)
        .ok_or_else(|| "unexpected EOF".to_string())?;
    if b == b'(' {
        *pos += 1;
        let mut items = Vec::new();
        loop {
            skip_ws(bytes, pos);
            if *pos >= bytes.len() {
                return Err("unclosed `(` in .ligq".into());
            }
            if bytes[*pos] == b')' {
                *pos += 1;
                break;
            }
            items.push(read_one(src, bytes, pos)?);
        }
        Ok(Sx::List(items))
    } else if b == b'"' {
        *pos += 1;
        let mut out = String::new();
        let mut closed = false;
        while *pos < bytes.len() {
            let ch = src[*pos..].chars().next().unwrap();
            *pos += ch.len_utf8();
            if ch == '"' {
                closed = true;
                break;
            }
            if ch == '\\' {
                let esc = src[*pos..]
                    .chars()
                    .next()
                    .ok_or_else(|| "unterminated escape in string literal in .ligq".to_string())?;
                *pos += esc.len_utf8();
                match esc {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    other => {
                        out.push('\\');
                        out.push(other);
                    }
                }
            } else {
                out.push(ch);
            }
        }
        if !closed {
            return Err("unterminated string literal in .ligq".into());
        }
        Ok(Sx::Str(out))
    } else {
        let start = *pos;
        while *pos < bytes.len()
            && !matches!(
                bytes[*pos],
                b' ' | b'\t' | b'\r' | b'\n' | b'(' | b')' | b';' | b'"'
            )
        {
            *pos += 1;
        }
        Ok(Sx::Atom(src[start..*pos].to_string()))
    }
}

pub fn parse_ligq(src: &str) -> Result<LigqProgram, String> {
    parse_ligq_with_resolver(src, &|_| None)
}

/// Parses `.ligq` and expands imports from the standard library or an optional module loader.
pub fn parse_ligq_with_resolver(
    src: &str,
    resolver: &dyn Fn(&str) -> Option<String>,
) -> Result<LigqProgram, String> {
    let mut visited = std::collections::BTreeSet::new();
    parse_ligq_inner(src, resolver, &mut visited)
}

fn resolve_stdlib_module(name: &str) -> Option<&'static str> {
    match name.trim_matches('"') {
        "std/may-leak" | "std::may-leak" | "may-leak" => Some(STDLIB_MAY_LEAK_LIGQ),
        "std/flow-type" | "std::flow-type" | "flow-type" => Some(STDLIB_FLOW_TYPE_LIGQ),
        "std/cleanup-unused-imports" | "std::cleanup-unused-imports" | "cleanup-unused-imports" => {
            Some(STDLIB_CLEANUP_UNUSED_IMPORTS_LIGQ)
        }
        _ => None,
    }
}

fn collect_template_vars(tpl: &TemplateSpec, out: &mut Vec<String>) {
    let mut push_var = |v: String| {
        let canonical = if v.starts_with('?') {
            v
        } else {
            format!("?{v}")
        };
        if !out.contains(&canonical) {
            out.push(canonical);
        }
    };
    match tpl {
        TemplateSpec::Var(v) => {
            if v.starts_with('?') {
                push_var(v.clone());
            }
        }
        TemplateSpec::Native { sigil, body, .. } => match sigil {
            Some((open, close)) => {
                let mut rest = body.as_str();
                while let Some(s) = rest.find(open.as_str()) {
                    let after = &rest[s + open.len()..];
                    if let Some(e) = after.find(close.as_str()) {
                        let vn = after[..e].trim();
                        if !vn.is_empty() {
                            push_var(vn.to_string());
                        }
                        rest = &after[e + close.len()..];
                    } else {
                        break;
                    }
                }
            }
            None => {
                let bytes = body.as_bytes();
                let mut i = 0;
                while i + 2 < bytes.len() {
                    if bytes[i] == b'$' && bytes[i + 1] == b'?' {
                        let start = i + 2;
                        let mut end = start;
                        while end < bytes.len()
                            && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_')
                        {
                            end += 1;
                        }
                        if end > start {
                            push_var(body[start..end].to_string());
                        }
                        i = end;
                    } else {
                        i += 1;
                    }
                }
            }
        },
        TemplateSpec::SExpr(src) => {
            for tok in src.split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | '"')) {
                if tok.starts_with('?') && tok.len() > 1 {
                    push_var(tok.to_string());
                }
            }
        }
    }
}

fn parse_ligq_inner(
    src: &str,
    resolver: &dyn Fn(&str) -> Option<String>,
    visited_imports: &mut std::collections::BTreeSet<String>,
) -> Result<LigqProgram, String> {
    let forms = read_sx(src)?;
    let mut prog = LigqProgram::default();
    let mut q_idx = 0usize;
    let mut fresh = 0usize;

    for f in forms {
        let Sx::List(items) = f else {
            return Err("top-level .ligq form must be a list".into());
        };
        let Some(Sx::Atom(head)) = items.first() else {
            return Err("top-level .ligq form must start with symbol".into());
        };
        match head.as_str() {
            "import" => {
                if let Some(Sx::Atom(p) | Sx::Str(p)) = items.get(1) {
                    prog.imports.push(p.clone());
                    if visited_imports.insert(p.clone()) {
                        let imported_src = resolve_stdlib_module(p)
                            .map(str::to_string)
                            .or_else(|| resolver(p));
                        if let Some(isrc) = imported_src {
                            let sub = parse_ligq_inner(&isrc, resolver, visited_imports)?;
                            prog.rules.extend(sub.rules);
                            for mut query in sub.queries {
                                query.rule.head.predicate = format!("__query_{q_idx}");
                                q_idx += 1;
                                prog.queries.push(query);
                            }
                            prog.rewrites.extend(sub.rewrites);
                            prog.pipelines.extend(sub.pipelines);
                        } else {
                            return Err(format!("cannot resolve rule import {p}"));
                        }
                    }
                }
            }
            "rule" => {
                if items.len() < 3 {
                    return Err("rule requires head and body".into());
                }
                let head_atom = parse_atom(&items[1])?;
                let body = parse_body(&items[2..], &mut fresh, &mut prog.rules)?;
                prog.rules.push(CoreRule {
                    head: head_atom,
                    positive_body: body.pos,
                    negated_body: body.neg,
                    comparisons: body.cmps,
                    aggregate: body.agg,
                    functors: body.functors,
                });
            }
            "query" => {
                let mut body_items = Vec::new();
                let mut emit = DiagnosticEmission {
                    kind: "diagnostic".into(),
                    node_var: None,
                };
                for it in &items[1..] {
                    if let Sx::List(sub) = it
                        && let Some(Sx::Atom(h)) = sub.first()
                        && h == "emit-diagnostic"
                    {
                        let mut i = 1;
                        while i < sub.len() {
                            if let (Some(Sx::Atom(k)), Some(v)) = (sub.get(i), sub.get(i + 1)) {
                                match (k.as_str(), v) {
                                    (":kind", Sx::Str(s) | Sx::Atom(s)) => emit.kind = s.clone(),
                                    (":node", Sx::Atom(s)) => emit.node_var = Some(s.clone()),
                                    _ => {}
                                }
                                i += 2;
                            } else {
                                i += 1;
                            }
                        }
                    } else {
                        body_items.push(it.clone());
                    }
                }
                let mut body = parse_body(&body_items, &mut fresh, &mut prog.rules)?;
                if !body.include_incomplete
                    && let Some(ref nv) = emit.node_var
                {
                    push_incomplete_guard(&mut body.neg, nv);
                }
                let qname = format!("__query_{q_idx}");
                q_idx += 1;
                let head_terms = emit.node_var.iter().map(|v| Term::Var(v.clone())).collect();
                prog.queries.push(LigqQuery {
                    rule: CoreRule {
                        head: Atom {
                            predicate: qname,
                            terms: head_terms,
                        },
                        positive_body: body.pos,
                        negated_body: body.neg,
                        comparisons: body.cmps,
                        aggregate: body.agg,
                        functors: body.functors,
                    },
                    include_incomplete: body.include_incomplete,
                    emit,
                });
            }
            "rewrite" => {
                let name = match items.get(1) {
                    Some(Sx::Atom(n)) => n.clone(),
                    _ => return Err("rewrite requires name".into()),
                };
                let mut priority = 0i32;
                let mut idx = 2usize;
                if matches!(items.get(idx), Some(Sx::Atom(s)) if s == ":priority") {
                    if let Some(Sx::Atom(p)) = items.get(idx + 1) {
                        priority = p.parse::<i32>().unwrap_or(0);
                    }
                    idx += 2;
                }
                let mut body = ParsedBody::default();
                let mut actions = Vec::new();
                for it in &items[idx..] {
                    if let Sx::List(sub) = it
                        && let Some(Sx::Atom(h)) = sub.first()
                    {
                        if h == "when" {
                            body = parse_body(&sub[1..], &mut fresh, &mut prog.rules)?;
                        } else {
                            actions.push(parse_rewrite_action(sub)?);
                        }
                    }
                }
                let mut head_vars: Vec<String> = Vec::new();
                for act in &actions {
                    let tv = match act {
                        RewriteActionSpec::Replace { target_var, .. }
                        | RewriteActionSpec::Delete { target_var } => target_var,
                        RewriteActionSpec::InsertBefore { anchor_var, .. }
                        | RewriteActionSpec::InsertAfter { anchor_var, .. } => anchor_var,
                    };
                    if tv.starts_with('?') {
                        if !body.include_incomplete {
                            push_incomplete_guard(&mut body.neg, tv);
                        }
                        if !head_vars.contains(tv) {
                            head_vars.push(tv.clone());
                        }
                    }
                    match act {
                        RewriteActionSpec::Replace { template, .. }
                        | RewriteActionSpec::InsertBefore { template, .. }
                        | RewriteActionSpec::InsertAfter { template, .. } => {
                            collect_template_vars(template, &mut head_vars);
                        }
                        RewriteActionSpec::Delete { .. } => {}
                    }
                }
                let head_terms: Vec<Term> =
                    head_vars.iter().map(|v| Term::Var(v.clone())).collect();
                prog.rewrites.push(LigqRewrite {
                    priority,
                    head_vars,
                    when_rule: CoreRule {
                        head: Atom {
                            predicate: format!("__rewrite_{name}"),
                            terms: head_terms,
                        },
                        positive_body: body.pos,
                        negated_body: body.neg,
                        comparisons: body.cmps,
                        aggregate: body.agg,
                        functors: body.functors,
                    },
                    include_incomplete: body.include_incomplete,
                    name,
                    actions,
                });
            }
            "pipeline" => {
                let mut steps = Vec::new();
                for it in &items[1..] {
                    steps.push(parse_pipeline_step(it)?);
                }
                prog.pipelines.push(steps);
            }
            other => return Err(format!("unknown .ligq form `{other}`")),
        }
    }
    Ok(prog)
}

#[derive(Default)]
struct ParsedBody {
    pos: Vec<Atom>,
    neg: Vec<NegatedAtom>,
    cmps: Vec<Comparison>,
    agg: Option<AggregateSpec>,
    functors: Vec<FunctorCall>,
    include_incomplete: bool,
}

fn push_incomplete_guard(neg: &mut Vec<NegatedAtom>, var: &str) {
    let exists = neg.iter().any(|n| {
        !n.is_ne_constraint
            && n.predicate == "is_incomplete"
            && n.terms.len() == 1
            && matches!(&n.terms[0], Term::Var(v) if v == var)
    });
    if !exists {
        neg.push(NegatedAtom {
            predicate: "is_incomplete".into(),
            terms: vec![Term::Var(var.to_string())],
            is_ne_constraint: false,
        });
    }
}

fn fresh_var(prefix: &str, counter: &mut usize) -> String {
    let id = *counter;
    *counter += 1;
    format!("?_{prefix}_{id}")
}

fn parse_body(
    items: &[Sx],
    fresh: &mut usize,
    aux_rules: &mut Vec<CoreRule>,
) -> Result<ParsedBody, String> {
    let mut out = ParsedBody::default();
    let mut match_nodes: Vec<String> = Vec::new();
    for it in items {
        let Sx::List(sub) = it else {
            continue;
        };
        let Some(Sx::Atom(h)) = sub.first() else {
            continue;
        };
        match h.as_str() {
            "include-incomplete" => {
                out.include_incomplete = true;
            }
            "incomplete" if sub.len() == 2 => {
                // An explicit `(incomplete ?node)` becomes `(is_incomplete ?node)` and allows
                // incomplete nodes to match.
                out.include_incomplete = true;
                out.pos.push(Atom {
                    predicate: "is_incomplete".into(),
                    terms: vec![parse_term(&sub[1])],
                });
            }
            "syntax-error" if sub.len() >= 3 => {
                out.include_incomplete = true;
                out.pos.push(Atom {
                    predicate: "syntax_error".into(),
                    terms: vec![parse_term(&sub[1]), parse_term(&sub[2])],
                });
            }
            "not" => {
                if sub.len() < 2 {
                    return Err("`not` requires an inner form".into());
                }
                // Generate a helper predicate for compound negation, either `(not (and a b))` or
                // `(not a b ...)`.
                let compound_items: Option<&[Sx]> = if sub.len() > 2 {
                    Some(&sub[1..])
                } else if let Sx::List(il) = &sub[1]
                    && matches!(il.first(), Some(Sx::Atom(ih)) if ih == "and")
                {
                    Some(&il[1..])
                } else {
                    None
                };
                if let Some(c_items) = compound_items {
                    let sub_body = parse_body(c_items, fresh, aux_rules)?;
                    let mut shared_vars: Vec<String> = Vec::new();
                    for a in &sub_body.pos {
                        for t in &a.terms {
                            if let Term::Var(v) = t
                                && v != "_"
                                && !shared_vars.contains(v)
                            {
                                shared_vars.push(v.clone());
                            }
                        }
                    }
                    let helper_pred = format!("__neg_aux_{}", *fresh);
                    *fresh += 1;
                    let head_terms: Vec<Term> =
                        shared_vars.iter().map(|v| Term::Var(v.clone())).collect();
                    aux_rules.push(CoreRule {
                        head: Atom {
                            predicate: helper_pred.clone(),
                            terms: head_terms.clone(),
                        },
                        positive_body: sub_body.pos,
                        negated_body: sub_body.neg,
                        comparisons: sub_body.cmps,
                        aggregate: sub_body.agg,
                        functors: sub_body.functors,
                    });
                    out.neg.push(NegatedAtom {
                        predicate: helper_pred,
                        terms: head_terms,
                        is_ne_constraint: false,
                    });
                } else if let Sx::List(il) = &sub[1]
                    && let Some(Sx::Atom(ih)) = il.first()
                    && ih == "="
                    && il.len() == 3
                {
                    out.cmps.push(Comparison {
                        op: CompareOp::Ne,
                        lhs: parse_term(&il[1]),
                        rhs: parse_term(&il[2]),
                    });
                } else {
                    let a = parse_atom(&sub[1])?;
                    out.neg.push(NegatedAtom {
                        predicate: a.predicate,
                        terms: a.terms,
                        is_ne_constraint: false,
                    });
                }
            }
            "=" | "!=" | "<" | "<=" | ">" | ">=" if sub.len() == 3 => {
                let op = match h.as_str() {
                    "=" => CompareOp::Eq,
                    "!=" => CompareOp::Ne,
                    "<" => CompareOp::Lt,
                    "<=" => CompareOp::Le,
                    ">" => CompareOp::Gt,
                    ">=" => CompareOp::Ge,
                    _ => unreachable!(),
                };
                out.cmps.push(Comparison {
                    op,
                    lhs: parse_term(&sub[1]),
                    rhs: parse_term(&sub[2]),
                });
            }
            "count" | "min" | "max" if sub.len() == 3 => {
                let op = match h.as_str() {
                    "count" => AggOp::Count,
                    "min" => AggOp::Min,
                    "max" => AggOp::Max,
                    _ => unreachable!(),
                };
                let (Sx::Atom(tv), Sx::Atom(ov)) = (&sub[1], &sub[2]) else {
                    return Err(format!("aggregate `{h}` requires variable arguments"));
                };
                out.agg = Some(AggregateSpec {
                    op,
                    target_var: tv.clone(),
                    out_var: ov.clone(),
                });
            }
            "functor" if sub.len() >= 4 => {
                let Some(Sx::Atom(fname)) = sub.get(1) else {
                    return Err("functor requires function name".into());
                };
                let mut args = Vec::new();
                let mut out_var = None;
                let mut i = 2;
                while i < sub.len() {
                    if let Sx::Atom(a) = &sub[i]
                        && a == "->"
                    {
                        if let Some(Sx::Atom(ov)) = sub.get(i + 1) {
                            out_var = Some(ov.clone());
                        }
                        break;
                    }
                    args.push(parse_term(&sub[i]));
                    i += 1;
                }
                let out_var = out_var.ok_or_else(|| "functor requires `-> ?out`".to_string())?;
                out.functors.push(FunctorCall {
                    name: fname.clone(),
                    args,
                    out_var,
                });
            }
            "cfg-dominates" | "cfg-post-dominates" | "cfg-normal-post-dominates" => {
                if sub.len() < 3 {
                    return Err(format!("`{h}` requires two node arguments"));
                }
                let pred = match h.as_str() {
                    "cfg-dominates" => "cfg_dom_interval",
                    "cfg-post-dominates" => "cfg_pdom_interval",
                    _ => "cfg_normal_pdom_interval",
                };
                let tin_a = fresh_var("tin_a", fresh);
                let tout_a = fresh_var("tout_a", fresh);
                let tin_b = fresh_var("tin_b", fresh);
                let tout_b = fresh_var("tout_b", fresh);
                let bnd = fresh_var("cfg_bnd", fresh);
                // Euler timestamps are comparable only within the same function boundary.
                out.pos.push(Atom {
                    predicate: "cfg_node_boundary".into(),
                    terms: vec![parse_term(&sub[1]), Term::Var(bnd.clone())],
                });
                out.pos.push(Atom {
                    predicate: "cfg_node_boundary".into(),
                    terms: vec![parse_term(&sub[2]), Term::Var(bnd)],
                });
                out.pos.push(Atom {
                    predicate: pred.into(),
                    terms: vec![
                        parse_term(&sub[1]),
                        Term::Var(tin_a.clone()),
                        Term::Var(tout_a.clone()),
                    ],
                });
                out.pos.push(Atom {
                    predicate: pred.into(),
                    terms: vec![
                        parse_term(&sub[2]),
                        Term::Var(tin_b.clone()),
                        Term::Var(tout_b.clone()),
                    ],
                });
                out.cmps.push(Comparison {
                    op: CompareOp::Le,
                    lhs: Term::Var(tin_a),
                    rhs: Term::Var(tin_b),
                });
                out.cmps.push(Comparison {
                    op: CompareOp::Le,
                    lhs: Term::Var(tout_b),
                    rhs: Term::Var(tout_a),
                });
            }
            "match" => {
                if sub.len() < 3 {
                    return Err("`match` requires target variable and pattern".into());
                }
                let Sx::Atom(node_var) = &sub[1] else {
                    return Err("`match` target must be a variable".into());
                };
                match_nodes.push(node_var.clone());
                desugar_match(node_var, &sub[2], &mut out.pos, fresh)?;
            }
            _ => {
                out.pos.push(parse_atom(it)?);
            }
        }
    }
    if !out.include_incomplete {
        for nv in match_nodes {
            if nv.starts_with('?') {
                push_incomplete_guard(&mut out.neg, &nv);
            }
        }
    }
    Ok(out)
}

fn is_pattern_form(items: &[Sx]) -> bool {
    let Some(Sx::Atom(head)) = items.first() else {
        return false;
    };
    if head.contains("::") {
        return true;
    }
    let starts_upper = head.chars().next().is_some_and(|c| c.is_ascii_uppercase());
    starts_upper
        && (items.len() == 1
            || items[1..]
                .iter()
                .any(|x| matches!(x, Sx::Atom(s) if s.ends_with(':'))))
}

fn desugar_match(
    node_var: &str,
    pattern: &Sx,
    pos: &mut Vec<Atom>,
    fresh: &mut usize,
) -> Result<(), String> {
    let Sx::List(items) = pattern else {
        return Err("match pattern must be a list".into());
    };
    let Some(Sx::Atom(head)) = items.first() else {
        return Err("match pattern must start with node or trait name".into());
    };

    let is_lang_node = head.contains("::");
    let slot_pred = if is_lang_node {
        pos.push(Atom {
            predicate: "node_kind_name".into(),
            terms: vec![
                Term::Var(node_var.to_string()),
                Term::Const(FactValue::Str(
                    head.strip_prefix("py::")
                        .map(|n| format!("python::{n}"))
                        .unwrap_or_else(|| head.clone())
                        .into(),
                )),
            ],
        });
        "slot"
    } else {
        pos.push(Atom {
            predicate: trait_pred_name(head),
            terms: vec![Term::Var(node_var.to_string())],
        });
        "u_slot"
    };

    let mut i = 1;
    while i < items.len() {
        let Some(Sx::Atom(key)) = items.get(i) else {
            return Err(format!("expected field keyword in match pattern `{head}`"));
        };
        let Some(field) = key.strip_suffix(':') else {
            return Err(format!("expected `field:` keyword, got `{key}`"));
        };
        let Some(val) = items.get(i + 1) else {
            return Err(format!("missing pattern value for field `{key}`"));
        };
        i += 2;

        match val {
            Sx::Atom(v) => {
                pos.push(Atom {
                    predicate: slot_pred.into(),
                    terms: vec![
                        Term::Var(node_var.to_string()),
                        Term::Const(FactValue::Str(field.into())),
                        parse_term(val),
                    ],
                });
                let _ = v;
            }
            Sx::Str(s) => {
                let tok_var = fresh_var("tok", fresh);
                pos.push(Atom {
                    predicate: slot_pred.into(),
                    terms: vec![
                        Term::Var(node_var.to_string()),
                        Term::Const(FactValue::Str(field.into())),
                        Term::Var(tok_var.clone()),
                    ],
                });
                pos.push(Atom {
                    predicate: "token_text".into(),
                    terms: vec![
                        Term::Var(tok_var),
                        Term::Const(FactValue::Str(s.clone().into())),
                    ],
                });
            }
            Sx::List(sub) => {
                if is_pattern_form(sub) {
                    let sub_var = fresh_var("sub", fresh);
                    pos.push(Atom {
                        predicate: slot_pred.into(),
                        terms: vec![
                            Term::Var(node_var.to_string()),
                            Term::Const(FactValue::Str(field.into())),
                            Term::Var(sub_var.clone()),
                        ],
                    });
                    desugar_match(&sub_var, val, pos, fresh)?;
                } else {
                    let list_var = fresh_var("list", fresh);
                    pos.push(Atom {
                        predicate: slot_pred.into(),
                        terms: vec![
                            Term::Var(node_var.to_string()),
                            Term::Const(FactValue::Str(field.into())),
                            Term::Var(list_var.clone()),
                        ],
                    });
                    desugar_list_pattern(&list_var, sub, pos, fresh)?;
                }
            }
        }
    }
    Ok(())
}

fn desugar_list_pattern(
    list_var: &str,
    items: &[Sx],
    pos: &mut Vec<Atom>,
    fresh: &mut usize,
) -> Result<(), String> {
    // Pattern 1: contains `(... ?x ...)`
    if items.len() == 3
        && matches!(&items[0], Sx::Atom(s) if s == "...")
        && matches!(&items[2], Sx::Atom(s) if s == "...")
    {
        let idx_var = fresh_var("idx", fresh);
        let elem_term = match &items[1] {
            Sx::List(sub) if is_pattern_form(sub) => {
                let sv = fresh_var("elem", fresh);
                desugar_match(&sv, &items[1], pos, fresh)?;
                Term::Var(sv)
            }
            Sx::Str(s) => {
                let tv = fresh_var("tok", fresh);
                pos.push(Atom {
                    predicate: "token_text".into(),
                    terms: vec![
                        Term::Var(tv.clone()),
                        Term::Const(FactValue::Str(s.clone().into())),
                    ],
                });
                Term::Var(tv)
            }
            _ => parse_term(&items[1]),
        };
        pos.push(Atom {
            predicate: "list_elem".into(),
            terms: vec![
                Term::Var(list_var.to_string()),
                Term::Var(idx_var),
                elem_term,
            ],
        });
        return Ok(());
    }

    // Pattern 2: indexed `(?x @index ?i)`
    if items.len() == 3 && matches!(&items[1], Sx::Atom(s) if s == "@index") {
        let elem_term = match &items[0] {
            Sx::List(sub) if is_pattern_form(sub) => {
                let sv = fresh_var("elem", fresh);
                desugar_match(&sv, &items[0], pos, fresh)?;
                Term::Var(sv)
            }
            _ => parse_term(&items[0]),
        };
        pos.push(Atom {
            predicate: "list_elem".into(),
            terms: vec![
                Term::Var(list_var.to_string()),
                parse_term(&items[2]),
                elem_term,
            ],
        });
        return Ok(());
    }

    // Pattern 3: exact length `(?a ?b ...)`
    pos.push(Atom {
        predicate: "list_len".into(),
        terms: vec![
            Term::Var(list_var.to_string()),
            Term::Const(FactValue::Int(items.len() as i64)),
        ],
    });
    for (idx, it) in items.iter().enumerate() {
        let elem_term = match it {
            Sx::List(sub) if is_pattern_form(sub) => {
                let sv = fresh_var("elem", fresh);
                desugar_match(&sv, it, pos, fresh)?;
                Term::Var(sv)
            }
            Sx::Str(s) => {
                let tv = fresh_var("tok", fresh);
                pos.push(Atom {
                    predicate: "token_text".into(),
                    terms: vec![
                        Term::Var(tv.clone()),
                        Term::Const(FactValue::Str(s.clone().into())),
                    ],
                });
                Term::Var(tv)
            }
            _ => parse_term(it),
        };
        pos.push(Atom {
            predicate: "list_elem".into(),
            terms: vec![
                Term::Var(list_var.to_string()),
                Term::Const(FactValue::Int(idx as i64)),
                elem_term,
            ],
        });
    }
    Ok(())
}

fn parse_rewrite_action(sub: &[Sx]) -> Result<RewriteActionSpec, String> {
    let Some(Sx::Atom(op)) = sub.first() else {
        return Err("rewrite action must start with symbol".into());
    };
    match op.as_str() {
        "replace" => {
            let mut allow_rebind = false;
            let mut idx = 1;
            if matches!(sub.get(idx), Some(Sx::Atom(s)) if s == ":allow-rebind") {
                allow_rebind = true;
                idx += 1;
            }
            let Some(Sx::Atom(target_var)) = sub.get(idx) else {
                return Err("replace requires target variable".into());
            };
            let Some(tpl_sx) = sub.get(idx + 1) else {
                return Err("replace requires template".into());
            };
            Ok(RewriteActionSpec::Replace {
                target_var: target_var.clone(),
                template: parse_template(tpl_sx)?,
                allow_rebind,
            })
        }
        "delete" => {
            let Some(Sx::Atom(target_var)) = sub.get(1) else {
                return Err("delete requires target variable".into());
            };
            Ok(RewriteActionSpec::Delete {
                target_var: target_var.clone(),
            })
        }
        "insert-before" => {
            let Some(Sx::Atom(anchor_var)) = sub.get(1) else {
                return Err("insert-before requires anchor variable".into());
            };
            let Some(tpl_sx) = sub.get(2) else {
                return Err("insert-before requires template".into());
            };
            Ok(RewriteActionSpec::InsertBefore {
                anchor_var: anchor_var.clone(),
                template: parse_template(tpl_sx)?,
            })
        }
        "insert-after" => {
            let Some(Sx::Atom(anchor_var)) = sub.get(1) else {
                return Err("insert-after requires anchor variable".into());
            };
            let Some(tpl_sx) = sub.get(2) else {
                return Err("insert-after requires template".into());
            };
            Ok(RewriteActionSpec::InsertAfter {
                anchor_var: anchor_var.clone(),
                template: parse_template(tpl_sx)?,
            })
        }
        other => Err(format!("unknown rewrite action `{other}`")),
    }
}

fn parse_template(sx: &Sx) -> Result<TemplateSpec, String> {
    match sx {
        Sx::Atom(v) => Ok(TemplateSpec::Var(v.clone())),
        Sx::Str(s) => Ok(TemplateSpec::Native {
            lang: "raw".into(),
            sigil: None,
            body: s.clone(),
        }),
        Sx::List(items) => {
            if let Some(Sx::Atom(head)) = items.first()
                && (head.ends_with("-expr") || head.ends_with("-stmt"))
            {
                let mut idx = 1;
                let mut sigil = None;
                if matches!(items.get(idx), Some(Sx::Atom(s)) if s == ":sigil") {
                    if let Some(Sx::List(pair)) = items.get(idx + 1)
                        && let (Some(Sx::Str(open)), Some(Sx::Str(close))) =
                            (pair.first(), pair.get(1))
                    {
                        if open.is_empty() || close.is_empty() {
                            return Err("template sigils must be nonempty".into());
                        }
                        sigil = Some((open.clone(), close.clone()));
                    } else {
                        return Err(":sigil requires (\"open\" \"close\")".into());
                    }
                    idx += 2;
                }
                let Some(Sx::Str(body)) = items.get(idx) else {
                    return Err(format!("native template `{head}` requires string body"));
                };
                return Ok(TemplateSpec::Native {
                    lang: head.clone(),
                    sigil,
                    body: body.clone(),
                });
            }
            Ok(TemplateSpec::SExpr(sx.to_source()))
        }
    }
}

fn parse_pipeline_step(sx: &Sx) -> Result<PipelineStep, String> {
    match sx {
        Sx::Atom(name) => Ok(PipelineStep::Rewrite(name.clone())),
        Sx::List(items) => {
            let Some(Sx::Atom(h)) = items.first() else {
                return Err("pipeline step list must start with keyword".into());
            };
            if h == "fixpoint" {
                let mut max_iters = 16usize;
                let mut idx = 1;
                if matches!(items.get(idx), Some(Sx::Atom(s)) if s == ":max") {
                    if let Some(Sx::Atom(n)) = items.get(idx + 1) {
                        max_iters = n
                            .parse::<usize>()
                            .map_err(|_| format!("invalid :max value `{n}`"))?;
                    }
                    idx += 2;
                }
                let mut inner = Vec::new();
                for it in &items[idx..] {
                    inner.push(parse_pipeline_step(it)?);
                }
                Ok(PipelineStep::Fixpoint {
                    max_iters,
                    steps: inner,
                })
            } else {
                Err(format!("unknown pipeline step `{h}`"))
            }
        }
        Sx::Str(s) => Err(format!("unexpected string in pipeline: {s:?}")),
    }
}

fn parse_atom(sx: &Sx) -> Result<Atom, String> {
    let Sx::List(items) = sx else {
        return Err("atom must be a list".into());
    };
    let Some(Sx::Atom(pred)) = items.first() else {
        return Err("atom must start with predicate symbol".into());
    };
    let terms = items[1..].iter().map(parse_term).collect();
    Ok(Atom {
        predicate: pred.clone(),
        terms,
    })
}

fn parse_term(sx: &Sx) -> Term {
    match sx {
        Sx::Str(s) => Term::Const(FactValue::Str(s.clone().into())),
        Sx::Atom(s) => {
            if s.starts_with('?') || s == "_" {
                Term::Var(s.clone())
            } else if let Ok(i) = s.parse::<i64>() {
                Term::Const(FactValue::Int(i))
            } else {
                Term::Const(FactValue::Str(s.clone().into()))
            }
        }
        Sx::List(_) => Term::Var("_".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ligq_adds_incomplete_guard_by_default() {
        let src = r#"
(query
  (live_res ?res ?exit)
  (cfg_exit ?exit)
  (emit-diagnostic :kind "resource-leak" :node ?res))
"#;
        let prog = parse_ligq(src).unwrap();
        assert_eq!(prog.queries.len(), 1);
        assert!(!prog.queries[0].include_incomplete);
        assert!(
            prog.queries[0]
                .rule
                .negated_body
                .iter()
                .any(|n| n.predicate == "is_incomplete")
        );
    }

    #[test]
    fn parse_match_all_six_desugaring_rules() {
        let src = r#"
(query
  (match ?call (CallExpr callee: ?c args: (?a ?b)))
  (match ?call2 (CallExpr args: (... ?x ...)))
  (match ?call3 (CallExpr args: (?y @index ?i)))
  (match ?dec (py::Decorator name: "cached"))
  (emit-diagnostic :kind "m" :node ?call))
"#;
        let prog = parse_ligq(src).unwrap();
        let pos = &prog.queries[0].rule.positive_body;
        assert!(pos.iter().any(|a| a.predicate == "u_call_expr"));
        assert!(pos.iter().any(|a| a.predicate == "u_slot"));
        assert!(pos.iter().any(|a| a.predicate == "list_len"));
        assert!(pos.iter().any(|a| a.predicate == "list_elem"));
        assert!(pos.iter().any(|a| a.predicate == "node_kind_name"));
        assert!(pos.iter().any(|a| a.predicate == "slot"));
        assert!(pos.iter().any(|a| a.predicate == "token_text"));
    }

    #[test]
    fn parse_cfg_dominates_uses_unique_vars_and_le_comparisons() {
        let src = r#"
(query
  (cfg-dominates ?a ?b)
  (cfg-post-dominates ?c ?d)
  (emit-diagnostic :kind "dom" :node ?a))
"#;
        let prog = parse_ligq(src).unwrap();
        let rule = &prog.queries[0].rule;
        assert_eq!(
            rule.positive_body
                .iter()
                .filter(|a| a.predicate == "cfg_dom_interval")
                .count(),
            2
        );
        assert_eq!(
            rule.positive_body
                .iter()
                .filter(|a| a.predicate == "cfg_pdom_interval")
                .count(),
            2
        );
        assert_eq!(rule.comparisons.len(), 4);
        assert!(rule.comparisons.iter().all(|c| c.op == CompareOp::Le));
    }

    #[test]
    fn parse_rewrite_pipeline_and_stdlib_rules() {
        let src = r#"
(rewrite modernize-exec
  (when
    (match ?n (CallExpr callee: ?c))
    (not (is_mock ?n)))
  (replace ?n (go-expr :sigil ("@{" "}") "@{c}.Execute(`raw`, @{n})")))
(pipeline modernize-exec (fixpoint :max 8 cleanup-unused-imports))
"#;
        let prog = parse_ligq(src).unwrap();
        assert_eq!(prog.rewrites.len(), 1);
        assert!(
            prog.rewrites[0]
                .when_rule
                .negated_body
                .iter()
                .any(|n| n.predicate == "is_mock")
        );
        assert!(
            prog.rewrites[0]
                .when_rule
                .negated_body
                .iter()
                .any(|n| n.predicate == "is_incomplete")
        );
        assert!(matches!(
            &prog.rewrites[0].actions[0],
            RewriteActionSpec::Replace {
                template: TemplateSpec::Native { sigil: Some(_), .. },
                ..
            }
        ));
        assert!(matches!(
            &prog.pipelines[0][1],
            PipelineStep::Fixpoint { max_iters: 8, .. }
        ));

        // All bundled stdlib rules must parse cleanly
        assert!(parse_ligq(STDLIB_MAY_LEAK_LIGQ).is_ok());
        assert!(parse_ligq(STDLIB_FLOW_TYPE_LIGQ).is_ok());
        assert!(parse_ligq(STDLIB_CLEANUP_UNUSED_IMPORTS_LIGQ).is_ok());
    }

    #[test]
    fn unterminated_string_and_escapes_handled() {
        assert!(parse_ligq(r#"(query (a "unterminated))"#).is_err());
        let p = parse_ligq(r#"(query (a "hi\n\"world\""))"#).unwrap();
        assert_eq!(
            p.queries[0].rule.positive_body[0].terms[0],
            Term::Const(FactValue::Str("hi\n\"world\"".into()))
        );
    }
}
