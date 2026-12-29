use lignin_lang_html::{ast, parse_html, parse_html_root};

#[test]
fn accepts_complete_inputs_losslessly() {
    for source in [
        "",
        "<!DOCTYPE html><html lang=\"en\"><head><title>A &amp; B</title></head><body><main><p id=\"a\">ok<br> 👋</p></main></body></html>",
        "a &amp; b <= c",
        "<input checked required data-x=12 />",
        "<div>simple<br> &amp; <strong>粗</STRONG></div>",
        "<a href=\"x\">hi</a><!--abc-->",
        "<script type=\"application/json\">{\"a\":\"<b>\"}</script>",
        "<textarea>x < y</textarea>",
        "<x-element data-z=20></x-element>",
        "<div />",
        "<nav><ul><li>1<li>2</ul></nav>",
        "<html><body>Hi!</html>",
        "<title>1 < 3</title>",
        "<a title=\">\">link</a>",
        "<svg><path d=\"M0,1\" /></svg>",
        "<table><tr><th>A<th>B<tr><td>C<td>D</table>",
        "<html><head><title>ok</title><body>ok",
        "<script>let s = \"</scr\";</SCRIPT><style>a:hover { color: red }</style>",
        "<X-Tag data-🧭=\"hi\"></x-tag>",
        "<p>A<section>B</section><p>C",
        "<dl><dt>key<dd>value</dl>",
    ] {
        let tree = parse_html(source);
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
        "<",
        "</div>",
        "<div",
        "<div></span>",
        "<div><a></div></a>",
        "<x a=\"x></x>",
        "<x attr=></x>",
        "<script>no close",
        "<!-- incomplete",
        "<section><b></section>",
        "<li></dd>",
        "<style></script>",
    ] {
        let tree = parse_html(source);
        assert!(!tree.diagnostics.is_empty(), "{source:?}");
        assert_eq!(tree.live_root.text(ast::static_token_text), source);
    }
}

#[test]
fn typed_attributes_entities_and_implicit_siblings() {
    use ast::{Child, NormalElement};
    let doc = parse_html_root("<ul id='nav' hidden><li>A &amp; B<li>C</ul>").unwrap();
    let Child::NormalElement(NormalElement::Element(list)) =
        doc.children().next().unwrap().unwrap()
    else {
        panic!("list element")
    };
    let start = list.open().unwrap();
    assert_eq!(start.name().unwrap().text(ast::static_token_text), "ul");
    let mut attrs = start.attributes();
    let id = attrs.next().unwrap().unwrap();
    assert_eq!(id.name().unwrap().text(ast::static_token_text), "id");
    assert_eq!(id.value().unwrap().text(ast::static_token_text), "'nav'");
    assert!(attrs.next().unwrap().unwrap().value().is_none());
    assert_eq!(list.children().len(), 2);
    let Child::ListItemElement(first) = list.children().next().unwrap().unwrap() else {
        panic!("first list entry")
    };
    assert!(first.close().is_none());
    assert!(matches!(
        first.children().nth(1),
        Some(Ok(Child::Entity(_)))
    ));
    assert_eq!(
        list.close()
            .unwrap()
            .name()
            .unwrap()
            .text(ast::static_token_text),
        "ul"
    );
}

#[test]
fn mismatched_names_report_the_closing_token_and_do_not_confuse_nested_tags() {
    let source = "<main><b>hello</i><img/></MAIN>";
    let tree = parse_html(source);
    assert_eq!(tree.diagnostics.len(), 1);
    assert_eq!(
        tree.diagnostics[0].range.start.0 as usize,
        source.find("i>").unwrap()
    );
    assert!(tree.is_incomplete());
    assert_eq!(tree.live_root.text(ast::static_token_text), source);
}

#[test]
fn raw_text_does_not_consume_the_closing_tag() {
    use lignin_std::AstNode;
    let doc = parse_html_root("<script>if (a < 2) go();</SCRIPT>").unwrap();
    let ast::Child::ScriptElement(script) = doc.children().next().unwrap().unwrap() else {
        panic!("script element")
    };
    assert_eq!(
        script
            .content()
            .unwrap()
            .syntax()
            .text(ast::static_token_text),
        "if (a < 2) go();"
    );
    assert_eq!(
        script.close().unwrap().text(ast::static_token_text),
        "</SCRIPT>"
    );
}
