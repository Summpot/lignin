use lignin_lang_json::{ast, parse_json};

#[test]
fn accepts_complete_inputs_losslessly() {
    for source in [
        "null",
        "true",
        "false",
        "-0.123e-34",
        "1.2E+5",
        "[]",
        "{}",
        "\"\\\\\\\"\\/\\b\\f\\n\\r\\t\\u1234\"",
        "{\"a\": [1, null], \"b\": \"caf\u{00e9}\"}",
        "// note\n{\"x\": 1}\n/* second */\n[0.0, -2]\n",
    ] {
        let tree = parse_json(source);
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
fn malformed_inputs_are_detected_without_losing_source() {
    for source in [
        "",
        "{",
        "{\"k\":true,}",
        "[1 2]",
        "00",
        "1.",
        "-.0",
        "truefalse",
        "\"\\q\"",
        "\"\\uXXXX\"",
        "\"\u{000e}\"",
        "1,2",
        "null true",
        "//only",
        "{\n\"a\":\n}",
        "{\"unclosed\": \"foo}",
    ] {
        let tree = parse_json(source);
        assert!(!tree.diagnostics.is_empty(), "{source:?}");
        assert_eq!(tree.live_root.text(ast::static_token_text), source);
    }
}

#[test]
fn typed_lists_expose_values_instead_of_commas() {
    use ast::Value;
    let root = lignin_lang_json::parse_json_root(r#"{"num":4,"arr":[false,2,"hello"]}"#).unwrap();
    let Value::Object(object) = root.value().unwrap() else {
        panic!("object")
    };
    let pairs = object.members().unwrap();
    assert_eq!(
        pairs
            .first()
            .unwrap()
            .key()
            .unwrap()
            .text(ast::static_token_text),
        "\"num\""
    );
    let pair = pairs.rest().next().unwrap().unwrap();
    let Value::Array(array) = pair.value().unwrap() else {
        panic!("array")
    };
    let entries = array.elements().unwrap();
    assert!(matches!(entries.first(), Ok(Value::BooleanValue(_))));
    assert_eq!(entries.rest().len(), 2);
    let mut tail = entries.rest();
    assert!(matches!(tail.next(), Some(Ok(Value::NumberValue(_)))));
    assert!(matches!(tail.next(), Some(Ok(Value::StringValue(_)))));
}
