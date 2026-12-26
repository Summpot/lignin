//! 唯一共享降低器：SurfaceGrammarIr -> CompiledGrammarIr + ParserLir + SemFactTables

use std::collections::{BTreeMap, BTreeSet};

use lignin_grammar_ir::{
    AluOp, BoundaryMode, ChoiceBranchKind, CmpOp, CompiledBranch, CompiledGrammarIr,
    CompiledNodeField, CompiledNodeSchema, CompiledRule, CompiledRuleBody, CompiledRuleKind,
    CompiledSemTables, CompiledSeqItem, CompiledToken, CompiledTraitImpl, FieldCardinality,
    LirExpr, LirFunction, LirModule, LirStmt, LirType, PeekPat, RuleItem, SimdScanHint,
    SurfaceGrammarIr, TokenPattern, assert_lir_well_formed,
};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::regex_dfa::{DfaBuilder, detect_simd_hint, lower_delimited};
use crate::validate::{ValidationError, validate_surface_grammar};

#[derive(Clone, Debug, Error)]
pub enum LowerError {
    #[error("validation failed: {0:?}")]
    Validation(Vec<ValidationError>),
    #[error("regex error for token `{token}`: {message}")]
    Regex { token: String, message: String },
    #[error("unknown literal `{literal}` in rule `{rule}` (must match a declared static token)")]
    UnknownLiteral { rule: String, literal: String },
    #[error("LIR verification failed: {0:?}")]
    LirVerify(Vec<lignin_grammar_ir::LirVerifyError>),
}

pub struct LowerOutput {
    pub compiled: CompiledGrammarIr,
    pub lir: LirModule,
}

pub fn lower_grammar(source_bytes: &[u8], ir: &SurfaceGrammarIr) -> Result<LowerOutput, LowerError> {
    validate_surface_grammar(ir).map_err(LowerError::Validation)?;

    let mut hasher = Sha256::new();
    hasher.update(source_bytes);
    let grammar_hash_hex = format!("{:x}", hasher.finalize());

    let language_name = ir
        .name
        .clone()
        .unwrap_or_else(|| "unknown".to_string());

    // 1. 收集并分配 Token SyntaxKind（从 1 开始；0 保留给 EOF/Empty）
    let mut tokens = Vec::new();
    let mut token_kind_by_name: BTreeMap<String, u16> = BTreeMap::new();
    let mut literal_to_kind: BTreeMap<String, u16> = BTreeMap::new();
    let mut dfa_builder = DfaBuilder::new();
    let mut modes = Vec::new();
    let mut next_kind = 1u16;
    let mut prio = 0usize;

    let mut all_tok_forms = Vec::new();
    for lex in &ir.lexers {
        for t in &lex.trivia {
            all_tok_forms.push(t);
        }
        for m in &lex.modes {
            for t in &m.trivia {
                all_tok_forms.push(t);
            }
            for t in &m.tokens {
                all_tok_forms.push(t);
            }
        }
    }

    for tf in all_tok_forms {
        if token_kind_by_name.contains_key(&tf.name) {
            continue;
        }
        let kind = next_kind;
        next_kind += 1;
        token_kind_by_name.insert(tf.name.clone(), kind);

        let trivia_kind = if tf.is_trivia {
            guess_trivia_kind(&tf.name)
        } else {
            0
        };

        let mut static_text = None;
        let mut regex = None;
        let mut delimited = None;
        let mut simd_hint = SimdScanHint::None;

        match &tf.pattern {
            TokenPattern::Literal(lit) => {
                static_text = Some(lit.clone());
                literal_to_kind.entry(lit.clone()).or_insert(kind);
                dfa_builder.add_literal(lit, prio, kind);
            }
            TokenPattern::Regex(rx) => {
                regex = Some(rx.clone());
                simd_hint = detect_simd_hint(rx);
                dfa_builder
                    .add_regex(rx, prio, kind)
                    .map_err(|m| LowerError::Regex {
                        token: tf.name.clone(),
                        message: m,
                    })?;
            }
            TokenPattern::Delimited { open, close } => {
                delimited = Some(lower_delimited(open, close).map_err(|m| LowerError::Regex {
                    token: tf.name.clone(),
                    message: m,
                })?);
            }
        }
        prio += 1;

        tokens.push(CompiledToken {
            kind,
            name: tf.name.clone(),
            is_trivia: tf.is_trivia,
            trivia_kind,
            static_text,
            regex,
            delimited,
            simd_hint,
            push_mode: tf.push_mode.clone(),
            pop_mode: tf.pop_mode,
            switch_mode: tf.switch_mode.clone(),
        });
    }

    let dfa = dfa_builder.build();
    // Build per-mode DFAs (inheriting `:extends` parent mode rules when specified)
    for lex in &ir.lexers {
        for m in &lex.modes {
            let mut mdfa = DfaBuilder::new();
            let mut mkinds = Vec::new();
            let mut mprio = 0usize;
            if let Some(parent_name) = &m.extends
                && let Some(parent) = lex.modes.iter().find(|pm| &pm.name == parent_name)
            {
                for tf in parent.trivia.iter().chain(parent.tokens.iter()) {
                    if let Some(&tk) = token_kind_by_name.get(&tf.name) {
                        mkinds.push(tk);
                        match &tf.pattern {
                            TokenPattern::Literal(l) => mdfa.add_literal(l, mprio, tk),
                            TokenPattern::Regex(rx) => {
                                let _ = mdfa.add_regex(rx, mprio, tk);
                            }
                            TokenPattern::Delimited { .. } => {}
                        }
                        mprio += 1;
                    }
                }
            }
            for tf in lex.trivia.iter().chain(m.trivia.iter()).chain(m.tokens.iter()) {
                if let Some(&tk) = token_kind_by_name.get(&tf.name) {
                    mkinds.push(tk);
                    match &tf.pattern {
                        TokenPattern::Literal(l) => mdfa.add_literal(l, mprio, tk),
                        TokenPattern::Regex(rx) => {
                            let _ = mdfa.add_regex(rx, mprio, tk);
                        }
                        TokenPattern::Delimited { .. } => {}
                    }
                    mprio += 1;
                }
            }
            modes.push(lignin_grammar_ir::CompiledMode {
                name: m.name.clone(),
                extends: m.extends.clone(),
                dfa: mdfa.build(),
                token_kinds: mkinds,
            });
        }
    }

    // 2. 分配 Rule SyntaxKind（node 与 choice，从 512 开始隔离 Token 区间）
    let mut rule_kind_by_name: BTreeMap<String, u16> = BTreeMap::new();
    let mut next_rule_kind = 512u16;
    for n in &ir.nodes {
        rule_kind_by_name.insert(n.name.clone(), next_rule_kind);
        next_rule_kind += 1;
    }
    for c in &ir.choices {
        rule_kind_by_name.insert(c.name.clone(), next_rule_kind);
        next_rule_kind += 1;
    }
    let mut next_list_kind = next_rule_kind;

    // 3. 降低规则体并构建 AST Schema
    let mut rules = Vec::new();
    let mut node_schemas = Vec::new();

    for n in &ir.nodes {
        let sk = rule_kind_by_name[&n.name];
        let mut seq_items = Vec::new();
        let mut fields = Vec::new();
        let mut slot_index = 0usize;

        for it in &n.items {
            let compiled_item = lower_rule_item(
                &n.name,
                it,
                &token_kind_by_name,
                &literal_to_kind,
                &rule_kind_by_name,
                &mut next_list_kind,
                true,
            )?;
            if let CompiledSeqItem::Field { name, item } = &compiled_item {
                let (type_name, is_token, cardinality) = describe_field(item, &tokens);
                fields.push(CompiledNodeField {
                    name: name.clone(),
                    rust_name: to_snake_case(name),
                    slot_index,
                    type_name,
                    is_token,
                    cardinality,
                });
            }
            slot_index += 1;
            seq_items.push(compiled_item);
        }

        let recover_until = n
            .recover
            .as_ref()
            .map(|r| {
                r.until
                    .iter()
                    .filter_map(|t| token_kind_by_name.get(t).copied())
                    .collect()
            })
            .unwrap_or_default();
        let recover_consume = n.recover.as_ref().is_some_and(|r| r.consume);

        let boundary_target = n
            .boundary
            .as_ref()
            .map(|b| (matches!(b.mode, BoundaryMode::Erased), b.target.clone()));

        rules.push(CompiledRule {
            name: n.name.clone(),
            kind: CompiledRuleKind::Node,
            syntax_kind: sk,
            is_list: false,
            recover_until,
            recover_consume,
            boundary_target,
            contributes_interface: n.contributes_interface,
            body: CompiledRuleBody::Sequence(seq_items),
        });

        node_schemas.push(CompiledNodeSchema {
            name: n.name.clone(),
            syntax_kind: sk,
            is_choice: false,
            fields,
            variants: Vec::new(),
        });
    }

    for c in &ir.choices {
        let sk = rule_kind_by_name[&c.name];
        let mut branches = Vec::new();
        let mut variants = Vec::new();

        for b in &c.branches {
            let (target_rule, target_kind, is_token) = match &b.item {
                RuleItem::TokenOrRule(name) => {
                    if let Some(&tk) = token_kind_by_name.get(name) {
                        (name.clone(), tk, true)
                    } else if let Some(&rk) = rule_kind_by_name.get(name) {
                        (name.clone(), rk, false)
                    } else {
                        return Err(LowerError::UnknownLiteral {
                            rule: c.name.clone(),
                            literal: name.clone(),
                        });
                    }
                }
                RuleItem::Literal(lit) => {
                    let tk = literal_to_kind
                        .get(lit)
                        .copied()
                        .ok_or_else(|| LowerError::UnknownLiteral {
                            rule: c.name.clone(),
                            literal: lit.clone(),
                        })?;
                    let tname = tokens
                        .iter()
                        .find(|t| t.kind == tk)
                        .map(|t| t.name.clone())
                        .unwrap_or_else(|| lit.clone());
                    (tname, tk, true)
                }
                RuleItem::TokText { kind, .. } => {
                    let tk = token_kind_by_name
                        .get(kind)
                        .copied()
                        .ok_or_else(|| LowerError::UnknownLiteral {
                            rule: c.name.clone(),
                            literal: kind.clone(),
                        })?;
                    (kind.clone(), tk, true)
                }
                _ => {
                    return Err(LowerError::UnknownLiteral {
                        rule: c.name.clone(),
                        literal: format!("{:?}", b.item),
                    });
                }
            };
            let (peek, ctx_cond) = match &b.kind {
                ChoiceBranchKind::Guard { peek, ctx_cond } => (peek.clone(), ctx_cond.clone()),
                _ => (Vec::new(), None),
            };
            let is_try = matches!(b.kind, ChoiceBranchKind::Try);
            let mut first_tokens = BTreeSet::new();
            if is_token {
                first_tokens.insert(target_kind);
            }
            variants.push(target_rule.clone());
            branches.push(CompiledBranch {
                peek,
                ctx_cond,
                target_rule,
                target_kind,
                first_tokens,
                is_try,
            });
        }

        let recover_until = c
            .recover
            .as_ref()
            .map(|r| {
                r.until
                    .iter()
                    .filter_map(|t| token_kind_by_name.get(t).copied())
                    .collect()
            })
            .unwrap_or_default();
        let recover_consume = c.recover.as_ref().is_some_and(|r| r.consume);

        rules.push(CompiledRule {
            name: c.name.clone(),
            kind: CompiledRuleKind::Choice,
            syntax_kind: sk,
            is_list: false,
            recover_until,
            recover_consume,
            boundary_target: None,
            contributes_interface: false,
            body: CompiledRuleBody::Choice(branches),
        });

        node_schemas.push(CompiledNodeSchema {
            name: c.name.clone(),
            syntax_kind: sk,
            is_choice: true,
            fields: Vec::new(),
            variants,
        });
    }

    // 4. 计算 FIRST 集合（不动点迭代，确定性 BTreeMap/BTreeSet）
    let mut first_sets: BTreeMap<String, BTreeSet<u16>> = BTreeMap::new();
    for r in &rules {
        first_sets.insert(r.name.clone(), BTreeSet::new());
    }
    let mut changed = true;
    while changed {
        changed = false;
        for r in &rules {
            let mut add = BTreeSet::new();
            match &r.body {
                CompiledRuleBody::Sequence(items) => {
                    for it in items {
                        collect_compiled_first(it, &first_sets, &mut add);
                        if !is_compiled_nullable(it) {
                            break;
                        }
                    }
                }
                CompiledRuleBody::Choice(branches) => {
                    for b in branches {
                        if token_kind_by_name.contains_key(&b.target_rule) {
                            add.insert(b.target_kind);
                        } else if let Some(sub) = first_sets.get(&b.target_rule) {
                            add.extend(sub.iter().copied());
                        }
                    }
                }
            }
            let entry = first_sets.get_mut(&r.name).unwrap();
            let before = entry.len();
            entry.extend(add);
            if entry.len() != before {
                changed = true;
            }
        }
    }

    // 回填 choice 分支 first_tokens
    for r in &mut rules {
        if let CompiledRuleBody::Choice(branches) = &mut r.body {
            for b in branches {
                if !token_kind_by_name.contains_key(&b.target_rule)
                    && let Some(sub) = first_sets.get(&b.target_rule)
                {
                    b.first_tokens = sub.clone();
                }
            }
        }
    }

    // 计算 FOLLOW 集合（不动点迭代）
    let mut follow_sets: BTreeMap<String, BTreeSet<u16>> = rules
        .iter()
        .map(|r| (r.name.clone(), BTreeSet::new()))
        .collect();
    if let Some(root) = ir.nodes.first()
        && let Some(fs) = follow_sets.get_mut(&root.name)
    {
        fs.insert(0); // EOF
    }
    let mut fchanged = true;
    while fchanged {
        fchanged = false;
        for r in &rules {
            let parent_follow = follow_sets.get(&r.name).cloned().unwrap_or_default();
            match &r.body {
                CompiledRuleBody::Sequence(items) => {
                    for (idx, it) in items.iter().enumerate() {
                        let target_name = match it {
                            CompiledSeqItem::Rule { name, .. } => name.as_str(),
                            CompiledSeqItem::Field { item, .. } => {
                                if let CompiledSeqItem::Rule { name, .. } = item.as_ref() {
                                    name.as_str()
                                } else {
                                    continue;
                                }
                            }
                            _ => continue,
                        };
                        let mut add = BTreeSet::new();
                        if idx + 1 < items.len() {
                            collect_compiled_first(&items[idx + 1], &first_sets, &mut add);
                        } else {
                            add.extend(parent_follow.iter().copied());
                        }
                        if let Some(entry) = follow_sets.get_mut(target_name) {
                            let before = entry.len();
                            entry.extend(add);
                            if entry.len() != before {
                                fchanged = true;
                            }
                        }
                    }
                }
                CompiledRuleBody::Choice(branches) => {
                    for b in branches {
                        if let Some(entry) = follow_sets.get_mut(&b.target_rule) {
                            let before = entry.len();
                            entry.extend(parent_follow.iter().copied());
                            if entry.len() != before {
                                fchanged = true;
                            }
                        }
                    }
                }
            }
        }
    }

    // 5. SemFactTables
    let trait_impls = ir
        .trait_impls
        .iter()
        .map(|ti| CompiledTraitImpl {
            trait_name: ti.trait_name.clone(),
            node_name: ti.target_node.clone(),
            node_kind: rule_kind_by_name.get(&ti.target_node).copied().unwrap_or(0),
            methods: ti
                .methods
                .iter()
                .map(|m| (m.name.clone(), m.body_expr.clone()))
                .collect(),
        })
        .collect();
    let scope_rules = ir
        .scopes
        .iter()
        .map(|s| (s.name.clone(), s.raw_entries.join("; ")))
        .collect();
    let typing_rules = ir
        .typings
        .iter()
        .map(|t| (t.name.clone(), t.raw_entries.join("; ")))
        .collect();

    let root_rule = ir.nodes.first().map(|n| n.name.clone());

    let compiled = CompiledGrammarIr {
        language_name: language_name.clone(),
        grammar_hash_hex,
        tokens,
        token_kind_by_name,
        dfa,
        modes,
        pipelines: ir.pipelines.clone(),
        rules,
        node_schemas,
        root_rule: root_rule.clone(),
        sem_tables: CompiledSemTables {
            trait_impls,
            scope_rules,
            typing_rules,
        },
        first_sets,
        follow_sets,
    };

    // 6. 降低至 ParserLir 并执行内部健全性断言
    let lir = build_parser_lir(&compiled);
    assert_lir_well_formed(&lir).map_err(LowerError::LirVerify)?;

    Ok(LowerOutput { compiled, lir })
}

fn lower_rule_item(
    rule_name: &str,
    item: &RuleItem,
    token_kinds: &BTreeMap<String, u16>,
    literal_kinds: &BTreeMap<String, u16>,
    rule_kinds: &BTreeMap<String, u16>,
    next_list_kind: &mut u16,
    required: bool,
) -> Result<CompiledSeqItem, LowerError> {
    match item {
        RuleItem::Literal(lit) => {
            let kind = literal_kinds
                .get(lit)
                .copied()
                .ok_or_else(|| LowerError::UnknownLiteral {
                    rule: rule_name.to_string(),
                    literal: lit.clone(),
                })?;
            Ok(CompiledSeqItem::Token { kind, required })
        }
        RuleItem::TokText { kind, text } => {
            let tk = token_kinds
                .get(kind)
                .copied()
                .ok_or_else(|| LowerError::UnknownLiteral {
                    rule: rule_name.to_string(),
                    literal: kind.clone(),
                })?;
            Ok(CompiledSeqItem::TokText {
                kind: tk,
                text: text.clone(),
            })
        }
        RuleItem::TokenOrRule(name) => {
            if let Some(&tk) = token_kinds.get(name) {
                Ok(CompiledSeqItem::Token { kind: tk, required })
            } else if let Some(&rk) = rule_kinds.get(name) {
                Ok(CompiledSeqItem::Rule {
                    name: name.clone(),
                    syntax_kind: rk,
                    required,
                })
            } else {
                Err(LowerError::UnknownLiteral {
                    rule: rule_name.to_string(),
                    literal: name.clone(),
                })
            }
        }
        RuleItem::Field { name, rule } => {
            let inner = lower_rule_item(
                rule_name,
                rule,
                token_kinds,
                literal_kinds,
                rule_kinds,
                next_list_kind,
                required,
            )?;
            Ok(CompiledSeqItem::Field {
                name: name.clone(),
                item: Box::new(inner),
            })
        }
        RuleItem::Optional(inner) => Ok(CompiledSeqItem::Optional(Box::new(lower_rule_item(
            rule_name,
            inner,
            token_kinds,
            literal_kinds,
            rule_kinds,
            next_list_kind,
            false,
        )?))),
        RuleItem::RepeatZero(inner) => {
            let list_kind = *next_list_kind;
            *next_list_kind += 1;
            Ok(CompiledSeqItem::RepeatZero {
                item: Box::new(lower_rule_item(
                    rule_name,
                    inner,
                    token_kinds,
                    literal_kinds,
                    rule_kinds,
                    next_list_kind,
                    false,
                )?),
                list_kind,
            })
        }
        RuleItem::RepeatOne(inner) => {
            let list_kind = *next_list_kind;
            *next_list_kind += 1;
            Ok(CompiledSeqItem::RepeatOne {
                item: Box::new(lower_rule_item(
                    rule_name,
                    inner,
                    token_kinds,
                    literal_kinds,
                    rule_kinds,
                    next_list_kind,
                    true,
                )?),
                list_kind,
            })
        }
        RuleItem::Seq(items) => {
            let mut out = Vec::with_capacity(items.len());
            for sub in items {
                out.push(lower_rule_item(
                    rule_name,
                    sub,
                    token_kinds,
                    literal_kinds,
                    rule_kinds,
                    next_list_kind,
                    required,
                )?);
            }
            Ok(CompiledSeqItem::Seq(out))
        }
        RuleItem::Alt(items) => {
            let mut out = Vec::with_capacity(items.len());
            for sub in items {
                out.push(lower_rule_item(
                    rule_name,
                    sub,
                    token_kinds,
                    literal_kinds,
                    rule_kinds,
                    next_list_kind,
                    false,
                )?);
            }
            Ok(CompiledSeqItem::Alt(out))
        }
        other => Err(LowerError::UnknownLiteral {
            rule: rule_name.to_string(),
            literal: format!("{other:?}"),
        }),
    }
}

fn is_compiled_nullable(item: &CompiledSeqItem) -> bool {
    match item {
        CompiledSeqItem::Optional(_) | CompiledSeqItem::RepeatZero { .. } => true,
        CompiledSeqItem::Field { item, .. } => is_compiled_nullable(item),
        CompiledSeqItem::Seq(items) => items.iter().all(is_compiled_nullable),
        CompiledSeqItem::Alt(items) => items.iter().any(is_compiled_nullable),
        _ => false,
    }
}

fn collect_compiled_first(
    item: &CompiledSeqItem,
    first_sets: &BTreeMap<String, BTreeSet<u16>>,
    out: &mut BTreeSet<u16>,
) {
    match item {
        CompiledSeqItem::Token { kind, .. } | CompiledSeqItem::TokText { kind, .. } => {
            out.insert(*kind);
        }
        CompiledSeqItem::Rule { name, .. } => {
            if let Some(sub) = first_sets.get(name) {
                out.extend(sub.iter().copied());
            }
        }
        CompiledSeqItem::Field { item, .. }
        | CompiledSeqItem::Optional(item)
        | CompiledSeqItem::RepeatZero { item, .. }
        | CompiledSeqItem::RepeatOne { item, .. } => {
            collect_compiled_first(item, first_sets, out);
        }
        CompiledSeqItem::Seq(items) => {
            for sub in items {
                collect_compiled_first(sub, first_sets, out);
                if !is_compiled_nullable(sub) {
                    break;
                }
            }
        }
        CompiledSeqItem::Alt(items) => {
            for sub in items {
                collect_compiled_first(sub, first_sets, out);
            }
        }
    }
}

fn describe_field(
    item: &CompiledSeqItem,
    tokens: &[CompiledToken],
) -> (String, bool, FieldCardinality) {
    match item {
        CompiledSeqItem::Token { kind, required } => {
            let _name = tokens
                .iter()
                .find(|t| t.kind == *kind)
                .map(|t| t.name.clone())
                .unwrap_or_else(|| "SyntaxToken".into());
            (
                "SyntaxToken".to_string(),
                true,
                if *required {
                    FieldCardinality::Required
                } else {
                    FieldCardinality::Optional
                },
            )
        }
        CompiledSeqItem::TokText { .. } => {
            ("SyntaxToken".to_string(), true, FieldCardinality::Required)
        }
        CompiledSeqItem::Rule { name, required, .. } => (
            name.clone(),
            false,
            if *required {
                FieldCardinality::Required
            } else {
                FieldCardinality::Optional
            },
        ),
        CompiledSeqItem::Optional(inner) => {
            let (ty, is_tok, card) = describe_field(inner, tokens);
            if card == FieldCardinality::List {
                // 可选列表自动展平（规格 02 §3.2）
                (ty, is_tok, FieldCardinality::List)
            } else {
                (ty, is_tok, FieldCardinality::Optional)
            }
        }
        CompiledSeqItem::RepeatZero { item, .. } | CompiledSeqItem::RepeatOne { item, .. } => {
            let (ty, is_tok, _) = describe_field(item, tokens);
            (ty, is_tok, FieldCardinality::List)
        }
        CompiledSeqItem::Field { item, .. } => describe_field(item, tokens),
        CompiledSeqItem::Seq(items) => {
            if let Some(first) = items.first() {
                describe_field(first, tokens)
            } else {
                ("SyntaxToken".to_string(), true, FieldCardinality::Optional)
            }
        }
        CompiledSeqItem::Alt(items) => {
            if let Some(first) = items.first() {
                describe_field(first, tokens)
            } else {
                ("SyntaxToken".to_string(), true, FieldCardinality::Optional)
            }
        }
    }
}

fn build_parser_lir(compiled: &CompiledGrammarIr) -> LirModule {
    let mut functions = Vec::new();
    let mut strings = Vec::new();
    let mut first_sets = compiled.first_sets.clone();
    let root_name = compiled
        .root_rule
        .clone()
        .unwrap_or_else(|| "Root".to_string());
    let root_func = format!("parse_{}", to_snake_case(&root_name));

    let mut next_label = 0u32;
    for r in &compiled.rules {
        let fname = format!("parse_{}", to_snake_case(&r.name));
        let mut body = Vec::new();
        match &r.body {
            CompiledRuleBody::Sequence(items) => {
                body.push(LirStmt::StartNode {
                    kind: r.syntax_kind,
                    is_list: false,
                    ctx_hazard: 0,
                });
                let btarget = r.boundary_target.as_ref();
                for it in items {
                    let is_btarget = btarget.is_some_and(|(_, fname)| match it {
                        CompiledSeqItem::Field { name, .. } => name == fname,
                        CompiledSeqItem::Optional(inner) => {
                            matches!(inner.as_ref(), CompiledSeqItem::Field { name, .. } if name == fname)
                        }
                        _ => false,
                    });
                    if is_btarget {
                        body.push(LirStmt::BoundaryHook {
                            op: lignin_grammar_ir::BoundaryHookOp::Enter,
                            rule_id: r.syntax_kind,
                        });
                    }
                    emit_seq_item_lir(it, &mut body, &mut first_sets, &mut strings, &mut next_label);
                    if is_btarget {
                        body.push(LirStmt::BoundaryHook {
                            op: lignin_grammar_ir::BoundaryHookOp::Exit,
                            rule_id: r.syntax_kind,
                        });
                    }
                }
                body.push(LirStmt::FinishNode);
            }
            CompiledRuleBody::Choice(branches) => {
                let mut guarded = Vec::new();
                let mut arms = Vec::new();
                for b in branches {
                    let target_fn = format!("parse_{}", to_snake_case(&b.target_rule));
                    let is_tok = compiled.tokens.iter().any(|t| t.name == b.target_rule);
                    let arm_body = if is_tok {
                        vec![LirStmt::Bump {
                            expected_kind: Some(b.target_kind),
                            required: true,
                        }]
                    } else {
                        vec![LirStmt::Call {
                            func_name: target_fn,
                            args: vec![],
                        }]
                    };
                    if !b.peek.is_empty() {
                        guarded.push((b.peek.clone(), arm_body));
                    } else {
                        for &tk in &b.first_tokens {
                            if !arms.iter().any(|(k, _): &(u32, Vec<LirStmt>)| *k == tk as u32) {
                                arms.push((tk as u32, arm_body.clone()));
                            }
                        }
                    }
                }
                let mut fallback = vec![LirStmt::Switch {
                    scrutinee: LirExpr::PeekKind(0),
                    arms,
                    default: vec![LirStmt::EmitMissing],
                }];
                for (peek_pats, then_body) in guarded.into_iter().rev() {
                    let cond = build_peek_cond(
                        &peek_pats,
                        &compiled.token_kind_by_name,
                        &compiled.tokens,
                        &mut strings,
                    );
                    fallback = vec![LirStmt::If {
                        cond,
                        then_body,
                        else_body: fallback,
                    }];
                }
                body.extend(fallback);
            }
        }
        functions.push(LirFunction {
            name: fname,
            rule_kind: r.syntax_kind,
            params: Vec::new(),
            locals: vec![LirType::U32],
            ret: None,
            body,
        });
    }

    LirModule {
        language_name: compiled.language_name.clone(),
        root_func,
        state_slot_count: 0,
        stack_count: 0,
        functions,
        tables: Vec::new(),
        strings,
    }
}

fn emit_seq_item_lir(
    item: &CompiledSeqItem,
    body: &mut Vec<LirStmt>,
    first_sets: &mut BTreeMap<String, BTreeSet<u16>>,
    strings: &mut Vec<String>,
    next_label: &mut u32,
) {
    match item {
        CompiledSeqItem::Token { kind, required } => {
            body.push(LirStmt::Bump {
                expected_kind: Some(*kind),
                required: *required,
            });
        }
        CompiledSeqItem::TokText { kind, text } => {
            let sid = strings.len() as u32;
            strings.push(text.clone());
            body.push(LirStmt::If {
                cond: LirExpr::PeekTextEq {
                    lookahead: 0,
                    str_id: sid,
                },
                then_body: vec![LirStmt::Bump {
                    expected_kind: Some(*kind),
                    required: true,
                }],
                else_body: vec![LirStmt::EmitMissing],
            });
        }
        CompiledSeqItem::Rule { name, .. } => {
            body.push(LirStmt::Call {
                func_name: format!("parse_{}", to_snake_case(name)),
                args: vec![],
            });
        }
        CompiledSeqItem::Field { item, .. } => {
            emit_seq_item_lir(item, body, first_sets, strings, next_label);
        }
        CompiledSeqItem::Optional(inner) => {
            let mut f = BTreeSet::new();
            collect_compiled_first(inner, first_sets, &mut f);
            let mut then_body = Vec::new();
            emit_seq_item_lir(inner, &mut then_body, first_sets, strings, next_label);
            let arms = f.into_iter().map(|tk| (tk as u32, then_body.clone())).collect();
            body.push(LirStmt::Switch {
                scrutinee: LirExpr::PeekKind(0),
                arms,
                default: vec![LirStmt::EmitEmpty],
            });
        }
        CompiledSeqItem::RepeatZero { item, list_kind } => {
            let mut f = BTreeSet::new();
            collect_compiled_first(item, first_sets, &mut f);
            let lbl = *next_label;
            *next_label += 1;
            body.push(LirStmt::StartNode {
                kind: *list_kind,
                is_list: true,
                ctx_hazard: 0,
            });
            let mut inner_body = Vec::new();
            emit_seq_item_lir(item, &mut inner_body, first_sets, strings, next_label);
            let arms: Vec<(u32, Vec<LirStmt>)> =
                f.into_iter().map(|tk| (tk as u32, inner_body.clone())).collect();
            body.push(LirStmt::Loop {
                label: lbl,
                body: vec![LirStmt::Switch {
                    scrutinee: LirExpr::PeekKind(0),
                    arms,
                    default: vec![LirStmt::Br(lbl)],
                }],
            });
            body.push(LirStmt::FinishNode);
        }
        CompiledSeqItem::RepeatOne { item, list_kind } => {
            let mut f = BTreeSet::new();
            collect_compiled_first(item, first_sets, &mut f);
            let lbl = *next_label;
            *next_label += 1;
            body.push(LirStmt::StartNode {
                kind: *list_kind,
                is_list: true,
                ctx_hazard: 0,
            });
            emit_seq_item_lir(item, body, first_sets, strings, next_label);
            let mut inner_body = Vec::new();
            emit_seq_item_lir(item, &mut inner_body, first_sets, strings, next_label);
            let arms: Vec<(u32, Vec<LirStmt>)> =
                f.into_iter().map(|tk| (tk as u32, inner_body.clone())).collect();
            body.push(LirStmt::Loop {
                label: lbl,
                body: vec![LirStmt::Switch {
                    scrutinee: LirExpr::PeekKind(0),
                    arms,
                    default: vec![LirStmt::Br(lbl)],
                }],
            });
            body.push(LirStmt::FinishNode);
        }
        CompiledSeqItem::Seq(items) => {
            for sub in items {
                emit_seq_item_lir(sub, body, first_sets, strings, next_label);
            }
        }
        CompiledSeqItem::Alt(items) => {
            let mut arms: Vec<(u32, Vec<LirStmt>)> = Vec::new();
            for sub in items {
                let mut f = BTreeSet::new();
                collect_compiled_first(sub, first_sets, &mut f);
                let mut arm_body = Vec::new();
                emit_seq_item_lir(sub, &mut arm_body, first_sets, strings, next_label);
                for tk in f {
                    if !arms.iter().any(|(k, _)| *k == tk as u32) {
                        arms.push((tk as u32, arm_body.clone()));
                    }
                }
            }
            body.push(LirStmt::Switch {
                scrutinee: LirExpr::PeekKind(0),
                arms,
                default: vec![LirStmt::EmitMissing],
            });
        }
    }
}

fn build_peek_cond(
    pats: &[PeekPat],
    token_kind_by_name: &BTreeMap<String, u16>,
    tokens: &[CompiledToken],
    strings: &mut Vec<String>,
) -> LirExpr {
    let mut cond: Option<LirExpr> = None;
    for (i, pat) in pats.iter().enumerate() {
        let la = i as u8;
        let term = match pat {
            PeekPat::Wildcard => continue,
            PeekPat::TokenKind(name) => {
                let tk = token_kind_by_name.get(name).copied().unwrap_or(0);
                LirExpr::Cmp(
                    CmpOp::Eq,
                    Box::new(LirExpr::PeekKind(la)),
                    Box::new(LirExpr::Const32(tk as u32)),
                )
            }
            PeekPat::Literal(lit) => {
                let tk = tokens
                    .iter()
                    .find(|t| t.static_text.as_deref() == Some(lit.as_str()))
                    .map(|t| t.kind)
                    .unwrap_or(0);
                LirExpr::Cmp(
                    CmpOp::Eq,
                    Box::new(LirExpr::PeekKind(la)),
                    Box::new(LirExpr::Const32(tk as u32)),
                )
            }
            PeekPat::TokText { kind, text } => {
                let tk = token_kind_by_name.get(kind).copied().unwrap_or(0);
                let sid = strings.len() as u32;
                strings.push(text.clone());
                LirExpr::Alu(
                    AluOp::And,
                    Box::new(LirExpr::Cmp(
                        CmpOp::Eq,
                        Box::new(LirExpr::PeekKind(la)),
                        Box::new(LirExpr::Const32(tk as u32)),
                    )),
                    Box::new(LirExpr::PeekTextEq {
                        lookahead: la,
                        str_id: sid,
                    }),
                )
            }
        };
        cond = Some(match cond {
            None => term,
            Some(prev) => LirExpr::Alu(AluOp::And, Box::new(prev), Box::new(term)),
        });
    }
    cond.unwrap_or(LirExpr::Const32(1))
}

fn guess_trivia_kind(name: &str) -> u8 {
    let upper = name.to_ascii_uppercase();
    if upper.contains("COMMENT") {
        if upper.contains("BLOCK") {
            3 // TriviaKind::BlockComment
        } else {
            2 // TriviaKind::LineComment
        }
    } else if upper.contains("NEWLINE") || upper.contains("NL") {
        1 // TriviaKind::Newline
    } else {
        0 // TriviaKind::Space
    }
}

pub fn to_snake_case(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    for (i, ch) in s.chars().enumerate() {
        if ch == '-' {
            out.push('_');
        } else if ch.is_ascii_uppercase() {
            if i > 0 && !out.ends_with('_') {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}
