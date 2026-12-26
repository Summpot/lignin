//! `.lig` 8 项静态校验清单（规格 02 §6）

use std::collections::{BTreeMap, BTreeSet};

use lignin_grammar_ir::{
    BoundaryMode, ChoiceBranchKind, FilterRuleKind, RuleItem, SurfaceGrammarIr, TokenPattern,
};
use thiserror::Error;

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ValidationError {
    #[error("[check 1: LL(1)] conflict in choice `{rule}` between branches")]
    Ll1Conflict { rule: String },
    #[error("[check 2: left-recursion] cycle detected involving rule `{rule}`")]
    LeftRecursion { rule: String },
    #[error("[check 3: lexer-mode] {message}")]
    LexerMode { message: String },
    #[error("[check 4: filter] filter `{filter}`: {message}")]
    FilterSafety { filter: String, message: String },
    #[error("[check 5: template] recursive template `{template}` is forbidden")]
    RecursiveTemplate { template: String },
    #[error("[check 6: trait-impl] impl `{trait_name}` for `{node}`: {message}")]
    TraitImpl {
        trait_name: String,
        node: String,
        message: String,
    },
    #[error("[check 7: ctx] rule `{rule}` param `{param}` has unbounded ctx type `{ty}`")]
    UnboundedCtx {
        rule: String,
        param: String,
        ty: String,
    },
    #[error("[check 8: boundary-leak] erased boundary target `{field}` referenced in interface rule `{rule}`")]
    BoundaryLeak { rule: String, field: String },
}

pub fn validate_surface_grammar(ir: &SurfaceGrammarIr) -> Result<(), Vec<ValidationError>> {
    let mut errors = Vec::new();

    check_left_recursion(ir, &mut errors);
    check_lexer_modes(ir, &mut errors);
    check_filters(ir, &mut errors);
    check_templates(ir, &mut errors);
    check_trait_impls(ir, &mut errors);
    check_ctx_boundedness(ir, &mut errors);
    check_boundary_leak(ir, &mut errors);
    check_ll1_conflicts(ir, &mut errors);

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// 1. LL(1) 冲突校验（忽略显式 guard / try 分支）
fn check_ll1_conflicts(ir: &SurfaceGrammarIr, errors: &mut Vec<ValidationError>) {
    let mut token_names = BTreeSet::new();
    for lex in &ir.lexers {
        for t in &lex.trivia {
            token_names.insert(t.name.as_str());
        }
        for m in &lex.modes {
            for t in &m.tokens {
                token_names.insert(t.name.as_str());
            }
        }
    }
    let mut direct_firsts: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for n in &ir.nodes {
        if let Some(first) = n.items.first() {
            let mut s = BTreeSet::new();
            collect_item_head_tokens(first, &token_names, &mut s);
            direct_firsts.insert(&n.name, s);
        }
    }
    for c in &ir.choices {
        let mut seen = BTreeSet::new();
        let mut conflicted = false;
        for b in &c.branches {
            if !matches!(b.kind, ChoiceBranchKind::Default) {
                continue;
            }
            let mut heads = BTreeSet::new();
            collect_item_head_tokens(&b.item, &token_names, &mut heads);
            if let RuleItem::TokenOrRule(r) = &b.item
                && let Some(sub) = direct_firsts.get(r.as_str())
            {
                heads.extend(sub.iter().cloned());
            }
            for h in heads {
                if !seen.insert(h) {
                    conflicted = true;
                }
            }
        }
        if conflicted {
            errors.push(ValidationError::Ll1Conflict {
                rule: c.name.clone(),
            });
        }
    }
}

fn collect_item_head_tokens(
    item: &RuleItem,
    token_names: &BTreeSet<&str>,
    out: &mut BTreeSet<String>,
) {
    match item {
        RuleItem::Literal(s) => {
            out.insert(format!("LIT:{s}"));
        }
        RuleItem::TokText { kind, text } => {
            out.insert(format!("TOK:{kind}:{text}"));
        }
        RuleItem::TokenOrRule(n) if token_names.contains(n.as_str()) => {
            out.insert(format!("TK:{n}"));
        }
        RuleItem::Field { rule, .. } => collect_item_head_tokens(rule, token_names, out),
        RuleItem::Seq(items) => {
            if let Some(first) = items.first() {
                collect_item_head_tokens(first, token_names, out);
            }
        }
        RuleItem::Alt(items) => {
            for it in items {
                collect_item_head_tokens(it, token_names, out);
            }
        }
        _ => {}
    }
}

/// 2. 直接与间接左递归校验
fn check_left_recursion(ir: &SurfaceGrammarIr, errors: &mut Vec<ValidationError>) {
    let mut adj: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for n in &ir.nodes {
        let entry = adj.entry(n.name.as_str()).or_default();
        if let Some(first) = n.items.first()
            && let Some(r) = leading_rule_ref(first)
        {
            entry.insert(r);
        }
    }
    for c in &ir.choices {
        let entry = adj.entry(c.name.as_str()).or_default();
        for b in &c.branches {
            if let Some(r) = leading_rule_ref(&b.item) {
                entry.insert(r);
            }
        }
    }
    let mut reported = BTreeSet::new();
    for &start in adj.keys() {
        let mut stack = vec![start];
        let mut visited = BTreeSet::new();
        while let Some(cur) = stack.pop() {
            if let Some(nexts) = adj.get(cur) {
                for &nx in nexts {
                    if nx == start {
                        if reported.insert(start) {
                            errors.push(ValidationError::LeftRecursion {
                                rule: start.to_string(),
                            });
                        }
                    } else if visited.insert(nx) {
                        stack.push(nx);
                    }
                }
            }
        }
    }
}

fn leading_rule_ref(item: &RuleItem) -> Option<&str> {
    match item {
        RuleItem::TokenOrRule(s) => Some(s.as_str()),
        RuleItem::Field { rule, .. } => leading_rule_ref(rule),
        RuleItem::Seq(items) => items.first().and_then(leading_rule_ref),
        _ => None,
    }
}

/// 3. 词法状态栈可达性与空匹配循环校验
fn check_lexer_modes(ir: &SurfaceGrammarIr, errors: &mut Vec<ValidationError>) {
    let mut declared = BTreeSet::new();
    let mut pushed = BTreeSet::new();
    for lex in &ir.lexers {
        for m in &lex.modes {
            declared.insert(m.name.as_str());
            for t in &m.tokens {
                if let TokenPattern::Literal(s) = &t.pattern
                    && s.is_empty()
                {
                    errors.push(ValidationError::LexerMode {
                        message: format!("token `{}` has empty literal match", t.name),
                    });
                }
                if let Some(target) = &t.push_mode {
                    pushed.insert(target.as_str());
                }
                if let Some(target) = &t.switch_mode {
                    pushed.insert(target.as_str());
                }
            }
        }
    }
    for target in pushed {
        if !declared.contains(target) {
            errors.push(ValidationError::LexerMode {
                message: format!("push/switch references undeclared mode `{target}`"),
            });
        }
    }
}

/// 4. filter 静态安全与单步动作隔离校验
fn check_filters(ir: &SurfaceGrammarIr, errors: &mut Vec<ValidationError>) {
    let allowed_scalars = ["bool", "u32", "TokenKind", "IndentFrame"];
    for f in &ir.filters {
        for st in &f.states {
            let valid = allowed_scalars.contains(&st.ty.as_str())
                || (st.ty.starts_with("(Stack ") && st.ty.ends_with(')'));
            if !valid {
                errors.push(ValidationError::FilterSafety {
                    filter: f.name.clone(),
                    message: format!("unsupported state type `{}` on `{}`", st.ty, st.name),
                });
            }
        }
        for r in &f.rules {
            let joined = r.body_forms.join(" ");
            match &r.kind {
                FilterRuleKind::Demote { .. } => {
                    if joined.contains("(emit ") || joined.contains("(yield-virtual-") {
                        errors.push(ValidationError::FilterSafety {
                            filter: f.name.clone(),
                            message: "demote rule may only use as-trivia or demote-and-yield-virtual".to_string(),
                        });
                    }
                }
                FilterRuleKind::BeforeEmit { .. } => {
                    if joined.contains("(emit ") {
                        errors.push(ValidationError::FilterSafety {
                            filter: f.name.clone(),
                            message: "before-emit rule must not consume real token with (emit ...)".to_string(),
                        });
                    }
                }
                _ => {}
            }
        }
    }
}

/// 5. 模板展开终止性校验（禁止递归调用）
fn check_templates(ir: &SurfaceGrammarIr, errors: &mut Vec<ValidationError>) {
    let names: BTreeSet<&str> = ir.templates.iter().map(|t| t.name.as_str()).collect();
    let mut calls: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for t in &ir.templates {
        let mut set = BTreeSet::new();
        for it in &t.body {
            collect_template_calls(it, &names, &mut set);
        }
        calls.insert(&t.name, set);
    }
    for &start in &names {
        let mut stack = vec![start];
        let mut visited = BTreeSet::new();
        while let Some(cur) = stack.pop() {
            if let Some(nexts) = calls.get(cur) {
                for &nx in nexts {
                    if nx == start {
                        errors.push(ValidationError::RecursiveTemplate {
                            template: start.to_string(),
                        });
                        break;
                    }
                    if visited.insert(nx) {
                        stack.push(nx);
                    }
                }
            }
        }
    }
}

fn collect_template_calls<'a>(
    item: &'a RuleItem,
    names: &BTreeSet<&str>,
    out: &mut BTreeSet<&'a str>,
) {
    match item {
        RuleItem::Call { name, args, .. } => {
            if names.contains(name.as_str()) {
                out.insert(name.as_str());
            }
            for a in args {
                collect_template_calls(a, names, out);
            }
        }
        RuleItem::Field { rule, .. }
        | RuleItem::Optional(rule)
        | RuleItem::RepeatZero(rule)
        | RuleItem::RepeatOne(rule) => collect_template_calls(rule, names, out),
        RuleItem::Seq(items) | RuleItem::Alt(items) | RuleItem::WhenCt { items, .. } => {
            for it in items {
                collect_template_calls(it, names, out);
            }
        }
        _ => {}
    }
}

/// 6. Universal Trait (impl ...) 契约校验
fn check_trait_impls(ir: &SurfaceGrammarIr, errors: &mut Vec<ValidationError>) {
    let nodes: BTreeMap<&str, BTreeSet<&str>> = ir
        .nodes
        .iter()
        .map(|n| {
            let mut fields = BTreeSet::new();
            for it in &n.items {
                collect_field_names(it, &mut fields);
            }
            (n.name.as_str(), fields)
        })
        .collect();
    for ti in &ir.trait_impls {
        let Some(fields) = nodes.get(ti.target_node.as_str()) else {
            errors.push(ValidationError::TraitImpl {
                trait_name: ti.trait_name.clone(),
                node: ti.target_node.clone(),
                message: format!("unknown target node `{}`", ti.target_node),
            });
            continue;
        };
        for m in &ti.methods {
            if let Some(rest) = m.body_expr.strip_prefix("(. self ")
                && let Some(fname) = rest.strip_suffix(')')
                && !fields.contains(fname)
            {
                errors.push(ValidationError::TraitImpl {
                    trait_name: ti.trait_name.clone(),
                    node: ti.target_node.clone(),
                    message: format!("missing field `{fname}` referenced by method `{}`", m.name),
                });
            }
        }
    }
}

fn collect_field_names<'a>(item: &'a RuleItem, out: &mut BTreeSet<&'a str>) {
    match item {
        RuleItem::Field { name, rule } => {
            out.insert(name.as_str());
            collect_field_names(rule, out);
        }
        RuleItem::Optional(r) | RuleItem::RepeatZero(r) | RuleItem::RepeatOne(r) => {
            collect_field_names(r, out)
        }
        RuleItem::Seq(items) | RuleItem::Alt(items) => {
            for it in items {
                collect_field_names(it, out);
            }
        }
        _ => {}
    }
}

/// 7. 上下文标志 `:ctx` 有界性校验
fn check_ctx_boundedness(ir: &SurfaceGrammarIr, errors: &mut Vec<ValidationError>) {
    let check_params = |rule: &str, params: &[lignin_grammar_ir::CtxParam], errs: &mut Vec<ValidationError>| {
        for p in params {
            let ok = p.ty == "bool" || p.ty == "u8" || p.ty.starts_with("(enum ");
            if !ok {
                errs.push(ValidationError::UnboundedCtx {
                    rule: rule.to_string(),
                    param: p.name.clone(),
                    ty: p.ty.clone(),
                });
            }
        }
    };
    for n in &ir.nodes {
        check_params(&n.name, &n.ctx_params, errors);
    }
    for c in &ir.choices {
        check_params(&c.name, &c.ctx_params, errors);
    }
    for p in &ir.pratts {
        check_params(&p.name, &p.ctx_params, errors);
    }
}

/// 8. (@boundary :mode erased ...) 接口防泄漏校验
fn check_boundary_leak(ir: &SurfaceGrammarIr, errors: &mut Vec<ValidationError>) {
    let mut erased_fields = BTreeSet::new();
    for n in &ir.nodes {
        if let Some(b) = &n.boundary
            && b.mode == BoundaryMode::Erased
        {
            erased_fields.insert((n.name.as_str(), b.target.as_str()));
        }
    }
    for sc in &ir.scopes {
        for entry in &sc.raw_entries {
            if entry.contains("export") {
                for &(rule, field) in &erased_fields {
                    if entry.contains(&format!("{rule}.{field}")) {
                        errors.push(ValidationError::BoundaryLeak {
                            rule: rule.to_string(),
                            field: field.to_string(),
                        });
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lignin_grammar_ir::*;

    #[test]
    fn detects_left_recursion_and_recursive_template() {
        let mut ir = SurfaceGrammarIr::default();
        ir.nodes.push(NodeForm {
            name: "A".into(),
            ctx_params: vec![],
            boundary: None,
            contributes_interface: false,
            recover: None,
            validate_lhs: None,
            items: vec![RuleItem::TokenOrRule("B".into())],
        });
        ir.nodes.push(NodeForm {
            name: "B".into(),
            ctx_params: vec![],
            boundary: None,
            contributes_interface: false,
            recover: None,
            validate_lhs: None,
            items: vec![RuleItem::TokenOrRule("A".into())],
        });
        ir.templates.push(TemplateForm {
            name: "rec".into(),
            params: vec![],
            is_pub: true,
            body: vec![RuleItem::Call {
                name: "rec".into(),
                args: vec![],
                named: vec![],
            }],
        });
        let errs = validate_surface_grammar(&ir).unwrap_err();
        assert!(errs.iter().any(|e| matches!(e, ValidationError::LeftRecursion { .. })));
        assert!(errs.iter().any(|e| matches!(e, ValidationError::RecursiveTemplate { .. })));
    }

    #[test]
    fn all_eight_static_checks_reject_invalid_grammars() {
        let mut ir = SurfaceGrammarIr::default();

        // Check 3: undeclared lexer mode & empty literal
        ir.lexers.push(LexerForm {
            modes: vec![ModeForm {
                name: "default".into(),
                extends: None,
                tokens: vec![
                    TokenForm {
                        name: "EMPTY".into(),
                        pattern: TokenPattern::Literal("".into()),
                        push_mode: Some("missing_mode".into()),
                        pop_mode: false,
                        switch_mode: None,
                        is_trivia: false,
                    },
                    TokenForm {
                        name: "ID".into(),
                        pattern: TokenPattern::Regex("[a-z]+".into()),
                        push_mode: None,
                        pop_mode: false,
                        switch_mode: None,
                        is_trivia: false,
                    },
                ],
                trivia: vec![],
            }],
            trivia: vec![],
        });

        // Check 1: LL(1) conflict in choice
        ir.choices.push(ChoiceForm {
            name: "BadChoice".into(),
            ctx_params: vec![],
            boundary: None,
            recover: None,
            branches: vec![
                ChoiceBranch {
                    kind: ChoiceBranchKind::Default,
                    item: RuleItem::TokenOrRule("ID".into()),
                },
                ChoiceBranch {
                    kind: ChoiceBranchKind::Default,
                    item: RuleItem::TokenOrRule("ID".into()),
                },
            ],
        });

        // Check 4: filter bad state type & demote using (emit ...)
        ir.filters.push(FilterForm {
            name: "BadFilter".into(),
            states: vec![FilterStateVar {
                name: "x".into(),
                ty: "String".into(),
                init: "\"\"".into(),
            }],
            consts: vec![],
            rules: vec![FilterRule {
                kind: FilterRuleKind::Demote {
                    token: "NL".into(),
                    has_when: false,
                },
                body_forms: vec!["(emit token)".into()],
            }],
        });

        // Check 6: trait impl missing field
        ir.nodes.push(NodeForm {
            name: "FuncDef".into(),
            ctx_params: vec![CtxParam {
                name: "depth".into(),
                ty: "usize".into(), // Check 7: unbounded ctx
                default: "0".into(),
            }],
            boundary: Some(BoundaryAnnotation {
                mode: BoundaryMode::Erased,
                target: "body".into(),
                anchor: vec!["name".into()],
            }),
            contributes_interface: false,
            recover: None,
            validate_lhs: None,
            items: vec![RuleItem::Field {
                name: "body".into(),
                rule: Box::new(RuleItem::TokenOrRule("ID".into())),
            }],
        });
        ir.trait_impls.push(TraitImplForm {
            trait_name: "FunctionDecl".into(),
            target_node: "FuncDef".into(),
            methods: vec![TraitMethodForm {
                name: "name".into(),
                ret_type: "Identifier".into(),
                body_expr: "(. self missing_field)".into(),
            }],
        });

        // Check 8: erased boundary target referenced in scope export
        ir.scopes.push(ScopeForm {
            name: "default".into(),
            raw_entries: vec!["(export FuncDef.body)".into()],
        });

        let errs = validate_surface_grammar(&ir).unwrap_err();
        assert!(errs.iter().any(|e| matches!(e, ValidationError::Ll1Conflict { .. })));
        assert!(errs.iter().any(|e| matches!(e, ValidationError::LexerMode { .. })));
        assert!(errs.iter().any(|e| matches!(e, ValidationError::FilterSafety { .. })));
        assert!(errs.iter().any(|e| matches!(e, ValidationError::TraitImpl { .. })));
        assert!(errs.iter().any(|e| matches!(e, ValidationError::UnboundedCtx { .. })));
        assert!(errs.iter().any(|e| matches!(e, ValidationError::BoundaryLeak { .. })));
    }
}
