//! Lowers `SurfaceGrammarIr` to a compiled grammar, parser LIR and semantic fact tables.

use std::collections::{BTreeMap, BTreeSet};

use lignin_grammar_ir::{
    AluOp, BoundaryMode, ChoiceBranchKind, CmpOp, CompiledAsi, CompiledBranch, CompiledCtxParam,
    CompiledGrammarIr, CompiledLayoutBlock, CompiledNodeField, CompiledNodeSchema,
    CompiledPrattPrec, CompiledRule, CompiledRuleBody, CompiledRuleKind, CompiledSeqItem,
    CompiledToken, CompiledValidateLhs, FieldCardinality, LayoutRuleKind, LexModeAction, LirExpr,
    LirFunction, LirLayoutRule, LirMisalignPolicy, LirModule, LirStmt, LirType, MisalignKind,
    PeekPat, PeekQuery, PrattFixity, RecoveryAction, RuleItem, SurfaceGrammarIr, TemplateForm,
    TokenPattern, assert_lir_well_formed,
};
use sha2::{Digest, Sha256};
use thiserror::Error;

mod fields;
mod highlight;
mod peg;
use lignin_base::peg::Action;
mod semantics;

use crate::regex_dfa::{DfaBuilder, lower_delimited};
use crate::validate::{ValidationError, validate_surface_grammar};

#[derive(Clone, Debug, Error)]
pub enum LowerError {
    #[error("template recursion in {0}: expansion depth exceeds 64")]
    TemplateRecursion(String),
    #[error("invalid PEG predicate: {0}")]
    Predicate(String),
    #[error("validation failed: {}", lignin_base::diag::format_errors(.0))]
    Validation(Vec<ValidationError>),
    #[error("invalid semantic rule: {0}")]
    Semantic(String),
    #[error("invalid highlight: {0}")]
    Highlight(String),
    #[error("invalid :min-bp for rule `{0}`")]
    BindingPower(String),
    #[error("invalid cover grammar: {0}")]
    Cover(String),
    #[error(
        "invalid @reparse-list {node}.{field}: expected a direct repetition of a rule, optionally preceded by a separator token"
    )]
    ReparseList { node: String, field: String },
    #[error("unresolved grammar import `{0}`")]
    UnresolvedImport(String),
    #[error("regex error for token `{token}`: {message}")]
    Regex { token: String, message: String },
    #[error("lexer mode `{mode}`: {message}")]
    Lexer { mode: String, message: String },
    #[error("unknown literal `{literal}` in rule `{rule}` (must match a declared static token)")]
    UnknownLiteral { rule: String, literal: String },
    #[error("LIR verification failed: {}", lignin_base::diag::format_errors(.0))]
    LirVerify(Vec<lignin_grammar_ir::LirVerifyError>),
}

pub struct LowerOutput {
    pub compiled: CompiledGrammarIr,
    pub lir: LirModule,
}

fn allocate_kind(next: &mut u16) -> Result<u16, LowerError> {
    if *next >= lignin_base::FIRST_RESERVED_KIND {
        return Err(LowerError::Validation(vec![ValidationError::Capacity(
            "12-bit syntax kind",
        )]));
    }
    let kind = *next;
    *next += 1;
    Ok(kind)
}

pub fn lower_grammar(
    source_bytes: &[u8],
    ir: &SurfaceGrammarIr,
) -> Result<LowerOutput, LowerError> {
    if let Some(base) = &ir.base {
        return Err(LowerError::UnresolvedImport(base.path.clone()));
    }
    if let Some(i) = ir.imports.first() {
        return Err(LowerError::UnresolvedImport(i.path.clone()));
    }
    validate_surface_grammar(ir).map_err(LowerError::Validation)?;

    let mut hasher = Sha256::new();
    hasher.update(source_bytes);
    let grammar_hash_hex = format!("{:x}", hasher.finalize());

    let language_name = ir.name.clone().unwrap_or_else(|| "unknown".to_string());

    // Assign up to eight global `:ctx` bits in sorted order for reproducible masks.
    let mut ctx_names: BTreeSet<String> = BTreeSet::new();
    for n in &ir.nodes {
        for cp in &n.ctx_params {
            ctx_names.insert(cp.name.clone());
        }
    }
    for c in &ir.choices {
        for cp in &c.ctx_params {
            ctx_names.insert(cp.name.clone());
        }
    }
    for p in &ir.pratts {
        for cp in &p.ctx_params {
            ctx_names.insert(cp.name.clone());
        }
    }
    let ctx_bit_by_name: BTreeMap<String, u8> = ctx_names
        .into_iter()
        .enumerate()
        .map(|(i, n)| (n, i as u8))
        .collect();

    // Token kinds start at 1. Kind 0 represents EOF or an empty slot.
    let mut tokens = Vec::new();
    let mut token_kind_by_name: BTreeMap<String, u16> = BTreeMap::new();
    let mut literal_to_kind: BTreeMap<String, u16> = BTreeMap::new();
    let mut next_kind = 1u16;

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

        let trivia_kind = tf.trivia_kind.map_or(0, |k| k as u8);
        let static_text = if let TokenPattern::Literal(lit) = &tf.pattern {
            literal_to_kind.entry(lit.clone()).or_insert(kind);
            Some(lit.clone())
        } else {
            None
        };
        tokens.push(CompiledToken {
            kind,
            name: tf.name.clone(),
            is_trivia: tf.trivia_kind.is_some(),
            is_virtual: false,
            trivia_kind,
            has_newline: tf.newline,
            newline_if_contains: tf.newline_if_contains.clone(),
            static_text,
        });
    }

    // Assign virtual token kinds without adding them to the Stage 1 DFA.
    let mut virtual_tokens = Vec::new();
    for lex in &ir.lexers {
        for vname in &lex.virtual_tokens {
            if token_kind_by_name.contains_key(vname) {
                continue;
            }
            let kind = next_kind;
            next_kind += 1;
            token_kind_by_name.insert(vname.clone(), kind);
            virtual_tokens.push((vname.clone(), kind));
            tokens.push(CompiledToken {
                kind,
                name: vname.clone(),
                is_trivia: false,
                is_virtual: true,
                trivia_kind: 0,
                has_newline: false,
                newline_if_contains: None,
                static_text: None,
            });
        }
    }

    let modes = compile_modes(ir, &token_kind_by_name)?;
    let mode_id_by_name = modes.iter().map(|m| (m.name.clone(), m.id)).collect();

    // Compile the top-level automatic semicolon insertion rule, as used by Go.
    let asi = ir.asi.as_ref().map(|a| CompiledAsi {
        token_kind: token_kind_by_name[&a.token],
        triggers: a.triggers.iter().map(|t| token_kind_by_name[t]).collect(),
    });

    // Index parameterized templates for conditional expansion with `when-ct`.
    let template_map: BTreeMap<&str, &TemplateForm> =
        ir.templates.iter().map(|t| (t.name.as_str(), t)).collect();

    // Start node, choice, Pratt and operator kinds at 512 to keep them distinct from tokens.
    let mut rule_kind_by_name: BTreeMap<String, u16> = BTreeMap::new();
    let mut next_rule_kind = lignin_base::FIRST_RULE_KIND;
    for n in &ir.nodes {
        rule_kind_by_name.insert(n.name.clone(), next_rule_kind);
        next_rule_kind += 1;
    }
    for c in &ir.choices {
        rule_kind_by_name.insert(c.name.clone(), next_rule_kind);
        next_rule_kind += 1;
    }
    for p in &ir.pratts {
        rule_kind_by_name.insert(p.name.clone(), next_rule_kind);
        next_rule_kind += 1;
        for prec in &p.precs {
            if !prec.op_name.is_empty() && !rule_kind_by_name.contains_key(&prec.op_name) {
                rule_kind_by_name.insert(prec.op_name.clone(), next_rule_kind);
                next_rule_kind += 1;
            }
        }
    }
    let mut next_aux_kind = next_rule_kind;
    let params: peg::Params<'_> = ir
        .nodes
        .iter()
        .map(|n| (&n.name, &n.param))
        .chain(ir.choices.iter().map(|c| (&c.name, &c.param)))
        .chain(ir.pratts.iter().map(|p| (&p.name, &p.param)))
        .filter_map(|(name, param)| Some((name.as_str(), param.as_ref()?)))
        .collect();
    for entry in ir
        .nodes
        .first()
        .map(|n| &n.name)
        .into_iter()
        .chain(&ir.rewrite_entries)
    {
        if params.contains_key(entry.as_str()) {
            return Err(LowerError::Predicate(format!(
                "entry {entry} requires an argument"
            )));
        }
    }

    // Nodes guarded by `(not <ctx_flag>)` contribute that bit to `NodeHeader::ctx_hazard_mask`.
    let mut node_ctx_hazards: BTreeMap<String, u8> = BTreeMap::new();
    for c in &ir.choices {
        for b in &c.branches {
            if let ChoiceBranchKind::Guard {
                ctx_cond: Some(cond),
                ..
            } = &b.kind
                && let RuleItem::TokenOrRule(target) = &b.item
            {
                mark_ctx_hazard(cond, target, &ctx_bit_by_name, &mut node_ctx_hazards);
            }
        }
    }
    for p in &ir.pratts {
        for a in &p.atoms {
            if let ChoiceBranchKind::Guard {
                ctx_cond: Some(cond),
                ..
            } = &a.kind
                && let RuleItem::TokenOrRule(target) = &a.item
            {
                mark_ctx_hazard(cond, target, &ctx_bit_by_name, &mut node_ctx_hazards);
            }
        }
    }

    // Lower rule bodies and build the AST schema.
    let mut rules = Vec::new();
    let mut node_schemas = Vec::new();
    let mut reparse_lists = BTreeMap::new();

    for n in &ir.nodes {
        let sk = rule_kind_by_name[&n.name];
        let mut seq_items = Vec::new();
        let mut fields = Vec::new();
        let layout_slots = usize::from(n.layout_block.is_some());
        let mut is_ctx_reset = false;

        let mut cut_after = None;
        for (index, it) in n.items.iter().enumerate() {
            let compiled_item = lower_rule_item(
                &n.name,
                it,
                &token_kind_by_name,
                &literal_to_kind,
                &rule_kind_by_name,
                &params,
                &mode_id_by_name,
                &ctx_bit_by_name,
                &template_map,
                &mut next_aux_kind,
                true,
                0,
            )?;
            if item_resets_ctx(&compiled_item) {
                is_ctx_reset = true;
            }
            append_slots(&mut seq_items, compiled_item);
            if n.cut_after == Some(index + 1) {
                cut_after = Some(seq_items.len());
            }
        }
        for (index, item) in seq_items.iter().enumerate() {
            collect_schema_fields(item, layout_slots + index, &tokens, &mut fields);
        }

        if let Some(field) = &n.reparse_list {
            let invalid = || LowerError::ReparseList {
                node: n.name.clone(),
                field: field.clone(),
            };
            let mut candidates = seq_items.iter().filter_map(|it| match it {
                CompiledSeqItem::Field { name, item } if name == field => Some(item.as_ref()),
                _ => None,
            });
            let Some(CompiledSeqItem::RepeatZero { item, list_kind }) = candidates.next() else {
                return Err(invalid());
            };
            if candidates.next().is_some()
                || n.boundary.is_some()
                || n.layout_block.is_some()
                || n.covers
                    .iter()
                    .any(|c| c.first().map(String::as_str) != Some("matching"))
            {
                return Err(invalid());
            }
            let width = match item.as_ref() {
                CompiledSeqItem::Rule { .. } => 1,
                CompiledSeqItem::Seq(items)
                    if matches!(
                        items.as_slice(),
                        [CompiledSeqItem::Token { .. }, CompiledSeqItem::Rule { .. }]
                    ) =>
                {
                    2
                }
                _ => return Err(invalid()),
            };
            reparse_lists.insert(*list_kind, width);
        }

        let recover_until = n
            .recover
            .as_ref()
            .map(|r| r.until.iter().map(|t| token_kind_by_name[t]).collect())
            .unwrap_or_default();
        let recover_consume = n.recover.as_ref().is_some_and(|r| r.consume);

        let boundary_target = n
            .boundary
            .as_ref()
            .map(|b| (matches!(b.mode, BoundaryMode::Erased), b.target.clone()));
        let boundary_anchor = n
            .boundary
            .as_ref()
            .map(|b| b.anchor.clone())
            .unwrap_or_default();

        let layout_block = n.layout_block.as_ref().map(|lb| CompiledLayoutBlock {
            metric: lb.metric,
            rule: lb.rule,
            close_on: lb.close_on.iter().map(|t| token_kind_by_name[t]).collect(),
            open_kind: token_kind_by_name[&lb.open],
            close_kind: token_kind_by_name[&lb.close],
            on_misalign: lb.on_misalign,
        });

        let ctx_params = lower_ctx_params(&n.ctx_params, &ctx_bit_by_name);
        let validate_lhs = if let Some(v) = &n.validate_lhs {
            let invalid =
                |msg: String| LowerError::Cover(format!("{}: @validate-lhs {msg}", n.name));
            let field = fields
                .iter()
                .find(|f| f.name == v.field || f.rust_name == v.field)
                .ok_or_else(|| invalid(format!("unknown field {}", v.field)))?;
            if field.is_token || v.allowed.is_empty() {
                return Err(invalid(
                    "requires a node field and at least one allowed kind".into(),
                ));
            }
            let kinds = |names: &[String]| {
                names
                    .iter()
                    .map(|name| {
                        rule_kind_by_name
                            .get(name)
                            .copied()
                            .ok_or_else(|| invalid(format!("unknown rule {name}")))
                    })
                    .collect::<Result<Vec<_>, _>>()
            };
            Some(CompiledValidateLhs {
                field_slot: field.slot_index,
                allowed_kinds: kinds(&v.allowed)?,
                nested_kinds: kinds(&v.nested)?,
            })
        } else {
            None
        };

        let ctx_hazard_mask = node_ctx_hazards.get(&n.name).copied().unwrap_or(0);

        rules.push(CompiledRule {
            param: n.param.clone(),
            cut_after,
            symbol_scope: n.symbol_scope,
            name: n.name.clone(),
            kind: CompiledRuleKind::Node,
            syntax_kind: sk,
            is_list: false,
            recover_until,
            recover_consume,
            boundary_target,
            boundary_anchor,
            layout_block,
            contributes_interface: n.contributes_interface,
            binding_power: n.binding_power,
            ctx_params,
            validate_lhs,
            cover_tables: Vec::new(),
            retry: None,
            is_ctx_reset,
            ctx_hazard_mask,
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
            let (target_rule, target_kind, is_token) = resolve_branch_target(
                &c.name,
                &b.item,
                &token_kind_by_name,
                &literal_to_kind,
                &rule_kind_by_name,
                &tokens,
            )?;
            let (peek, ctx_cond) = match &b.kind {
                ChoiceBranchKind::Guard { peek, ctx_cond } => (peek.clone(), ctx_cond.clone()),
                _ => (Vec::new(), None),
            };
            let is_try = matches!(b.kind, ChoiceBranchKind::Try);
            let mut first_tokens = BTreeSet::new();
            if is_token {
                first_tokens.insert(target_kind);
            }
            if !variants.contains(&target_rule) {
                variants.push(target_rule.clone());
            }
            branches.push(CompiledBranch {
                argument: peg::parser_argument(&params, &c.name, &target_rule, &b.item)?,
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
            .map(|r| r.until.iter().map(|t| token_kind_by_name[t]).collect())
            .unwrap_or_default();
        let recover_consume = c.recover.as_ref().is_some_and(|r| r.consume);
        let ctx_params = lower_ctx_params(&c.ctx_params, &ctx_bit_by_name);

        rules.push(CompiledRule {
            param: c.param.clone(),
            cut_after: None,
            symbol_scope: false,
            name: c.name.clone(),
            kind: CompiledRuleKind::Choice,
            syntax_kind: sk,
            is_list: false,
            recover_until,
            recover_consume,
            boundary_target: None,
            boundary_anchor: Vec::new(),
            layout_block: None,
            contributes_interface: false,
            binding_power: None,
            ctx_params,
            validate_lhs: None,
            cover_tables: Vec::new(),
            retry: None,
            is_ctx_reset: false,
            ctx_hazard_mask: 0,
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

    // Each Pratt rule produces an expression enum, operator node structs and a precedence loop.
    let existing_node_names: BTreeSet<&str> = ir.nodes.iter().map(|n| n.name.as_str()).collect();
    for p in &ir.pratts {
        let sk = rule_kind_by_name[&p.name];
        let mut atoms = Vec::new();
        let mut variants = Vec::new();

        for a in &p.atoms {
            let (target_rule, target_kind, is_token) = resolve_branch_target(
                &p.name,
                &a.item,
                &token_kind_by_name,
                &literal_to_kind,
                &rule_kind_by_name,
                &tokens,
            )?;
            let (peek, ctx_cond) = match &a.kind {
                ChoiceBranchKind::Guard { peek, ctx_cond } => (peek.clone(), ctx_cond.clone()),
                _ => (Vec::new(), None),
            };
            let is_try = matches!(a.kind, ChoiceBranchKind::Try);
            let mut first_tokens = BTreeSet::new();
            if is_token {
                first_tokens.insert(target_kind);
            }
            if !variants.contains(&target_rule) {
                variants.push(target_rule.clone());
            }
            atoms.push(CompiledBranch {
                argument: peg::parser_argument(&params, &p.name, &target_rule, &a.item)?,
                peek,
                ctx_cond,
                target_rule,
                target_kind,
                first_tokens,
                is_try,
            });
        }

        let mut compiled_precs = Vec::new();
        for pr in &p.precs {
            // A chain accepts successive comparisons, but a nested comparison
            // in either operand has to retain its own grouping.
            let chain = pr.assoc.as_deref() == Some("chain");
            let fixity = match (pr.fixity.as_str(), pr.assoc.as_deref()) {
                ("prefix", _) => PrattFixity::Prefix,
                ("postfix", _) => PrattFixity::Postfix,
                (_, Some("right")) => PrattFixity::InfixRight,
                (_, Some("none")) => PrattFixity::InfixNone,
                _ => PrattFixity::InfixLeft,
            };
            let op_kind = rule_kind_by_name.get(&pr.op_name).copied().unwrap_or(sk);
            let mut op_tokens = Vec::new();
            for tok in &pr.tokens {
                if let Some(&tk) = literal_to_kind
                    .get(tok)
                    .or_else(|| token_kind_by_name.get(tok))
                {
                    op_tokens.push(tk);
                } else {
                    return Err(LowerError::UnknownLiteral {
                        rule: p.name.clone(),
                        literal: tok.clone(),
                    });
                }
            }
            let postfix_rule = if let Some(suffix) = &pr.suffix {
                if !existing_node_names.contains(suffix.as_str()) {
                    return Err(LowerError::UnknownLiteral {
                        rule: p.name.clone(),
                        literal: suffix.clone(),
                    });
                }
                Some(suffix.clone())
            } else if fixity == PrattFixity::Postfix
                && op_tokens.is_empty()
                && existing_node_names.contains(pr.op_name.as_str())
            {
                Some(pr.op_name.clone())
            } else {
                None
            };

            if let Some(name) = &postfix_rule
                && params.contains_key(name.as_str())
            {
                return Err(LowerError::Predicate(format!(
                    "postfix rule {name} requires an argument"
                )));
            }
            if !pr.op_name.is_empty() && !variants.contains(&pr.op_name) {
                variants.push(pr.op_name.clone());
            }
            // Synthesize operator AST struct if not already declared as a `(node ...)`
            if !pr.op_name.is_empty()
                && !existing_node_names.contains(pr.op_name.as_str())
                && !node_schemas.iter().any(|s| s.name == pr.op_name)
            {
                let op_fields = match fixity {
                    PrattFixity::Prefix => vec![
                        CompiledNodeField {
                            name: "op".into(),
                            rust_name: "op".into(),
                            slot_index: 0,
                            sub_slot_index: None,
                            type_name: "SyntaxToken".into(),
                            is_token: true,
                            cardinality: FieldCardinality::Required,
                            min_bp: 0,
                            ctx_mask: 0,
                        },
                        CompiledNodeField {
                            name: "rhs".into(),
                            rust_name: "rhs".into(),
                            slot_index: 1,
                            sub_slot_index: None,
                            type_name: p.name.clone(),
                            is_token: false,
                            cardinality: FieldCardinality::Required,
                            min_bp: pr.bp,
                            ctx_mask: 0,
                        },
                    ],
                    PrattFixity::Postfix => vec![
                        CompiledNodeField {
                            name: "lhs".into(),
                            rust_name: "lhs".into(),
                            slot_index: 0,
                            sub_slot_index: None,
                            type_name: p.name.clone(),
                            is_token: false,
                            cardinality: FieldCardinality::Required,
                            min_bp: pr.bp.saturating_add(u32::from(
                                chain || pr.assoc.as_deref() == Some("right"),
                            )),
                            ctx_mask: 0,
                        },
                        CompiledNodeField {
                            name: "op".into(),
                            rust_name: "op".into(),
                            slot_index: 1,
                            sub_slot_index: None,
                            type_name: postfix_rule.clone().unwrap_or_else(|| "SyntaxToken".into()),
                            is_token: postfix_rule.is_none(),
                            cardinality: FieldCardinality::Required,
                            min_bp: 0,
                            ctx_mask: 0,
                        },
                    ],
                    PrattFixity::InfixLeft | PrattFixity::InfixRight | PrattFixity::InfixNone => {
                        vec![
                            CompiledNodeField {
                                name: "lhs".into(),
                                rust_name: "lhs".into(),
                                slot_index: 0,
                                sub_slot_index: None,
                                type_name: p.name.clone(),
                                is_token: false,
                                cardinality: FieldCardinality::Required,
                                min_bp: pr.bp.saturating_add(u32::from(
                                    chain || fixity != PrattFixity::InfixLeft,
                                )),
                                ctx_mask: 0,
                            },
                            CompiledNodeField {
                                name: "op".into(),
                                rust_name: "op".into(),
                                slot_index: 1,
                                sub_slot_index: None,
                                type_name: "SyntaxToken".into(),
                                is_token: true,
                                cardinality: FieldCardinality::Required,
                                min_bp: 0,
                                ctx_mask: 0,
                            },
                            CompiledNodeField {
                                name: "rhs".into(),
                                rust_name: "rhs".into(),
                                slot_index: 2,
                                sub_slot_index: None,
                                type_name: p.name.clone(),
                                is_token: false,
                                cardinality: FieldCardinality::Required,
                                min_bp: pr
                                    .bp
                                    .saturating_add(u32::from(fixity != PrattFixity::InfixRight)),
                                ctx_mask: 0,
                            },
                        ]
                    }
                };
                node_schemas.push(CompiledNodeSchema {
                    name: pr.op_name.clone(),
                    syntax_kind: op_kind,
                    is_choice: false,
                    fields: op_fields,
                    variants: Vec::new(),
                });
            }

            compiled_precs.push(CompiledPrattPrec {
                unless_bit: pr.unless.as_ref().map(|name| ctx_bit_by_name[name]),
                when: pr.when.clone(),
                fixity,
                bp: pr.bp,
                op_name: pr.op_name.clone(),
                op_kind,
                tokens: op_tokens,
                postfix_rule,
            });
        }

        let ctx_params = lower_ctx_params(&p.ctx_params, &ctx_bit_by_name);
        rules.push(CompiledRule {
            param: p.param.clone(),
            cut_after: None,
            symbol_scope: false,
            name: p.name.clone(),
            kind: CompiledRuleKind::Pratt,
            syntax_kind: sk,
            is_list: false,
            recover_until: Vec::new(),
            recover_consume: false,
            boundary_target: None,
            boundary_anchor: Vec::new(),
            layout_block: None,
            contributes_interface: false,
            binding_power: None,
            ctx_params,
            validate_lhs: None,
            cover_tables: Vec::new(),
            retry: None,
            is_ctx_reset: false,
            ctx_hazard_mask: 0,
            body: CompiledRuleBody::Pratt {
                line_continuation: p
                    .line_continuation
                    .as_ref()
                    .map(|name| ctx_bit_by_name[name]),
                atoms,
                precs: compiled_precs,
            },
        });

        node_schemas.push(CompiledNodeSchema {
            name: p.name.clone(),
            syntax_kind: sk,
            is_choice: true,
            fields: Vec::new(),
            variants,
        });
    }

    fields::normalize(
        &mut rules,
        &mut node_schemas,
        &mut next_aux_kind,
        &mut rule_kind_by_name,
        &tokens,
    )?;
    lower_covers(
        ir,
        &mut rules,
        &mut node_schemas,
        &mut next_aux_kind,
        &mut rule_kind_by_name,
        &tokens,
    )?;
    for r in &rules {
        if let Some(retry) = &r.retry
            && params.contains_key(retry.target.as_str())
        {
            return Err(LowerError::Predicate(format!(
                "retry rule {} requires an argument",
                retry.target
            )));
        }
    }
    let mut nullable_rules = BTreeSet::new();
    loop {
        let before = nullable_rules.len();
        for r in &rules {
            let nullable = match &r.body {
                CompiledRuleBody::Sequence(items) => items
                    .iter()
                    .all(|i| is_compiled_nullable(i, &nullable_rules)),
                CompiledRuleBody::Choice(branches)
                | CompiledRuleBody::Pratt {
                    atoms: branches, ..
                } => branches
                    .iter()
                    .any(|b| nullable_rules.contains(&b.target_rule)),
            };
            if nullable {
                nullable_rules.insert(r.name.clone());
            }
        }
        if before == nullable_rules.len() {
            break;
        }
    }

    // Compute FIRST sets to a fixed point using ordered maps and sets for reproducibility.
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
                        collect_compiled_first(it, &first_sets, &nullable_rules, &mut add);
                        if !is_compiled_nullable(it, &nullable_rules) {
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
                CompiledRuleBody::Pratt { atoms, precs, .. } => {
                    for a in atoms {
                        if token_kind_by_name.contains_key(&a.target_rule) {
                            add.insert(a.target_kind);
                        } else if let Some(sub) = first_sets.get(&a.target_rule) {
                            add.extend(sub.iter().copied());
                        }
                    }
                    for pr in precs {
                        if pr.fixity == PrattFixity::Prefix {
                            add.extend(pr.tokens.iter().copied());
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

    // Populate `first_tokens` for choice branches and Pratt atoms.
    for r in &mut rules {
        match &mut r.body {
            CompiledRuleBody::Choice(branches) => {
                for b in branches {
                    if !token_kind_by_name.contains_key(&b.target_rule)
                        && let Some(sub) = first_sets.get(&b.target_rule)
                    {
                        b.first_tokens = sub.clone();
                    }
                }
            }
            CompiledRuleBody::Pratt { atoms, .. } => {
                for a in atoms {
                    if !token_kind_by_name.contains_key(&a.target_rule)
                        && let Some(sub) = first_sets.get(&a.target_rule)
                    {
                        a.first_tokens = sub.clone();
                    }
                }
            }
            CompiledRuleBody::Sequence(_) => {}
        }
    }

    // Propagate FOLLOW sets through nullable suffixes and nested combinators to a fixed point.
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
                    if propagate_follow_seq(
                        items,
                        &parent_follow,
                        &first_sets,
                        &nullable_rules,
                        &mut follow_sets,
                    ) {
                        fchanged = true;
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
                CompiledRuleBody::Pratt { atoms, precs, .. } => {
                    let mut pratt_follow = parent_follow.clone();
                    for pr in precs {
                        if pr.fixity != PrattFixity::Prefix {
                            pratt_follow.extend(pr.tokens.iter().copied());
                            if let Some(pr_rule) = &pr.postfix_rule
                                && let Some(f) = first_sets.get(pr_rule)
                            {
                                pratt_follow.extend(f.iter().copied());
                            }
                        }
                    }
                    for a in atoms {
                        if let Some(entry) = follow_sets.get_mut(&a.target_rule) {
                            let before = entry.len();
                            entry.extend(pratt_follow.iter().copied());
                            if entry.len() != before {
                                fchanged = true;
                            }
                        }
                    }
                }
            }
        }
    }

    validate_alternatives(&rules, &first_sets, &nullable_rules, &follow_sets)?;
    let sem_tables = semantics::lower(ir, &node_schemas)?;

    let root_rule = ir.nodes.first().map(|n| n.name.clone());

    let predicates = peg::compile(
        &ir.predicates,
        &token_kind_by_name,
        &literal_to_kind,
        &rule_kind_by_name,
    )?;
    let compiled = CompiledGrammarIr {
        highlights: highlight::lower(&ir.highlights, &token_kind_by_name, &node_schemas)?,
        predicates,
        language_name: language_name.clone(),
        grammar_hash_hex,
        tokens,
        virtual_tokens,
        recovery_delimiters: ir
            .recovery_delimiters
            .iter()
            .map(|(a, b)| (token_kind_by_name[a], token_kind_by_name[b]))
            .collect(),
        token_kind_by_name,
        modes,
        mode_id_by_name,
        asi,
        rules,
        node_schemas,
        root_rule: root_rule.clone(),
        reparse_lists,
        rewrite_entries: ir
            .rewrite_entries
            .iter()
            .map(|name| rule_kind_by_name[name])
            .collect(),
        sem_tables,
        nullable_rules,
        first_sets,
        follow_sets,
    };

    // Lower to parser LIR and verify the result, including `U32` and `U64` type consistency.
    let lir = build_parser_lir(&compiled, &ctx_bit_by_name)?;
    assert_lir_well_formed(&lir).map_err(LowerError::LirVerify)?;

    Ok(LowerOutput { compiled, lir })
}

/// Build only the reachable mode tables. Unioning all modes also combines
/// mutually exclusive regexes and can cause a large subset construction.
fn compile_modes(
    ir: &SurfaceGrammarIr,
    kinds: &BTreeMap<String, u16>,
) -> Result<Vec<lignin_grammar_ir::CompiledMode>, LowerError> {
    let mut names = Vec::new();
    let mut by_name = BTreeMap::<&str, Vec<_>>::new();
    for lexer in &ir.lexers {
        for mode in &lexer.modes {
            let entries = by_name.entry(&mode.name).or_default();
            if entries.is_empty() {
                names.push(mode.name.as_str());
            }
            entries.push((lexer, mode));
        }
    }
    // A grammar with just global trivia (or no tokens) still has mode zero.
    if names.is_empty() {
        names.push("default");
    }
    let mut modes = Vec::with_capacity(names.len());
    for name in names {
        let mut builder = DfaBuilder::new();
        let mut token_kinds = Vec::new();
        let mut delimited = Vec::new();
        // Token kinds are dense and start at one. Only the first definition
        // of a kind in the inheritance chain contributes to this mode.
        let mut seen = vec![false; kinds.len() + 1];
        let mut add = |t: &lignin_grammar_ir::TokenForm| -> Result<(), LowerError> {
            let kind = kinds[&t.name];
            if seen[kind as usize] {
                return Ok(());
            }
            seen[kind as usize] = true;
            let priority = token_kinds.len();
            match &t.pattern {
                TokenPattern::Literal(text) => builder.add_literal(text, priority, kind),
                TokenPattern::Regex(rx) => {
                    builder
                        .add_regex(rx, priority, kind)
                        .map_err(|message| LowerError::Regex {
                            token: t.name.clone(),
                            message,
                        })?
                }
                TokenPattern::Delimited {
                    open,
                    close,
                    nested,
                } => {
                    delimited.push((
                        kind,
                        lower_delimited(open, close, *nested).map_err(|message| {
                            LowerError::Regex {
                                token: t.name.clone(),
                                message,
                            }
                        })?,
                    ));
                }
            }
            token_kinds.push(kind);
            Ok(())
        };

        // Global trivia, then the child mode, then its ancestors. Validation
        // rejects missing parents and inheritance cycles before lowering.
        if by_name.is_empty() {
            for lexer in &ir.lexers {
                for t in &lexer.trivia {
                    add(t)?;
                }
            }
        } else {
            for (lexer, _) in &by_name[name] {
                for t in &lexer.trivia {
                    add(t)?;
                }
            }
        }
        let parent = |mode: &str| {
            by_name
                .get(mode)?
                .iter()
                .rev()
                .find_map(|(_, m)| m.extends.as_deref())
        };
        let mut current = Some(name);
        while let Some(mode) = current
            && let Some(entries) = by_name.get(mode)
        {
            for (_, m) in entries {
                for t in m.trivia.iter().chain(&m.tokens) {
                    add(t)?;
                }
            }
            current = parent(mode);
        }
        modes.push(lignin_grammar_ir::CompiledMode {
            id: modes.len() as u16,
            name: name.to_owned(),
            extends: parent(name).map(str::to_owned),
            dfa: builder.build().map_err(|message| LowerError::Lexer {
                mode: name.to_owned(),
                message,
            })?,
            token_kinds,
            delimited,
        });
    }
    Ok(modes)
}

fn lower_ctx_params(
    params: &[lignin_grammar_ir::CtxParam],
    ctx_bit_by_name: &BTreeMap<String, u8>,
) -> Vec<CompiledCtxParam> {
    params
        .iter()
        .filter_map(|p| {
            let &bit = ctx_bit_by_name.get(&p.name)?;
            Some(CompiledCtxParam {
                name: p.name.clone(),
                bit,
                default: p.default == "true",
            })
        })
        .collect()
}

fn mark_ctx_hazard(
    cond: &str,
    target_node: &str,
    ctx_bit_by_name: &BTreeMap<String, u8>,
    out: &mut BTreeMap<String, u8>,
) {
    fn inspect(cond: &str, negated: bool, bits: &BTreeMap<String, u8>) -> u8 {
        let cond = cond.trim();
        let inner = cond
            .strip_prefix('(')
            .and_then(|s| s.strip_suffix(')'))
            .unwrap_or(cond);
        match split_top_sexpr_args(inner).as_slice() {
            ["not", arg] => inspect(arg, !negated, bits),
            ["and" | "or", args @ ..] => args
                .iter()
                .fold(0, |mask, arg| mask | inspect(arg, negated, bits)),
            [name] if negated => bits.get(*name).map_or(0, |bit| 1 << bit),
            _ => 0,
        }
    }
    *out.entry(target_node.to_string()).or_default() |= inspect(cond, false, ctx_bit_by_name);
}

fn item_resets_ctx(item: &CompiledSeqItem) -> bool {
    match item {
        CompiledSeqItem::CallWithCtx { ctx_overrides, .. } => {
            ctx_overrides.iter().any(|&(_, val)| !val)
        }
        CompiledSeqItem::Field { item, .. }
        | CompiledSeqItem::Optional(item)
        | CompiledSeqItem::RepeatZero { item, .. }
        | CompiledSeqItem::RepeatOne { item, .. }
        | CompiledSeqItem::Guard { item, .. } => item_resets_ctx(item),
        CompiledSeqItem::Seq(items)
        | CompiledSeqItem::Alt(items)
        | CompiledSeqItem::WithLexMode { items, .. }
        | CompiledSeqItem::OptionalGroup { items, .. } => items.iter().any(item_resets_ctx),
        _ => false,
    }
}

fn field_min_bp(item: &CompiledSeqItem) -> u32 {
    match item {
        CompiledSeqItem::CallWithCtx { min_bp, .. } => min_bp.unwrap_or(0),
        CompiledSeqItem::Optional(inner) | CompiledSeqItem::Guard { item: inner, .. } => {
            field_min_bp(inner)
        }
        _ => 0,
    }
}

/// An unwrapped sequence (including a multi-item template expansion) emits
/// its children directly into the parent. Keep schema indices and cuts in
/// sync with the emitted slots. Fields, groups and lists retain their owner.
fn append_slots(slots: &mut Vec<CompiledSeqItem>, item: CompiledSeqItem) {
    if let CompiledSeqItem::Seq(children) = item {
        for child in children {
            append_slots(slots, child);
        }
    } else {
        slots.push(item);
    }
}

fn collect_schema_fields(
    item: &CompiledSeqItem,
    slot_index: usize,
    tokens: &[CompiledToken],
    out: &mut Vec<CompiledNodeField>,
) {
    match item {
        CompiledSeqItem::Field { name, item } => {
            let (type_name, is_token, cardinality, ctx_mask) = describe_field(item, tokens);
            out.push(CompiledNodeField {
                name: name.clone(),
                rust_name: field_accessor_name(name),
                slot_index,
                sub_slot_index: None,
                type_name,
                is_token,
                cardinality,
                min_bp: field_min_bp(item),
                ctx_mask,
            });
        }
        CompiledSeqItem::Optional(inner) | CompiledSeqItem::Guard { item: inner, .. } => {
            let start = out.len();
            collect_schema_fields(inner, slot_index, tokens, out);
            for field in &mut out[start..] {
                if field.cardinality != FieldCardinality::List {
                    field.cardinality = FieldCardinality::Optional;
                }
            }
        }
        CompiledSeqItem::OptionalGroup { items, .. } => {
            for (sub_idx, sub) in items.iter().enumerate() {
                if let CompiledSeqItem::Field { name, item } = sub {
                    let (type_name, is_token, card, ctx_mask) = describe_field(item, tokens);
                    let cardinality = if card == FieldCardinality::List {
                        FieldCardinality::List
                    } else {
                        FieldCardinality::Optional
                    };
                    out.push(CompiledNodeField {
                        name: name.clone(),
                        rust_name: field_accessor_name(name),
                        slot_index,
                        sub_slot_index: Some(sub_idx),
                        type_name,
                        is_token,
                        cardinality,
                        min_bp: field_min_bp(item),
                        ctx_mask,
                    });
                }
            }
        }
        _ => {}
    }
}

fn resolve_branch_target(
    rule_name: &str,
    item: &RuleItem,
    token_kind_by_name: &BTreeMap<String, u16>,
    literal_to_kind: &BTreeMap<String, u16>,
    rule_kind_by_name: &BTreeMap<String, u16>,
    tokens: &[CompiledToken],
) -> Result<(String, u16, bool), LowerError> {
    match item {
        RuleItem::Call { name, named, .. }
            if named.is_empty() && rule_kind_by_name.contains_key(name) =>
        {
            Ok((name.clone(), rule_kind_by_name[name], false))
        }
        RuleItem::TokenOrRule(name) => {
            if let Some(&tk) = token_kind_by_name.get(name) {
                Ok((name.clone(), tk, true))
            } else if let Some(&rk) = rule_kind_by_name.get(name) {
                Ok((name.clone(), rk, false))
            } else {
                Err(LowerError::UnknownLiteral {
                    rule: rule_name.to_string(),
                    literal: name.clone(),
                })
            }
        }
        RuleItem::Literal(lit) => {
            let tk =
                literal_to_kind
                    .get(lit)
                    .copied()
                    .ok_or_else(|| LowerError::UnknownLiteral {
                        rule: rule_name.to_string(),
                        literal: lit.clone(),
                    })?;
            let tname = tokens
                .iter()
                .find(|t| t.kind == tk)
                .map(|t| t.name.clone())
                .unwrap_or_else(|| lit.clone());
            Ok((tname, tk, true))
        }
        RuleItem::TokText { kind, .. } => {
            let tk = token_kind_by_name.get(kind).copied().ok_or_else(|| {
                LowerError::UnknownLiteral {
                    rule: rule_name.to_string(),
                    literal: kind.clone(),
                }
            })?;
            Ok((kind.clone(), tk, true))
        }
        RuleItem::WithLexMode { items, .. } if items.len() == 1 => resolve_branch_target(
            rule_name,
            &items[0],
            token_kind_by_name,
            literal_to_kind,
            rule_kind_by_name,
            tokens,
        ),
        _ => Err(LowerError::UnknownLiteral {
            rule: rule_name.to_string(),
            literal: format!("{item:?}"),
        }),
    }
}

fn propagate_follow_seq(
    items: &[CompiledSeqItem],
    tail_follow: &BTreeSet<u16>,
    first_sets: &BTreeMap<String, BTreeSet<u16>>,
    nullable: &BTreeSet<String>,
    follow_sets: &mut BTreeMap<String, BTreeSet<u16>>,
) -> bool {
    let mut changed = false;
    let mut cur_follow = tail_follow.clone();
    for it in items.iter().rev() {
        if propagate_follow_item(it, &cur_follow, first_sets, nullable, follow_sets) {
            changed = true;
        }
        if is_compiled_nullable(it, nullable) {
            collect_compiled_first(it, first_sets, nullable, &mut cur_follow);
        } else {
            cur_follow.clear();
            collect_compiled_first(it, first_sets, nullable, &mut cur_follow);
        }
    }
    changed
}

fn propagate_follow_item(
    item: &CompiledSeqItem,
    follow: &BTreeSet<u16>,
    first_sets: &BTreeMap<String, BTreeSet<u16>>,
    nullable: &BTreeSet<String>,
    follow_sets: &mut BTreeMap<String, BTreeSet<u16>>,
) -> bool {
    match item {
        CompiledSeqItem::Rule { name, .. } | CompiledSeqItem::CallWithCtx { name, .. } => {
            if let Some(entry) = follow_sets.get_mut(name) {
                let before = entry.len();
                entry.extend(follow.iter().copied());
                entry.len() != before
            } else {
                false
            }
        }
        CompiledSeqItem::Field { item, .. }
        | CompiledSeqItem::Optional(item)
        | CompiledSeqItem::Guard { item, .. } => {
            propagate_follow_item(item, follow, first_sets, nullable, follow_sets)
        }
        CompiledSeqItem::RepeatZero { item, .. } | CompiledSeqItem::RepeatOne { item, .. } => {
            let mut loop_follow = follow.clone();
            collect_compiled_first(item, first_sets, nullable, &mut loop_follow);
            propagate_follow_item(item, &loop_follow, first_sets, nullable, follow_sets)
        }
        CompiledSeqItem::Seq(items)
        | CompiledSeqItem::WithLexMode { items, .. }
        | CompiledSeqItem::OptionalGroup { items, .. } => {
            propagate_follow_seq(items, follow, first_sets, nullable, follow_sets)
        }
        CompiledSeqItem::Alt(items) => {
            let mut ch = false;
            for sub in items {
                if propagate_follow_item(sub, follow, first_sets, nullable, follow_sets) {
                    ch = true;
                }
            }
            ch
        }
        _ => false,
    }
}

fn expand_template_item(
    item: &RuleItem,
    item_bindings: &BTreeMap<String, RuleItem>,
    flag_bindings: &BTreeMap<String, bool>,
) -> Vec<RuleItem> {
    match item {
        RuleItem::TokenOrRule(name) => {
            if let Some(bound) = item_bindings.get(name) {
                vec![bound.clone()]
            } else {
                vec![item.clone()]
            }
        }
        RuleItem::WhenCt { flag, items } => {
            let trimmed = flag.trim();
            let active = if let Some(inner) = trimmed
                .strip_prefix("(not ")
                .and_then(|s| s.strip_suffix(')'))
            {
                !flag_bindings.get(inner.trim()).copied().unwrap_or(false)
            } else {
                flag_bindings.get(trimmed).copied().unwrap_or(false)
            };
            if active {
                items
                    .iter()
                    .flat_map(|sub| expand_template_item(sub, item_bindings, flag_bindings))
                    .collect()
            } else {
                Vec::new()
            }
        }
        RuleItem::Field { name, rule } => {
            let mut inner = expand_template_item(rule, item_bindings, flag_bindings);
            let r = if inner.len() == 1 {
                inner.pop().unwrap()
            } else {
                RuleItem::Seq(inner)
            };
            vec![RuleItem::Field {
                name: name.clone(),
                rule: Box::new(r),
            }]
        }
        RuleItem::Optional(inner) => {
            let mut exp = expand_template_item(inner, item_bindings, flag_bindings);
            if exp.is_empty() {
                Vec::new()
            } else if exp.len() == 1 {
                vec![RuleItem::Optional(Box::new(exp.pop().unwrap()))]
            } else {
                vec![RuleItem::Optional(Box::new(RuleItem::Seq(exp)))]
            }
        }
        RuleItem::RepeatZero(inner) => {
            let mut exp = expand_template_item(inner, item_bindings, flag_bindings);
            let r = if exp.len() == 1 {
                exp.pop().unwrap()
            } else {
                RuleItem::Seq(exp)
            };
            vec![RuleItem::RepeatZero(Box::new(r))]
        }
        RuleItem::RepeatOne(inner) => {
            let mut exp = expand_template_item(inner, item_bindings, flag_bindings);
            let r = if exp.len() == 1 {
                exp.pop().unwrap()
            } else {
                RuleItem::Seq(exp)
            };
            vec![RuleItem::RepeatOne(Box::new(r))]
        }
        RuleItem::Seq(items) => vec![RuleItem::Seq(
            items
                .iter()
                .flat_map(|s| expand_template_item(s, item_bindings, flag_bindings))
                .collect(),
        )],
        RuleItem::Alt(items) => vec![RuleItem::Alt(
            items
                .iter()
                .flat_map(|s| expand_template_item(s, item_bindings, flag_bindings))
                .collect(),
        )],
        RuleItem::WithLexMode { mode, items } => vec![RuleItem::WithLexMode {
            mode: mode.clone(),
            items: items
                .iter()
                .flat_map(|s| expand_template_item(s, item_bindings, flag_bindings))
                .collect(),
        }],
        RuleItem::Guard { pred, item } => {
            let mut exp = expand_template_item(item, item_bindings, flag_bindings);
            let r = if exp.len() == 1 {
                exp.pop().unwrap()
            } else {
                RuleItem::Seq(exp)
            };
            vec![RuleItem::Guard {
                pred: pred.clone(),
                item: Box::new(r),
            }]
        }
        RuleItem::Call { name, args, named } => vec![RuleItem::Call {
            name: name.clone(),
            args: args
                .iter()
                .flat_map(|a| expand_template_item(a, item_bindings, flag_bindings))
                .collect(),
            named: named.clone(),
        }],
        other => vec![other.clone()],
    }
}

#[allow(clippy::too_many_arguments)]
fn lower_rule_item(
    rule_name: &str,
    item: &RuleItem,
    token_kinds: &BTreeMap<String, u16>,
    literal_kinds: &BTreeMap<String, u16>,
    rule_kinds: &BTreeMap<String, u16>,
    params: &peg::Params<'_>,
    mode_ids: &BTreeMap<String, u16>,
    ctx_bits: &BTreeMap<String, u8>,
    templates: &BTreeMap<&str, &TemplateForm>,
    next_aux_kind: &mut u16,
    required: bool,
    depth: usize,
) -> Result<CompiledSeqItem, LowerError> {
    if depth > 64 {
        return Err(LowerError::TemplateRecursion(rule_name.into()));
    }
    match item {
        RuleItem::Literal(lit) => {
            let kind =
                literal_kinds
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
                peg::parser_argument(params, rule_name, name, item)?;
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
                params,
                mode_ids,
                ctx_bits,
                templates,
                next_aux_kind,
                required,
                depth,
            )?;
            Ok(CompiledSeqItem::Field {
                name: name.clone(),
                item: Box::new(inner),
            })
        }
        RuleItem::Optional(inner) => {
            let compiled_inner = lower_rule_item(
                rule_name,
                inner,
                token_kinds,
                literal_kinds,
                rule_kinds,
                params,
                mode_ids,
                ctx_bits,
                templates,
                next_aux_kind,
                false,
                depth,
            )?;
            // Give an optional sequence with multiple items or a leading delimiter its own child
            // slot. Later fields then keep the same indices when the group is absent.
            match compiled_inner {
                CompiledSeqItem::Seq(items) if items.len() > 1 => {
                    let group_kind = allocate_kind(next_aux_kind)?;
                    Ok(CompiledSeqItem::OptionalGroup { group_kind, items })
                }
                CompiledSeqItem::Seq(mut items) if items.len() == 1 => {
                    Ok(CompiledSeqItem::Optional(Box::new(items.pop().unwrap())))
                }
                other => Ok(CompiledSeqItem::Optional(Box::new(other))),
            }
        }
        RuleItem::RepeatZero(inner) => {
            let list_kind = allocate_kind(next_aux_kind)?;
            Ok(CompiledSeqItem::RepeatZero {
                item: Box::new(lower_rule_item(
                    rule_name,
                    inner,
                    token_kinds,
                    literal_kinds,
                    rule_kinds,
                    params,
                    mode_ids,
                    ctx_bits,
                    templates,
                    next_aux_kind,
                    false,
                    depth,
                )?),
                list_kind,
            })
        }
        RuleItem::RepeatOne(inner) => {
            let list_kind = allocate_kind(next_aux_kind)?;
            Ok(CompiledSeqItem::RepeatOne {
                item: Box::new(lower_rule_item(
                    rule_name,
                    inner,
                    token_kinds,
                    literal_kinds,
                    rule_kinds,
                    params,
                    mode_ids,
                    ctx_bits,
                    templates,
                    next_aux_kind,
                    true,
                    depth,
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
                    params,
                    mode_ids,
                    ctx_bits,
                    templates,
                    next_aux_kind,
                    required,
                    depth,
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
                    params,
                    mode_ids,
                    ctx_bits,
                    templates,
                    next_aux_kind,
                    false,
                    depth,
                )?);
            }
            Ok(CompiledSeqItem::Alt(out))
        }
        RuleItem::WithLexMode { mode, items } => {
            let mode_id = mode_ids[mode];
            let mut out = Vec::with_capacity(items.len());
            for sub in items {
                out.push(lower_rule_item(
                    rule_name,
                    sub,
                    token_kinds,
                    literal_kinds,
                    rule_kinds,
                    params,
                    mode_ids,
                    ctx_bits,
                    templates,
                    next_aux_kind,
                    required,
                    depth,
                )?);
            }
            Ok(CompiledSeqItem::WithLexMode {
                mode_id,
                items: out,
            })
        }
        RuleItem::Virtual {
            kind,
            anchor_before_trivia,
            when,
        } => {
            let tk = token_kinds
                .get(kind)
                .copied()
                .ok_or_else(|| LowerError::UnknownLiteral {
                    rule: rule_name.to_string(),
                    literal: kind.clone(),
                })?;
            Ok(CompiledSeqItem::Virtual {
                kind: tk,
                anchor_before_trivia: *anchor_before_trivia,
                when: when.clone(),
            })
        }
        RuleItem::Guard { pred, item } => {
            let inner = lower_rule_item(
                rule_name,
                item,
                token_kinds,
                literal_kinds,
                rule_kinds,
                params,
                mode_ids,
                ctx_bits,
                templates,
                next_aux_kind,
                false,
                depth,
            )?;
            Ok(CompiledSeqItem::Guard {
                pred: pred.clone(),
                item: Box::new(inner),
            })
        }
        RuleItem::Number(_) => Err(LowerError::Predicate(
            "numeric value outside a predicate or binding".into(),
        )),
        RuleItem::Call { name, args, named } if name == "bind" => {
            if let [RuleItem::TokenOrRule(token), RuleItem::Number(class)] = args.as_slice()
                && named.is_empty()
                && let Some(&kind) = token_kinds.get(token)
            {
                Ok(CompiledSeqItem::Bind {
                    kind,
                    class: *class,
                })
            } else {
                Err(LowerError::Predicate(format!(
                    "{rule_name}: expected (bind TOKEN class-number)"
                )))
            }
        }
        RuleItem::Call { name, args, named } => {
            if let Some(&tmpl) = templates.get(name.as_str()) {
                let mut item_bindings = BTreeMap::new();
                let mut flag_bindings = BTreeMap::new();
                let mut pos_idx = 0usize;
                for p in &tmpl.params {
                    if p.ty.as_deref() == Some("bool") {
                        let def = p.default.as_deref() == Some("true");
                        let val = named
                            .iter()
                            .find(|(k, _)| k.trim_start_matches(':') == p.name)
                            .map(|(_, v)| v == "true")
                            .unwrap_or(def);
                        flag_bindings.insert(p.name.clone(), val);
                    } else if let Some(arg) = args.get(pos_idx) {
                        item_bindings.insert(p.name.clone(), arg.clone());
                        pos_idx += 1;
                    }
                }
                let expanded: Vec<RuleItem> = tmpl
                    .body
                    .iter()
                    .flat_map(|sub| expand_template_item(sub, &item_bindings, &flag_bindings))
                    .collect();
                if expanded.len() == 1 {
                    lower_rule_item(
                        rule_name,
                        &expanded[0],
                        token_kinds,
                        literal_kinds,
                        rule_kinds,
                        params,
                        mode_ids,
                        ctx_bits,
                        templates,
                        next_aux_kind,
                        required,
                        depth + 1,
                    )
                } else {
                    let mut out = Vec::with_capacity(expanded.len());
                    for sub in &expanded {
                        out.push(lower_rule_item(
                            rule_name,
                            sub,
                            token_kinds,
                            literal_kinds,
                            rule_kinds,
                            params,
                            mode_ids,
                            ctx_bits,
                            templates,
                            next_aux_kind,
                            required,
                            depth + 1,
                        )?);
                    }
                    Ok(CompiledSeqItem::Seq(out))
                }
            } else if let Some(&rk) = rule_kinds.get(name) {
                let mut ctx_overrides = Vec::new();
                let mut min_bp = None;
                for (k, v) in named {
                    let cname = k.trim_start_matches(':');
                    if cname == "min-bp" {
                        let bp = v
                            .parse()
                            .map_err(|_| LowerError::BindingPower(name.clone()))?;
                        if min_bp.replace(bp).is_some() {
                            return Err(LowerError::BindingPower(name.clone()));
                        }
                    } else if let Some(&bit) = ctx_bits.get(cname) {
                        ctx_overrides.push((bit, v == "true"));
                    }
                }
                let argument = peg::parser_argument(params, rule_name, name, item)?;
                if ctx_overrides.is_empty() && min_bp.is_none() && argument.is_none() {
                    Ok(CompiledSeqItem::Rule {
                        name: name.clone(),
                        syntax_kind: rk,
                        required,
                    })
                } else {
                    Ok(CompiledSeqItem::CallWithCtx {
                        argument,
                        name: name.clone(),
                        syntax_kind: rk,
                        ctx_overrides,
                        min_bp,
                        required,
                    })
                }
            } else {
                Err(LowerError::UnknownLiteral {
                    rule: rule_name.to_string(),
                    literal: format!("call:{name}"),
                })
            }
        }
        RuleItem::WhenCt { .. } => Ok(CompiledSeqItem::Seq(Vec::new())),
    }
}

/// Check the prediction sets after template expansion and token normalization.
/// A nullable alternative competes for the caller's lookahead as well as its own FIRST.
fn validate_alternatives(
    rules: &[CompiledRule],
    first: &BTreeMap<String, BTreeSet<u16>>,
    nullable: &BTreeSet<String>,
    follow: &BTreeMap<String, BTreeSet<u16>>,
) -> Result<(), LowerError> {
    use CompiledSeqItem as Item;
    struct Prediction<'a> {
        first: &'a BTreeMap<String, BTreeSet<u16>>,
        nullable: &'a BTreeSet<String>,
    }
    impl Prediction<'_> {
        fn sequence(&self, items: &[Item], after: &BTreeSet<u16>) -> bool {
            let mut suffix = after.clone();
            for item in items.iter().rev() {
                if self.conflict(item, &suffix) {
                    return true;
                }
                if !is_compiled_nullable(item, self.nullable) {
                    suffix.clear();
                }
                collect_compiled_first(item, self.first, self.nullable, &mut suffix);
            }
            false
        }
        fn conflict(&self, item: &Item, after: &BTreeSet<u16>) -> bool {
            match item {
                Item::Alt(items) => {
                    let mut seen = BTreeSet::new();
                    let mut empty = false;
                    for sub in items {
                        if self.conflict(sub, after) {
                            return true;
                        }
                        if matches!(sub, Item::Guard { .. } | Item::Virtual { .. }) {
                            continue;
                        }
                        let mut selection = BTreeSet::new();
                        collect_compiled_first(sub, self.first, self.nullable, &mut selection);
                        if is_compiled_nullable(sub, self.nullable) {
                            if empty {
                                return true;
                            }
                            empty = true;
                            selection.extend(after);
                        }
                        if !seen.is_disjoint(&selection) {
                            return true;
                        }
                        seen.extend(selection);
                    }
                    false
                }
                Item::OptionalGroup { items, .. }
                | Item::Seq(items)
                | Item::WithLexMode { items, .. } => self.sequence(items, after),
                Item::Field { item, .. } | Item::Optional(item) | Item::Guard { item, .. } => {
                    self.conflict(item, after)
                }
                Item::RepeatZero { item, .. } | Item::RepeatOne { item, .. } => {
                    let mut suffix = after.clone();
                    collect_compiled_first(item, self.first, self.nullable, &mut suffix);
                    self.conflict(item, &suffix)
                }
                _ => false,
            }
        }
    }
    let prediction = Prediction { first, nullable };
    let mut errors = Vec::new();
    for rule in rules {
        let after = &follow[&rule.name];
        let conflict = match &rule.body {
            CompiledRuleBody::Sequence(items) => prediction.sequence(items, after),
            CompiledRuleBody::Choice(branches)
            | CompiledRuleBody::Pratt {
                atoms: branches, ..
            } => {
                let mut seen = BTreeSet::new();
                let mut empty = false;
                branches
                    .iter()
                    .filter(|b| !b.is_try && b.peek.is_empty() && b.ctx_cond.is_none())
                    .any(|b| {
                        let mut selection = b.first_tokens.clone();
                        if nullable.contains(&b.target_rule) {
                            if empty {
                                return true;
                            }
                            empty = true;
                            selection.extend(after);
                        }
                        if !seen.is_disjoint(&selection) {
                            return true;
                        }
                        seen.extend(selection);
                        false
                    })
            }
        };
        if conflict {
            errors.push(ValidationError::Ll1Conflict {
                rule: rule.name.clone(),
            });
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(LowerError::Validation(errors))
    }
}

fn is_compiled_nullable(item: &CompiledSeqItem, nullable: &BTreeSet<String>) -> bool {
    match item {
        CompiledSeqItem::Optional(_)
        | CompiledSeqItem::OptionalGroup { .. }
        | CompiledSeqItem::RepeatZero { .. }
        | CompiledSeqItem::Virtual { .. } => true,
        CompiledSeqItem::Field { item, .. } | CompiledSeqItem::Guard { item, .. } => {
            is_compiled_nullable(item, nullable)
        }
        CompiledSeqItem::Seq(items) | CompiledSeqItem::WithLexMode { items, .. } => {
            items.iter().all(|i| is_compiled_nullable(i, nullable))
        }
        CompiledSeqItem::Alt(items) => items.iter().any(|i| is_compiled_nullable(i, nullable)),
        CompiledSeqItem::RepeatOne { item, .. } => is_compiled_nullable(item, nullable),
        CompiledSeqItem::Rule { name, .. } | CompiledSeqItem::CallWithCtx { name, .. } => {
            nullable.contains(name)
        }
        _ => false,
    }
}

fn collect_compiled_first(
    item: &CompiledSeqItem,
    first_sets: &BTreeMap<String, BTreeSet<u16>>,
    nullable: &BTreeSet<String>,
    out: &mut BTreeSet<u16>,
) {
    match item {
        CompiledSeqItem::Bind { kind, .. }
        | CompiledSeqItem::Token { kind, .. }
        | CompiledSeqItem::TokText { kind, .. } => {
            out.insert(*kind);
        }
        CompiledSeqItem::Virtual { .. } => {}
        CompiledSeqItem::Rule { name, .. } | CompiledSeqItem::CallWithCtx { name, .. } => {
            if let Some(sub) = first_sets.get(name) {
                out.extend(sub.iter().copied());
            }
        }
        CompiledSeqItem::Field { item, .. }
        | CompiledSeqItem::Optional(item)
        | CompiledSeqItem::RepeatZero { item, .. }
        | CompiledSeqItem::RepeatOne { item, .. }
        | CompiledSeqItem::Guard { item, .. } => {
            collect_compiled_first(item, first_sets, nullable, out);
        }
        CompiledSeqItem::Seq(items)
        | CompiledSeqItem::WithLexMode { items, .. }
        | CompiledSeqItem::OptionalGroup { items, .. } => {
            for sub in items {
                collect_compiled_first(sub, first_sets, nullable, out);
                if !is_compiled_nullable(sub, nullable) {
                    break;
                }
            }
        }
        CompiledSeqItem::Alt(items) => {
            for sub in items {
                collect_compiled_first(sub, first_sets, nullable, out);
            }
        }
    }
}

fn describe_field(
    item: &CompiledSeqItem,
    tokens: &[CompiledToken],
) -> (String, bool, FieldCardinality, u8) {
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
                0,
            )
        }
        CompiledSeqItem::Bind { .. } | CompiledSeqItem::TokText { .. } => (
            "SyntaxToken".to_string(),
            true,
            FieldCardinality::Required,
            0,
        ),
        CompiledSeqItem::Rule { name, required, .. } => (
            name.clone(),
            false,
            if *required {
                FieldCardinality::Required
            } else {
                FieldCardinality::Optional
            },
            0,
        ),
        CompiledSeqItem::CallWithCtx {
            name,
            ctx_overrides,
            required,
            ..
        } => {
            let mut mask = 0u8;
            for &(bit, val) in ctx_overrides {
                if val {
                    mask |= 1u8 << bit;
                }
            }
            (
                name.clone(),
                false,
                if *required {
                    FieldCardinality::Required
                } else {
                    FieldCardinality::Optional
                },
                mask,
            )
        }
        CompiledSeqItem::Optional(inner) => {
            let (ty, is_tok, card, mask) = describe_field(inner, tokens);
            if card == FieldCardinality::List {
                (ty, is_tok, FieldCardinality::List, mask)
            } else {
                (ty, is_tok, FieldCardinality::Optional, mask)
            }
        }
        CompiledSeqItem::OptionalGroup { items, .. } => {
            if let Some(first) = items.first() {
                let (ty, is_tok, _, mask) = describe_field(first, tokens);
                (ty, is_tok, FieldCardinality::Optional, mask)
            } else {
                (
                    "SyntaxToken".to_string(),
                    true,
                    FieldCardinality::Optional,
                    0,
                )
            }
        }
        CompiledSeqItem::RepeatZero { item, .. } | CompiledSeqItem::RepeatOne { item, .. } => {
            // AstList iterates child nodes, skipping separators in either
            // position. In a repeated sequence such as (seq "," Expr) the
            // first slot is a token, while the sole child has type Expr.
            let mut element = item.as_ref();
            while let CompiledSeqItem::Guard { item, .. } = element {
                element = item;
            }
            if let CompiledSeqItem::Seq(items) = element {
                let mut children = items.iter().filter(|it| !describe_field(it, tokens).1);
                if let Some(child) = children.next()
                    && children.next().is_none()
                {
                    element = child;
                }
            }
            let (ty, is_tok, _, mask) = describe_field(element, tokens);
            (ty, is_tok, FieldCardinality::List, mask)
        }
        CompiledSeqItem::Field { item, .. } | CompiledSeqItem::Guard { item, .. } => {
            describe_field(item, tokens)
        }
        CompiledSeqItem::Seq(items) | CompiledSeqItem::WithLexMode { items, .. } => {
            if let Some(first) = items.first() {
                describe_field(first, tokens)
            } else {
                (
                    "SyntaxToken".to_string(),
                    true,
                    FieldCardinality::Optional,
                    0,
                )
            }
        }
        CompiledSeqItem::Virtual { .. } => (
            "SyntaxToken".to_string(),
            true,
            FieldCardinality::Optional,
            0,
        ),
        CompiledSeqItem::Alt(items) => {
            if let Some(first) = items.first() {
                describe_field(first, tokens)
            } else {
                (
                    "SyntaxToken".to_string(),
                    true,
                    FieldCardinality::Optional,
                    0,
                )
            }
        }
    }
}

fn resolve_boundary_target_kind(
    item: &CompiledSeqItem,
    compiled: &CompiledGrammarIr,
    fallback: u16,
) -> u16 {
    match item {
        CompiledSeqItem::Rule { name, .. } | CompiledSeqItem::CallWithCtx { name, .. } => compiled
            .rules
            .iter()
            .find(|r| r.name == *name)
            .map_or(fallback, |r| r.syntax_kind),
        CompiledSeqItem::Optional(inner)
        | CompiledSeqItem::Field { item: inner, .. }
        | CompiledSeqItem::Guard { item: inner, .. } => {
            resolve_boundary_target_kind(inner, compiled, fallback)
        }
        _ => fallback,
    }
}

struct LirEmitCtx<'a> {
    compiled: &'a CompiledGrammarIr,
    direct_pratt: BTreeSet<&'a str>,
    recovering_list: Option<u16>,
    ctx_bits: &'a BTreeMap<String, u8>,
    strings: Vec<String>,
    tables: Vec<Vec<u32>>,
    next_label: u32,
    predicates: Vec<lignin_base::peg::Op>,
    predicate_error: Option<String>,
    param: Option<&'a lignin_grammar_ir::RuleParam>,
}

fn read_only_guard(expr: &LirExpr) -> bool {
    match expr {
        LirExpr::Const32(_) | LirExpr::CtxMaskGet | LirExpr::Peek(_) | LirExpr::Matches(_) => true,
        LirExpr::Cmp(_, a, b)
        | LirExpr::Alu(_, a, b)
        | LirExpr::AndThen(a, b)
        | LirExpr::OrElse(a, b) => read_only_guard(a) && read_only_guard(b),
        _ => false,
    }
}

/// Context guards can also check layout, which can emit diagnostics.
/// Only skip a right operand made of read-only tests.
fn combine_guard(op: AluOp, left: LirExpr, right: LirExpr) -> LirExpr {
    if let (
        AluOp::Or,
        LirExpr::Peek(PeekQuery::LayoutFlag {
            lookahead,
            flag_mask: a,
        }),
        LirExpr::Peek(PeekQuery::LayoutFlag {
            lookahead: other,
            flag_mask: b,
        }),
    ) = (&op, &left, &right)
        && lookahead == other
    {
        return LirExpr::Peek(PeekQuery::LayoutFlag {
            lookahead: *lookahead,
            flag_mask: a | b,
        });
    }
    let (a, b) = (Box::new(left), Box::new(right));
    match op {
        AluOp::And if read_only_guard(&b) => LirExpr::AndThen(a, b),
        AluOp::Or if read_only_guard(&b) => LirExpr::OrElse(a, b),
        _ => LirExpr::Alu(op, a, b),
    }
}

impl<'a> LirEmitCtx<'a> {
    // A Pratt entry point supplies the initial binding power for external
    // callers. An internal invocation is one grammar call at any binding power.
    fn call(&self, name: &str, min_bp: Option<u32>) -> LirStmt {
        let mut func_name = parser_name(name);
        let mut args = Vec::new();
        if min_bp.is_some() || self.direct_pratt.contains(name) {
            func_name.push_str("_bp");
            args.push(LirExpr::Const32(min_bp.unwrap_or(0)));
        }
        LirStmt::Call { func_name, args }
    }

    fn intern_str(&mut self, s: &str) -> u32 {
        if let Some(pos) = self.strings.iter().position(|x| x == s) {
            return pos as u32;
        }
        let id = self.strings.len() as u32;
        self.strings.push(s.to_string());
        id
    }

    fn alloc_label(&mut self) -> u32 {
        let l = self.next_label;
        self.next_label += 1;
        l
    }

    fn lower_ctx_cond(&mut self, cond: &str) -> LirExpr {
        let trimmed = cond.trim();
        if let Some(inner) = trimmed
            .strip_prefix("(matches ")
            .and_then(|s| s.strip_suffix(')'))
        {
            return match peg::entry(&self.compiled.predicates.entries, inner.trim(), self.param) {
                Ok(op) => {
                    let i = self.predicates.len();
                    self.predicates.push(op);
                    LirExpr::Matches(i as u32)
                }
                Err(message) => {
                    self.predicate_error = Some(message);
                    LirExpr::Const32(0)
                }
            };
        }
        if let Some(inner) = trimmed
            .strip_prefix("(not ")
            .and_then(|s| s.strip_suffix(')'))
        {
            let inner_expr = self.lower_ctx_cond(inner);
            return LirExpr::Cmp(
                CmpOp::Eq,
                Box::new(inner_expr),
                Box::new(LirExpr::Const32(0)),
            );
        }
        for (prefix, op) in [("(or ", AluOp::Or), ("(and ", AluOp::And)] {
            if let Some(inner) = trimmed
                .strip_prefix(prefix)
                .and_then(|s| s.strip_suffix(')'))
                && let Some(expr) = split_top_sexpr_args(inner)
                    .into_iter()
                    .map(|part| self.lower_ctx_cond(part))
                    .reduce(|a, b| combine_guard(op, a, b))
            {
                return expr;
            }
        }
        if let Some(inner) = trimmed
            .strip_prefix("(peek ")
            .and_then(|s| s.strip_suffix(')'))
        {
            let parts = split_top_sexpr_args(inner);
            if !(1..=256).contains(&parts.len()) {
                self.predicate_error = Some(
                    "peek requires 1 to 256 tokens, use (matches Predicate) for longer lookahead"
                        .into(),
                );
                return LirExpr::Const32(0);
            }
            let mut pats = Vec::with_capacity(parts.len());
            for p in parts {
                let p = p.trim();
                if p == "_" {
                    pats.push(PeekPat::Wildcard);
                } else if p.starts_with('"') && p.ends_with('"') && p.len() >= 2 {
                    let unq = p[1..p.len() - 1]
                        .replace("\\\"", "\"")
                        .replace("\\\\", "\\");
                    pats.push(PeekPat::Literal(unq));
                } else {
                    pats.push(PeekPat::TokenKind(p.to_string()));
                }
            }
            return build_peek_cond_from(
                &pats,
                0,
                &self.compiled.token_kind_by_name,
                &self.compiled.tokens,
                &mut self.strings,
                &mut self.predicate_error,
            );
        }
        if let Some(name) = trimmed
            .strip_prefix("(after ")
            .and_then(|s| s.strip_suffix(')'))
        {
            let Some(&kind) = self.compiled.token_kind_by_name.get(name.trim()) else {
                self.predicate_error = Some(format!("unknown after token {name}"));
                return LirExpr::Const32(0);
            };
            return LirExpr::Cmp(
                CmpOp::Eq,
                Box::new(LirExpr::Peek(PeekQuery::PreviousKind)),
                Box::new(LirExpr::Const32(kind as u32)),
            );
        }
        if trimmed == "(has-preceding-newline)" {
            return LirExpr::Peek(PeekQuery::LayoutFlag {
                lookahead: 0,
                flag_mask: 1 << 0,
            });
        }
        if trimmed == "(is-joint-with-prev)" {
            return LirExpr::Peek(PeekQuery::LayoutFlag {
                lookahead: 0,
                flag_mask: 1 << 1,
            });
        }
        if trimmed == "(at-eof)" {
            return LirExpr::Peek(PeekQuery::LayoutFlag {
                lookahead: 0,
                flag_mask: 1 << 3,
            });
        }
        if trimmed == "(at-layout-close)" {
            return LirExpr::Cmp(
                CmpOp::Eq,
                Box::new(LirExpr::LayoutCheck {
                    misalign: LirMisalignPolicy::ErrorOnly,
                    close_on_table: None,
                }),
                Box::new(LirExpr::Const32(0)),
            );
        }
        for (cname, &bit) in self.ctx_bits {
            if trimmed == cname || trimmed == format!("({cname})") {
                return LirExpr::Cmp(
                    CmpOp::Ne,
                    Box::new(LirExpr::Alu(
                        AluOp::And,
                        Box::new(LirExpr::CtxMaskGet),
                        Box::new(LirExpr::Const32(1u32 << bit)),
                    )),
                    Box::new(LirExpr::Const32(0)),
                );
            }
        }
        self.predicate_error = Some(format!("unknown guard {trimmed}"));
        LirExpr::Const32(0)
    }
}

fn split_top_sexpr_args(s: &str) -> Vec<&str> {
    let mut args = Vec::new();
    let mut depth = 0usize;
    let (mut quote, mut escape) = (false, false);
    let mut start = None;
    for (i, c) in s.char_indices() {
        if !quote && depth == 0 && c.is_whitespace() {
            if let Some(begin) = start.take() {
                args.push(&s[begin..i]);
            }
            continue;
        }
        start.get_or_insert(i);
        match c {
            _ if escape => escape = false,
            '\\' if quote => escape = true,
            '"' => quote = !quote,
            '(' if !quote => depth += 1,
            ')' if !quote => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    if let Some(begin) = start {
        args.push(&s[begin..]);
    }
    args
}

/// Assign syntax kinds to the concrete results of cover productions. The parser
/// entry stays a sum type, so typed field access works after event reshaping.
fn lower_covers(
    ir: &SurfaceGrammarIr,
    rules: &mut [CompiledRule],
    schemas: &mut Vec<CompiledNodeSchema>,
    next: &mut u16,
    kinds: &mut BTreeMap<String, u16>,
    tokens: &[CompiledToken],
) -> Result<(), LowerError> {
    use lignin_base::cover::*;
    let source_kinds = kinds.clone();
    let mut replaced = BTreeSet::new();
    for (node, r) in ir.nodes.iter().zip(rules) {
        let invalid = |msg: &str| LowerError::Cover(format!("{}: {msg}", node.name));
        let mut assign = false;
        for args in &node.covers {
            let names = args.iter().map(String::as_str).collect::<Vec<_>>();
            let mut variant = |base: &str, name: &str, replace: bool| -> Result<u32, LowerError> {
                if kinds.contains_key(name) {
                    return Err(invalid(&format!("duplicate cover variant {name}")));
                }
                let original = schemas
                    .iter()
                    .position(|s| s.name == base)
                    .ok_or_else(|| invalid(base))?;
                let kind = allocate_kind(next)?;
                kinds.insert(name.to_owned(), kind);
                let mut concrete = schemas[original].clone();
                concrete.name = name.to_owned();
                concrete.syntax_kind = kind;
                concrete.is_choice = false;
                concrete.variants.clear();
                schemas.push(concrete);
                if replace {
                    replaced.insert(base.to_owned());
                    schemas[original].is_choice = true;
                    schemas[original].variants.push(name.to_owned());
                }
                for schema in schemas
                    .iter_mut()
                    .filter(|s| s.variants.iter().any(|v| v == base))
                {
                    schema.variants.push(name.to_owned());
                }
                Ok(kind as u32)
            };
            let token = |s: &str| {
                tokens
                    .iter()
                    .find(|t| t.name == s || t.static_text.as_deref() == Some(s))
                    .map(|t| t.kind as u32)
                    .ok_or_else(|| invalid(&format!("unknown token {s}")))
            };
            let rule = |s: &str| {
                source_kinds
                    .get(s)
                    .map(|&k| k as u32)
                    .ok_or_else(|| invalid(&format!("unknown rule {s}")))
            };
            match names.as_slice() {
                ["group-list", field, item, ident, ty, named, unnamed] => {
                    let named = variant(&node.name, named, true)?;
                    let unnamed = variant(&node.name, unnamed, true)?;
                    let slot = schemas
                        .iter()
                        .find(|s| s.name == node.name)
                        .and_then(|s| {
                            s.fields.iter().find(|f| {
                                f.name == *field
                                    && f.sub_slot_index.is_none()
                                    && f.cardinality == FieldCardinality::List
                            })
                        })
                        .ok_or_else(|| invalid("group-list requires a direct list field"))?
                        .slot_index;
                    r.cover_tables.push(vec![
                        GROUP_LIST,
                        slot as u32,
                        rule(item)?,
                        rule(ident)?,
                        rule(ty)?,
                        named,
                        unnamed,
                    ]);
                }
                ["retag-parent-on-separator", base, sep, list] => {
                    let target = variant(base, list, false)?;
                    r.cover_tables.push(vec![
                        RETAG_PARENT_ON_SEPARATOR,
                        kinds[*base] as u32,
                        token(sep)?,
                        target,
                    ]);
                }
                ["followed-by", delimiter, yes, no, line, validation @ ..] => {
                    let same_line = match *line {
                        "same-line" => true,
                        "any-line" => false,
                        _ => return Err(invalid("expected same-line or any-line")),
                    };
                    let mut op = vec![
                        RETAG,
                        token(delimiter)?,
                        u32::from(same_line),
                        variant(&node.name, yes, true)?,
                        variant(&node.name, no, true)?,
                    ];
                    match validation {
                        [] => {}
                        ["bindings", allowed @ ..] if !allowed.is_empty() => {
                            for name in allowed {
                                op.push(rule(name)?);
                            }
                        }
                        _ => {
                            return Err(invalid(
                                "expected bindings followed by allowed node kinds",
                            ));
                        }
                    }
                    r.cover_tables.push(op);
                }
                ["matching", left, right, mode] => {
                    let fold = match *mode {
                        "exact" => false,
                        "ascii-insensitive" => true,
                        _ => return Err(invalid("expected exact or ascii-insensitive")),
                    };
                    let mut op = vec![MATCHING, u32::from(fold)];
                    let mut token_path = None;
                    for path in [left, right] {
                        let mut owner = node.name.as_str();
                        let mut slots = Vec::new();
                        let mut parts = path.split('.').peekable();
                        while let Some(part) = parts.next() {
                            let field = schemas
                                .iter()
                                .find(|s| s.name == owner)
                                .and_then(|s| s.fields.iter().find(|f| f.name == part))
                                .filter(|f| {
                                    f.cardinality != FieldCardinality::List
                                        && (!f.is_token || parts.peek().is_none())
                                })
                                .ok_or_else(|| invalid(&format!("expected token path {path}")))?;
                            if parts.peek().is_none()
                                && token_path
                                    .replace(field.is_token)
                                    .is_some_and(|previous| previous != field.is_token)
                            {
                                return Err(invalid(
                                    "expected token paths or two matching node paths",
                                ));
                            }
                            slots.push(field.slot_index as u32);
                            if let Some(sub) = field.sub_slot_index {
                                slots.push(sub as u32);
                            }
                            owner = &field.type_name;
                        }
                        op.push(slots.len() as u32);
                        op.extend(slots);
                    }
                    r.cover_tables.push(op);
                }
                ["separated-fields", init, sep, cond, mode, exceptions @ ..] => {
                    let schema = schemas
                        .iter_mut()
                        .find(|s| s.name == node.name)
                        .ok_or_else(|| invalid("missing header schema"))?;
                    let field = |name: &str| {
                        schema
                            .fields
                            .iter()
                            .find(|f| {
                                f.name == name
                                    && !f.is_token
                                    && f.cardinality == FieldCardinality::Optional
                                    && f.sub_slot_index.is_none()
                            })
                            .map(|f| f.slot_index as u32)
                            .ok_or_else(|| {
                                invalid(&format!("expected optional header field {name}"))
                            })
                    };
                    let start = field(init)?;
                    let condition = field(cond)?;
                    let post = !matches!(*mode, "optional" | "required");
                    if condition != start + 2 || (post && field(mode)? != condition + 2) {
                        return Err(invalid(
                            "header fields must be separated by one delimiter slot",
                        ));
                    }
                    if *mode == "required" {
                        schema
                            .fields
                            .iter_mut()
                            .find(|f| f.name == *cond)
                            .unwrap()
                            .cardinality = FieldCardinality::Required;
                    }
                    let mut table = vec![
                        SEPARATED_FIELDS,
                        start,
                        token(sep)?,
                        u32::from(*mode == "required"),
                        u32::from(post),
                    ];
                    for kw in exceptions {
                        table.push(token(kw)?);
                    }
                    r.cover_tables.push(table);
                }
                ["assignment", stmt, expr, list, ops @ ..] if !ops.is_empty() => {
                    let lhs = r
                        .validate_lhs
                        .as_ref()
                        .ok_or_else(|| invalid("assignment needs @validate-lhs"))?;
                    let mut op = vec![
                        ASSIGNMENT,
                        variant(&node.name, stmt, true)?,
                        variant(&node.name, expr, true)?,
                        rule(list)?,
                        lhs.allowed_kinds.len() as u32,
                        lhs.nested_kinds.len() as u32,
                    ];
                    op.extend(
                        lhs.allowed_kinds
                            .iter()
                            .chain(&lhs.nested_kinds)
                            .map(|&k| k as u32),
                    );
                    for symbol in ops {
                        op.push(token(symbol)?);
                    }
                    r.cover_tables.push(op);
                    assign = true;
                }
                ["retry", start, after, end, target] => {
                    rule(target)?;
                    let after_item = after
                        .parse::<usize>()
                        .map_err(|_| invalid("expected item index"))?;
                    if r.retry.is_some()
                        || r.layout_block.is_some()
                        || r.boundary_target.is_some()
                        || !matches!(&r.body, CompiledRuleBody::Sequence(items) if (1..=items.len()).contains(&after_item))
                    {
                        return Err(invalid(
                            "retry needs one valid checkpoint in a non-boundary sequence without layout",
                        ));
                    }
                    r.retry = Some(lignin_grammar_ir::compiled::CompiledRetry {
                        start_predicate: start.to_string(),
                        after_item,
                        end_predicate: end.to_string(),
                        target: target.to_string(),
                    });
                }
                _ => return Err(invalid(&format!("invalid cover operation {args:?}"))),
            }
        }
        if let Some(v) = &r.validate_lhs
            && !assign
        {
            let mut op = vec![LHS, v.field_slot as u32, v.allowed_kinds.len() as u32];
            op.extend(
                v.allowed_kinds
                    .iter()
                    .chain(&v.nested_kinds)
                    .map(|&k| k as u32),
            );
            r.cover_tables.push(op);
        }
    }
    // A field declared as the cover type still uses its sum type. Enclosing
    // choices already include every concrete kind. Leaving the sum there too
    // would let its cast absorb those kinds before their own match arms.
    for schema in schemas {
        schema.variants.retain(|name| !replaced.contains(name));
    }
    Ok(())
}

/// Install alternatives in reverse grammar order so a failed predicate
/// falls through to the next operator sharing its first token.
fn insert_operator_arm(
    arms: &mut Vec<(u32, Vec<LirStmt>)>,
    token: u16,
    predicate: Option<&LirExpr>,
    body: &[LirStmt],
    default: &[LirStmt],
) {
    let key = u32::from(token);
    let alternative = |fallback: &[LirStmt]| match predicate {
        Some(cond) => vec![LirStmt::If {
            cond: cond.clone(),
            then_body: body.to_vec(),
            else_body: fallback.to_vec(),
        }],
        None => body.to_vec(),
    };
    if let Some((_, previous)) = arms.iter_mut().find(|(kind, _)| *kind == key) {
        *previous = alternative(previous);
    } else {
        arms.push((key, alternative(default)));
    }
}

// Keep generated rule functions distinct from public parser entry points.
fn parser_name(rule: &str) -> String {
    let name = to_snake_case(rule);
    match name.as_str() {
        "file" | "file_with_reuse" | "with_context" | "boundary" | "template_fragment"
        | "events" | "interface" => {
            format!("rule_{name}")
        }
        _ => format!("parse_{name}"),
    }
}

fn build_parser_lir(
    compiled: &CompiledGrammarIr,
    ctx_bits: &BTreeMap<String, u8>,
) -> Result<LirModule, LowerError> {
    let mut ctx = LirEmitCtx {
        compiled,
        direct_pratt: compiled
            .rules
            .iter()
            .filter(|rule| {
                matches!(rule.body, CompiledRuleBody::Pratt { .. })
                    && rule.recover_until.is_empty()
                    && !rule.symbol_scope
            })
            .map(|r| r.name.as_str())
            .collect(),
        recovering_list: None,
        ctx_bits,
        strings: compiled.predicates.strings.clone(),
        tables: Vec::new(),
        next_label: 0,
        predicates: compiled.predicates.ops.clone(),
        predicate_error: None,
        param: None,
    };
    let mut functions = Vec::new();
    let root_name = compiled
        .root_rule
        .clone()
        .unwrap_or_else(|| "Root".to_string());
    let root_func = parser_name(&root_name);

    for r in &compiled.rules {
        ctx.param = r.param.as_ref();
        let fname = parser_name(&r.name);
        let mut body = Vec::new();
        let mut locals = vec![LirType::U32]; // local 0 reserved for scratch

        // `@recover :until (...)` push on entry
        let has_recover = !r.recover_until.is_empty();
        if has_recover {
            for &rk in &r.recover_until {
                body.push(LirStmt::RecoveryOp(RecoveryAction::Push(rk)));
            }
        }

        let mut cleanup = Vec::new();
        if r.symbol_scope {
            body.push(LirStmt::Action(Action::OpenScope));
            cleanup.push(LirStmt::Action(Action::CloseScope));
        }
        for _ in &r.recover_until {
            cleanup.push(LirStmt::RecoveryOp(RecoveryAction::Pop));
        }
        match &r.body {
            CompiledRuleBody::Sequence(items) => {
                let tail = recovery_list(r, items, r.name == root_name);
                ctx.recovering_list = match tail {
                    Some((kind, CompiledSeqItem::Rule { .. })) => Some(kind),
                    _ => None,
                };
                let mark = locals.len() as u16;
                if !r.cover_tables.is_empty() {
                    locals.push(LirType::U32);
                    body.push(LirStmt::LocalSet(mark, LirExpr::EventMark));
                }
                let retry_dispatch = r.retry.as_ref().map(|retry| {
                    let matched = locals.len() as u16;
                    locals.extend([LirType::U32, LirType::U32]);
                    let cp = matched + 1;
                    body.push(LirStmt::LocalSet(
                        matched,
                        ctx.lower_ctx_cond(&format!("(matches {})", retry.start_predicate)),
                    ));
                    body.push(LirStmt::If {
                        cond: LirExpr::LocalGet(matched),
                        then_body: vec![LirStmt::LocalSet(cp, LirExpr::Checkpoint)],
                        else_body: Vec::new(),
                    });
                    LirStmt::If {
                        cond: LirExpr::AndThen(
                            Box::new(LirExpr::LocalGet(matched)),
                            Box::new(
                                ctx.lower_ctx_cond(&format!("(matches {})", retry.end_predicate)),
                            ),
                        ),
                        then_body: {
                            let mut fallback = vec![LirStmt::Rollback {
                                checkpoint_local: cp,
                            }];
                            fallback.extend_from_slice(&cleanup);
                            fallback.push(ctx.call(&retry.target, None));
                            fallback.push(LirStmt::Return(None));
                            fallback
                        },
                        else_body: vec![LirStmt::If {
                            cond: LirExpr::LocalGet(matched),
                            then_body: vec![LirStmt::Action(Action::Release)],
                            else_body: vec![],
                        }],
                    }
                });
                body.push(LirStmt::StartNode {
                    kind: r.syntax_kind,
                    is_list: false,
                    ctx_hazard: r.ctx_hazard_mask,
                });
                let btarget = r.boundary_target.as_ref();
                if let Some(lb) = &r.layout_block {
                    let metric = lb.metric.into();
                    let rule = match lb.rule {
                        LayoutRuleKind::StrictGreater => LirLayoutRule::StrictGreater,
                        LayoutRuleKind::AlignFirstToken => LirLayoutRule::AlignFirstToken,
                    };
                    let misalign = match lb.on_misalign {
                        MisalignKind::ConvergeTop => LirMisalignPolicy::ConvergeTop,
                        MisalignKind::ErrorOnly => LirMisalignPolicy::ErrorOnly,
                    };
                    let close_on_table = if lb.close_on.is_empty() {
                        None
                    } else {
                        let tid = ctx.tables.len() as u32;
                        ctx.tables
                            .push(lb.close_on.iter().map(|&k| k as u32).collect());
                        Some(tid)
                    };
                    let mut inner_body = Vec::new();
                    for (idx, it) in items.iter().enumerate() {
                        let btarget_kind =
                            find_boundary_target_kind(it, btarget, compiled, r.syntax_kind);
                        if let Some(tk) = btarget_kind {
                            inner_body.push(LirStmt::BoundaryHook {
                                op: lignin_grammar_ir::BoundaryHookOp::Enter,
                                rule_id: tk,
                            });
                        }
                        emit_layout_seq_item(
                            it,
                            misalign,
                            close_on_table,
                            &mut inner_body,
                            &mut locals,
                            &mut ctx,
                        );
                        if r.cut_after == Some(idx + 1) {
                            inner_body.push(LirStmt::Action(Action::Cut));
                        }
                        if let Some(tk) = btarget_kind {
                            inner_body.push(LirStmt::BoundaryHook {
                                op: lignin_grammar_ir::BoundaryHookOp::Exit,
                                rule_id: tk,
                            });
                        }
                    }
                    inner_body.push(LirStmt::LayoutExit {
                        close_kind: lb.close_kind,
                    });
                    body.push(LirStmt::If {
                        cond: LirExpr::LayoutEnter {
                            metric,
                            rule,
                            open_kind: lb.open_kind,
                        },
                        then_body: inner_body,
                        else_body: vec![LirStmt::EmitMissing],
                    });
                } else {
                    for (idx, it) in items.iter().enumerate() {
                        let btarget_kind =
                            find_boundary_target_kind(it, btarget, compiled, r.syntax_kind);
                        if let Some(target_kind) = btarget_kind {
                            body.push(LirStmt::BoundaryHook {
                                op: lignin_grammar_ir::BoundaryHookOp::Enter,
                                rule_id: target_kind,
                            });
                        }
                        // Recover before consuming the closing delimiter owned by this
                        // sequence. A delimiter in an outer recovery frame stays untouched.
                        if r.recover_consume
                            && idx + 1 == items.len()
                            && let CompiledSeqItem::Token {
                                kind,
                                required: true,
                            } = it
                            && r.recover_until.contains(kind)
                        {
                            let mut stop = recovery_stop();
                            // A guarded list can stop before syntax belonging to
                            // its caller, even when the closing token is missing.
                            if let Some((_, CompiledSeqItem::Guard { pred, .. })) = tail {
                                let guard = ctx.lower_ctx_cond(pred);
                                if read_only_guard(&guard) {
                                    stop = LirExpr::OrElse(
                                        Box::new(stop),
                                        Box::new(LirExpr::Cmp(
                                            CmpOp::Eq,
                                            Box::new(guard),
                                            Box::new(LirExpr::Const32(0)),
                                        )),
                                    );
                                }
                            }
                            body.push(LirStmt::If {
                                cond: stop,
                                then_body: vec![],
                                else_body: vec![
                                    LirStmt::EmitDiag {
                                        code: 1002,
                                        msg_id: ctx.intern_str(
                                            "unexpected input before closing delimiter",
                                        ),
                                    },
                                    LirStmt::RecoveryOp(RecoveryAction::SkipBalanced {
                                        layout_guard: true,
                                    }),
                                ],
                            });
                        }
                        emit_seq_item_lir(it, &mut body, &mut locals, &mut ctx);
                        if r.cut_after == Some(idx + 1) {
                            body.push(LirStmt::Action(Action::Cut));
                        }
                        if r.retry.as_ref().is_some_and(|r| r.after_item == idx + 1)
                            && let Some(dispatch) = &retry_dispatch
                        {
                            body.push(dispatch.clone());
                        }
                        if let Some(target_kind) = btarget_kind {
                            body.push(LirStmt::BoundaryHook {
                                op: lignin_grammar_ir::BoundaryHookOp::Exit,
                                rule_id: target_kind,
                            });
                        }
                    }
                }
                body.push(LirStmt::FinishNode);
                for op in &r.cover_tables {
                    use lignin_base::cover::{RETAG, TABLE};
                    let mut reshape = |table| {
                        let op_id = TABLE | ctx.tables.len() as u16;
                        ctx.tables.push(table);
                        LirStmt::ReshapeEvents {
                            start_local: mark,
                            op_id,
                        }
                    };
                    if let [RETAG, token, same_line, yes, no, ref allowed @ ..] = **op {
                        let mut cond = LirExpr::Cmp(
                            CmpOp::Eq,
                            Box::new(LirExpr::Peek(PeekQuery::Kind { lookahead: 0 })),
                            Box::new(LirExpr::Const32(token)),
                        );
                        if same_line != 0 {
                            cond = LirExpr::AndThen(
                                Box::new(cond),
                                Box::new(LirExpr::Cmp(
                                    CmpOp::Eq,
                                    Box::new(LirExpr::Peek(PeekQuery::LayoutFlag {
                                        lookahead: 0,
                                        flag_mask: 1,
                                    })),
                                    Box::new(LirExpr::Const32(0)),
                                )),
                            );
                        }
                        let mut matched = vec![RETAG, yes];
                        matched.extend_from_slice(allowed);
                        body.push(LirStmt::If {
                            cond,
                            then_body: vec![reshape(matched)],
                            else_body: vec![reshape(vec![RETAG, no])],
                        });
                    } else {
                        body.push(reshape(op.clone()));
                    }
                }
            }
            CompiledRuleBody::Choice(branches) => {
                emit_choice_branches(
                    branches,
                    r.syntax_kind,
                    &mut body,
                    &mut locals,
                    &mut ctx,
                    None,
                );
            }
            CompiledRuleBody::Pratt {
                atoms,
                precs,
                line_continuation,
            } => {
                let bp_fn_name = format!("{fname}_bp");
                // Wrapper `parse_<name>()` calls `parse_<name>_bp(0)`
                body.push(LirStmt::Call {
                    func_name: bp_fn_name.clone(),
                    args: vec![LirExpr::Const32(0)],
                });
                // Emit `parse_<name>_bp(min_bp: U32)`
                // Trial checkpoints are indexed after both min_bp and the
                // expression marker. Keep them in one index space during emission.
                let mut bp_slots = vec![LirType::U32, LirType::U32];
                let marker_local: u16 = 1;
                let mut bp_body = Vec::new();
                bp_body.push(LirStmt::LocalSet(marker_local, LirExpr::EventMark));

                // Resolve explicit guards and trials before prefix operators. This permits e.g.
                // a generic arrow and a prefix expression to share the same token.
                let (guarded_atoms, plain_atoms): (Vec<_>, Vec<_>) = atoms
                    .iter()
                    .cloned()
                    .partition(|b| b.is_try || !b.peek.is_empty() || b.ctx_cond.is_some());
                let mut atom_body = Vec::new();
                emit_choice_branches(
                    &plain_atoms,
                    r.syntax_kind,
                    &mut atom_body,
                    &mut bp_slots,
                    &mut ctx,
                    None,
                );
                let mut prefix_arms = Vec::new();
                for pr in precs
                    .iter()
                    .rev()
                    .filter(|p| p.fixity == PrattFixity::Prefix)
                {
                    let arm_body = vec![
                        LirStmt::StartNode {
                            kind: pr.op_kind,
                            is_list: false,
                            ctx_hazard: 0,
                        },
                        LirStmt::Bump {
                            expected_kind: None,
                            required: true,
                        },
                        LirStmt::Call {
                            func_name: bp_fn_name.clone(),
                            args: vec![LirExpr::Const32(pr.bp)],
                        },
                        LirStmt::FinishNode,
                    ];
                    let arm_body = if let Some(bit) = pr.unless_bit {
                        vec![LirStmt::If {
                            cond: LirExpr::Alu(
                                AluOp::And,
                                Box::new(LirExpr::CtxMaskGet),
                                Box::new(LirExpr::Const32(1u32 << bit)),
                            ),
                            then_body: atom_body.clone(),
                            else_body: arm_body,
                        }]
                    } else {
                        arm_body
                    };
                    let when = pr.when.as_deref().map(|p| ctx.lower_ctx_cond(p));
                    for &tk in pr.tokens.iter().rev() {
                        insert_operator_arm(
                            &mut prefix_arms,
                            tk,
                            when.as_ref(),
                            &arm_body,
                            &atom_body,
                        );
                    }
                }
                prefix_arms.reverse();
                let mut prefix_or_atom = Vec::new();
                if prefix_arms.is_empty() {
                    prefix_or_atom.extend(atom_body);
                } else {
                    prefix_or_atom.push(LirStmt::Switch {
                        scrutinee: LirExpr::Peek(PeekQuery::Kind { lookahead: 0 }),
                        arms: prefix_arms,
                        default: atom_body,
                    });
                }
                emit_choice_branches(
                    &guarded_atoms,
                    r.syntax_kind,
                    &mut bp_body,
                    &mut bp_slots,
                    &mut ctx,
                    Some(prefix_or_atom),
                );

                // 2. Pratt Postfix / Infix precedence loop with Precede & Layer 4 incomplete-RHS recovery
                let loop_lbl = ctx.alloc_label();
                let mut loop_inner = Vec::new();

                if let Some(bit) = line_continuation {
                    let nl_disallowed = LirExpr::AndThen(
                        Box::new(LirExpr::Cmp(
                            CmpOp::Eq,
                            Box::new(LirExpr::Alu(
                                AluOp::And,
                                Box::new(LirExpr::CtxMaskGet),
                                Box::new(LirExpr::Const32(1u32 << bit)),
                            )),
                            Box::new(LirExpr::Const32(0)),
                        )),
                        Box::new(LirExpr::Peek(PeekQuery::LayoutFlag {
                            lookahead: 0,
                            flag_mask: 1 << 0,
                        })),
                    );
                    loop_inner.push(LirStmt::BrIf {
                        label: loop_lbl,
                        cond: nl_disallowed,
                    });
                }

                let mut op_arms: Vec<(u32, Vec<LirStmt>)> = Vec::new();
                for pr in precs
                    .iter()
                    .rev()
                    .filter(|p| p.fixity != PrattFixity::Prefix)
                {
                    let l_bp = pr.bp;
                    let r_bp = match pr.fixity {
                        PrattFixity::InfixLeft => pr.bp.saturating_add(1),
                        PrattFixity::InfixRight => pr.bp,
                        PrattFixity::InfixNone => pr.bp.saturating_add(1),
                        PrattFixity::Postfix => pr.bp,
                        PrattFixity::Prefix => pr.bp,
                    };
                    let trigger_tokens = compiled.pratt_triggers(pr);
                    let mut op_then = vec![LirStmt::Precede {
                        marker_local,
                        kind: pr.op_kind,
                    }];
                    if let Some(pf_rule) = &pr.postfix_rule {
                        op_then.push(ctx.call(pf_rule, None));
                    } else if pr.fixity == PrattFixity::Postfix {
                        op_then.push(LirStmt::Bump {
                            expected_kind: None,
                            required: true,
                        });
                    } else {
                        op_then.push(LirStmt::Bump {
                            expected_kind: None,
                            required: true,
                        });
                        // Keep the missing operand in the tree and surface it to diagnostic consumers.
                        op_then.push(LirStmt::If {
                            cond: LirExpr::Peek(PeekQuery::LayoutFlag {
                                lookahead: 0,
                                flag_mask: 1 << 3,
                            }),
                            then_body: vec![
                                LirStmt::EmitDiag {
                                    code: 1004,
                                    msg_id: ctx.intern_str("expected operand after operator"),
                                },
                                LirStmt::EmitMissing,
                            ],
                            else_body: vec![LirStmt::Call {
                                func_name: bp_fn_name.clone(),
                                args: vec![LirExpr::Const32(r_bp)],
                            }],
                        });
                    }
                    op_then.push(LirStmt::FinishNode);
                    if pr.fixity == PrattFixity::InfixNone {
                        op_then.push(LirStmt::Br(loop_lbl));
                    }

                    let op_body = if let Some(gbit) = pr.unless_bit {
                        vec![LirStmt::If {
                            cond: LirExpr::Alu(
                                AluOp::And,
                                Box::new(LirExpr::CtxMaskGet),
                                Box::new(LirExpr::Const32(1u32 << gbit)),
                            ),
                            then_body: vec![LirStmt::Br(loop_lbl)],
                            else_body: op_then,
                        }]
                    } else {
                        op_then
                    };

                    let guarded_arm = vec![LirStmt::If {
                        cond: LirExpr::Cmp(
                            CmpOp::Lt,
                            Box::new(LirExpr::Const32(l_bp)),
                            Box::new(LirExpr::LocalGet(0)), // min_bp
                        ),
                        then_body: vec![LirStmt::Br(loop_lbl)],
                        else_body: op_body,
                    }];

                    let when = pr.when.as_deref().map(|p| ctx.lower_ctx_cond(p));
                    for tk in trigger_tokens.into_iter().rev() {
                        insert_operator_arm(
                            &mut op_arms,
                            tk,
                            when.as_ref(),
                            &guarded_arm,
                            &[LirStmt::Br(loop_lbl)],
                        );
                    }
                }
                op_arms.reverse();
                if !op_arms.is_empty() {
                    loop_inner.push(LirStmt::Switch {
                        scrutinee: LirExpr::Peek(PeekQuery::Kind { lookahead: 0 }),
                        arms: op_arms,
                        default: vec![LirStmt::Br(loop_lbl)],
                    });
                    bp_body.push(LirStmt::Loop {
                        label: loop_lbl,
                        body: loop_inner,
                    });
                }

                let bp_locals = bp_slots.split_off(1);
                functions.push(LirFunction {
                    name: bp_fn_name,
                    rule_kind: r.syntax_kind,
                    params: bp_slots,
                    locals: bp_locals,
                    ret: None,
                    body: bp_body,
                });
            }
        }

        body.extend(cleanup);
        functions.push(LirFunction {
            name: fname,
            rule_kind: r.syntax_kind,
            params: Vec::new(),
            locals,
            ret: None,
            body,
        });
    }

    let (has_lexical_asi, asi_token, asi_triggers) = if let Some(a) = &compiled.asi {
        (true, a.token_kind, a.triggers.clone())
    } else {
        (false, 0, Vec::new())
    };

    if ctx.tables.len() > lignin_base::cover::TABLE as usize {
        return Err(LowerError::Validation(vec![ValidationError::Capacity(
            "LIR table",
        )]));
    }
    if let Some(message) = ctx.predicate_error {
        return Err(LowerError::Predicate(message));
    }
    Ok(LirModule {
        predicates: ctx.predicates,
        language_name: compiled.language_name.clone(),
        root_func,
        mode_count: compiled.modes.len() as u16,
        recovery_delimiters: compiled.recovery_delimiters.clone(),
        has_lexical_asi,
        asi_token,
        asi_triggers,
        functions,
        tables: ctx.tables,
        strings: ctx.strings,
    })
}

// A list of independent items can resume at the next item starter. A list
// with separators instead recovers as a unit at its closing delimiter.
fn recovery_list<'a>(
    rule: &CompiledRule,
    items: &'a [CompiledSeqItem],
    root: bool,
) -> Option<(u16, &'a CompiledSeqItem)> {
    use CompiledSeqItem as Item;
    if !rule.recover_consume {
        return None;
    }
    let tail = match items {
        [
            ..,
            item,
            Item::Token {
                kind,
                required: true,
            },
        ] if rule.recover_until.contains(kind) => item,
        [.., item] if root => item,
        _ => return None,
    };
    let Item::Field { item, .. } = tail else {
        return None;
    };
    let Item::RepeatZero { list_kind, item } = item.as_ref() else {
        return None;
    };
    Some((*list_kind, item))
}

fn recovery_stop() -> LirExpr {
    LirExpr::OrElse(
        Box::new(LirExpr::RecoveryContains {
            kind_expr: Box::new(LirExpr::Peek(PeekQuery::Kind { lookahead: 0 })),
        }),
        Box::new(LirExpr::Peek(PeekQuery::LayoutFlag {
            lookahead: 0,
            flag_mask: 1 << 3,
        })),
    )
}

fn find_boundary_target_kind(
    it: &CompiledSeqItem,
    btarget: Option<&(bool, String)>,
    compiled: &CompiledGrammarIr,
    fallback: u16,
) -> Option<u16> {
    let (_, fname) = btarget?;
    match it {
        CompiledSeqItem::Field { name, item } if name == fname => {
            Some(resolve_boundary_target_kind(item, compiled, fallback))
        }
        CompiledSeqItem::Optional(opt_inner) => match opt_inner.as_ref() {
            CompiledSeqItem::Field { name, item } if name == fname => {
                Some(resolve_boundary_target_kind(item, compiled, fallback))
            }
            _ => None,
        },
        _ => None,
    }
}

fn branch_body(b: &CompiledBranch, choice_kind: u16, ctx: &LirEmitCtx<'_>) -> Vec<LirStmt> {
    let is_tok = ctx.compiled.tokens.iter().any(|t| t.name == b.target_rule);
    if is_tok {
        // A bare token needs an owning node for typed lists and Pratt's Precede marker.
        vec![
            LirStmt::StartNode {
                kind: choice_kind,
                is_list: false,
                ctx_hazard: 0,
            },
            LirStmt::Bump {
                expected_kind: Some(b.target_kind),
                required: true,
            },
            LirStmt::FinishNode,
        ]
    } else {
        let call = ctx.call(&b.target_rule, None);
        match b.argument {
            Some(arg) => vec![
                LirStmt::Action(Action::Push(arg)),
                call,
                LirStmt::Action(Action::Pop),
            ],
            None => vec![call],
        }
    }
}

fn emit_choice_branches(
    branches: &[CompiledBranch],
    choice_kind: u16,
    body: &mut Vec<LirStmt>,
    locals: &mut Vec<LirType>,
    ctx: &mut LirEmitCtx<'_>,
    prefix_or_atom: Option<Vec<LirStmt>>,
) {
    // Explicit alternatives are ordered. Each successful arm leaves this block.
    // In particular a failed try falls through without duplicating all later arms.
    let mut tests = Vec::new();
    let mut arms = Vec::new();
    let mut default_arm = None;
    for b in branches {
        if b.is_try || !b.peek.is_empty() || b.ctx_cond.is_some() {
            tests.push(b);
        } else {
            let arm = branch_body(b, choice_kind, ctx);
            if default_arm.is_none() && ctx.compiled.nullable_rules.contains(&b.target_rule) {
                default_arm = Some(arm.clone());
            }
            arms.extend(b.first_tokens.iter().map(|&tk| (tk as u32, arm.clone())));
        }
    }
    let kind = || LirExpr::Peek(PeekQuery::Kind { lookahead: 0 });
    let fallback = prefix_or_atom.unwrap_or_else(|| {
        vec![LirStmt::Switch {
            scrutinee: kind(),
            arms,
            default: default_arm.unwrap_or_else(|| vec![LirStmt::EmitMissing]),
        }]
    });
    if tests.is_empty() {
        body.extend(fallback);
        return;
    }
    let label = ctx.alloc_label();
    let mut dispatch = Vec::new();
    for run in tests.chunk_by(|a, b| a.peek.len() > 1 && b.peek.len() > 1 && a.peek[0] == b.peek[0])
    {
        let skip = usize::from(run.len() > 1);
        let mut group = Vec::new();
        for b in run {
            let mut arm = branch_body(b, choice_kind, ctx);
            if b.is_try {
                let checkpoint_local = locals.len() as u16;
                locals.push(LirType::U32);
                arm.insert(0, LirStmt::LocalSet(checkpoint_local, LirExpr::Checkpoint));
                arm.push(LirStmt::BrIf {
                    label,
                    cond: LirExpr::TryCommit { checkpoint_local },
                });
                arm.push(LirStmt::Rollback { checkpoint_local });
            } else {
                arm.push(LirStmt::Br(label));
            }
            if !b.peek.is_empty() {
                let mut cond = build_peek_cond_from(
                    &b.peek[skip..],
                    skip as u8,
                    &ctx.compiled.token_kind_by_name,
                    &ctx.compiled.tokens,
                    &mut ctx.strings,
                    &mut ctx.predicate_error,
                );
                if let Some(cc) = &b.ctx_cond {
                    cond = combine_guard(AluOp::And, cond, ctx.lower_ctx_cond(cc));
                }
                group.push(LirStmt::If {
                    cond,
                    then_body: arm,
                    else_body: vec![],
                });
            } else {
                // A context guard also requires the target FIRST set. Keep
                // diagnostic-producing layout checks outside the dispatch.
                let mut cond = b.ctx_cond.as_deref().map(|p| ctx.lower_ctx_cond(p));
                if let Some(cond) = cond.take_if(|expr| read_only_guard(expr)) {
                    arm = vec![LirStmt::If {
                        cond,
                        then_body: arm,
                        else_body: vec![],
                    }];
                }
                if !b.first_tokens.is_empty() {
                    arm = vec![LirStmt::Switch {
                        scrutinee: kind(),
                        arms: b
                            .first_tokens
                            .iter()
                            .map(|&tk| (tk as u32, arm.clone()))
                            .collect(),
                        default: vec![],
                    }];
                }
                if let Some(cond) = cond {
                    arm = vec![LirStmt::If {
                        cond,
                        then_body: arm,
                        else_body: vec![],
                    }];
                }
                group.extend(arm);
            }
        }
        if skip != 0 {
            let cond = build_peek_cond_from(
                &run[0].peek[..1],
                0,
                &ctx.compiled.token_kind_by_name,
                &ctx.compiled.tokens,
                &mut ctx.strings,
                &mut ctx.predicate_error,
            );
            dispatch.push(LirStmt::If {
                cond,
                then_body: group,
                else_body: vec![],
            });
        } else {
            dispatch.extend(group);
        }
    }
    dispatch.extend(fallback);
    body.push(LirStmt::Block {
        label,
        body: dispatch,
    });
}

#[allow(clippy::too_many_arguments)]
fn emit_layout_seq_item(
    item: &CompiledSeqItem,
    misalign: LirMisalignPolicy,
    close_on_table: Option<u32>,
    body: &mut Vec<LirStmt>,
    locals: &mut Vec<LirType>,
    ctx: &mut LirEmitCtx<'_>,
) {
    match item {
        CompiledSeqItem::Field { item, .. } => {
            emit_layout_seq_item(item, misalign, close_on_table, body, locals, ctx);
        }
        CompiledSeqItem::RepeatOne { item, list_kind }
        | CompiledSeqItem::RepeatZero { item, list_kind } => {
            let lbl = ctx.alloc_label();
            body.push(LirStmt::StartNode {
                kind: *list_kind,
                is_list: true,
                ctx_hazard: 0,
            });
            let mut inner_body = Vec::new();
            emit_seq_item_lir(item, &mut inner_body, locals, ctx);
            body.push(LirStmt::Loop {
                label: lbl,
                body: vec![LirStmt::If {
                    cond: LirExpr::LayoutCheck {
                        misalign,
                        close_on_table,
                    },
                    then_body: inner_body,
                    else_body: vec![LirStmt::Br(lbl)],
                }],
            });
            body.push(LirStmt::FinishNode);
        }
        _ => emit_seq_item_lir(item, body, locals, ctx),
    }
}

fn emit_seq_item_lir(
    item: &CompiledSeqItem,
    body: &mut Vec<LirStmt>,
    locals: &mut Vec<LirType>,
    ctx: &mut LirEmitCtx<'_>,
) {
    match item {
        CompiledSeqItem::Bind { kind, class } => {
            body.push(LirStmt::Action(Action::Bind {
                kind: *kind,
                class: *class,
            }));
            body.push(LirStmt::Bump {
                expected_kind: Some(*kind),
                required: true,
            });
        }
        CompiledSeqItem::Token { kind, .. } => {
            // FIRST sets already decide whether an optional, repeated or
            // alternative sequence is entered. Once selected, the sequence
            // must consume each terminal, including closing delimiters.
            body.push(LirStmt::Bump {
                expected_kind: Some(*kind),
                required: true,
            });
        }
        CompiledSeqItem::TokText { kind, text } => {
            let sid = ctx.intern_str(text);
            body.push(LirStmt::If {
                cond: LirExpr::Peek(PeekQuery::TextEq {
                    lookahead: 0,
                    str_id: sid,
                }),
                then_body: vec![LirStmt::Bump {
                    expected_kind: Some(*kind),
                    required: true,
                }],
                else_body: vec![LirStmt::EmitMissing],
            });
        }
        CompiledSeqItem::Rule { name, .. } => {
            body.push(ctx.call(name, None));
        }
        CompiledSeqItem::CallWithCtx {
            name,
            ctx_overrides,
            min_bp,
            argument,
            ..
        } => {
            let saved_local = (!ctx_overrides.is_empty()).then(|| {
                let saved_local = locals.len() as u16;
                locals.push(LirType::U32);
                body.push(LirStmt::LocalSet(saved_local, LirExpr::CtxMaskGet));
                let mut set_mask = 0u32;
                let mut clear_mask = 0u32;
                for &(bit, val) in ctx_overrides {
                    if val {
                        set_mask |= 1u32 << bit;
                    } else {
                        clear_mask |= 1u32 << bit;
                    }
                }
                let mut new_ctx = LirExpr::LocalGet(saved_local);
                if clear_mask != 0 {
                    new_ctx = LirExpr::Alu(
                        AluOp::And,
                        Box::new(new_ctx),
                        Box::new(LirExpr::Const32(!clear_mask & 0xFF)),
                    );
                }
                if set_mask != 0 {
                    new_ctx = LirExpr::Alu(
                        AluOp::Or,
                        Box::new(new_ctx),
                        Box::new(LirExpr::Const32(set_mask)),
                    );
                }
                body.push(LirStmt::CtxMaskSet(new_ctx));
                saved_local
            });
            if let Some(arg) = argument {
                body.push(LirStmt::Action(Action::Push(*arg)));
            }
            body.push(ctx.call(name, *min_bp));
            if argument.is_some() {
                body.push(LirStmt::Action(Action::Pop));
            }
            if let Some(saved_local) = saved_local {
                body.push(LirStmt::CtxMaskSet(LirExpr::LocalGet(saved_local)));
            }
        }
        CompiledSeqItem::Field { item, .. } => {
            emit_seq_item_lir(item, body, locals, ctx);
        }
        CompiledSeqItem::Guard { pred, item } => {
            let cond = ctx.lower_ctx_cond(pred);
            let mut then_body = Vec::new();
            emit_seq_item_lir(item, &mut then_body, locals, ctx);
            body.push(LirStmt::If {
                cond,
                then_body,
                else_body: vec![LirStmt::EmitEmpty],
            });
        }
        CompiledSeqItem::WithLexMode { mode_id, items } => {
            let save_local = locals.len() as u16;
            locals.push(LirType::U32);
            body.push(LirStmt::LocalSet(
                save_local,
                LirExpr::LexModeOp(LexModeAction::Get),
            ));
            body.push(LirStmt::LexModeSet(*mode_id));
            for sub in items {
                emit_seq_item_lir(sub, body, locals, ctx);
            }
            body.push(LirStmt::LexModeRestore(save_local));
        }
        CompiledSeqItem::Virtual {
            kind,
            anchor_before_trivia,
            when,
        } => {
            let emit = LirStmt::EmitVirtual {
                kind: *kind,
                before_trivia: *anchor_before_trivia,
                threshold_col: u32::MAX,
            };
            // A virtual token is the fallback arm of an alternative. Its
            // condition must hold or the required separator is missing.
            body.push(if let Some(when) = when {
                LirStmt::If {
                    cond: ctx.lower_ctx_cond(when),
                    then_body: vec![emit],
                    else_body: vec![LirStmt::EmitMissing],
                }
            } else {
                emit
            });
        }
        CompiledSeqItem::Optional(inner) => {
            let mut f = BTreeSet::new();
            collect_compiled_first(
                inner,
                &ctx.compiled.first_sets,
                &ctx.compiled.nullable_rules,
                &mut f,
            );
            let mut then_body = Vec::new();
            emit_seq_item_lir(inner, &mut then_body, locals, ctx);
            let arms = f
                .into_iter()
                .map(|tk| (tk as u32, then_body.clone()))
                .collect();
            body.push(LirStmt::Switch {
                scrutinee: LirExpr::Peek(PeekQuery::Kind { lookahead: 0 }),
                arms,
                default: vec![LirStmt::EmitEmpty],
            });
        }
        CompiledSeqItem::OptionalGroup { group_kind, items } => {
            let mut f = BTreeSet::new();
            for sub in items {
                collect_compiled_first(
                    sub,
                    &ctx.compiled.first_sets,
                    &ctx.compiled.nullable_rules,
                    &mut f,
                );
                if !is_compiled_nullable(sub, &ctx.compiled.nullable_rules) {
                    break;
                }
            }
            let mut then_body = vec![LirStmt::StartNode {
                kind: *group_kind,
                is_list: false,
                ctx_hazard: 0,
            }];
            for sub in items {
                emit_seq_item_lir(sub, &mut then_body, locals, ctx);
            }
            then_body.push(LirStmt::FinishNode);
            let arms = f
                .into_iter()
                .map(|tk| (tk as u32, then_body.clone()))
                .collect();
            body.push(LirStmt::Switch {
                scrutinee: LirExpr::Peek(PeekQuery::Kind { lookahead: 0 }),
                arms,
                default: vec![LirStmt::EmitEmpty],
            });
        }
        repetition @ (CompiledSeqItem::RepeatZero { item, list_kind }
        | CompiledSeqItem::RepeatOne { item, list_kind }) => {
            let mut f = BTreeSet::new();
            collect_compiled_first(
                item,
                &ctx.compiled.first_sets,
                &ctx.compiled.nullable_rules,
                &mut f,
            );
            let lbl = ctx.alloc_label();
            body.push(LirStmt::StartNode {
                kind: *list_kind,
                is_list: true,
                ctx_hazard: 0,
            });
            let required = matches!(repetition, CompiledSeqItem::RepeatOne { .. });
            let mut inner_body = Vec::new();
            if let CompiledSeqItem::Guard { pred, item } = item.as_ref() {
                let mut then_body = Vec::new();
                emit_seq_item_lir(item, &mut then_body, locals, ctx);
                let cond = ctx.lower_ctx_cond(pred);
                if required {
                    body.push(LirStmt::If {
                        cond: cond.clone(),
                        then_body: then_body.clone(),
                        else_body: vec![LirStmt::EmitMissing],
                    });
                }
                inner_body.push(LirStmt::If {
                    cond,
                    then_body,
                    else_body: vec![LirStmt::Br(lbl)],
                });
            } else {
                emit_seq_item_lir(item, &mut inner_body, locals, ctx);
                if required {
                    body.extend_from_slice(&inner_body);
                }
            }
            let arms: Vec<(u32, Vec<LirStmt>)> = f
                .into_iter()
                .map(|tk| (tk as u32, inner_body.clone()))
                .collect();
            // Preserve a stray token and retry FIRST(item) without stealing
            // a delimiter owned by this or an enclosing recovery frame.
            let default = if ctx.recovering_list == Some(*list_kind) {
                vec![
                    LirStmt::BrIf {
                        label: lbl,
                        cond: recovery_stop(),
                    },
                    LirStmt::EmitDiag {
                        code: 1002,
                        msg_id: ctx.intern_str("unexpected token between items"),
                    },
                    LirStmt::StartNode {
                        kind: 0x0FFE,
                        is_list: false,
                        ctx_hazard: 0,
                    },
                    LirStmt::Bump {
                        expected_kind: None,
                        required: true,
                    },
                    LirStmt::FinishNode,
                ]
            } else {
                vec![LirStmt::Br(lbl)]
            };
            body.push(LirStmt::Loop {
                label: lbl,
                body: vec![LirStmt::Switch {
                    scrutinee: LirExpr::Peek(PeekQuery::Kind { lookahead: 0 }),
                    arms,
                    default,
                }],
            });
            body.push(LirStmt::FinishNode);
        }
        CompiledSeqItem::Seq(items) => {
            for sub in items {
                emit_seq_item_lir(sub, body, locals, ctx);
            }
        }
        CompiledSeqItem::Alt(items) => {
            let mut virtual_fallback: Option<Vec<LirStmt>> = None;
            let mut arm_map: BTreeMap<u32, Vec<LirStmt>> = BTreeMap::new();
            // Fold branches in reverse so a failed guard falls through to the next branch with
            // the same first token.
            for sub in items.iter().rev() {
                if matches!(sub, CompiledSeqItem::Virtual { .. }) {
                    let mut fb = Vec::new();
                    emit_seq_item_lir(sub, &mut fb, locals, ctx);
                    virtual_fallback = Some(fb);
                    continue;
                }
                if let CompiledSeqItem::Guard { pred, item } = sub {
                    let mut f = BTreeSet::new();
                    collect_compiled_first(
                        item,
                        &ctx.compiled.first_sets,
                        &ctx.compiled.nullable_rules,
                        &mut f,
                    );
                    let cond = ctx.lower_ctx_cond(pred);
                    let mut then_body = Vec::new();
                    emit_seq_item_lir(item, &mut then_body, locals, ctx);
                    for tk in f {
                        let else_body = arm_map
                            .remove(&(tk as u32))
                            .unwrap_or_else(|| vec![LirStmt::EmitMissing]);
                        arm_map.insert(
                            tk as u32,
                            vec![LirStmt::If {
                                cond: cond.clone(),
                                then_body: then_body.clone(),
                                else_body,
                            }],
                        );
                    }
                    continue;
                }
                let mut f = BTreeSet::new();
                collect_compiled_first(
                    sub,
                    &ctx.compiled.first_sets,
                    &ctx.compiled.nullable_rules,
                    &mut f,
                );
                let mut arm_body = Vec::new();
                emit_seq_item_lir(sub, &mut arm_body, locals, ctx);
                if is_compiled_nullable(sub, &ctx.compiled.nullable_rules) {
                    virtual_fallback = Some(arm_body.clone());
                }
                for tk in f {
                    arm_map.insert(tk as u32, arm_body.clone());
                }
            }
            let arms: Vec<(u32, Vec<LirStmt>)> = arm_map.into_iter().collect();
            body.push(LirStmt::Switch {
                scrutinee: LirExpr::Peek(PeekQuery::Kind { lookahead: 0 }),
                arms,
                default: virtual_fallback.unwrap_or_else(|| vec![LirStmt::EmitMissing]),
            });
        }
    }
}

fn build_peek_cond_from(
    pats: &[PeekPat],
    base_la: u8,
    token_kind_by_name: &BTreeMap<String, u16>,
    tokens: &[CompiledToken],
    strings: &mut Vec<String>,
    error: &mut Option<String>,
) -> LirExpr {
    if pats.len() + base_la as usize > 256 {
        *error = Some("peek exceeds 256 tokens".into());
        return LirExpr::Const32(0);
    }
    let mut cond: Option<LirExpr> = None;
    for (i, pat) in pats.iter().enumerate() {
        let la = base_la + i as u8;
        let term = match pat {
            PeekPat::Wildcard => continue,
            PeekPat::TokenKind(name) => {
                let Some(&tk) = token_kind_by_name.get(name) else {
                    *error = Some(format!("unknown peek token {}", name));
                    return LirExpr::Const32(0);
                };
                LirExpr::Cmp(
                    CmpOp::Eq,
                    Box::new(LirExpr::Peek(PeekQuery::Kind { lookahead: la })),
                    Box::new(LirExpr::Const32(tk as u32)),
                )
            }
            PeekPat::Literal(lit) => {
                if let Some(tk) = tokens
                    .iter()
                    .find(|t| t.static_text.as_deref() == Some(lit.as_str()))
                    .map(|t| t.kind)
                {
                    LirExpr::Cmp(
                        CmpOp::Eq,
                        Box::new(LirExpr::Peek(PeekQuery::Kind { lookahead: la })),
                        Box::new(LirExpr::Const32(tk as u32)),
                    )
                } else {
                    // A contextual keyword has no dedicated token kind.
                    let sid = if let Some(p) = strings.iter().position(|x| x == lit) {
                        p as u32
                    } else {
                        let id = strings.len() as u32;
                        strings.push(lit.clone());
                        id
                    };
                    LirExpr::Peek(PeekQuery::TextEq {
                        lookahead: la,
                        str_id: sid,
                    })
                }
            }
            PeekPat::TokText { kind, text } => {
                let Some(&tk) = token_kind_by_name.get(kind) else {
                    *error = Some(format!("unknown peek token {}", kind));
                    return LirExpr::Const32(0);
                };
                let sid = if let Some(p) = strings.iter().position(|x| x == text) {
                    p as u32
                } else {
                    let id = strings.len() as u32;
                    strings.push(text.clone());
                    id
                };
                LirExpr::AndThen(
                    Box::new(LirExpr::Cmp(
                        CmpOp::Eq,
                        Box::new(LirExpr::Peek(PeekQuery::Kind { lookahead: la })),
                        Box::new(LirExpr::Const32(tk as u32)),
                    )),
                    Box::new(LirExpr::Peek(PeekQuery::TextEq {
                        lookahead: la,
                        str_id: sid,
                    })),
                )
            }
        };
        cond = Some(match cond {
            None => term,
            Some(prev) => LirExpr::AndThen(Box::new(prev), Box::new(term)),
        });
    }
    cond.unwrap_or(LirExpr::Const32(1))
}

/// Keep the surface field name intact for queries. The same accessor is
/// emitted in Rust and in the native bindings, where raw identifiers do not
/// have a portable spelling.
fn field_accessor_name(name: &str) -> String {
    let mut name = to_snake_case(name);
    if matches!(
        name.as_str(),
        "as" | "break"
            | "const"
            | "continue"
            | "crate"
            | "else"
            | "enum"
            | "extern"
            | "false"
            | "fn"
            | "for"
            | "if"
            | "impl"
            | "in"
            | "let"
            | "loop"
            | "match"
            | "mod"
            | "move"
            | "mut"
            | "pub"
            | "ref"
            | "return"
            | "self"
            | "static"
            | "struct"
            | "super"
            | "trait"
            | "true"
            | "type"
            | "unsafe"
            | "use"
            | "where"
            | "while"
            | "async"
            | "await"
            | "dyn"
            | "abstract"
            | "become"
            | "box"
            | "do"
            | "final"
            | "gen"
            | "macro"
            | "override"
            | "priv"
            | "try"
            | "typeof"
            | "unsized"
            | "virtual"
            | "yield"
            | "_"
            // JavaScript reserves this method for class construction.
            | "constructor"
            // Additional Python keywords in generated methods and stubs.
            | "and"
            | "assert"
            | "class"
            | "def"
            | "del"
            | "elif"
            | "except"
            | "finally"
            | "from"
            | "global"
            | "import"
            | "is"
            | "lambda"
            | "nonlocal"
            | "not"
            | "or"
            | "pass"
            | "raise"
            | "with"
    ) {
        name.insert_str(0, "field_");
    }
    name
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

#[test]
fn only_read_only_guards_can_be_skipped() {
    let check = LirExpr::LayoutCheck {
        misalign: LirMisalignPolicy::ConvergeTop,
        close_on_table: None,
    };
    let nested = combine_guard(AluOp::Or, check, LirExpr::Const32(1));
    assert!(matches!(nested, LirExpr::OrElse(..)));
    assert!(matches!(
        combine_guard(AluOp::And, LirExpr::Const32(0), nested),
        LirExpr::Alu(AluOp::And, ..)
    ));
}

#[test]
fn hazard_mask_tracks_negative_polarity_of_exact_context_symbols() {
    let bits = BTreeMap::from([("ctx".into(), 0), ("ctx_long".into(), 1)]);
    let mut hazards = BTreeMap::new();
    mark_ctx_hazard(
        r#"(and ctx (or (not ctx_long) (not (peek "ctx"))) (not (not ctx)))"#,
        "Node",
        &bits,
        &mut hazards,
    );
    assert_eq!(hazards["Node"], 2);
}
