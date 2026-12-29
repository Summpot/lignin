use lignin_lang_css::{ast, parse_css, parse_css_root};

#[test]
fn accepts_complete_inputs_losslessly() {
    for source in [
        "",
        "a:hover { display: flex; padding: 1px 2em !important }",
        "@media screen and (min-width: 720px) { :root { --theme: #abc } .卡片:hover { color: var(--theme) } }",
        "/* doc */\n.x{background:url(../icons/logo.svg?v=2#logo) center no-repeat;}",
        "a { color: red; &:hover { color: green } }",
        "a{background:url(data:image/svg+xml;base64,YQ==)}",
        "a{cursor:url(//abc.example/a.png)}",
        "a { color: black !IMPORTANT; }",
        "a{content:\"/* hi */\"}",
        "@layer util { .btn { @apply text-blue; } }",
        ".hover\\:red[data-a^=\"bar\"] > #x::after { content: \"\\f123\"; }",
        "@keyframes pulse { from {opacity:0} 50%,to {opacity:1} }",
        "@supports (display:grid) { main { display: grid } }",
        "@import url(\"a.css\") screen;",
    ] {
        let tree = parse_css(source);
        assert!(
            tree.diagnostics.is_empty(),
            "{source:?} -> {:?}",
            tree.diagnostics
        );
        assert!(!tree.is_incomplete(), "{source:?}");
        assert_eq!(tree.live_root.text(ast::static_token_text), source);
    }
}

#[test]
fn reports_malformed_inputs_without_losing_source() {
    for source in [
        "{",
        "a { color: ; }",
        "a{color:red",
        "a{color:red; width: }",
        "a{color red;}",
        "a{ background: url( ; }",
        "a { width: calc(3px; }",
        "a,,b{}",
        "a{color: red background: blue}",
        ". {}",
        "ul[foo=] {}",
        "a{content:\"hello}",
        "a{color: red !none;}",
        "@import;",
        "@import 'missing.css'",
        "/*bad",
        "a:hover {",
    ] {
        let tree = parse_css(source);
        assert!(!tree.diagnostics.is_empty(), "{source:?}");
        assert_eq!(tree.live_root.text(ast::static_token_text), source);
    }
}

#[test]
fn ambiguous_prefixes_choose_the_right_tree_without_leaking_diagnostics() {
    use ast::{Item, SelectorPart, ValuePart};
    let root =
        parse_css_root("a:hover, .card { color: var(--ink) !important; &:focus { opacity: .8 } }")
            .unwrap();
    let Item::RuleSet(rule) = root.items().next().unwrap().unwrap() else {
        panic!("style rule")
    };
    let selectors = rule.selectors().unwrap();
    assert_eq!(selectors.rest().len(), 1);
    let mut parts = selectors.first().unwrap().parts();
    assert!(matches!(
        parts.next(),
        Some(Ok(SelectorPart::TypeSelector(_)))
    ));
    assert!(matches!(
        parts.next(),
        Some(Ok(SelectorPart::PseudoSelector(_)))
    ));
    let mut items = rule.body().unwrap().items();
    let Item::Declaration(decl) = items.next().unwrap().unwrap() else {
        panic!("declaration")
    };
    assert_eq!(decl.name().unwrap().text(ast::static_token_text), "color");
    assert!(decl.important().is_some());
    assert!(matches!(
        decl.value().unwrap().parts().next(),
        Some(Ok(ValuePart::FunctionCall(_)))
    ));
    assert!(matches!(items.next(), Some(Ok(Item::RuleSet(_)))));
}

#[test]
fn imports_retain_their_paths_and_media_queries() {
    let root = parse_css_root("@import url('colors.css') screen; @import 'reset.css';").unwrap();
    let mut items = root.items();
    let ast::Item::ImportRule(import) = items.next().unwrap().unwrap() else {
        panic!("import")
    };
    assert!(matches!(
        import.path(),
        Ok(ast::ImportPath::FunctionCall(_))
    ));
    assert_eq!(import.media().len(), 1);
    assert!(matches!(items.next(), Some(Ok(ast::Item::ImportRule(_)))));
}
