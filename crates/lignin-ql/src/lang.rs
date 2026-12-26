//! LigninQL (`.ligq`) S 表达式表面语法解析与脱糖编译器（规格 05 §1）

use crate::engine::{Atom, CoreRule, NegatedAtom, Term};
use crate::fact::FactValue;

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
pub struct LigqRewrite {
    pub name: String,
    pub when: Vec<Atom>,
    pub actions: Vec<String>,
    pub include_incomplete: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LigqProgram {
    pub imports: Vec<String>,
    pub rules: Vec<CoreRule>,
    pub queries: Vec<LigqQuery>,
    pub rewrites: Vec<LigqRewrite>,
    pub pipelines: Vec<Vec<String>>,
}

#[derive(Clone, Debug)]
enum Sx {
    List(Vec<Sx>),
    Atom(String),
    Str(String),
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
    let b = *bytes.get(*pos).ok_or_else(|| "unexpected EOF".to_string())?;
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
        let start = *pos;
        while *pos < bytes.len() && bytes[*pos] != b'"' {
            if bytes[*pos] == b'\\' {
                *pos += 1;
            }
            *pos += 1;
        }
        let s = src[start..*pos].to_string();
        if *pos < bytes.len() {
            *pos += 1;
        }
        Ok(Sx::Str(s))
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
    let forms = read_sx(src)?;
    let mut prog = LigqProgram::default();
    let mut q_idx = 0usize;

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
                }
            }
            "rule" => {
                if items.len() < 3 {
                    return Err("rule requires head and body".into());
                }
                let head_atom = parse_atom(&items[1])?;
                let (pos, neg, _) = parse_body(&items[2..])?;
                prog.rules.push(CoreRule {
                    head: head_atom,
                    positive_body: pos,
                    negated_body: neg,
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
                let (pos, mut neg, include_incomplete) = parse_body(&body_items)?;
                // 规格 05 §1.2：默认残缺节点安全过滤
                if !include_incomplete
                    && let Some(ref nv) = emit.node_var
                {
                    neg.push(NegatedAtom {
                        predicate: "is_incomplete".into(),
                        terms: vec![Term::Var(nv.clone())],
                        is_ne_constraint: false,
                    });
                }
                let qname = format!("__query_{q_idx}");
                q_idx += 1;
                let head_terms = emit
                    .node_var
                    .iter()
                    .map(|v| Term::Var(v.clone()))
                    .collect();
                prog.queries.push(LigqQuery {
                    rule: CoreRule {
                        head: Atom {
                            predicate: qname,
                            terms: head_terms,
                        },
                        positive_body: pos,
                        negated_body: neg,
                    },
                    include_incomplete,
                    emit,
                });
            }
            "rewrite" => {
                let name = match items.get(1) {
                    Some(Sx::Atom(n)) => n.clone(),
                    _ => return Err("rewrite requires name".into()),
                };
                let mut when = Vec::new();
                let mut actions = Vec::new();
                let mut include_incomplete = false;
                for it in &items[2..] {
                    if let Sx::List(sub) = it
                        && let Some(Sx::Atom(h)) = sub.first()
                    {
                        if h == "when" {
                            let (pos, _, inc) = parse_body(&sub[1..])?;
                            when = pos;
                            include_incomplete = inc;
                        } else {
                            actions.push(h.clone());
                        }
                    }
                }
                prog.rewrites.push(LigqRewrite {
                    name,
                    when,
                    actions,
                    include_incomplete,
                });
            }
            "pipeline" => {
                let steps = items[1..]
                    .iter()
                    .filter_map(|x| match x {
                        Sx::Atom(s) => Some(s.clone()),
                        _ => None,
                    })
                    .collect();
                prog.pipelines.push(steps);
            }
            other => return Err(format!("unknown .ligq form `{other}`")),
        }
    }
    Ok(prog)
}

fn parse_body(items: &[Sx]) -> Result<(Vec<Atom>, Vec<NegatedAtom>, bool), String> {
    let mut pos = Vec::new();
    let mut neg = Vec::new();
    let mut include_incomplete = false;
    for it in items {
        let Sx::List(sub) = it else {
            continue;
        };
        let Some(Sx::Atom(h)) = sub.first() else {
            continue;
        };
        if h == "include-incomplete" {
            include_incomplete = true;
            continue;
        }
        if h == "not"
            && let Some(inner) = sub.get(1)
        {
            if let Sx::List(il) = inner
                && let Some(Sx::Atom(ih)) = il.first()
                && ih == "="
            {
                let terms = il[1..].iter().map(parse_term).collect();
                neg.push(NegatedAtom {
                    predicate: "=".into(),
                    terms,
                    is_ne_constraint: true,
                });
            } else {
                let a = parse_atom(inner)?;
                neg.push(NegatedAtom {
                    predicate: a.predicate,
                    terms: a.terms,
                    is_ne_constraint: false,
                });
            }
            continue;
        }
        if h == "cfg-dominates" || h == "cfg-post-dominates" {
            // 规格 05 §2.4：脱糖为 Euler 序区间查询原子
            let pred = if h == "cfg-dominates" {
                "cfg_dom_interval"
            } else {
                "cfg_pdom_interval"
            };
            if sub.len() >= 3 {
                pos.push(Atom {
                    predicate: pred.into(),
                    terms: vec![parse_term(&sub[1]), Term::Var("_tin_a".into()), Term::Var("_tout_a".into())],
                });
                pos.push(Atom {
                    predicate: pred.into(),
                    terms: vec![parse_term(&sub[2]), Term::Var("_tin_b".into()), Term::Var("_tout_b".into())],
                });
            }
            continue;
        }
        pos.push(parse_atom(it)?);
    }
    Ok((pos, neg, include_incomplete))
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
        assert!(prog.queries[0]
            .rule
            .negated_body
            .iter()
            .any(|n| n.predicate == "is_incomplete"));
    }
}
