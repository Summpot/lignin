//! Shared decoder for all `.lig` forms, from `SExprView` to `SurfaceGrammarIr`.

use crate::sexpr::{DecodeError, SExprView};
use crate::surface::*;

pub fn decode_grammar<V: SExprView>(forms: &[V]) -> Result<SurfaceGrammarIr, Vec<DecodeError>> {
    let mut ir = SurfaceGrammarIr::default();
    let mut errors = Vec::new();
    for form in forms {
        if let Err(e) = decode_top_form(form, &mut ir) {
            errors.push(e);
        }
    }
    if errors.is_empty() {
        Ok(ir)
    } else {
        Err(errors)
    }
}

fn decode_top_form<V: SExprView>(form: &V, ir: &mut SurfaceGrammarIr) -> Result<(), DecodeError> {
    let list = form
        .as_list()
        .ok_or_else(|| DecodeError::new(form.span(), "top-level form must be a list"))?;
    let head = list
        .first()
        .and_then(|v| v.as_symbol())
        .ok_or_else(|| DecodeError::new(form.span(), "top-level form must start with a symbol"))?;
    let rest = &list[1..];

    match head {
        "grammar" => {
            if let Some(name) = rest.first().and_then(|v| v.as_symbol()) {
                ir.name = Some(name.to_string());
            }
            for item in rest.iter().skip(1) {
                decode_top_form(item, ir)?;
            }
        }
        "highlight" => {
            for entry in rest {
                ir.highlights.push(decode_highlight(entry)?);
            }
        }
        "recovery-delimiters" => {
            for pair in rest {
                let invalid = || DecodeError::new(pair.span(), "expected (OPEN CLOSE) token names");
                let [open, close] = pair.as_list().ok_or_else(invalid)? else {
                    return Err(invalid());
                };
                ir.recovery_delimiters.push((
                    open.as_symbol().ok_or_else(invalid)?.into(),
                    close.as_symbol().ok_or_else(invalid)?.into(),
                ));
            }
        }
        "asi" => {
            ir.asi = Some(decode_asi(form, rest)?);
        }
        "extends" => {
            let invalid = || {
                DecodeError::new(
                    form.span(),
                    "expected one (extends path [:omit-tokens (TOKEN ...)])",
                )
            };
            if ir.base.is_some() {
                return Err(invalid());
            }
            let Some((path, options)) = rest.split_first() else {
                return Err(invalid());
            };
            let path = path
                .as_string()
                .or_else(|| path.as_symbol())
                .ok_or_else(invalid)?
                .to_owned();
            let omit_tokens = match options {
                [] => Vec::new(),
                [key, list] if key.as_keyword() == Some(":omit-tokens") => list
                    .as_list()
                    .ok_or_else(invalid)?
                    .iter()
                    .map(|v| v.as_symbol().map(str::to_owned).ok_or_else(invalid))
                    .collect::<Result<_, _>>()?,
                _ => return Err(invalid()),
            };
            ir.base = Some(BaseGrammar { path, omit_tokens });
        }
        "import" => {
            let path = rest
                .first()
                .and_then(|v| v.as_symbol().or_else(|| v.as_string()))
                .ok_or_else(|| DecodeError::new(form.span(), "import requires module path"))?
                .to_string();
            let mut items = Vec::new();
            for item in &rest[1..] {
                if let Some(s) = item.as_symbol() {
                    items.push(s.to_string());
                }
            }
            ir.imports.push(ImportForm { path, items });
        }
        "lexer" => {
            ir.lexers.push(decode_lexer(rest)?);
        }
        "predicate" => ir.predicates.push(decode_predicate(form, rest)?),
        "node" => {
            ir.nodes.push(decode_node(form, rest)?);
        }
        "choice" => {
            ir.choices.push(decode_choice(form, rest)?);
        }
        "pratt" => {
            ir.pratts.push(decode_pratt(form, rest)?);
        }
        "rewrite-entry" => {
            let [rule] = rest else {
                return Err(DecodeError::new(
                    form.span(),
                    "rewrite-entry requires one parser rule",
                ));
            };
            let name = rule
                .as_symbol()
                .ok_or_else(|| DecodeError::new(rule.span(), "expected a parser rule"))?;
            ir.rewrite_entries.push(name.to_owned());
        }
        "template" => {
            ir.templates.push(decode_template(form, rest)?);
        }
        "impl" => {
            ir.trait_impls.push(decode_impl(form, rest)?);
        }
        "scope" => ir.scopes.push(decode_semantic_form(form, rest)?),
        "typing" => ir.typings.push(decode_semantic_form(form, rest)?),
        other => {
            return Err(DecodeError::new(
                form.span(),
                format!("unknown top-level form `{other}`"),
            ));
        }
    }
    Ok(())
}

fn decode_highlight<V: SExprView>(entry: &V) -> Result<HighlightForm, DecodeError> {
    let invalid = || {
        DecodeError::new(
            entry.span(),
            "expected (default ROLE), (tokens ROLE TOKEN ...), or (rule ROLE TOKEN STEP ...)",
        )
    };
    let [head, role, args @ ..] = entry.as_list().ok_or_else(invalid)? else {
        return Err(invalid());
    };
    let role = match role.as_symbol().ok_or_else(invalid)? {
        "none" => None,
        name => Some(crate::HighlightKind::from_name(name).ok_or_else(|| {
            DecodeError::new(role.span(), format!("unknown highlight role '{name}'"))
        })?),
    };
    let symbol = |v: &V| {
        v.as_symbol()
            .map(str::to_owned)
            .ok_or_else(|| DecodeError::new(v.span(), "expected highlight name"))
    };
    match (head.as_symbol(), args) {
        (Some("default"), []) => Ok(HighlightForm::Default(role)),
        (Some("tokens"), [_, ..]) => Ok(HighlightForm::Tokens(
            role,
            args.iter().map(symbol).collect::<Result<_, _>>()?,
        )),
        (Some("rule"), [token, steps @ ..]) if !steps.is_empty() => {
            let token = symbol(token)?;
            let mut path = Vec::new();
            for step in steps {
                use HighlightSelector::*;
                path.push(match step.as_list() {
                    None if step.as_symbol() == Some("*") => Any,
                    None => Node(symbol(step)?),
                    Some([node, key]) if key.as_keyword() == Some(":first") => First(symbol(node)?),
                    Some([node, field]) => Field(symbol(node)?, symbol(field)?),
                    Some([node, key, child]) if key.as_keyword() == Some(":has") => {
                        Has(symbol(node)?, symbol(child)?)
                    }
                    _ => {
                        return Err(DecodeError::new(
                            step.span(),
                            "expected NODE, *, (NODE FIELD), (NODE :first) or (NODE :has CHILD)",
                        ));
                    }
                });
            }
            Ok(HighlightForm::Rule {
                role,
                token: (token != "*").then_some(token),
                path,
            })
        }
        _ => Err(invalid()),
    }
}

fn decode_lexer<V: SExprView>(forms: &[V]) -> Result<LexerForm, DecodeError> {
    let mut lex = LexerForm::default();
    for item in forms {
        let list = item
            .as_list()
            .ok_or_else(|| DecodeError::new(item.span(), "lexer entry must be a list"))?;
        let head = list
            .first()
            .and_then(|v| v.as_symbol())
            .ok_or_else(|| DecodeError::new(item.span(), "lexer entry must start with symbol"))?;
        match head {
            "mode" => lex.modes.push(decode_mode(item, &list[1..])?),
            "virtual-token" => {
                for v in &list[1..] {
                    if let Some(s) = v.as_symbol() {
                        lex.virtual_tokens.push(s.to_string());
                    }
                }
            }
            "trivia" => {
                if list.len() >= 2 && list[1].as_symbol().is_some() {
                    lex.trivia.push(decode_token_inner(item, &list[1..], true)?);
                } else {
                    for t in &list[1..] {
                        lex.trivia.push(decode_token(t, true)?);
                    }
                }
            }
            "token" => {
                if lex.modes.is_empty() {
                    lex.modes.push(ModeForm {
                        name: "default".to_string(),
                        extends: None,
                        tokens: Vec::new(),
                        trivia: Vec::new(),
                    });
                }
                lex.modes[0].tokens.push(decode_token(item, false)?);
            }
            other => {
                return Err(DecodeError::new(
                    item.span(),
                    format!("unknown lexer entry `{other}`"),
                ));
            }
        }
    }
    Ok(lex)
}

fn decode_mode<V: SExprView>(form: &V, rest: &[V]) -> Result<ModeForm, DecodeError> {
    let name = rest
        .first()
        .and_then(|v| v.as_symbol())
        .ok_or_else(|| DecodeError::new(form.span(), "mode requires name"))?
        .to_string();
    let mut extends = None;
    let mut tokens = Vec::new();
    let mut trivia = Vec::new();
    let mut i = 1;
    while i < rest.len() {
        if let Some(":extends") = rest[i].as_keyword() {
            if let Some(p) = rest.get(i + 1).and_then(|v| v.as_symbol()) {
                extends = Some(p.to_string());
            }
            i += 2;
            continue;
        }
        if let Some(list) = rest[i].as_list() {
            match list.first().and_then(|v| v.as_symbol()) {
                Some("token") => tokens.push(decode_token(&rest[i], false)?),
                Some("trivia") => {
                    // Accept both `(trivia NAME pattern)` and `(trivia (token ...) ...)`.
                    if list.len() >= 2 && list[1].as_symbol().is_some() {
                        trivia.push(decode_token_inner(&rest[i], &list[1..], true)?);
                    } else {
                        for t in &list[1..] {
                            trivia.push(decode_token(t, true)?);
                        }
                    }
                }
                _ => {
                    return Err(DecodeError::new(
                        rest[i].span(),
                        "expected `token` or `trivia` inside mode",
                    ));
                }
            }
        }
        i += 1;
    }
    Ok(ModeForm {
        name,
        extends,
        tokens,
        trivia,
    })
}

fn decode_token<V: SExprView>(form: &V, is_trivia: bool) -> Result<TokenForm, DecodeError> {
    let list = form
        .as_list()
        .ok_or_else(|| DecodeError::new(form.span(), "token declaration must be a list"))?;
    let head = list.first().and_then(|v| v.as_symbol());
    let rest = if matches!(head, Some("token" | "trivia")) {
        &list[1..]
    } else {
        list
    };
    decode_token_inner(form, rest, is_trivia)
}

fn decode_token_inner<V: SExprView>(
    form: &V,
    rest: &[V],
    is_trivia: bool,
) -> Result<TokenForm, DecodeError> {
    let name = rest
        .first()
        .and_then(|v| v.as_symbol())
        .ok_or_else(|| DecodeError::new(form.span(), "token requires name"))?
        .to_string();
    let pat_expr = rest
        .get(1)
        .ok_or_else(|| DecodeError::new(form.span(), "token requires pattern"))?;
    let pattern = if let Some(s) = pat_expr.as_string() {
        TokenPattern::Literal(s.to_string())
    } else if let Some(rx) = pat_expr.as_regex() {
        TokenPattern::Regex(rx.to_string())
    } else if let Some(l) = pat_expr.as_list() {
        if l.first().and_then(|v| v.as_symbol()) == Some("delimited") {
            let mut open = None;
            let mut close = None;
            let mut nested = None;
            for option in l[1..].chunks(2) {
                let [key, value] = option else {
                    return Err(DecodeError::new(
                        option[0].span(),
                        "expected delimiter option value",
                    ));
                };
                let pattern = || {
                    value
                        .as_regex()
                        .or_else(|| value.as_string())
                        .map(str::to_string)
                        .ok_or_else(|| DecodeError::new(value.span(), "expected delimiter pattern"))
                };
                match key.as_keyword() {
                    Some(":open") if open.is_none() => open = Some(pattern()?),
                    Some(":close") if close.is_none() => close = Some(pattern()?),
                    Some(":nested") if nested.is_none() => {
                        nested = Some(value.as_bool().ok_or_else(|| {
                            DecodeError::new(value.span(), "expected boolean :nested")
                        })?)
                    }
                    _ => {
                        return Err(DecodeError::new(
                            key.span(),
                            "unknown or duplicate delimiter option",
                        ));
                    }
                }
            }
            TokenPattern::Delimited {
                open: open.ok_or_else(|| {
                    DecodeError::new(pat_expr.span(), "delimited requires :open pattern")
                })?,
                close: close.ok_or_else(|| {
                    DecodeError::new(pat_expr.span(), "delimited requires :close pattern")
                })?,
                nested: nested.unwrap_or(false),
            }
        } else {
            return Err(DecodeError::new(
                pat_expr.span(),
                "unsupported token pattern list",
            ));
        }
    } else {
        return Err(DecodeError::new(
            pat_expr.span(),
            "token pattern must be string, regex, or (delimited ...)",
        ));
    };

    let mut trivia_kind = None;
    let mut newline = false;
    let mut newline_if_contains = None;
    let mut forbidden_stack_action = false;
    let mut i = 2;
    while i < rest.len() {
        match rest[i].as_keyword() {
            Some(":kind") => {
                use lignin_base::TriviaKind;
                if !is_trivia || trivia_kind.is_some() {
                    return Err(DecodeError::new(
                        rest[i].span(),
                        "expected one :kind on trivia only",
                    ));
                }
                trivia_kind = Some(match rest.get(i + 1).and_then(|v| v.as_symbol()) {
                    Some("space") => TriviaKind::Space,
                    Some("newline") => TriviaKind::Newline,
                    Some("line-comment") => TriviaKind::LineComment,
                    Some("block-comment") => TriviaKind::BlockComment,
                    Some("backslash-cont") => TriviaKind::BackslashCont,
                    Some("shebang") => TriviaKind::Shebang,
                    _ => return Err(DecodeError::new(rest[i].span(), "unknown trivia :kind")),
                });
                i += 2;
            }
            Some(":newline") => {
                newline = rest.get(i + 1).and_then(|v| v.as_bool()).unwrap_or(true);
                i += 2;
            }
            Some(":newline-if-contains") => {
                if let Some(s) = rest.get(i + 1).and_then(|v| v.as_string()) {
                    newline_if_contains = Some(s.to_string());
                }
                i += 2;
            }
            Some(":push" | ":pop" | ":switch") => {
                forbidden_stack_action = true;
                i += 2;
            }
            _ => i += 1,
        }
    }

    Ok(TokenForm {
        name,
        pattern,
        trivia_kind,
        newline,
        newline_if_contains,
        forbidden_stack_action,
    })
}

fn decode_asi<V: SExprView>(form: &V, rest: &[V]) -> Result<AsiForm, DecodeError> {
    let mut mode = AsiMode::Lexical;
    let mut token = String::new();
    let mut triggers = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_keyword() {
            Some(":mode") => {
                if let Some(m) = rest.get(i + 1).and_then(|v| v.as_symbol()) {
                    match m {
                        "lexical" => mode = AsiMode::Lexical,
                        other => {
                            return Err(DecodeError::new(
                                rest[i + 1].span(),
                                format!("unsupported asi mode `{other}` (expected `lexical`)"),
                            ));
                        }
                    }
                }
                i += 2;
            }
            Some(":token") => {
                if let Some(t) = rest.get(i + 1).and_then(|v| v.as_symbol()) {
                    token = t.to_string();
                }
                i += 2;
            }
            Some(":triggers") => {
                triggers = token_names(&rest[i..])?;
                i += 2;
            }
            _ => i += 1,
        }
    }
    if token.is_empty() {
        return Err(DecodeError::new(form.span(), "asi requires :token"));
    }
    Ok(AsiForm {
        mode,
        token,
        triggers,
    })
}

fn decode_layout_block<V: SExprView>(
    form: &V,
    rest: &[V],
) -> Result<LayoutBlockAnnotation, DecodeError> {
    let mut metric = LayoutMetricKind::DualTab8;
    let mut rule = LayoutRuleKind::StrictGreater;
    let mut close_on = Vec::new();
    let mut open = String::new();
    let mut close = String::new();
    let mut on_misalign = MisalignKind::ConvergeTop;
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_keyword() {
            Some(":metric") => {
                if let Some(m) = rest.get(i + 1).and_then(|v| v.as_symbol()) {
                    metric = match m {
                        "dual-tab8" => LayoutMetricKind::DualTab8,
                        "col-1" => LayoutMetricKind::Col1,
                        "byte-col" => LayoutMetricKind::ByteCol,
                        other => {
                            return Err(DecodeError::new(
                                rest[i + 1].span(),
                                format!("unknown layout metric `{other}`"),
                            ));
                        }
                    };
                }
                i += 2;
            }
            Some(":rule") => {
                if let Some(r) = rest.get(i + 1).and_then(|v| v.as_symbol()) {
                    rule = match r {
                        "strict-greater" => LayoutRuleKind::StrictGreater,
                        "align-first-token" => LayoutRuleKind::AlignFirstToken,
                        other => {
                            return Err(DecodeError::new(
                                rest[i + 1].span(),
                                format!("unknown layout rule `{other}`"),
                            ));
                        }
                    };
                }
                i += 2;
            }
            Some(":close-on") => {
                close_on = token_names(&rest[i..])?;
                i += 2;
            }
            Some(":open") => {
                if let Some(s) = rest.get(i + 1).and_then(|v| v.as_symbol()) {
                    open = s.to_string();
                }
                i += 2;
            }
            Some(":close") => {
                if let Some(s) = rest.get(i + 1).and_then(|v| v.as_symbol()) {
                    close = s.to_string();
                }
                i += 2;
            }
            Some(":on-misalign") => {
                if let Some(m) = rest.get(i + 1).and_then(|v| v.as_symbol()) {
                    on_misalign = match m {
                        "converge-top" => MisalignKind::ConvergeTop,
                        "error-only" => MisalignKind::ErrorOnly,
                        other => {
                            return Err(DecodeError::new(
                                rest[i + 1].span(),
                                format!("unknown :on-misalign policy `{other}`"),
                            ));
                        }
                    };
                }
                i += 2;
            }
            _ => i += 1,
        }
    }
    if open.is_empty() || close.is_empty() {
        return Err(DecodeError::new(
            form.span(),
            "@layout-block requires :open and :close virtual token names",
        ));
    }
    Ok(LayoutBlockAnnotation {
        metric,
        rule,
        close_on,
        open,
        close,
        on_misalign,
    })
}

fn decode_binding_power<V: SExprView>(value: &V) -> Result<u32, DecodeError> {
    value
        .as_int()
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| DecodeError::new(value.span(), "expected a nonnegative binding power"))
}

fn decode_param<V: SExprView>(mut body: &[V]) -> Result<(Option<RuleParam>, &[V]), DecodeError> {
    let mut param = None;
    if let Some(list) = body.first().and_then(SExprView::as_list)
        && list.first().and_then(SExprView::as_keyword) == Some(":param")
    {
        let invalid =
            || DecodeError::new(body[0].span(), "expected (:param name scalar|text|symbols)");
        let [_, id, ty] = list else {
            return Err(invalid());
        };
        let ty = match ty.as_symbol() {
            Some("scalar") => ParamType::Scalar,
            Some("text") => ParamType::Text,
            Some("symbols") => ParamType::Symbols,
            _ => return Err(invalid()),
        };
        param = Some(RuleParam {
            name: id.as_symbol().ok_or_else(invalid)?.to_owned(),
            ty,
        });
        body = &body[1..];
    }
    for expr in body {
        if expr
            .as_list()
            .and_then(|l| l.first())
            .and_then(V::as_keyword)
            == Some(":param")
        {
            return Err(DecodeError::new(
                expr.span(),
                "expected at most one :param immediately after the rule name",
            ));
        }
    }
    Ok((param, body))
}

fn decode_predicate<V: SExprView>(form: &V, rest: &[V]) -> Result<PredicateForm, DecodeError> {
    let name = rest
        .first()
        .and_then(SExprView::as_symbol)
        .ok_or_else(|| DecodeError::new(form.span(), "predicate requires a name"))?
        .to_owned();
    let (param, body) = decode_param(&rest[1..])?;
    if body.is_empty() {
        return Err(DecodeError::new(form.span(), "empty predicate body"));
    }
    Ok(PredicateForm {
        name,
        param,
        body: RuleItem::Seq(
            body.iter()
                .map(decode_rule_item)
                .collect::<Result<_, _>>()?,
        ),
    })
}

fn decode_node<V: SExprView>(form: &V, rest: &[V]) -> Result<NodeForm, DecodeError> {
    let name = rest
        .first()
        .and_then(|v| v.as_symbol())
        .ok_or_else(|| DecodeError::new(form.span(), "node requires name"))?
        .to_string();
    let (param, body) = decode_param(&rest[1..])?;
    let mut ctx_params = Vec::new();
    let mut boundary = None;
    let mut binding_power = None;
    let mut layout_block = None;
    let mut reparse_list = None;
    let mut contributes_interface = false;
    let mut recover = None;
    let mut validate_lhs = None;
    let mut covers = Vec::new();
    let mut symbol_scope = false;
    let mut cut_after = None;
    let mut items = Vec::new();

    for expr in body {
        if let Some(list) = expr.as_list() {
            if list.first().and_then(V::as_keyword) == Some(":ctx") {
                for p in &list[1..] {
                    if let Some(pl) = p.as_list()
                        && pl.len() >= 3
                    {
                        ctx_params.push(CtxParam {
                            name: pl[0].as_symbol().unwrap_or("").to_string(),
                            ty: render_sexpr(&pl[1]),
                            default: render_sexpr(&pl[2]),
                        });
                    }
                }
                continue;
            }
            match list.first().and_then(|v| v.as_symbol()) {
                Some("@symbol-scope") => {
                    if list.len() != 1 || symbol_scope {
                        return Err(DecodeError::new(
                            expr.span(),
                            "expected one (@symbol-scope)",
                        ));
                    }
                    symbol_scope = true;
                    continue;
                }
                Some("cut") => {
                    if list.len() != 1
                        || items.is_empty()
                        || cut_after.replace(items.len()).is_some()
                    {
                        return Err(DecodeError::new(
                            expr.span(),
                            "expected one (cut) after a node prefix",
                        ));
                    }
                    continue;
                }
                Some("@binding-power") => {
                    let [_, value] = list else {
                        return Err(DecodeError::new(
                            expr.span(),
                            "expected (@binding-power integer)",
                        ));
                    };
                    let bp = decode_binding_power(value)?;
                    if binding_power.replace(bp).is_some() {
                        return Err(DecodeError::new(expr.span(), "duplicate @binding-power"));
                    }
                    continue;
                }
                Some("@boundary") => {
                    boundary = Some(decode_boundary(expr, &list[1..])?);
                    continue;
                }
                Some("@layout-block") => {
                    layout_block = Some(decode_layout_block(expr, &list[1..])?);
                    continue;
                }
                Some("@reparse-list") => {
                    let [_, field] = list else {
                        return Err(DecodeError::new(
                            expr.span(),
                            "expected (@reparse-list field)",
                        ));
                    };
                    let field = field
                        .as_symbol()
                        .ok_or_else(|| DecodeError::new(expr.span(), "expected list field name"))?;
                    if reparse_list.replace(field.to_owned()).is_some() {
                        return Err(DecodeError::new(expr.span(), "duplicate @reparse-list"));
                    }
                    continue;
                }
                Some("@contributes-interface") => {
                    contributes_interface = true;
                    continue;
                }
                Some("@recover") => {
                    recover = Some(decode_recover(&list[1..])?);
                    continue;
                }
                Some("@cover") => {
                    let args = list[1..]
                        .iter()
                        .map(|arg| {
                            arg.as_symbol()
                                .or_else(|| arg.as_string())
                                .map(str::to_owned)
                                .ok_or_else(|| {
                                    DecodeError::new(arg.span(), "expected cover operation or name")
                                })
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    covers.push(args);
                    continue;
                }
                Some("@validate-lhs") => {
                    validate_lhs = Some(decode_validate_lhs(&list[1..]));
                    continue;
                }
                _ => {}
            }
        }
        items.push(decode_rule_item(expr)?);
    }

    Ok(NodeForm {
        param,
        symbol_scope,
        cut_after,
        name,
        binding_power,
        ctx_params,
        boundary,
        layout_block,
        reparse_list,
        contributes_interface,
        recover,
        validate_lhs,
        covers,
        items,
    })
}

fn decode_choice<V: SExprView>(form: &V, rest: &[V]) -> Result<ChoiceForm, DecodeError> {
    let name = rest
        .first()
        .and_then(|v| v.as_symbol())
        .ok_or_else(|| DecodeError::new(form.span(), "choice requires name"))?
        .to_string();
    let (param, body) = decode_param(&rest[1..])?;
    let mut ctx_params = Vec::new();
    let mut boundary = None;
    let mut recover = None;
    let mut branches = Vec::new();

    for expr in body {
        if let Some(list) = expr.as_list() {
            if list.first().and_then(|v| v.as_keyword()) == Some(":ctx") {
                for p in &list[1..] {
                    if let Some(pl) = p.as_list()
                        && pl.len() >= 3
                    {
                        ctx_params.push(CtxParam {
                            name: pl[0].as_symbol().unwrap_or("").to_string(),
                            ty: render_sexpr(&pl[1]),
                            default: render_sexpr(&pl[2]),
                        });
                    }
                }
                continue;
            }
            match list.first().and_then(|v| v.as_symbol()) {
                Some("@boundary") => {
                    boundary = Some(decode_boundary(expr, &list[1..])?);
                    continue;
                }
                Some("@recover") => {
                    recover = Some(decode_recover(&list[1..])?);
                    continue;
                }
                _ => {}
            }
        }
        branches.push(decode_branch(expr)?);
    }

    Ok(ChoiceForm {
        param,
        name,
        ctx_params,
        boundary,
        recover,
        branches,
    })
}

// Choice rules and Pratt atoms use the same ordered guards and trials.
fn decode_branch<V: SExprView>(expr: &V) -> Result<ChoiceBranch, DecodeError> {
    let (kind, body) = match expr.as_list() {
        Some([head, pred, body @ ..]) if head.as_symbol() == Some("guard") => {
            let (peek, ctx_cond) = decode_guard_pred(pred)?;
            (ChoiceBranchKind::Guard { peek, ctx_cond }, body)
        }
        Some([head, body @ ..]) if head.as_symbol() == Some("try") => (ChoiceBranchKind::Try, body),
        _ => (ChoiceBranchKind::Default, std::slice::from_ref(expr)),
    };
    let item = match body {
        [] => return Err(DecodeError::new(expr.span(), "missing branch target")),
        [item] => decode_rule_item(item)?,
        items => RuleItem::Seq(
            items
                .iter()
                .map(decode_rule_item)
                .collect::<Result<_, _>>()?,
        ),
    };
    Ok(ChoiceBranch { kind, item })
}

fn decode_guard_pred<V: SExprView>(
    pred: &V,
) -> Result<(Vec<PeekPat>, Option<String>), DecodeError> {
    if let Some(list) = pred.as_list()
        && list.first().and_then(|v| v.as_symbol()) == Some("peek")
    {
        if !(1..=256).contains(&(list.len() - 1)) {
            return Err(DecodeError::new(
                pred.span(),
                "peek requires 1 to 256 tokens, use (matches Predicate) for longer lookahead",
            ));
        }
        let mut pats = Vec::new();
        for p in &list[1..] {
            pats.push(decode_peek_pat(p)?);
        }
        return Ok((pats, None));
    }
    Ok((Vec::new(), Some(render_sexpr(pred))))
}

fn decode_peek_pat<V: SExprView>(p: &V) -> Result<PeekPat, DecodeError> {
    if let Some(s) = p.as_string() {
        Ok(PeekPat::Literal(s.to_string()))
    } else if let Some("_") = p.as_symbol() {
        Ok(PeekPat::Wildcard)
    } else if let Some(sym) = p.as_symbol() {
        Ok(PeekPat::TokenKind(sym.to_string()))
    } else if let Some(list) = p.as_list()
        && list.first().and_then(|v| v.as_symbol()) == Some("tok")
        && list.len() >= 3
    {
        let kind = list[1]
            .as_symbol()
            .ok_or_else(|| DecodeError::new(list[1].span(), "tok requires TokenKind symbol"))?
            .to_string();
        let text = list[2]
            .as_string()
            .ok_or_else(|| DecodeError::new(list[2].span(), "tok requires string text"))?
            .to_string();
        Ok(PeekPat::TokText { kind, text })
    } else {
        Err(DecodeError::new(p.span(), "invalid peek pattern"))
    }
}

fn check_operator_predicate<V: SExprView>(
    expr: &V,
    params: &[CtxParam],
) -> Result<(), DecodeError> {
    if expr
        .as_symbol()
        .is_some_and(|s| params.iter().any(|p| p.name == s))
    {
        return Ok(());
    }
    let invalid = || DecodeError::new(expr.span(), "invalid operator :when predicate");
    let (head, args) = expr
        .as_list()
        .and_then(|list| list.split_first())
        .ok_or_else(invalid)?;
    match head.as_symbol() {
        Some("has-preceding-newline" | "is-joint-with-prev" | "at-eof") if args.is_empty() => {
            Ok(())
        }
        Some("matches") if !args.is_empty() => Ok(()),
        Some("after") if args.len() == 1 && args[0].as_symbol().is_some() => Ok(()),
        Some("peek")
            if !args.is_empty()
                && args.len() <= 256
                && args
                    .iter()
                    .all(|arg| arg.as_string().is_some() || arg.as_symbol().is_some()) =>
        {
            Ok(())
        }
        Some("not") if args.len() == 1 => check_operator_predicate(&args[0], params),
        Some("and" | "or") if !args.is_empty() => args
            .iter()
            .try_for_each(|arg| check_operator_predicate(arg, params)),
        _ => Err(invalid()),
    }
}

fn decode_pratt<V: SExprView>(form: &V, rest: &[V]) -> Result<PrattForm, DecodeError> {
    let name = rest
        .first()
        .and_then(|v| v.as_symbol())
        .ok_or_else(|| DecodeError::new(form.span(), "pratt requires name"))?
        .to_string();
    let (param, body) = decode_param(&rest[1..])?;
    let mut ctx_params = Vec::new();
    let mut atoms = Vec::new();
    let mut precs = Vec::new();
    let mut line_continuation = None;

    for expr in body {
        if let Some(list) = expr.as_list() {
            if list.first().and_then(|v| v.as_keyword()) == Some(":ctx") {
                for p in &list[1..] {
                    if let Some(pl) = p.as_list()
                        && pl.len() >= 3
                    {
                        ctx_params.push(CtxParam {
                            name: pl[0].as_symbol().unwrap_or("").to_string(),
                            ty: render_sexpr(&pl[1]),
                            default: render_sexpr(&pl[2]),
                        });
                    }
                }
                continue;
            }
            if list.first().and_then(V::as_keyword) == Some(":line-continuation") {
                let [_, flag] = list else {
                    return Err(DecodeError::new(
                        expr.span(),
                        "expected one :line-continuation flag",
                    ));
                };
                let name = flag
                    .as_symbol()
                    .ok_or_else(|| DecodeError::new(flag.span(), "expected a context flag"))?;
                if line_continuation.replace(name.to_owned()).is_some() {
                    return Err(DecodeError::new(
                        expr.span(),
                        "duplicate :line-continuation",
                    ));
                }
                continue;
            }
            match list.first().and_then(|v| v.as_symbol()) {
                Some("atom") => {
                    for a in &list[1..] {
                        atoms.push(decode_branch(a)?);
                    }
                }
                Some("prec") => {
                    for p in &list[1..] {
                        if let Some(pl) = p.as_list()
                            && pl.len() >= 3
                        {
                            let fixity = pl[0].as_symbol().unwrap_or("infix").to_string();
                            let bp = decode_binding_power(&pl[1])?;
                            let mut idx = 2;
                            let mut assoc = None;
                            let mut unless = None;
                            let mut when = None;
                            while let Some(key) = pl.get(idx).and_then(V::as_keyword) {
                                let value = pl.get(idx + 1).and_then(V::as_symbol);
                                match key {
                                    ":assoc" if assoc.is_none() => {
                                        let Some(value @ ("left" | "right" | "none" | "chain")) =
                                            value
                                        else {
                                            return Err(DecodeError::new(
                                                p.span(),
                                                "invalid :assoc value",
                                            ));
                                        };
                                        assoc = Some(value.to_owned());
                                    }
                                    ":when" if when.is_none() => {
                                        let pred = pl.get(idx + 1).ok_or_else(|| {
                                            DecodeError::new(
                                                p.span(),
                                                "expected a predicate after :when",
                                            )
                                        })?;
                                        check_operator_predicate(pred, &ctx_params)?;
                                        when = Some(render_sexpr(pred));
                                    }
                                    ":unless" if unless.is_none() => {
                                        unless = Some(
                                            value
                                                .ok_or_else(|| {
                                                    DecodeError::new(
                                                        p.span(),
                                                        "expected a context flag after :unless",
                                                    )
                                                })?
                                                .to_owned(),
                                        );
                                    }
                                    _ => {
                                        return Err(DecodeError::new(
                                            p.span(),
                                            format!("unknown or duplicate operator option {key}"),
                                        ));
                                    }
                                }
                                idx += 2;
                            }
                            if pl.get(idx).is_none() {
                                return Err(DecodeError::new(
                                    p.span(),
                                    "missing operator after precedence options",
                                ));
                            }
                            let rest_items = &pl[idx..];
                            // One form can list several rules, as in `(postfix 100 Call Index)`.
                            let all_rule_syms = fixity == "postfix"
                                && rest_items.len() >= 2
                                && rest_items.iter().all(|v| v.as_symbol().is_some());
                            if fixity == "postfix"
                                && rest_items.len() == 1
                                && let Some(pair) = rest_items[0].as_list()
                            {
                                let [operator, suffix] = pair else {
                                    return Err(DecodeError::new(
                                        p.span(),
                                        "expected (operator suffix) in postfix declaration",
                                    ));
                                };
                                precs.push(PrattPrec {
                                    fixity,
                                    bp,
                                    assoc,
                                    unless,
                                    when,
                                    op_name: operator
                                        .as_symbol()
                                        .ok_or_else(|| {
                                            DecodeError::new(p.span(), "expected operator name")
                                        })?
                                        .into(),
                                    suffix: Some(
                                        suffix
                                            .as_symbol()
                                            .ok_or_else(|| {
                                                DecodeError::new(p.span(), "expected suffix rule")
                                            })?
                                            .into(),
                                    ),
                                    tokens: Vec::new(),
                                });
                            } else if all_rule_syms {
                                for v in rest_items {
                                    if let Some(sym) = v.as_symbol() {
                                        precs.push(PrattPrec {
                                            fixity: fixity.clone(),
                                            bp,
                                            assoc: assoc.clone(),
                                            unless: unless.clone(),
                                            when: when.clone(),
                                            op_name: sym.to_string(),
                                            suffix: None,
                                            tokens: Vec::new(),
                                        });
                                    }
                                }
                            } else {
                                let op_name = pl
                                    .get(idx)
                                    .and_then(|v| v.as_symbol())
                                    .unwrap_or("")
                                    .to_string();
                                let tokens = pl
                                    .iter()
                                    .skip(idx + 1)
                                    .filter_map(|v| {
                                        v.as_string().or_else(|| v.as_symbol()).map(str::to_string)
                                    })
                                    .collect();
                                precs.push(PrattPrec {
                                    fixity,
                                    bp,
                                    assoc,
                                    unless,
                                    when,
                                    op_name,
                                    suffix: None,
                                    tokens,
                                });
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    Ok(PrattForm {
        param,
        name,
        line_continuation,
        ctx_params,
        atoms,
        precs,
    })
}

fn decode_template<V: SExprView>(form: &V, rest: &[V]) -> Result<TemplateForm, DecodeError> {
    let name = rest
        .first()
        .and_then(|v| v.as_symbol())
        .ok_or_else(|| DecodeError::new(form.span(), "template requires name"))?
        .to_string();
    let mut params = Vec::new();
    if let Some(plist) = rest.get(1).and_then(|v| v.as_list()) {
        for p in plist {
            if let Some(sym) = p.as_symbol() {
                params.push(TemplateParam {
                    name: sym.to_string(),
                    ty: None,
                    default: None,
                });
            } else if let Some(pl) = p.as_list() {
                let pname = pl
                    .first()
                    .and_then(|v| {
                        v.as_symbol()
                            .or_else(|| v.as_keyword().map(|k| k.trim_start_matches(':')))
                    })
                    .unwrap_or("")
                    .to_string();
                params.push(TemplateParam {
                    name: pname,
                    ty: pl.get(1).map(render_sexpr),
                    default: pl.get(2).map(render_sexpr),
                });
            }
        }
    }
    let mut is_pub = false;
    let mut body = Vec::new();
    let mut i = 2;
    while i < rest.len() {
        if rest[i].as_keyword() == Some(":pub") {
            is_pub = rest.get(i + 1).and_then(|v| v.as_bool()).unwrap_or(true);
            i += 2;
            continue;
        }
        body.push(decode_rule_item(&rest[i])?);
        i += 1;
    }
    Ok(TemplateForm {
        name,
        params,
        is_pub,
        body,
    })
}

fn decode_semantic_form<V: SExprView>(form: &V, rest: &[V]) -> Result<SemanticForm, DecodeError> {
    let name = rest
        .first()
        .and_then(V::as_symbol)
        .ok_or_else(|| DecodeError::new(form.span(), "semantic rule group requires a name"))?;
    let mut entries = Vec::new();
    for entry in &rest[1..] {
        let [head, target, items @ ..] = entry.as_list().unwrap_or_default() else {
            return Err(DecodeError::new(entry.span(), "expected (action Node ...)"));
        };
        let action = head
            .as_symbol()
            .ok_or_else(|| DecodeError::new(head.span(), "expected semantic action"))?;
        let node = target
            .as_symbol()
            .ok_or_else(|| DecodeError::new(target.span(), "expected semantic target node"))?;
        let mut args = Vec::new();
        let mut options = std::collections::BTreeMap::new();
        let mut iter = items.iter();
        while let Some(item) = iter.next() {
            if let Some(key) = item.as_keyword() {
                let value = iter.next().ok_or_else(|| {
                    DecodeError::new(item.span(), format!("missing value for {key}"))
                })?;
                let text = if let Some(b) = value.as_bool() {
                    b.to_string()
                } else {
                    value
                        .as_symbol()
                        .ok_or_else(|| {
                            DecodeError::new(value.span(), format!("invalid value for {key}"))
                        })?
                        .to_owned()
                };
                if options.insert(key.to_owned(), text).is_some() {
                    return Err(DecodeError::new(
                        item.span(),
                        format!("duplicate option {key}"),
                    ));
                }
            } else {
                let arg = item
                    .as_symbol()
                    .or_else(|| item.as_string())
                    .ok_or_else(|| {
                        DecodeError::new(item.span(), format!("invalid argument for {action}"))
                    })?;
                args.push(arg.to_owned());
            }
        }
        entries.push(SemanticEntry {
            action: action.to_owned(),
            node: node.to_owned(),
            args,
            options,
        });
    }
    Ok(SemanticForm {
        name: name.to_owned(),
        entries,
    })
}

fn decode_impl<V: SExprView>(form: &V, rest: &[V]) -> Result<TraitImplForm, DecodeError> {
    let trait_name = rest
        .first()
        .and_then(|v| v.as_symbol())
        .ok_or_else(|| DecodeError::new(form.span(), "impl requires trait name"))?
        .to_string();
    let mut target_node = String::new();
    let mut methods = Vec::new();
    let mut i = 1;
    while i < rest.len() {
        if rest[i].as_keyword() == Some(":for") {
            if let Some(n) = rest.get(i + 1).and_then(|v| v.as_symbol()) {
                target_node = n.to_string();
            }
            i += 2;
            continue;
        }
        if let Some(list) = rest[i].as_list()
            && list.first().and_then(|v| v.as_symbol()) == Some("fn")
            && list.len() >= 3
        {
            let mname = list[1].as_symbol().unwrap_or("").to_string();
            let mut ret_type = String::new();
            let mut j = 3;
            if list.get(j).and_then(|v| v.as_keyword()) == Some(":ret") {
                if let Some(rt) = list.get(j + 1) {
                    ret_type = render_sexpr(rt);
                }
                j += 2;
            }
            let body_expr = list[j..]
                .iter()
                .map(render_sexpr)
                .collect::<Vec<_>>()
                .join(" ");
            methods.push(TraitMethodForm {
                name: mname,
                ret_type,
                body_expr,
            });
        }
        i += 1;
    }
    Ok(TraitImplForm {
        trait_name,
        target_node,
        methods,
    })
}

fn decode_boundary<V: SExprView>(form: &V, rest: &[V]) -> Result<BoundaryAnnotation, DecodeError> {
    let mut mode = BoundaryMode::Erased;
    let mut target = String::new();
    let mut anchor = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_keyword() {
            Some(":mode") => {
                if let Some(m) = rest.get(i + 1).and_then(|v| v.as_symbol()) {
                    mode = match m {
                        "erased" => BoundaryMode::Erased,
                        "interface-container" => BoundaryMode::InterfaceContainer,
                        other => {
                            return Err(DecodeError::new(
                                rest[i + 1].span(),
                                format!("unknown boundary mode `{other}`"),
                            ));
                        }
                    };
                }
                i += 2;
            }
            Some(":target") => {
                if let Some(t) = rest.get(i + 1).and_then(|v| v.as_symbol()) {
                    target = t.to_string();
                }
                i += 2;
            }
            Some(":anchor") => {
                if let Some(a) = rest.get(i + 1) {
                    if let Some(s) = a.as_symbol() {
                        anchor.push(s.to_string());
                    } else if let Some(l) = a.as_list() {
                        for elem in l {
                            if let Some(s) = elem.as_symbol() {
                                anchor.push(s.to_string());
                            }
                        }
                    }
                }
                i += 2;
            }
            _ => i += 1,
        }
    }
    if target.is_empty() {
        return Err(DecodeError::new(form.span(), "@boundary requires :target"));
    }
    Ok(BoundaryAnnotation {
        mode,
        target,
        anchor,
    })
}

fn token_names<V: SExprView>(args: &[V]) -> Result<Vec<String>, DecodeError> {
    let list = args
        .get(1)
        .and_then(|v| v.as_list())
        .ok_or_else(|| DecodeError::new(args[0].span(), "expected list of tokens"))?;
    list.iter()
        .map(|t| {
            t.as_symbol()
                .map(str::to_owned)
                .ok_or_else(|| DecodeError::new(t.span(), "expected token name"))
        })
        .collect()
}

fn decode_recover<V: SExprView>(rest: &[V]) -> Result<RecoverAnnotation, DecodeError> {
    let mut until = Vec::new();
    let mut consume = false;
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_keyword() {
            Some(":until") => {
                until = token_names(&rest[i..])?;
                i += 2;
            }
            Some(":consume") => {
                consume = rest.get(i + 1).and_then(|v| v.as_bool()).unwrap_or(false);
                i += 2;
            }
            _ => i += 1,
        }
    }
    Ok(RecoverAnnotation { until, consume })
}

fn decode_validate_lhs<V: SExprView>(rest: &[V]) -> ValidateLhsAnnotation {
    let mut field = String::new();
    let mut allowed = Vec::new();
    let mut nested = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_keyword() {
            Some(":field") => {
                if let Some(f) = rest.get(i + 1).and_then(|v| v.as_symbol()) {
                    field = f.to_string();
                }
                i += 2;
            }
            Some(key @ (":allowed" | ":nested")) => {
                let kinds = if key == ":allowed" {
                    &mut allowed
                } else {
                    &mut nested
                };
                if let Some(list) = rest.get(i + 1).and_then(|v| v.as_list()) {
                    for a in list {
                        if let Some(s) = a.as_symbol() {
                            kinds.push(s.to_string());
                        }
                    }
                }
                i += 2;
            }
            _ => i += 1,
        }
    }
    ValidateLhsAnnotation {
        field,
        allowed,
        nested,
    }
}

fn decode_rule_item<V: SExprView>(expr: &V) -> Result<RuleItem, DecodeError> {
    if let Some(n) = expr.as_int() {
        return u32::try_from(n)
            .map(RuleItem::Number)
            .map_err(|_| DecodeError::new(expr.span(), "expected unsigned 32-bit value"));
    }
    if let Some(s) = expr.as_string() {
        return Ok(RuleItem::Literal(s.to_string()));
    }
    if let Some(sym) = expr.as_symbol() {
        return Ok(RuleItem::TokenOrRule(sym.to_string()));
    }
    let list = expr
        .as_list()
        .ok_or_else(|| DecodeError::new(expr.span(), "invalid rule item"))?;
    let head = list
        .first()
        .and_then(|v| v.as_symbol())
        .ok_or_else(|| DecodeError::new(expr.span(), "rule item list must start with symbol"))?;

    match head {
        "field" => {
            if list.len() < 3 {
                return Err(DecodeError::new(
                    expr.span(),
                    "field requires name and rule",
                ));
            }
            let name = list[1]
                .as_symbol()
                .ok_or_else(|| DecodeError::new(list[1].span(), "field name must be symbol"))?
                .to_string();
            let rule = decode_rule_item(&list[2])?;
            Ok(RuleItem::Field {
                name,
                rule: Box::new(rule),
            })
        }
        "tok" => {
            if list.len() < 3 {
                return Err(DecodeError::new(expr.span(), "tok requires kind and text"));
            }
            let kind = list[1]
                .as_symbol()
                .ok_or_else(|| DecodeError::new(list[1].span(), "tok kind must be symbol"))?
                .to_string();
            let text = list[2]
                .as_string()
                .ok_or_else(|| DecodeError::new(list[2].span(), "tok text must be string"))?
                .to_string();
            Ok(RuleItem::TokText { kind, text })
        }
        "?" => {
            if list.len() < 2 {
                return Err(DecodeError::new(expr.span(), "? requires inner rule"));
            }
            let inner = if list.len() == 2 {
                decode_rule_item(&list[1])?
            } else {
                let mut items = Vec::with_capacity(list.len() - 1);
                for sub in &list[1..] {
                    items.push(decode_rule_item(sub)?);
                }
                RuleItem::Seq(items)
            };
            Ok(RuleItem::Optional(Box::new(inner)))
        }
        "*" => {
            if list.len() < 2 {
                return Err(DecodeError::new(expr.span(), "* requires inner rule"));
            }
            let inner = if list.len() == 2 {
                decode_rule_item(&list[1])?
            } else {
                let mut items = Vec::with_capacity(list.len() - 1);
                for sub in &list[1..] {
                    items.push(decode_rule_item(sub)?);
                }
                RuleItem::Seq(items)
            };
            Ok(RuleItem::RepeatZero(Box::new(inner)))
        }
        "+" => {
            if list.len() < 2 {
                return Err(DecodeError::new(expr.span(), "+ requires inner rule"));
            }
            let inner = if list.len() == 2 {
                decode_rule_item(&list[1])?
            } else {
                let mut items = Vec::with_capacity(list.len() - 1);
                for sub in &list[1..] {
                    items.push(decode_rule_item(sub)?);
                }
                RuleItem::Seq(items)
            };
            Ok(RuleItem::RepeatOne(Box::new(inner)))
        }
        "seq" => {
            let mut items = Vec::new();
            for sub in &list[1..] {
                items.push(decode_rule_item(sub)?);
            }
            Ok(RuleItem::Seq(items))
        }
        "alt" => {
            let mut items = Vec::new();
            for sub in &list[1..] {
                items.push(decode_rule_item(sub)?);
            }
            Ok(RuleItem::Alt(items))
        }
        "with-lex-mode" => {
            let mode = list
                .get(1)
                .and_then(|v| v.as_symbol())
                .ok_or_else(|| DecodeError::new(expr.span(), "with-lex-mode requires mode name"))?
                .to_string();
            let mut items = Vec::new();
            for sub in &list[2..] {
                items.push(decode_rule_item(sub)?);
            }
            Ok(RuleItem::WithLexMode { mode, items })
        }
        "virtual" => {
            let kind = list
                .get(1)
                .and_then(|v| v.as_symbol())
                .ok_or_else(|| {
                    DecodeError::new(expr.span(), "virtual requires virtual token name")
                })?
                .to_string();
            let mut anchor_before_trivia = true;
            let mut when = None;
            let mut i = 2;
            while i < list.len() {
                match list[i].as_keyword() {
                    Some(":anchor") => {
                        if let Some(a) = list.get(i + 1).and_then(|v| v.as_symbol()) {
                            anchor_before_trivia = a != "at-token";
                        }
                        i += 2;
                    }
                    Some(":when") => {
                        when = list.get(i + 1).map(render_sexpr);
                        i += 2;
                    }
                    _ => i += 1,
                }
            }
            Ok(RuleItem::Virtual {
                kind,
                anchor_before_trivia,
                when,
            })
        }
        "guard" => {
            if list.len() < 3 {
                return Err(DecodeError::new(
                    expr.span(),
                    "guard requires predicate and item",
                ));
            }
            let pred = render_sexpr(&list[1]);
            let item = if list.len() == 3 {
                decode_rule_item(&list[2])?
            } else {
                let mut seq = Vec::new();
                for sub in &list[2..] {
                    seq.push(decode_rule_item(sub)?);
                }
                RuleItem::Seq(seq)
            };
            Ok(RuleItem::Guard {
                pred,
                item: Box::new(item),
            })
        }
        "when-ct" => {
            let flag = list
                .get(1)
                .and_then(|v| v.as_symbol())
                .ok_or_else(|| DecodeError::new(expr.span(), "when-ct requires flag"))?
                .to_string();
            let mut items = Vec::new();
            for sub in &list[2..] {
                items.push(decode_rule_item(sub)?);
            }
            Ok(RuleItem::WhenCt { flag, items })
        }
        other => {
            let mut args = Vec::new();
            let mut named = Vec::new();
            let mut i = 1;
            while i < list.len() {
                if let Some(kw) = list[i].as_keyword() {
                    let val = list.get(i + 1).map(render_sexpr).unwrap_or_default();
                    named.push((kw.to_string(), val));
                    i += 2;
                } else {
                    args.push(decode_rule_item(&list[i])?);
                    i += 1;
                }
            }
            Ok(RuleItem::Call {
                name: other.to_string(),
                args,
                named,
            })
        }
    }
}

fn render_sexpr<V: SExprView>(v: &V) -> String {
    if let Some(s) = v.as_symbol() {
        s.to_string()
    } else if let Some(k) = v.as_keyword() {
        k.to_string()
    } else if let Some(s) = v.as_string() {
        format!("{s:?}")
    } else if let Some(r) = v.as_regex() {
        format!("#rx{r:?}")
    } else if let Some(i) = v.as_int() {
        i.to_string()
    } else if let Some(b) = v.as_bool() {
        b.to_string()
    } else if let Some(list) = v.as_list() {
        let parts: Vec<String> = list.iter().map(render_sexpr).collect();
        format!("({})", parts.join(" "))
    } else {
        String::new()
    }
}
