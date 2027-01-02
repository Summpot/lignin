use lignin_base::{TextRange, TextSize};
use lignin_lang_fluent::{
    FluentLanguage, ast,
    ast::{Expression, InlineExpression as Inline, SyntaxKind as K, static_token_text as text},
    parse_fluent, parse_fluent_root,
};
use lignin_std::{AstList, AstNode, RawSyntaxKind, StaticSyntaxLanguage, SyntaxResult};
use lignin_syntax::{BoundaryReuseCtx, LigninFileTree, SyntaxNode, TextEdit, TriviaKind};

const RESOURCE: &str = r#"### 设置 🌐

## Navigation
# Button label
-brand-name = Firefox
    .gender = neuter
welcome = 欢迎，{ $user }！ 🎉
    .title = { -brand-name }
    .aria-label = Open { welcome.title }
items = { NUMBER($count, minimumFractionDigits: 2) ->
    [0] None
    [one] One
   *[other] { $count } items
}
"#;

const COMPACT: &str = "items = { $count -> [one] One *[other] { $count } items }";
const ESCAPES: &str = r#"literal = { "quote \" slash \\ \u4E2D \U01F600" } { -42 } { 3.14 }"#;

fn lossless(source: &str) -> LigninFileTree {
    let tree = parse_fluent(source);
    assert_eq!(tree.live_root.text(text), source, "round trip: {source:?}");
    tree
}

fn valid(source: &str) -> ast::Resource {
    let tree = lossless(source);
    assert!(
        tree.diagnostics.is_empty(),
        "{source:?} -> {:?}",
        tree.diagnostics
    );
    assert!(!tree.is_incomplete(), "{source:?}");
    assert!(!tree.live_root.header().has_error(), "{source:?}");
    ast::Resource::cast(SyntaxNode::new_root(tree.live_root)).unwrap()
}

fn message(entry: ast::Entry) -> ast::Message {
    let ast::Entry::Message(message) = entry else {
        panic!("expected message");
    };
    message
}

fn only<T: AstNode>(mut nodes: AstList<T>) -> T {
    assert_eq!(nodes.len(), 1);
    nodes.next().unwrap().unwrap()
}

fn value(source: &str) -> ast::Pattern {
    message(only(valid(source).entries())).value().unwrap()
}

fn expressions(pattern: &ast::Pattern) -> impl Iterator<Item = Expression> {
    pattern
        .elements()
        .filter_map(|element| match element.unwrap() {
            ast::PatternElement::TextElement(_) => None,
            ast::PatternElement::Placeable(p) => Some(p.expression().unwrap()),
        })
}

fn inline(pattern: &ast::Pattern) -> Vec<Inline> {
    expressions(pattern)
        .map(|expression| {
            let Expression::InlineExpression(inner) = expression else {
                panic!("expected inline expression");
            };
            inner
        })
        .collect()
}

fn select(pattern: &ast::Pattern) -> (Expression, ast::Variants) {
    let mut exprs = expressions(pattern);
    let Some(Expression::SelectExpression(select)) = exprs.next() else {
        panic!("expected select expression");
    };
    assert!(exprs.next().is_none());
    (
        select.lhs().unwrap(),
        select.op().unwrap().variants().unwrap(),
    )
}

#[test]
fn comments_have_distinct_tokens_and_are_trivia_on_the_first_entry() {
    let headers = "### Resource 🌐\n## Group\n# Message\n";
    let comments: Vec<_> = (FluentLanguage::PARSER.raw_tokens)(headers)
        .iter()
        .map(|t| K::from_raw(t.kind))
        .filter(|&kind| kind != K::NEWLINE)
        .collect();
    assert_eq!(comments, [K::ResourceComment, K::GroupComment, K::COMMENT]);
    let source = format!("{headers}msg = # literal\n");
    let root = parse_fluent_root(&source).unwrap();
    assert_eq!(root.syntax().text(text), source);
    let msg = message(only(root.entries()));
    let name = msg.name().unwrap();
    let comments: Vec<_> = name
        .leading_trivia()
        .filter(|(kind, _)| *kind == TriviaKind::LineComment)
        .map(|(_, range)| range.slice_str(&source))
        .collect();
    assert_eq!(comments, ["### Resource 🌐", "## Group", "# Message"]);
    assert_eq!(msg.value().unwrap().syntax().text(text).trim(), "# literal");
}

#[test]
fn indented_lines_and_attributes_belong_to_their_message() -> SyntaxResult<()> {
    use ast::PatternElement::{Placeable, TextElement};

    let root = valid(
        "plain = Save
button =
    Open { $name }
    in a new tab
    .title = Open
    .aria-label =
        Open { $name }
        in a new tab
next = Close
",
    );
    let mut entries = root.entries().map(|entry| message(entry.unwrap()));
    let plain = entries.next().unwrap();
    assert_eq!(plain.value().unwrap().syntax().text(text).trim(), "Save");
    assert!(plain.attributes().is_empty());
    let button = entries.next().unwrap();
    assert_eq!(button.name()?.text(text), "button");
    let parts = button
        .value()
        .unwrap()
        .elements()
        .collect::<SyntaxResult<Vec<_>>>()?;
    let [TextElement(first), Placeable(_), TextElement(last)] = parts.as_slice() else {
        panic!("expected text on either side of the placeable");
    };
    assert_eq!(first.value()?.text(text), "Open ");
    assert_eq!(last.value()?.text(text), "in a new tab");
    let attrs = button.attributes().collect::<SyntaxResult<Vec<_>>>()?;
    assert_eq!(attrs.len(), 2);
    assert_eq!(attrs[0].name()?.text(text), "title");
    assert_eq!(attrs[0].value()?.syntax().text(text).trim(), "Open");
    assert_eq!(attrs[1].name()?.text(text), "aria-label");
    assert_eq!(
        attrs[1].value()?.syntax().text(text).trim(),
        "Open { $name }\n        in a new tab"
    );
    assert_eq!(entries.next().unwrap().name()?.text(text), "next");
    assert!(entries.next().is_none());
    Ok(())
}

#[test]
fn attribute_only_message_has_no_value() {
    let root = valid("button =\n    .title = Save\n    .aria-label = Save changes");
    let button = message(only(root.entries()));
    assert!(button.value().is_none());
    assert_eq!(button.attributes().len(), 2);
}

#[test]
fn terms_keep_their_attributes_and_named_call_arguments() -> SyntaxResult<()> {
    let root = valid(
        r#"-brand-name = Firefox
    .gender = neuter
label = { -brand-name } { -brand(case: "nominative") }"#,
    );
    let mut entries = root.entries().map(Result::unwrap);
    let ast::Entry::Term(term) = entries.next().unwrap() else {
        panic!("expected term");
    };
    assert_eq!(term.name()?.text(text), "-brand-name");
    assert_eq!(term.value()?.syntax().text(text).trim(), "Firefox");
    let attr = only(term.attributes());
    assert_eq!(attr.name()?.text(text), "gender");
    assert_eq!(attr.value()?.syntax().text(text).trim(), "neuter");
    let pattern = message(entries.next().unwrap()).value().unwrap();
    let refs = inline(&pattern);
    let [Inline::TermReference(reference), Inline::TermCall(call)] = refs.as_slice() else {
        panic!("term and parameterized term");
    };
    assert_eq!(reference.name()?.text(text), "-brand-name");
    assert_eq!(call.callee()?.name()?.text(text), "-brand");
    let ast::Argument::NamedArgument(arg) = only(call.arguments()?.items()) else {
        panic!("case argument");
    };
    assert_eq!(arg.name()?.text(text), "case");
    let ast::NamedArgumentValue::StringLiteral(case) = arg.value()? else {
        panic!("case string");
    };
    assert_eq!(case.value()?.text(text), r#""nominative""#);
    Ok(())
}

#[test]
fn literal_placeables_preserve_escapes_sign_and_precision() -> SyntaxResult<()> {
    let literals = inline(&value(ESCAPES));
    let [
        Inline::StringLiteral(string),
        Inline::NumberLiteral(integer),
        Inline::NumberLiteral(decimal),
    ] = literals.as_slice()
    else {
        panic!("expected a string and two numbers");
    };
    assert_eq!(
        string.value()?.text(text),
        r#""quote \" slash \\ \u4E2D \U01F600""#
    );
    assert_eq!(integer.value()?.text(text), "-42");
    assert_eq!(decimal.value()?.text(text), "3.14");
    Ok(())
}

#[test]
fn variables_and_message_references_keep_their_names_and_accessors() -> SyntaxResult<()> {
    let refs = inline(&value(
        "label = { $user-name } { welcome } { button.aria-label }",
    ));
    let [
        Inline::VariableReference(var),
        Inline::MessageReference(bare),
        Inline::MessageReference(qualified),
    ] = refs.as_slice()
    else {
        panic!("variable and message references");
    };
    assert_eq!(var.name()?.text(text), "$user-name");
    assert_eq!(bare.name()?.text(text), "welcome");
    assert!(bare.attribute().is_none());
    assert_eq!(qualified.name()?.text(text), "button");
    assert_eq!(
        qualified.attribute().unwrap().name()?.text(text),
        "aria-label"
    );
    Ok(())
}

#[test]
fn function_call_separates_positional_and_named_arguments() -> SyntaxResult<()> {
    let refs = inline(&value(
        "total = { NUMBER($count, minimumFractionDigits: 2) }",
    ));
    let [Inline::FunctionReference(call)] = refs.as_slice() else {
        panic!("function call");
    };
    assert_eq!(call.callee()?.name()?.text(text), "NUMBER");
    let args = call
        .arguments()?
        .items()
        .collect::<SyntaxResult<Vec<_>>>()?;
    let [
        ast::Argument::InlineExpression(Inline::VariableReference(var)),
        ast::Argument::NamedArgument(option),
    ] = args.as_slice()
    else {
        panic!("positional variable and named argument");
    };
    assert_eq!(var.name()?.text(text), "$count");
    assert_eq!(option.name()?.text(text), "minimumFractionDigits");
    let ast::NamedArgumentValue::NumberLiteral(digits) = option.value()? else {
        panic!("number option");
    };
    assert_eq!(digits.value()?.text(text), "2");
    Ok(())
}

#[test]
fn compact_select_preserves_keys_default_and_nested_placeable() -> SyntaxResult<()> {
    let (selector, variants) = select(&value(COMPACT));
    let Expression::InlineExpression(Inline::VariableReference(var)) = selector else {
        panic!("count selector");
    };
    assert_eq!(var.name()?.text(text), "$count");
    let one = only(variants.before());
    assert_eq!(one.key()?.value()?.text(text), "one");
    assert_eq!(one.value().unwrap().syntax().text(text).trim(), "One");
    let default = variants.default()?.variant()?;
    assert_eq!(default.key()?.value()?.text(text), "other");
    let pattern = default.value().unwrap();
    assert_eq!(pattern.syntax().text(text).trim(), "{ $count } items");
    assert!(matches!(
        inline(&pattern).as_slice(),
        [Inline::VariableReference(_)]
    ));
    assert!(variants.after().is_empty());
    Ok(())
}

#[test]
fn multiline_select_keeps_brackets_in_text_and_variants_after_the_default() -> SyntaxResult<()> {
    let pattern = value(
        r#"result = { NUMBER($n) ->
    [-1.5] See [details] *here*
   *[other] Many
        on two lines
    [0] None
}"#,
    );
    let (selector, variants) = select(&pattern);
    assert!(matches!(
        selector,
        Expression::InlineExpression(Inline::FunctionReference(_))
    ));
    let first = only(variants.before());
    let key = first.key()?.value()?;
    assert_eq!(key.kind(), K::NUMBER as u16);
    assert_eq!(key.text(text), "-1.5");
    assert_eq!(
        first.value().unwrap().syntax().text(text).trim(),
        "See [details] *here*"
    );
    let default = variants.default()?.variant()?;
    assert_eq!(default.key()?.value()?.text(text), "other");
    assert_eq!(default.value().unwrap().elements().len(), 2);
    let last = only(variants.after());
    assert_eq!(last.key()?.value()?.text(text), "0");
    assert_eq!(last.value().unwrap().syntax().text(text).trim(), "None");
    Ok(())
}

#[test]
fn nested_select_restores_the_outer_pattern_mode() -> SyntaxResult<()> {
    let pattern = value(
        r#"label = { -brand.gender ->
    [feminine] { $count -> [1] One *[other] { { $count } } } [units]
   *[other] Many
}"#,
    );
    let (selector, variants) = select(&pattern);
    let Expression::InlineExpression(Inline::TermReference(term)) = selector else {
        panic!("term selector");
    };
    assert_eq!(term.attribute().unwrap().name()?.text(text), "gender");
    let outer = only(variants.before()).value().unwrap();
    assert!(outer.syntax().text(text).trim().ends_with("[units]"));
    let (_, inner) = select(&outer);
    assert_eq!(inner.before().len(), 1);
    let inner_value = inner.default()?.variant()?.value().unwrap();
    let nested = inline(&inner_value);
    let [Inline::Placeable(placeable)] = nested.as_slice() else {
        panic!("nested placeable");
    };
    assert!(matches!(
        placeable.expression()?,
        Expression::InlineExpression(Inline::VariableReference(_))
    ));
    Ok(())
}

#[test]
fn complete_resources_are_lossless() {
    for source in [
        "",
        "  \r\n\n ",
        "#\n##\n###",
        RESOURCE,
        &RESOURCE.replace('\n', "\r\n"),
        "text = # literal\n    ## still text\n    ### also text\n# end\n",
        "hello = Hello\n\n    world\n{ $name }!\nnext = 🙂",
        "punctuation = .file [key] *star* -> (a,b): # $var = yes\n",
        "nested = { { $name } } { NUMBER(NUMBER($n), style: \"percent\",) }",
        "choice = { -brand.gender ->\n   *[other] any\n    [feminine] her\n}\n",
        "choice = { -brand.gender(case: \"accusative\") -> [m] He *[n] It }",
        "choice = { PLATFORM() -> [windows] Windows *[other] Other }",
        "choice = { $n ->\n    [one] Read [this] *carefully*\n   *[other] 其他\n}",
        "message = {\n    NUMBER(\n        $count,\n        minimumFractionDigits: 2,\n    )\n}\n",
        "message = {\nother.title\n}\n",
    ] {
        valid(source);
    }
}

#[test]
fn attributes_require_indentation() {
    for source in [
        "msg = text\n.title = orphan\n",
        "-brand = Firefox\r\n.case = orphan\r\n",
    ] {
        let tree = lossless(source);
        assert!(!tree.diagnostics.is_empty(), "{source:?}");
    }
}

#[test]
fn recovery_resumes_at_the_next_entry() {
    for bad in [
        "#### invalid",
        "   junk",
        "broken =",
        "broken = { $name",
        "broken = {",
        "broken = { NUMBER(",
    ] {
        let source = format!("{bad}\nnext = 你好\n");
        let tree = lossless(&source);
        assert!(!tree.diagnostics.is_empty(), "{source:?}");
        let root = ast::Resource::cast(SyntaxNode::new_root(tree.live_root)).unwrap();
        let last = message(root.entries().last().unwrap().unwrap());
        assert_eq!(last.name().unwrap().text(text), "next", "{source:?}");
        assert_eq!(last.value().unwrap().syntax().text(text).trim(), "你好");
    }
    let source = "broken = {\r\n-brand-name = Firefox\r\n";
    let root = parse_fluent_root(source).unwrap();
    assert_eq!(root.syntax().text(text), source);
    assert!(matches!(
        root.entries().last(),
        Some(Ok(ast::Entry::Term(_)))
    ));
}

#[test]
fn malformed_resources_are_diagnosed_losslessly() {
    for source in [
        "#### too many marks\n",
        "#missing space\n",
        "  indented = junk\n",
        "  # indented comment\n",
        "no-equals",
        "_invalid = invalid\n",
        "invalid = { _invalid }",
        "empty =",
        "empty = \nnext = ok\n",
        "-missing =\n    .title = Only an attribute\n",
        "attr = ok\n    .title =\n",
        "orphan = }",
        "placeable = {}",
        "placeable = 你好 🦊 { $",
        "ref = { welcome. }",
        "ref = { welcome .title }",
        r#"bad = { "\q" }"#,
        r#"bad = { "\u123" }"#,
        r#"bad = { "\U01F60" }"#,
        r#"bad = { "unterminated"#,
        "bad = { NUMBER($n, digits: ) }",
        "bad = { -brand(case: \"nominative\" }",
        "bad = { $n -> [one] One }",
        "bad = { $n -> [one] *[other] Other }",
        "bad = { $n -> *[] Other }",
        "bad = { $n -> *[other] }",
        "bad = { $n -> *[one] One *[other] Other }",
        "bad = { $n ->\n    [0] No\n   *[other] { $n }",
        "🚫 无效\r\nvalid = 尚可\r\n",
    ] {
        let tree = lossless(source);
        assert!(!tree.diagnostics.is_empty(), "{source:?}");
    }
}

#[test]
fn every_utf8_prefix_and_single_character_deletion_round_trips() {
    for source in [RESOURCE, COMPACT, ESCAPES, &RESOURCE.replace('\n', "\r\n")] {
        for (at, ch) in source.char_indices() {
            lossless(&source[..at]);
            let mut damaged = source.to_owned();
            damaged.replace_range(at..at + ch.len_utf8(), "");
            lossless(&damaged);
        }
    }
}

#[test]
fn editing_a_pattern_reuses_entries_and_matches_a_fresh_parse() {
    let source: String = (0..20).map(|i| format!("item-{i} = Value {i}\n")).collect();
    let before = lossless(&source);
    let old = "Value 10";
    let at = source.find(old).unwrap();
    for (replacement, valid) in [
        ("你好，{ $user } 🌐\n    .title = Welcome", true),
        ("A", true),
        ("{ $count", false),
    ] {
        let edit = TextEdit {
            range: TextRange::new(TextSize(at as u32), TextSize((at + old.len()) as u32)),
            replacement: replacement.into(),
        };
        let changed = edit.apply(&source);
        let reuse = BoundaryReuseCtx::new(&before, edit.range, edit.delta_bytes()).unwrap();
        let actual = FluentLanguage::parse_file(&changed, Some(&reuse));
        let fresh = lossless(&changed);
        assert_eq!(fresh.diagnostics.is_empty(), valid, "{replacement:?}");
        assert_eq!(actual.diagnostics, fresh.diagnostics);
        assert_eq!(actual.live_root.text(text), changed);
        assert_eq!(
            actual.live_root.arena.structural_digest,
            fresh.live_root.arena.structural_digest
        );
        if valid {
            let index = actual.boundaries.list.as_ref().unwrap();
            assert!((1..20).contains(&index.reparsed_items.unwrap()));
        }
    }
}

#[test]
fn highlight_table_distinguishes_tokens_and_contextual_identifiers() {
    use lignin_std::highlight::{HighlightKind::*, HighlightStep::*};

    let table = FluentLanguage::HIGHLIGHT;
    assert!(std::ptr::eq(table, &ast::HIGHLIGHT_TABLE));
    for (role, kinds) in [
        (
            Comment,
            &[K::COMMENT, K::GroupComment, K::ResourceComment][..],
        ),
        (Property, &[K::IDENT]),
        (Variable, &[K::TermId, K::VARIABLE]),
        (String, &[K::TEXT, K::STRING]),
        (Number, &[K::NUMBER]),
        (Operator, &[K::EQUAL, K::ARROW, K::STAR]),
        (
            Punctuation,
            &[
                K::LBRACE,
                K::RBRACE,
                K::LBRACK,
                K::RBRACK,
                K::LPAREN,
                K::RPAREN,
                K::DOT,
                K::COLON,
                K::COMMA,
            ],
        ),
    ] {
        for &kind in kinds {
            assert_eq!(table.tokens[kind as usize], Some(role), "{kind:?}");
        }
    }
    for (step, role) in [
        (Field(K::Attribute as u16, 1, None), Attribute),
        (Field(K::AttributeAccessor as u16, 1, None), Attribute),
        (Node(K::FunctionName as u16), Function),
        (Field(K::NamedArgument as u16, 0, None), Parameter),
        (Node(K::VariantKey as u16), Keyword),
    ] {
        let rule = table
            .rules
            .iter()
            .find(|r| r.token == Some(K::IDENT as u16) && r.path == [step]);
        assert_eq!(rule.and_then(|r| r.role), Some(role), "{step:?}");
    }
}

#[cfg(feature = "ql")]
#[test]
fn native_rewrites_can_insert_captures_into_entries_and_attributes() {
    use lignin_ql::render_native_template;
    use lignin_std::{StaticSyntaxAdapter, TemplateSigil};

    let syntax = StaticSyntaxAdapter::<FluentLanguage>::default();
    let bindings = std::collections::BTreeMap::from([
        ("?value".into(), "保存".into()),
        ("?user".into(), "$name".into()),
    ]);
    for (template, expected) in [
        ("label = $?value", "label = 保存"),
        (".title = $?value", ".title = 保存"),
        (
            "label = 你好 { $?user } { $?user }",
            "label = 你好 { $name } { $name }",
        ),
    ] {
        let actual =
            render_native_template(&syntax, template, &TemplateSigil::default(), &bindings)
                .unwrap();
        assert_eq!(actual, expected);
    }
}

#[cfg(feature = "ql")]
#[test]
fn native_rewrites_reject_partial_tokens_and_invalid_expansions() {
    use lignin_ql::render_native_template;
    use lignin_std::{StaticSyntaxAdapter, TemplateSigil};

    let syntax = StaticSyntaxAdapter::<FluentLanguage>::default();
    for (template, capture) in [
        ("prefix$?x = text", "name"),
        ("label = { \"$?x\" }", "foo"),
        ("# $?x\nlabel = text", "comment"),
        ("label = { $?x }", "NUMBER("),
    ] {
        let bindings = std::collections::BTreeMap::from([("?x".into(), capture.into())]);
        assert!(
            render_native_template(&syntax, template, &TemplateSigil::default(), &bindings)
                .is_err(),
            "{template:?}"
        );
    }
}

#[cfg(feature = "ql")]
#[test]
fn query_and_rewrite_project_fluent_fields_and_call_arguments() {
    use lignin_base::{BoundaryId, ConcurrentInterner, FileId};
    use lignin_ql::{
        BoundaryInternTable, DatalogEngine, FactProjector, RewriteContext, SessionAgnosticFactSink,
        StaticQueryLanguage, active_predicate_names, build_rewrite_plan_from_engine,
        execute_rewrite_plan, load_slice_into_engine, parse_ligq, plan_active_predicates,
    };
    use lignin_sem::SemanticBuildCtx;
    use lignin_std::StaticSyntaxAdapter;
    use lignin_syntax::GreenSubtree;
    use std::sync::Arc;

    let tree = lossless("title = Count\nitems = { NUMBER($count) } items\n");
    let program = parse_ligq(
        r#"
        (query (match ?m (fluent::Message name: "items"))
            (emit-diagnostic :kind "item" :node ?m))
        (rewrite format
            (when (match ?call (CallExpr callee: "NUMBER" args: (?n))))
            (replace ?call "NUMBER($?n, minimumFractionDigits: 2)"))
    "#,
    )
    .unwrap();
    let ctx = SemanticBuildCtx {
        file_id: FileId(1),
        boundary_id: BoundaryId::ROOT,
        ast_ids: &tree.skeleton_ast_ids,
        interner: &ConcurrentInterner::new(),
    };
    let mut sink = SessionAgnosticFactSink::default();
    FluentLanguage::fact_projector().project_boundary_facts(
        &ctx,
        &tree.live_root,
        &plan_active_predicates(&program),
        &mut sink,
    );
    let facts = sink.finalize();
    let mut engine = DatalogEngine::new();
    let mut ids = BoundaryInternTable::new();
    for (key, name) in active_predicate_names(&program) {
        if let Some(slice) = facts.get(&key) {
            load_slice_into_engine(
                &mut engine,
                &mut ids,
                ctx.file_id,
                ctx.boundary_id,
                &name,
                slice,
            );
        }
    }
    for rule in program.rules {
        engine.add_rule(rule);
    }
    let query = &program.queries[0].rule;
    engine.add_rule(query.clone());
    engine.add_rule(program.rewrites[0].when_rule.clone());
    engine.evaluate_all().unwrap();
    assert_eq!(engine.relation_len(&query.head.predicate), 1);
    let syntax = StaticSyntaxAdapter::<FluentLanguage>::default();
    let plan = build_rewrite_plan_from_engine(
        &program.rewrites,
        &engine,
        &ids,
        &|id| {
            let sub = GreenSubtree {
                arena: tree.live_root.arena.clone(),
                node: ctx.ast_ids.node_of(id.local)?,
            };
            Some(lignin_ql::rewrite::capture_text(&sub, &syntax))
        },
        &|_| Some(Arc::new(StaticSyntaxAdapter::<FluentLanguage>::default())),
    )
    .unwrap();
    assert_eq!(plan.actions.len(), 1);
    let rewrite = RewriteContext {
        file_id: ctx.file_id,
        boundary_id: ctx.boundary_id,
        file_path: "messages.ftl",
        root: &tree.live_root,
        ast_ids: ctx.ast_ids,
        syntax: &syntax,
        encoding: Default::default(),
        target_indent: None,
        slot_metas: Default::default(),
        node_bps: Default::default(),
        expansion_map: None,
        hygiene_verifier: None,
    };
    let result = execute_rewrite_plan(&rewrite, &plan).unwrap();
    assert_eq!(
        result.new_source,
        "title = Count\nitems = { NUMBER($count, minimumFractionDigits: 2) } items\n"
    );
    valid(&result.new_source);
}

#[cfg(feature = "workspace")]
#[test]
fn workspace_registers_ftl_and_resolves_message_and_term_references() {
    use lignin_db::{DatalogSession, RootKind, VfsPath, Workspace};
    use lignin_ql::parse_ligq;

    let mut ws = Workspace::new();
    let lang = ws.register::<FluentLanguage>().unwrap();
    assert_eq!(ws.languages().by_extension("ftl"), Some(lang));
    ws.add_file(
        VfsPath::new("messages.ftl"),
        RootKind::Workspace,
        lang,
        "-brand = Firefox\nabout = About { -brand }\nlabel = { about } { missing }\n",
    );
    let program = parse_ligq(
        r#"
        (query (match ?ref (fluent::TermReference)) (resolves_to ?ref ?decl)
               (match ?decl (fluent::Term name: "-brand"))
               (emit-diagnostic :kind "term" :node ?ref))
        (query (match ?ref (fluent::MessageReference)) (resolves_to ?ref ?decl)
               (match ?decl (fluent::Message name: "about"))
               (emit-diagnostic :kind "message" :node ?ref))
    "#,
    )
    .unwrap();
    let session = DatalogSession::run_program(&ws.snapshot(), &program).unwrap();
    for query in &program.queries {
        assert_eq!(
            session.engine.relation_len(&query.rule.head.predicate),
            1,
            "{}",
            query.emit.kind
        );
    }
}
