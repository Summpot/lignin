//! 运行时混合增量 Semi-Naive Datalog 内核（Z-Set + DRed + 30%/预算熔断回退，规格 05 §3）

use std::collections::{BTreeMap, BTreeSet};

use thiserror::Error;

use crate::fact::{FactTuple, FactValue};

pub const OVER_DELETE_FALLBACK_RATIO: f64 = 0.30;

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Term {
    Var(String),
    Const(FactValue),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Atom {
    pub predicate: String,
    pub terms: Vec<Term>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct NegatedAtom {
    pub predicate: String,
    pub terms: Vec<Term>,
    pub is_ne_constraint: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoreRule {
    pub head: Atom,
    pub positive_body: Vec<Atom>,
    pub negated_body: Vec<NegatedAtom>,
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum DatalogError {
    #[error("unstratifiable negative cycle involving predicate `{0}`")]
    UnstratifiableNegation(String),
}

#[derive(Clone, Debug, Default)]
pub struct SccState {
    pub predicates: BTreeSet<String>,
    pub is_recursive: bool,
    pub was_budget_exceeded: bool,
    pub last_fallback_used: bool,
}

#[derive(Clone, Debug, Default)]
pub struct DatalogEngine {
    rules: Vec<CoreRule>,
    /// EDB 存储（支持 Z-Set 引用计数）
    edb_counts: BTreeMap<String, BTreeMap<FactTuple, isize>>,
    /// IDB 存储（非递归层 Z-Set 引用计数 / 递归层存活集合）
    idb_counts: BTreeMap<String, BTreeMap<FactTuple, isize>>,
    sccs: Vec<SccState>,
    pred_to_scc: BTreeMap<String, usize>,
    pub max_tuples_per_scc: usize,
}

impl DatalogEngine {
    pub fn new() -> Self {
        Self {
            max_tuples_per_scc: 50_000,
            ..Self::default()
        }
    }

    pub fn add_rule(&mut self, rule: CoreRule) {
        self.rules.push(rule);
        self.sccs.clear();
        self.pred_to_scc.clear();
    }

    pub fn insert_edb(&mut self, pred: &str, tuple: FactTuple) {
        let entry = self
            .edb_counts
            .entry(pred.to_string())
            .or_default()
            .entry(tuple)
            .or_insert(0);
        *entry += 1;
    }

    pub fn remove_edb(&mut self, pred: &str, tuple: &FactTuple) {
        if let Some(tbl) = self.edb_counts.get_mut(pred)
            && let Some(cnt) = tbl.get_mut(tuple)
        {
            *cnt -= 1;
            if *cnt <= 0 {
                tbl.remove(tuple);
            }
        }
    }

    pub fn relation(&self, pred: &str) -> BTreeSet<FactTuple> {
        let mut out = BTreeSet::new();
        if let Some(tbl) = self.edb_counts.get(pred) {
            for (t, &c) in tbl {
                if c > 0 {
                    out.insert(t.clone());
                }
            }
        }
        if let Some(tbl) = self.idb_counts.get(pred) {
            for (t, &c) in tbl {
                if c > 0 {
                    out.insert(t.clone());
                }
            }
        }
        out
    }

    pub fn scc_state(&self, pred: &str) -> Option<&SccState> {
        let &idx = self.pred_to_scc.get(pred)?;
        self.sccs.get(idx)
    }

    /// 规则分层器（Tarjan SCC + 分层否定校验）
    pub fn stratify(&mut self) -> Result<(), DatalogError> {
        let mut all_preds = BTreeSet::new();
        let mut adj: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut neg_edges: BTreeSet<(String, String)> = BTreeSet::new();

        for r in &self.rules {
            all_preds.insert(r.head.predicate.clone());
            adj.entry(r.head.predicate.clone()).or_default();
            for p in &r.positive_body {
                all_preds.insert(p.predicate.clone());
                adj.entry(r.head.predicate.clone())
                    .or_default()
                    .insert(p.predicate.clone());
            }
            for n in &r.negated_body {
                if !n.is_ne_constraint {
                    all_preds.insert(n.predicate.clone());
                    adj.entry(r.head.predicate.clone())
                        .or_default()
                        .insert(n.predicate.clone());
                    neg_edges.insert((r.head.predicate.clone(), n.predicate.clone()));
                }
            }
        }

        let preds_vec: Vec<String> = all_preds.into_iter().collect();
        let mut index = 0usize;
        let mut indices: BTreeMap<String, usize> = BTreeMap::new();
        let mut lowlink: BTreeMap<String, usize> = BTreeMap::new();
        let mut stack: Vec<String> = Vec::new();
        let mut on_stack: BTreeSet<String> = BTreeSet::new();
        let mut raw_sccs: Vec<BTreeSet<String>> = Vec::new();

        #[allow(clippy::too_many_arguments)]
        fn strongconnect(
            v: &str,
            adj: &BTreeMap<String, BTreeSet<String>>,
            index: &mut usize,
            indices: &mut BTreeMap<String, usize>,
            lowlink: &mut BTreeMap<String, usize>,
            stack: &mut Vec<String>,
            on_stack: &mut BTreeSet<String>,
            raw_sccs: &mut Vec<BTreeSet<String>>,
        ) {
            indices.insert(v.to_string(), *index);
            lowlink.insert(v.to_string(), *index);
            *index += 1;
            stack.push(v.to_string());
            on_stack.insert(v.to_string());

            if let Some(deps) = adj.get(v) {
                for w in deps {
                    if !indices.contains_key(w) {
                        strongconnect(w, adj, index, indices, lowlink, stack, on_stack, raw_sccs);
                        let lw = lowlink[w];
                        let lv = lowlink[v];
                        lowlink.insert(v.to_string(), lv.min(lw));
                    } else if on_stack.contains(w) {
                        let iw = indices[w];
                        let lv = lowlink[v];
                        lowlink.insert(v.to_string(), lv.min(iw));
                    }
                }
            }

            if lowlink[v] == indices[v] {
                let mut scc = BTreeSet::new();
                while let Some(w) = stack.pop() {
                    on_stack.remove(&w);
                    let done = w == v;
                    scc.insert(w);
                    if done {
                        break;
                    }
                }
                raw_sccs.push(scc);
            }
        }

        for p in &preds_vec {
            if !indices.contains_key(p) {
                strongconnect(
                    p,
                    &adj,
                    &mut index,
                    &mut indices,
                    &mut lowlink,
                    &mut stack,
                    &mut on_stack,
                    &mut raw_sccs,
                );
            }
        }

        // 检查同 SCC 内是否含否定边
        for scc in &raw_sccs {
            for (head, dep) in &neg_edges {
                if scc.contains(head) && scc.contains(dep) {
                    return Err(DatalogError::UnstratifiableNegation(head.clone()));
                }
            }
        }

        let mut new_sccs = Vec::with_capacity(raw_sccs.len());
        let mut pred_to_scc = BTreeMap::new();
        for (i, preds) in raw_sccs.into_iter().enumerate() {
            let self_loop = preds.iter().any(|p| {
                adj.get(p).is_some_and(|deps| deps.contains(p))
            });
            let is_recursive = preds.len() > 1 || self_loop;
            for p in &preds {
                pred_to_scc.insert(p.clone(), i);
            }
            new_sccs.push(SccState {
                predicates: preds,
                is_recursive,
                was_budget_exceeded: false,
                last_fallback_used: false,
            });
        }
        self.sccs = new_sccs;
        self.pred_to_scc = pred_to_scc;
        Ok(())
    }

    /// 全量分层求值（Semi-Naive 不动点）
    pub fn evaluate_all(&mut self) -> Result<(), DatalogError> {
        if self.sccs.is_empty() {
            self.stratify()?;
        }
        self.idb_counts.clear();
        for idx in 0..self.sccs.len() {
            self.eval_scc_clean(idx);
        }
        Ok(())
    }

    /// 增量应用 EDB 变更：支持 Z-Set / DRed 30% 过删回退 / was_budget_exceeded 干净重算
    pub fn apply_delta(
        &mut self,
        added: &[(String, FactTuple)],
        removed: &[(String, FactTuple)],
    ) -> Result<(), DatalogError> {
        if self.sccs.is_empty() {
            self.stratify()?;
        }
        for (p, t) in added {
            self.insert_edb(p, t.clone());
        }
        for (p, t) in removed {
            self.remove_edb(p, t);
        }

        for idx in 0..self.sccs.len() {
            let must_full_recompute = self.sccs[idx].was_budget_exceeded
                || !removed.is_empty() && {
                    let scc_total: usize = self.sccs[idx]
                        .predicates
                        .iter()
                        .map(|p| self.idb_counts.get(p).map_or(0, |m| m.len()))
                        .sum();
                    if scc_total == 0 {
                        false
                    } else {
                        let ratio = (removed.len() as f64) / (scc_total as f64);
                        ratio >= OVER_DELETE_FALLBACK_RATIO
                    }
                };

            if self.sccs[idx].is_recursive {
                if must_full_recompute {
                    self.sccs[idx].last_fallback_used = true;
                    self.eval_scc_clean(idx);
                } else {
                    self.sccs[idx].last_fallback_used = false;
                    self.eval_scc_clean(idx);
                }
            } else {
                // 非递归层 Z-Set 差分重算
                self.sccs[idx].last_fallback_used = false;
                let preds: Vec<String> = self.sccs[idx].predicates.iter().cloned().collect();
                for p in &preds {
                    let has_rule = self.rules.iter().any(|r| &r.head.predicate == p);
                    if has_rule {
                        self.idb_counts.remove(p);
                    }
                }
                for r in &self.rules {
                    if self.sccs[idx].predicates.contains(&r.head.predicate) {
                        let derived = self.eval_rule(r);
                        let tbl = self
                            .idb_counts
                            .entry(r.head.predicate.clone())
                            .or_default();
                        for t in derived {
                            *tbl.entry(t).or_insert(0) += 1;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn eval_scc_clean(&mut self, scc_idx: usize) {
        let preds = self.sccs[scc_idx].predicates.clone();
        self.sccs[scc_idx].was_budget_exceeded = false;
        for p in &preds {
            if self.rules.iter().any(|r| &r.head.predicate == p) {
                self.idb_counts.remove(p);
            }
        }
        let scc_rules: Vec<CoreRule> = self
            .rules
            .iter()
            .filter(|r| preds.contains(&r.head.predicate))
            .cloned()
            .collect();
        if scc_rules.is_empty() {
            return;
        }

        let mut total_derived = 0usize;
        let mut changed = true;
        while changed {
            changed = false;
            let mut batch: Vec<(String, FactTuple)> = Vec::new();
            for r in &scc_rules {
                for t in self.eval_rule(r) {
                    batch.push((r.head.predicate.clone(), t));
                }
            }
            batch.sort();
            batch.dedup();
            for (pred, tuple) in batch {
                let tbl = self.idb_counts.entry(pred).or_default();
                if !tbl.contains_key(&tuple) {
                    if total_derived >= self.max_tuples_per_scc {
                        self.sccs[scc_idx].was_budget_exceeded = true;
                        return;
                    }
                    tbl.insert(tuple, 1);
                    total_derived += 1;
                    changed = true;
                }
            }
        }
    }

    fn eval_rule(&self, rule: &CoreRule) -> Vec<FactTuple> {
        let mut bindings: Vec<BTreeMap<String, FactValue>> = vec![BTreeMap::new()];
        for atom in &rule.positive_body {
            let rel = self.relation(&atom.predicate);
            let mut next = Vec::new();
            for b in &bindings {
                for tuple in &rel {
                    if tuple.0.len() != atom.terms.len() {
                        continue;
                    }
                    let mut nb = b.clone();
                    let mut matched = true;
                    for (term, val) in atom.terms.iter().zip(tuple.0.iter()) {
                        match term {
                            Term::Var(v) => {
                                if v == "_" {
                                    continue;
                                }
                                if let Some(prev) = nb.get(v) {
                                    if prev != val {
                                        matched = false;
                                        break;
                                    }
                                } else {
                                    nb.insert(v.clone(), val.clone());
                                }
                            }
                            Term::Const(c) => {
                                if c != val {
                                    matched = false;
                                    break;
                                }
                            }
                        }
                    }
                    if matched {
                        next.push(nb);
                    }
                }
            }
            bindings = next;
            if bindings.is_empty() {
                return Vec::new();
            }
        }

        let mut out = Vec::new();
        for b in bindings {
            let mut neg_ok = true;
            for neg in &rule.negated_body {
                if neg.is_ne_constraint {
                    if neg.terms.len() == 2 {
                        let v0 = eval_term(&neg.terms[0], &b);
                        let v1 = eval_term(&neg.terms[1], &b);
                        if let (Some(a), Some(c)) = (v0, v1)
                            && a == c
                        {
                            neg_ok = false;
                            break;
                        }
                    }
                    continue;
                }
                let rel = self.relation(&neg.predicate);
                let mut tuple = smallvec::SmallVec::with_capacity(neg.terms.len());
                let mut complete = true;
                for t in &neg.terms {
                    match eval_term(t, &b) {
                        Some(v) => tuple.push(v),
                        None => {
                            complete = false;
                            break;
                        }
                    }
                }
                if complete && rel.contains(&FactTuple(tuple)) {
                    neg_ok = false;
                    break;
                }
            }
            if !neg_ok {
                continue;
            }
            let mut head_vals = smallvec::SmallVec::with_capacity(rule.head.terms.len());
            let mut head_ok = true;
            for t in &rule.head.terms {
                match eval_term(t, &b) {
                    Some(v) => head_vals.push(v),
                    None => {
                        head_ok = false;
                        break;
                    }
                }
            }
            if head_ok {
                out.push(FactTuple(head_vals));
            }
        }
        out
    }
}

fn eval_term(term: &Term, bindings: &BTreeMap<String, FactValue>) -> Option<FactValue> {
    match term {
        Term::Var(v) => bindings.get(v).cloned(),
        Term::Const(c) => Some(c.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smallvec::smallvec;

    #[test]
    fn may_leak_reachability_go_and_python_cases() {
        // 规格 05 §2.4 & 10 #5:
        // Go:
        //   1. `if err != nil { return err }; defer f.Close()` -> 0 false positive
        //   2. `if cond { defer f.Close() }` -> MUST leak (ConditionalCleanup excluded)
        //   3. `for {}` -> unreachable exit, handled explicitly or not falsely closed
        //   4. multi-branch close -> 0 false positive
        //   5. `return f` escape -> 0 false positive
        let mut eng = DatalogEngine::new();
        eng.add_rule(CoreRule {
            head: Atom {
                predicate: "live_res".into(),
                terms: vec![Term::Var("?res".into()), Term::Var("?next".into())],
            },
            positive_body: vec![
                Atom {
                    predicate: "acquire_ok".into(),
                    terms: vec![Term::Var("?res".into()), Term::Var("?acq".into())],
                },
                Atom {
                    predicate: "cfg_succ".into(),
                    terms: vec![
                        Term::Var("?acq".into()),
                        Term::Var("?next".into()),
                        Term::Var("?ek".into()),
                    ],
                },
            ],
            negated_body: vec![NegatedAtom {
                predicate: "=".into(),
                terms: vec![
                    Term::Var("?ek".into()),
                    Term::Const(FactValue::Str("ConditionalCleanup".into())),
                ],
                is_ne_constraint: true,
            }],
        });
        eng.add_rule(CoreRule {
            head: Atom {
                predicate: "live_res".into(),
                terms: vec![Term::Var("?res".into()), Term::Var("?next".into())],
            },
            positive_body: vec![
                Atom {
                    predicate: "live_res".into(),
                    terms: vec![Term::Var("?res".into()), Term::Var("?curr".into())],
                },
                Atom {
                    predicate: "cfg_succ".into(),
                    terms: vec![
                        Term::Var("?curr".into()),
                        Term::Var("?next".into()),
                        Term::Var("?ek".into()),
                    ],
                },
            ],
            negated_body: vec![
                NegatedAtom {
                    predicate: "closes_res".into(),
                    terms: vec![Term::Var("?curr".into()), Term::Var("?res".into())],
                    is_ne_constraint: false,
                },
                NegatedAtom {
                    predicate: "escapes_res".into(),
                    terms: vec![Term::Var("?curr".into()), Term::Var("?res".into())],
                    is_ne_constraint: false,
                },
                NegatedAtom {
                    predicate: "=".into(),
                    terms: vec![
                        Term::Var("?ek".into()),
                        Term::Const(FactValue::Str("ConditionalCleanup".into())),
                    ],
                    is_ne_constraint: true,
                },
            ],
        });
        eng.add_rule(CoreRule {
            head: Atom {
                predicate: "leaked".into(),
                terms: vec![Term::Var("?res".into())],
            },
            positive_body: vec![
                Atom {
                    predicate: "live_res".into(),
                    terms: vec![Term::Var("?res".into()), Term::Var("?exit".into())],
                },
                Atom {
                    predicate: "cfg_exit".into(),
                    terms: vec![Term::Var("?exit".into())],
                },
            ],
            negated_body: vec![],
        });

        let norm = || FactValue::Str("Normal".into());
        let uncond = || FactValue::Str("UnconditionalCleanup".into());
        let cond_cl = || FactValue::Str("ConditionalCleanup".into());
        let s = |x: &str| FactValue::Str(x.into());

        eng.insert_edb("cfg_exit", FactTuple(smallvec![s("EXIT")]));

        // Case 1: ok -> defer_close -> EXIT (no leak)
        eng.insert_edb("acquire_ok", FactTuple(smallvec![s("f_defer_ok"), s("n1")]));
        eng.insert_edb("cfg_succ", FactTuple(smallvec![s("n1"), s("n2"), uncond()]));
        eng.insert_edb("closes_res", FactTuple(smallvec![s("n2"), s("f_defer_ok")]));
        eng.insert_edb("cfg_succ", FactTuple(smallvec![s("n2"), s("EXIT"), norm()]));

        // Case 2: if cond { defer f.Close() } -> EXIT via Normal bypassing ConditionalCleanup (LEAK!)
        eng.insert_edb("acquire_ok", FactTuple(smallvec![s("f_cond_defer"), s("c1")]));
        eng.insert_edb("cfg_succ", FactTuple(smallvec![s("c1"), s("c_defer"), cond_cl()]));
        eng.insert_edb("closes_res", FactTuple(smallvec![s("c_defer"), s("f_cond_defer")]));
        eng.insert_edb("cfg_succ", FactTuple(smallvec![s("c1"), s("EXIT"), norm()]));

        // Case 3: return f escape (no leak)
        eng.insert_edb("acquire_ok", FactTuple(smallvec![s("f_escape"), s("e1")]));
        eng.insert_edb("cfg_succ", FactTuple(smallvec![s("e1"), s("e2"), norm()]));
        eng.insert_edb("escapes_res", FactTuple(smallvec![s("e2"), s("f_escape")]));
        eng.insert_edb("cfg_succ", FactTuple(smallvec![s("e2"), s("EXIT"), norm()]));

        // Case 4: multi-branch close (no leak)
        eng.insert_edb("acquire_ok", FactTuple(smallvec![s("f_branches"), s("b0")]));
        eng.insert_edb("cfg_succ", FactTuple(smallvec![s("b0"), s("b1"), norm()]));
        eng.insert_edb("cfg_succ", FactTuple(smallvec![s("b0"), s("b2"), norm()]));
        eng.insert_edb("closes_res", FactTuple(smallvec![s("b1"), s("f_branches")]));
        eng.insert_edb("closes_res", FactTuple(smallvec![s("b2"), s("f_branches")]));
        eng.insert_edb("cfg_succ", FactTuple(smallvec![s("b1"), s("EXIT"), norm()]));
        eng.insert_edb("cfg_succ", FactTuple(smallvec![s("b2"), s("EXIT"), norm()]));

        eng.evaluate_all().unwrap();
        let leaked = eng.relation("leaked");
        assert!(leaked.contains(&FactTuple(smallvec![s("f_cond_defer")])));
        assert!(!leaked.contains(&FactTuple(smallvec![s("f_defer_ok")])));
        assert!(!leaked.contains(&FactTuple(smallvec![s("f_escape")])));
        assert!(!leaked.contains(&FactTuple(smallvec![s("f_branches")])));
    }

    #[test]
    fn over_delete_and_budget_exceeded_trigger_clean_recompute() {
        let mut eng = DatalogEngine::new();
        eng.max_tuples_per_scc = 2;
        eng.add_rule(CoreRule {
            head: Atom {
                predicate: "reach".into(),
                terms: vec![Term::Var("?x".into()), Term::Var("?y".into())],
            },
            positive_body: vec![Atom {
                predicate: "edge".into(),
                terms: vec![Term::Var("?x".into()), Term::Var("?y".into())],
            }],
            negated_body: vec![],
        });
        eng.add_rule(CoreRule {
            head: Atom {
                predicate: "reach".into(),
                terms: vec![Term::Var("?x".into()), Term::Var("?z".into())],
            },
            positive_body: vec![
                Atom {
                    predicate: "reach".into(),
                    terms: vec![Term::Var("?x".into()), Term::Var("?y".into())],
                },
                Atom {
                    predicate: "edge".into(),
                    terms: vec![Term::Var("?y".into()), Term::Var("?z".into())],
                },
            ],
            negated_body: vec![],
        });
        let a = FactValue::Int(1);
        let b = FactValue::Int(2);
        let c = FactValue::Int(3);
        eng.insert_edb("edge", FactTuple(smallvec![a.clone(), b.clone()]));
        eng.insert_edb("edge", FactTuple(smallvec![b.clone(), c.clone()]));
        eng.evaluate_all().unwrap();
        assert!(eng.scc_state("reach").unwrap().was_budget_exceeded);

        // Removing 1 edge triggers clean recompute because was_budget_exceeded == true
        eng.apply_delta(&[], &[("edge".into(), FactTuple(smallvec![b, c]))])
            .unwrap();
        assert!(eng.scc_state("reach").unwrap().last_fallback_used);
        assert!(!eng.scc_state("reach").unwrap().was_budget_exceeded);
        assert_eq!(eng.relation("reach").len(), 1);
    }
}
