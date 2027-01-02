//! Eight static checks for `.lig` grammars. The parser controls lexer modes and layout, so the
//! lexer must be stateless and make progress on every match.

use std::collections::{BTreeMap, BTreeSet};

use lignin_grammar_ir::{BoundaryMode, ChoiceBranchKind, RuleItem, SurfaceGrammarIr, TokenPattern};
use thiserror::Error;

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ValidationError {
    #[error("grammar exceeds {0} capacity")]
    Capacity(&'static str),
    #[error("{0}")]
    InvalidToken(String),
    #[error("[check 1: LL(1)] conflict in choice `{rule}` between branches")]
    Ll1Conflict { rule: String },
    #[error("[check 2: left-recursion] cycle detected involving rule `{rule}`")]
    LeftRecursion { rule: String },
    #[error("[check 3: lexer-mode] {message}")]
    LexerMode { message: String },
    #[error("[check 4: virtual-layout] {message}")]
    VirtualLayout { message: String },
    #[error("[check 5: template] recursive template `{template}` is forbidden")]
    RecursiveTemplate { template: String },
    #[error("[check 5: template] invalid or duplicate rewrite entry '{rule}'")]
    InvalidRewriteEntry { rule: String },
    #[error("[check 6: trait-impl] impl `{trait_name}` for `{node}`: {message}")]
    TraitImpl {
        trait_name: String,
        node: String,
        message: String,
    },
    #[error("[check 7: ctx] rule '{rule}' requires a declared boolean context flag '{flag}'")]
    InvalidContextFlag { rule: String, flag: String },
    #[error("[check 7: ctx] at most eight distinct context flags fit in the context mask")]
    ContextOverflow,
    #[error("[check 7: ctx] rule `{rule}` param `{param}` has unbounded ctx type `{ty}`")]
    UnboundedCtx {
        rule: String,
        param: String,
        ty: String,
    },
    #[error(
        "[check 8: boundary-leak] erased boundary target `{field}` referenced in interface rule `{rule}`"
    )]
    BoundaryLeak { rule: String, field: String },
}

pub fn validate_surface_grammar(ir: &SurfaceGrammarIr) -> Result<(), Vec<ValidationError>> {
    let mut errors = Vec::new();

    check_kinds(ir, &mut errors);
    if !errors.is_empty() {
        return Err(errors);
    }
    check_left_recursion(ir, &mut errors);
    check_lexer_modes(ir, &mut errors);
    check_virtual_and_layout(ir, &mut errors);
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

fn check_kinds(ir: &SurfaceGrammarIr, errors: &mut Vec<ValidationError>) {
    let mut tokens = BTreeSet::new();
    let mut real = BTreeSet::new();
    let mut trivia_kinds = BTreeMap::new();
    let mut modes = BTreeSet::new();
    for lexer in &ir.lexers {
        tokens.extend(&lexer.virtual_tokens);
        for mode in &lexer.modes {
            modes.insert(&mode.name);
            real.extend(mode.tokens.iter().map(|t| &t.name));
        }
        for (t, trivia) in
            lexer
                .trivia
                .iter()
                .map(|t| (t, true))
                .chain(lexer.modes.iter().flat_map(|m| {
                    m.trivia
                        .iter()
                        .map(|t| (t, true))
                        .chain(m.tokens.iter().map(|t| (t, false)))
                }))
        {
            tokens.insert(&t.name);
            if trivia_kinds
                .insert(&t.name, t.trivia_kind)
                .is_some_and(|kind| kind != t.trivia_kind)
            {
                errors.push(ValidationError::InvalidToken(format!(
                    "inconsistent trivia kind for {}",
                    t.name
                )));
            }
            if t.trivia_kind.is_some() != trivia
                || matches!(
                    t.trivia_kind,
                    Some(lignin_base::TriviaKind::Reserved0 | lignin_base::TriviaKind::Reserved1)
                )
            {
                errors.push(ValidationError::InvalidToken(format!(
                    "{}: trivia requires an explicit :kind, tokens forbid it",
                    t.name
                )));
            }
        }
    }
    if tokens.len() >= lignin_base::FIRST_RULE_KIND as usize {
        errors.push(ValidationError::Capacity("token (511)"));
    }
    if modes.len() >= lignin_base::CHECKPOINT_FIELD_LIMIT {
        errors.push(ValidationError::Capacity("lexer mode (1023)"));
    }
    let rules = ir.nodes.len() + ir.choices.len() + ir.pratts.len();
    let operators: BTreeSet<_> = ir
        .pratts
        .iter()
        .flat_map(|p| &p.precs)
        .map(|p| &p.op_name)
        .filter(|n| !n.is_empty())
        .collect();
    if rules + operators.len()
        > (lignin_base::FIRST_RESERVED_KIND - lignin_base::FIRST_RULE_KIND) as usize
    {
        errors.push(ValidationError::Capacity("12-bit syntax kind"));
    }
    let mut opens = BTreeSet::new();
    let mut closes = BTreeSet::new();
    for (open, close) in &ir.recovery_delimiters {
        closes.insert(close);
        if !real.contains(open) || !real.contains(close) || !opens.insert(open) {
            errors.push(ValidationError::InvalidToken(format!("invalid recovery delimiters ({open} {close}), expected real tokens and a unique opener")));
        }
    }
    for kind in opens.intersection(&closes) {
        errors.push(ValidationError::InvalidToken(format!(
            "ambiguous recovery delimiter {kind}"
        )));
    }
    for recovery in ir
        .nodes
        .iter()
        .filter_map(|n| n.recover.as_ref())
        .chain(ir.choices.iter().filter_map(|c| c.recover.as_ref()))
    {
        for name in &recovery.until {
            if !tokens.contains(name) {
                errors.push(ValidationError::InvalidToken(format!(
                    "unknown recovery token {name}"
                )));
            }
        }
    }
}

/// 1. Detect LL(1) conflicts using transitive FIRST sets. Explicit `guard` and `try` branches
///    resolve their own conflicts.
fn check_ll1_conflicts(ir: &SurfaceGrammarIr, errors: &mut Vec<ValidationError>) {
    let mut token_names = BTreeSet::new();
    for lex in &ir.lexers {
        for t in &lex.trivia {
            token_names.insert(t.name.as_str());
        }
        for v in &lex.virtual_tokens {
            token_names.insert(v.as_str());
        }
        for m in &lex.modes {
            for t in &m.tokens {
                token_names.insert(t.name.as_str());
            }
        }
    }
    let mut rule_firsts: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for n in &ir.nodes {
        rule_firsts.insert(&n.name, BTreeSet::new());
    }
    for c in &ir.choices {
        rule_firsts.insert(&c.name, BTreeSet::new());
    }
    for p in &ir.pratts {
        rule_firsts.insert(&p.name, BTreeSet::new());
    }
    // Fixed-point transitive FIRST propagation through nullable prefixes
    let mut changed = true;
    while changed {
        changed = false;
        for n in &ir.nodes {
            let mut add = BTreeSet::new();
            for it in &n.items {
                collect_item_first_transitive(it, &token_names, &rule_firsts, &mut add);
                if !is_surface_nullable(it) {
                    break;
                }
            }
            let entry = rule_firsts.get_mut(n.name.as_str()).unwrap();
            let before = entry.len();
            entry.extend(add);
            if entry.len() != before {
                changed = true;
            }
        }
        for c in &ir.choices {
            let mut add = BTreeSet::new();
            for b in &c.branches {
                collect_item_first_transitive(&b.item, &token_names, &rule_firsts, &mut add);
            }
            let entry = rule_firsts.get_mut(c.name.as_str()).unwrap();
            let before = entry.len();
            entry.extend(add);
            if entry.len() != before {
                changed = true;
            }
        }
        for p in &ir.pratts {
            let mut add = BTreeSet::new();
            for a in &p.atoms {
                collect_item_first_transitive(&a.item, &token_names, &rule_firsts, &mut add);
            }
            for pr in &p.precs {
                if pr.fixity == "prefix" {
                    for tok in &pr.tokens {
                        add.insert(format!("LIT:{tok}"));
                    }
                }
            }
            let entry = rule_firsts.get_mut(p.name.as_str()).unwrap();
            let before = entry.len();
            entry.extend(add);
            if entry.len() != before {
                changed = true;
            }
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
            collect_item_first_transitive(&b.item, &token_names, &rule_firsts, &mut heads);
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
    for p in &ir.pratts {
        let mut seen = BTreeSet::new();
        let mut conflicted = false;
        for a in &p.atoms {
            if !matches!(a.kind, ChoiceBranchKind::Default) {
                continue;
            }
            let mut heads = BTreeSet::new();
            collect_item_first_transitive(&a.item, &token_names, &rule_firsts, &mut heads);
            for h in heads {
                if !seen.insert(h) {
                    conflicted = true;
                }
            }
        }
        if conflicted {
            errors.push(ValidationError::Ll1Conflict {
                rule: p.name.clone(),
            });
        }
    }
}

fn is_surface_nullable(item: &RuleItem) -> bool {
    match item {
        RuleItem::Optional(_) | RuleItem::RepeatZero(_) | RuleItem::Virtual { .. } => true,
        RuleItem::Field { rule, .. } | RuleItem::Guard { item: rule, .. } => {
            is_surface_nullable(rule)
        }
        RuleItem::Seq(items) | RuleItem::WithLexMode { items, .. } => {
            items.iter().all(is_surface_nullable)
        }
        RuleItem::Alt(items) => items.iter().any(is_surface_nullable),
        _ => false,
    }
}

fn collect_item_first_transitive(
    item: &RuleItem,
    token_names: &BTreeSet<&str>,
    rule_firsts: &BTreeMap<&str, BTreeSet<String>>,
    out: &mut BTreeSet<String>,
) {
    match item {
        RuleItem::Literal(s) => {
            out.insert(format!("LIT:{s}"));
        }
        RuleItem::TokText { kind, text } => {
            out.insert(format!("TOK:{kind}:{text}"));
        }
        RuleItem::TokenOrRule(n) => {
            if token_names.contains(n.as_str()) {
                out.insert(format!("TK:{n}"));
            } else if let Some(sub) = rule_firsts.get(n.as_str()) {
                out.extend(sub.iter().cloned());
            }
        }
        RuleItem::Call { name, args, .. } if name == "bind" => {
            if let Some(token) = args.first() {
                collect_item_first_transitive(token, token_names, rule_firsts, out);
            }
        }
        RuleItem::Call { name, .. } => {
            if let Some(sub) = rule_firsts.get(name.as_str()) {
                out.extend(sub.iter().cloned());
            }
        }
        RuleItem::Field { rule, .. }
        | RuleItem::Guard { item: rule, .. }
        | RuleItem::Optional(rule)
        | RuleItem::RepeatZero(rule)
        | RuleItem::RepeatOne(rule) => {
            collect_item_first_transitive(rule, token_names, rule_firsts, out)
        }
        RuleItem::Seq(items) | RuleItem::WithLexMode { items, .. } => {
            for it in items {
                collect_item_first_transitive(it, token_names, rule_firsts, out);
                if !is_surface_nullable(it) {
                    break;
                }
            }
        }
        RuleItem::Alt(items) => {
            for it in items {
                collect_item_first_transitive(it, token_names, rule_firsts, out);
            }
        }
        _ => {}
    }
}

/// 2. Detect direct and indirect left recursion through nullable prefixes, choices and loops.
fn check_left_recursion(ir: &SurfaceGrammarIr, errors: &mut Vec<ValidationError>) {
    let mut adj: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for n in &ir.nodes {
        let entry = adj.entry(n.name.as_str()).or_default();
        for it in &n.items {
            collect_leading_rule_refs(it, entry);
            if !is_surface_nullable(it) {
                break;
            }
        }
    }
    for c in &ir.choices {
        let entry = adj.entry(c.name.as_str()).or_default();
        for b in &c.branches {
            collect_leading_rule_refs(&b.item, entry);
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

fn collect_leading_rule_refs<'a>(item: &'a RuleItem, out: &mut BTreeSet<&'a str>) {
    match item {
        RuleItem::TokenOrRule(s) | RuleItem::Call { name: s, .. } => {
            out.insert(s.as_str());
        }
        RuleItem::Field { rule, .. }
        | RuleItem::Guard { item: rule, .. }
        | RuleItem::Optional(rule)
        | RuleItem::RepeatZero(rule)
        | RuleItem::RepeatOne(rule) => collect_leading_rule_refs(rule, out),
        RuleItem::Seq(items) | RuleItem::WithLexMode { items, .. } => {
            for it in items {
                collect_leading_rule_refs(it, out);
                if !is_surface_nullable(it) {
                    break;
                }
            }
        }
        RuleItem::Alt(items) => {
            for it in items {
                collect_leading_rule_refs(it, out);
            }
        }
        _ => {}
    }
}

/// 3. Check lexer modes and termination. Reject implicit stack actions, empty matches, invalid
///    delimiters and cyclic inheritance. Require every `with-lex-mode` to name a declared mode.
fn check_lexer_modes(ir: &SurfaceGrammarIr, errors: &mut Vec<ValidationError>) {
    let mut declared = BTreeSet::new();
    let mut extends_map: BTreeMap<&str, &str> = BTreeMap::new();
    let mut first_mode: Option<&str> = None;
    for lex in &ir.lexers {
        for m in &lex.modes {
            if first_mode.is_none() {
                first_mode = Some(m.name.as_str());
            }
            declared.insert(m.name.as_str());
            if let Some(parent) = &m.extends {
                extends_map.insert(m.name.as_str(), parent.as_str());
            }
        }
        for t in lex.trivia.iter().chain(
            lex.modes
                .iter()
                .flat_map(|m| m.trivia.iter().chain(&m.tokens)),
        ) {
            if t.forbidden_stack_action {
                errors.push(ValidationError::LexerMode {
                        message: format!(
                            "token `{}` uses forbidden stateful stack action (:push/:pop/:switch); use parser-driven (with-lex-mode ...) instead",
                            t.name
                        ),
                    });
            }
            match &t.pattern {
                TokenPattern::Literal(s) if s.is_empty() => {
                    errors.push(ValidationError::LexerMode {
                        message: format!("token `{}` matches an empty string", t.name),
                    });
                }
                TokenPattern::Regex(rx) => match crate::regex_dfa::is_regex_nullable(rx) {
                    Ok(false) => {}
                    Ok(true) => errors.push(ValidationError::LexerMode {
                        message: format!(
                            "token {} has nullable zero-consumption regex {rx}",
                            t.name
                        ),
                    }),
                    Err(e) => errors.push(ValidationError::LexerMode {
                        message: format!("token {}: {e}", t.name),
                    }),
                },
                TokenPattern::Delimited {
                    open,
                    close,
                    nested,
                } => {
                    if let Err(e) = crate::regex_dfa::lower_delimited(open, close, *nested) {
                        errors.push(ValidationError::LexerMode {
                            message: format!("token {}: {e}", t.name),
                        });
                    }
                }
                _ => {}
            }
        }
    }

    // Check `:extends` targets exist and have no inheritance cycle
    for (&child, &parent) in &extends_map {
        if !declared.contains(parent) {
            errors.push(ValidationError::LexerMode {
                message: format!("mode `{child}` extends undeclared mode `{parent}`"),
            });
            continue;
        }
        let mut seen = BTreeSet::new();
        let mut cur = child;
        while let Some(&p) = extends_map.get(cur) {
            if !seen.insert(cur) {
                errors.push(ValidationError::LexerMode {
                    message: format!("cyclic mode :extends chain involving `{child}`"),
                });
                break;
            }
            cur = p;
        }
    }

    let mut referenced = BTreeSet::new();
    for n in &ir.nodes {
        for it in &n.items {
            collect_with_lex_modes(it, &mut referenced);
        }
    }
    for c in &ir.choices {
        for b in &c.branches {
            collect_with_lex_modes(&b.item, &mut referenced);
        }
    }
    for p in &ir.pratts {
        for a in &p.atoms {
            collect_with_lex_modes(&a.item, &mut referenced);
        }
    }
    for t in &ir.templates {
        for it in &t.body {
            collect_with_lex_modes(it, &mut referenced);
        }
    }
    for target in &referenced {
        if !declared.contains(*target) {
            errors.push(ValidationError::LexerMode {
                message: format!("with-lex-mode references undeclared mode `{target}`"),
            });
        }
    }
    // Check unreachable modes (all modes other than the initial default mode must be reachable via with-lex-mode or :extends)
    let parent_targets: BTreeSet<&str> = extends_map.values().copied().collect();
    for &m in &declared {
        if Some(m) != first_mode
            && m != "default"
            && !referenced.contains(m)
            && !parent_targets.contains(m)
        {
            errors.push(ValidationError::LexerMode {
                message: format!(
                    "unreachable lexer mode `{m}` (not referenced by any with-lex-mode)"
                ),
            });
        }
    }
}

fn collect_with_lex_modes<'a>(item: &'a RuleItem, out: &mut BTreeSet<&'a str>) {
    match item {
        RuleItem::WithLexMode { mode, items } => {
            out.insert(mode.as_str());
            for it in items {
                collect_with_lex_modes(it, out);
            }
        }
        RuleItem::Field { rule, .. }
        | RuleItem::Optional(rule)
        | RuleItem::RepeatZero(rule)
        | RuleItem::RepeatOne(rule)
        | RuleItem::Guard { item: rule, .. } => collect_with_lex_modes(rule, out),
        RuleItem::Seq(items) | RuleItem::Alt(items) | RuleItem::WhenCt { items, .. } => {
            for it in items {
                collect_with_lex_modes(it, out);
            }
        }
        RuleItem::Call { args, .. } => {
            for a in args {
                collect_with_lex_modes(a, out);
            }
        }
        _ => {}
    }
}

/// 4. Validate virtual tokens, layout blocks and implicit terminators.
fn check_virtual_and_layout(ir: &SurfaceGrammarIr, errors: &mut Vec<ValidationError>) {
    let mut real_tokens = BTreeSet::new();
    let mut virtual_tokens = BTreeSet::new();

    for lex in &ir.lexers {
        for t in &lex.trivia {
            real_tokens.insert(t.name.as_str());
        }
        for m in &lex.modes {
            for t in m.trivia.iter().chain(m.tokens.iter()) {
                real_tokens.insert(t.name.as_str());
            }
        }
        for v in &lex.virtual_tokens {
            if real_tokens.contains(v.as_str()) {
                errors.push(ValidationError::VirtualLayout {
                    message: format!(
                        "virtual-token `{v}` collides with a real lexer token or trivia"
                    ),
                });
            }
            virtual_tokens.insert(v.as_str());
        }
    }

    // Check ASI token and triggers exist
    if let Some(asi) = &ir.asi {
        if !virtual_tokens.contains(asi.token.as_str()) && !real_tokens.contains(asi.token.as_str())
        {
            errors.push(ValidationError::VirtualLayout {
                message: format!(
                    "asi references undeclared token `{}` (declare via virtual-token or token)",
                    asi.token
                ),
            });
        }
        for trig in &asi.triggers {
            if !real_tokens.contains(trig.as_str()) && !virtual_tokens.contains(trig.as_str()) {
                errors.push(ValidationError::VirtualLayout {
                    message: format!("asi :triggers references undeclared token `{trig}`"),
                });
            }
        }
    }

    let continuation_flags: BTreeSet<_> = ir
        .pratts
        .iter()
        .filter_map(|p| p.line_continuation.as_deref())
        .collect();
    // Check layout tokens and prevent continuation flags leaking into a layout block.
    for n in &ir.nodes {
        if let Some(lb) = &n.layout_block {
            if !virtual_tokens.contains(lb.open.as_str()) {
                errors.push(ValidationError::VirtualLayout {
                    message: format!(
                        "node `{}` @layout-block :open `{}` must be declared with (virtual-token ...)",
                        n.name, lb.open
                    ),
                });
            }
            if !virtual_tokens.contains(lb.close.as_str()) {
                errors.push(ValidationError::VirtualLayout {
                    message: format!(
                        "node `{}` @layout-block :close `{}` must be declared with (virtual-token ...)",
                        n.name, lb.close
                    ),
                });
            }
            for co in &lb.close_on {
                if !real_tokens.contains(co.as_str()) && !virtual_tokens.contains(co.as_str()) {
                    errors.push(ValidationError::VirtualLayout {
                        message: format!(
                            "node `{}` @layout-block :close-on references undeclared token `{co}`",
                            n.name
                        ),
                    });
                }
            }
            for &flag in &continuation_flags {
                if n.ctx_params
                    .iter()
                    .any(|cp| cp.name == flag && cp.default == "true")
                    || n.items.iter().any(|it| item_enables_flag(it, flag))
                {
                    errors.push(ValidationError::VirtualLayout {
                        message: format!(
                            "node '{}' @layout-block enables :{flag} at top level",
                            n.name
                        ),
                    });
                }
            }
        }
        for it in &n.items {
            check_virtual_items(it, &virtual_tokens, false, errors);
        }
    }
    for t in &ir.templates {
        for it in &t.body {
            check_virtual_items(it, &virtual_tokens, false, errors);
        }
    }
}

fn item_enables_flag(item: &RuleItem, flag: &str) -> bool {
    match item {
        RuleItem::Call { named, .. } => named
            .iter()
            .any(|(k, v)| k.trim_start_matches(':') == flag && v == "true"),
        RuleItem::Field { rule, .. } | RuleItem::Guard { item: rule, .. } => {
            item_enables_flag(rule, flag)
        }
        _ => false,
    }
}

fn item_is_zero_consume_virtual(item: &RuleItem) -> bool {
    match item {
        RuleItem::Virtual { .. } => true,
        RuleItem::Field { rule, .. }
        | RuleItem::Optional(rule)
        | RuleItem::Guard { item: rule, .. } => item_is_zero_consume_virtual(rule),
        RuleItem::Seq(items) | RuleItem::WithLexMode { items, .. } => {
            !items.is_empty()
                && items.iter().all(is_surface_nullable)
                && items.iter().any(item_is_zero_consume_virtual)
        }
        RuleItem::Alt(items) => items.iter().any(item_is_zero_consume_virtual),
        _ => false,
    }
}

fn check_virtual_items(
    item: &RuleItem,
    virtual_tokens: &BTreeSet<&str>,
    in_loop: bool,
    errors: &mut Vec<ValidationError>,
) {
    match item {
        RuleItem::Virtual { kind, .. } => {
            if !virtual_tokens.contains(kind.as_str()) {
                errors.push(ValidationError::VirtualLayout {
                    message: format!("(virtual `{kind}`) must be declared via (virtual-token ...)"),
                });
            }
            if in_loop {
                errors.push(ValidationError::VirtualLayout {
                    message: format!(
                        "zero-consumption (virtual `{kind}`) inside a loop can spin indefinitely"
                    ),
                });
            }
        }
        RuleItem::RepeatZero(inner) | RuleItem::RepeatOne(inner) => {
            let zero_virt = item_is_zero_consume_virtual(inner);
            check_virtual_items(inner, virtual_tokens, zero_virt, errors);
        }
        RuleItem::Field { rule, .. }
        | RuleItem::Optional(rule)
        | RuleItem::Guard { item: rule, .. } => {
            check_virtual_items(rule, virtual_tokens, in_loop, errors);
        }
        RuleItem::Seq(items)
        | RuleItem::Alt(items)
        | RuleItem::WithLexMode { items, .. }
        | RuleItem::WhenCt { items, .. } => {
            for it in items {
                check_virtual_items(it, virtual_tokens, in_loop, errors);
            }
        }
        RuleItem::Call { args, .. } => {
            for a in args {
                check_virtual_items(a, virtual_tokens, false, errors);
            }
        }
        _ => {}
    }
}

/// 5. Check fragment parser entry points and reject recursive template calls.
fn check_templates(ir: &SurfaceGrammarIr, errors: &mut Vec<ValidationError>) {
    let mut entries = BTreeSet::new();
    for name in &ir.rewrite_entries {
        // Pratt rules already serve as expression entries.
        if !entries.insert(name)
            || !(ir.nodes.iter().any(|n| n.name == *name)
                || ir.choices.iter().any(|c| c.name == *name))
        {
            errors.push(ValidationError::InvalidRewriteEntry { rule: name.clone() });
        }
    }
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
        | RuleItem::RepeatOne(rule)
        | RuleItem::Guard { item: rule, .. } => collect_template_calls(rule, names, out),
        RuleItem::Seq(items)
        | RuleItem::Alt(items)
        | RuleItem::WithLexMode { items, .. }
        | RuleItem::WhenCt { items, .. } => {
            for it in items {
                collect_template_calls(it, names, out);
            }
        }
        _ => {}
    }
}

pub(crate) const KNOWN_UNIVERSAL_TRAITS: &[&str] = &[
    "SymbolDecl",
    "FunctionDecl",
    "TypeDecl",
    "VarDecl",
    "ParamDecl",
    "ImportDecl",
    "ExportDecl",
    "CallExpr",
    "MemberAccess",
    "AssignExpr",
    "IdentifierRef",
    "Literal",
    "Block",
    "Branch",
    "Loop",
    "ReturnLike",
    "Jump",
    "CleanupScope",
    "ExceptionEdge",
];

fn field_item<'a>(item: &'a RuleItem, field: &str) -> Option<&'a RuleItem> {
    match item {
        RuleItem::Field { name, rule } if name == field => Some(rule),
        RuleItem::Optional(r)
        | RuleItem::RepeatZero(r)
        | RuleItem::RepeatOne(r)
        | RuleItem::Guard { item: r, .. }
        | RuleItem::Field { rule: r, .. } => field_item(r, field),
        RuleItem::Seq(items)
        | RuleItem::Alt(items)
        | RuleItem::WithLexMode { items, .. }
        | RuleItem::WhenCt { items, .. } => items.iter().find_map(|it| field_item(it, field)),
        _ => None,
    }
}

fn repeated(item: &RuleItem) -> bool {
    match item {
        RuleItem::RepeatZero(_) | RuleItem::RepeatOne(_) => true,
        RuleItem::Field { rule, .. } | RuleItem::Guard { item: rule, .. } => repeated(rule),
        _ => false,
    }
}

fn projection_matches(ir: &SurfaceGrammarIr, item: &RuleItem, ret: &str) -> bool {
    let list = ret.strip_prefix("(List ").and_then(|v| v.strip_suffix(')'));
    let token = matches!(
        ret,
        "Identifier" | "SyntaxToken" | "Token" | "Str" | "String"
    );
    match item {
        RuleItem::Optional(r) => projection_matches(
            ir,
            r,
            ret.strip_prefix("(Option ")
                .and_then(|v| v.strip_suffix(')'))
                .unwrap_or(ret),
        ),
        RuleItem::Guard { item: r, .. } | RuleItem::Field { rule: r, .. } => {
            projection_matches(ir, r, ret)
        }
        RuleItem::RepeatZero(r) | RuleItem::RepeatOne(r) => {
            list.is_some_and(|ty| projection_matches(ir, r, ty))
        }
        RuleItem::Seq(items)
        | RuleItem::WithLexMode { items, .. }
        | RuleItem::WhenCt { items, .. } => items
            .first()
            .is_some_and(|it| projection_matches(ir, it, ret)),
        RuleItem::Alt(items) => items.iter().any(|it| projection_matches(ir, it, ret)),
        RuleItem::Call { name, .. } if name == "bind" => token,
        RuleItem::TokenOrRule(name) | RuleItem::Call { name, .. } => {
            if let Some(ty) = list {
                return name.strip_suffix("List") == Some(ty)
                    && ir
                        .nodes
                        .iter()
                        .any(|node| node.name == *name && node.items.iter().any(repeated));
            }
            if ir.lexers.iter().any(|l| {
                l.modes
                    .iter()
                    .any(|m| m.tokens.iter().any(|t| t.name == *name))
            }) {
                return token || name == ret;
            }
            if name == ret
                || ir
                    .trait_impls
                    .iter()
                    .any(|imp| imp.target_node == *name && imp.trait_name == ret)
            {
                return true;
            }
            // A choice can expose the interface of a concrete arm, e.g. a block suite.
            if let Some(c) = ir.choices.iter().find(|c| c.name == *name) {
                return c.branches.iter().any(|b|matches!(&b.item, RuleItem::TokenOrRule(arm) if arm==ret || ir.trait_impls.iter().any(|imp|imp.target_node==*arm && imp.trait_name==ret)));
            }
            false
        }
        RuleItem::Number(_) => false,
        RuleItem::Literal(_) | RuleItem::TokText { .. } | RuleItem::Virtual { .. } => token,
    }
}

/// 6. Check `(impl ...)` declarations against the universal trait contracts.
fn check_trait_impls(ir: &SurfaceGrammarIr, errors: &mut Vec<ValidationError>) {
    let mut nodes: BTreeMap<&str, BTreeSet<&str>> = ir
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
    for pratt in &ir.pratts {
        for op in &pratt.precs {
            let slots = nodes.entry(&op.op_name).or_default();
            if op.fixity != "prefix" {
                slots.insert("lhs");
            }
            if op.fixity != "postfix" {
                slots.insert("rhs");
            }
            slots.insert("op");
        }
    }
    for ti in &ir.trait_impls {
        if !KNOWN_UNIVERSAL_TRAITS.contains(&ti.trait_name.as_str()) {
            errors.push(ValidationError::TraitImpl {
                trait_name: ti.trait_name.clone(),
                node: ti.target_node.clone(),
                message: format!("unknown Universal AST trait `{}`", ti.trait_name),
            });
        }
        let Some(fields) = nodes.get(ti.target_node.as_str()) else {
            errors.push(ValidationError::TraitImpl {
                trait_name: ti.trait_name.clone(),
                node: ti.target_node.clone(),
                message: format!("unknown target node `{}`", ti.target_node),
            });
            continue;
        };
        if ti.trait_name == "CleanupScope"
            && ti
                .methods
                .iter()
                .filter(|m| m.name == "cleanup-kind")
                .count()
                != 1
        {
            errors.push(ValidationError::TraitImpl {
                trait_name: ti.trait_name.clone(),
                node: ti.target_node.clone(),
                message: "expected one cleanup-kind method".into(),
            });
        }
        for m in &ti.methods {
            let valid_signature = match (ti.trait_name.as_str(), m.name.as_str()) {
                ("CleanupScope", "cleanup-kind") => {
                    m.ret_type == "CleanupKind"
                        && matches!(
                            m.body_expr.as_str(),
                            "DeferLifo" | "ContextManagerExit" | "FinallyBlock"
                        )
                }
                ("FunctionDecl", "params") => m.ret_type == "(List Param)",
                ("FunctionDecl", "body") => m.ret_type == "Block",
                (
                    "FunctionDecl" | "TypeDecl" | "ParamDecl" | "IdentifierRef" | "SymbolDecl",
                    "name",
                )
                | ("MemberAccess", "member") => m.ret_type == "Identifier",
                ("Block", "items" | "stmts") => m.ret_type.starts_with("(List "),
                _ => !m.ret_type.is_empty(),
            };
            if !valid_signature
                || (m
                    .body_expr
                    .strip_prefix("(. self ")
                    .and_then(|s| s.strip_suffix(')'))
                    .and_then(|field| {
                        ir.nodes
                            .iter()
                            .find(|n| n.name == ti.target_node)
                            .and_then(|n| n.items.iter().find_map(|it| field_item(it, field)))
                    })
                    .is_some_and(|item| !projection_matches(ir, item, &m.ret_type)))
            {
                errors.push(ValidationError::TraitImpl {
                    trait_name: ti.trait_name.clone(),
                    node: ti.target_node.clone(),
                    message: format!(
                        "method `{}` cannot project `{}` as `{}`",
                        m.name, m.body_expr, m.ret_type
                    ),
                });
            }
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
        RuleItem::Optional(r)
        | RuleItem::RepeatZero(r)
        | RuleItem::RepeatOne(r)
        | RuleItem::Guard { item: r, .. } => collect_field_names(r, out),
        RuleItem::Seq(items) | RuleItem::Alt(items) | RuleItem::WithLexMode { items, .. } => {
            for it in items {
                collect_field_names(it, out);
            }
        }
        _ => {}
    }
}

/// 7. Restrict `:ctx` flags to `bool` or a finite static `(enum ...)`.
fn check_ctx_boundedness(ir: &SurfaceGrammarIr, errors: &mut Vec<ValidationError>) {
    let check_params =
        |rule: &str, params: &[lignin_grammar_ir::CtxParam], errs: &mut Vec<ValidationError>| {
            for p in params {
                let ok = if p.ty == "bool" {
                    matches!(p.default.as_str(), "true" | "false")
                } else if let Some(inner) =
                    p.ty.strip_prefix("(enum ")
                        .and_then(|s| s.strip_suffix(')'))
                {
                    let variants: Vec<&str> = inner.split_whitespace().collect();
                    !variants.is_empty() && variants.contains(&p.default.as_str())
                } else {
                    false
                };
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
        for flag in p
            .line_continuation
            .iter()
            .chain(p.precs.iter().filter_map(|op| op.unless.as_ref()))
        {
            if !p
                .ctx_params
                .iter()
                .any(|ctx| &ctx.name == flag && ctx.ty == "bool")
            {
                errors.push(ValidationError::InvalidContextFlag {
                    rule: p.name.clone(),
                    flag: flag.clone(),
                });
            }
        }
    }
    let names = ir
        .nodes
        .iter()
        .map(|n| &n.ctx_params)
        .chain(ir.choices.iter().map(|c| &c.ctx_params))
        .chain(ir.pratts.iter().map(|p| &p.ctx_params))
        .flatten()
        .map(|p| &p.name)
        .collect::<BTreeSet<_>>();
    if names.len() > u8::BITS as usize {
        errors.push(ValidationError::ContextOverflow);
    }
}

/// 8. Prevent module interfaces from exposing fields erased by `(@boundary :mode erased ...)`.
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
        for entry in &sc.entries {
            if entry.action == "export"
                && let Some(field) = entry.args.first()
                && erased_fields.contains(&(entry.node.as_str(), field.as_str()))
            {
                errors.push(ValidationError::BoundaryLeak {
                    rule: entry.node.clone(),
                    field: field.clone(),
                });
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
            param: None,
            symbol_scope: false,
            cut_after: None,
            binding_power: None,
            name: "A".into(),
            ctx_params: vec![],
            boundary: None,
            layout_block: None,
            reparse_list: None,
            contributes_interface: false,
            recover: None,
            validate_lhs: None,
            covers: Vec::new(),
            items: vec![RuleItem::TokenOrRule("B".into())],
        });
        ir.nodes.push(NodeForm {
            param: None,
            symbol_scope: false,
            cut_after: None,
            binding_power: None,
            name: "B".into(),
            ctx_params: vec![],
            boundary: None,
            layout_block: None,
            reparse_list: None,
            contributes_interface: false,
            recover: None,
            validate_lhs: None,
            covers: Vec::new(),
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
        assert!(
            errs.iter()
                .any(|e| matches!(e, ValidationError::LeftRecursion { .. }))
        );
        assert!(
            errs.iter()
                .any(|e| matches!(e, ValidationError::RecursiveTemplate { .. }))
        );
    }

    #[test]
    fn all_eight_static_checks_reject_invalid_grammars() {
        let mut ir = SurfaceGrammarIr::default();

        // Check 3: empty literal, forbidden :push/:pop/:switch, undeclared with-lex-mode
        ir.lexers.push(LexerForm {
            virtual_tokens: vec!["ID".into()], // Check 4: collides with real token
            modes: vec![ModeForm {
                name: "default".into(),
                extends: None,
                tokens: vec![
                    TokenForm {
                        name: "EMPTY".into(),
                        pattern: TokenPattern::Literal("".into()),
                        trivia_kind: None,
                        newline: false,
                        newline_if_contains: None,
                        forbidden_stack_action: true,
                    },
                    TokenForm {
                        name: "ID".into(),
                        pattern: TokenPattern::Regex("[a-z]+".into()),
                        trivia_kind: None,
                        newline: false,
                        newline_if_contains: None,
                        forbidden_stack_action: false,
                    },
                ],
                trivia: vec![],
            }],
            trivia: vec![],
        });

        // Check 1: LL(1) conflict in choice
        ir.choices.push(ChoiceForm {
            param: None,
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

        // Check 4: undeclared @layout-block virtual tokens & bare virtual in loop
        ir.nodes.push(NodeForm {
            param: None,
            symbol_scope: false,
            cut_after: None,
            binding_power: None,
            name: "BadLayout".into(),
            ctx_params: vec![],
            boundary: None,
            layout_block: Some(LayoutBlockAnnotation {
                metric: LayoutMetricKind::DualTab8,
                rule: LayoutRuleKind::StrictGreater,
                close_on: vec![],
                open: "MISSING_INDENT".into(),
                close: "MISSING_DEDENT".into(),
                on_misalign: MisalignKind::ConvergeTop,
            }),
            reparse_list: None,
            contributes_interface: false,
            recover: None,
            validate_lhs: None,
            covers: Vec::new(),
            items: vec![
                RuleItem::WithLexMode {
                    mode: "undeclared_mode".into(),
                    items: vec![],
                },
                RuleItem::RepeatZero(Box::new(RuleItem::Virtual {
                    kind: "MISSING_V".into(),
                    anchor_before_trivia: true,
                    when: None,
                })),
            ],
        });

        // Check 6: trait impl missing field; Check 7: unbounded ctx
        ir.nodes.push(NodeForm {
            param: None,
            symbol_scope: false,
            cut_after: None,
            binding_power: None,
            name: "FuncDef".into(),
            ctx_params: vec![CtxParam {
                name: "depth".into(),
                ty: "usize".into(),
                default: "0".into(),
            }],
            boundary: Some(BoundaryAnnotation {
                mode: BoundaryMode::Erased,
                target: "body".into(),
                anchor: vec!["name".into()],
            }),
            layout_block: None,
            reparse_list: None,
            contributes_interface: false,
            recover: None,
            validate_lhs: None,
            covers: Vec::new(),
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
        ir.scopes.push(SemanticForm {
            name: "default".into(),
            entries: vec![SemanticEntry {
                action: "export".into(),
                node: "FuncDef".into(),
                args: vec!["body".into()],
                options: Default::default(),
            }],
        });

        let errs = validate_surface_grammar(&ir).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| matches!(e, ValidationError::Ll1Conflict { .. }))
        );
        assert!(
            errs.iter()
                .any(|e| matches!(e, ValidationError::LexerMode { .. }))
        );
        assert!(
            errs.iter()
                .any(|e| matches!(e, ValidationError::VirtualLayout { .. }))
        );
        assert!(
            errs.iter()
                .any(|e| matches!(e, ValidationError::TraitImpl { .. }))
        );
        assert!(
            errs.iter()
                .any(|e| matches!(e, ValidationError::UnboundedCtx { .. }))
        );
        assert!(
            errs.iter()
                .any(|e| matches!(e, ValidationError::BoundaryLeak { .. }))
        );
    }
}
