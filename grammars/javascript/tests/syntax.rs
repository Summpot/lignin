use lignin_lang_javascript::{ast, parse_javascript};

#[test]
fn accepts_complete_inputs_losslessly() {
    for source in [
        "let x = 1\n++x\nx\n+1",
        "let x = a ? .3 : .5;",
        "const x = await fetch(url);",
        "const f = async a => a+1;",
        "const f = async (x,y) => x*y",
        "const z = a?.[0]?.x ?? true;",
        "const x = <div a='ok'>{items.map(i => <b>{i}</b>)}</div>;",
        "function f() { return\n{a: 1}; }",
        "const re = /[a-z]+/gi; if (a / 2) { doIt(re); }",
        "if(ok) /a/.test(x);",
        "class C { #x = 0; get x(){ return this.#x; } }",
        "const obj={get(){return 1},set(x){}, async(){}};",
        "export default async function f(x) { return await x; }",
        "export {x as default} from './x.js';",
        "let q = a\n/ b / c;",
        "const a = [1,, ...more];",
        "function def(x) {return x / 2;}",
        "let x = 1; x --> 0;",
        "const m = x => ({value: x});",
        "const text = `msg: ${name} / ${`inner`}`;",
        "const module = require('pkg');",
        "const key = obj.default;",
        "({a: b = 1} = obj);",
        "((x) => x)(1);",
        "import x from 'lib'\nimport {y} from './a.js'",
        "a\nb\nc",
        "try {a()} catch {b()} finally {c()}",
        "let value = new.target;",
        "const i = import.meta.url;",
        "const r=/[$/]/; const e=/=foo/;",
        "function *g() {yield* foo();}",
        "async function f() {for await (const x of xs) await x()}",
        "function f({a, b}, [x, y]) { return a+x; }",
        "let x= a < b && b > c;",
        "const X = () => <><a />foo</>;",
        "if (x) { [a, b] = [b, a]; }",
        "function f(x) { x++; return x }",
        "\u{feff}// line separator\u{2028}const \u{03bb} = 1\u{2029}++\u{03bb}",
        "let x = 1;\n// end\n\nx++",
    ] {
        let tree = parse_javascript(source);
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
        "const x = ;",
        "const = 1;",
        "function ( {",
        "export const x = (1;",
        "const q = 'bad;",
        "let x = [1 2];",
        "const x = {a:1 b:2};",
        "if (x {return 1;}",
        "const m = /abc;",
        "const a = <x>",
        "a b",
        "a(1 2);",
        "function f(a b) {}",
        "let x = `foo",
        "a + ;",
        "throw\nx",
        "let x = 01n;",
        "const x;",
        "let x = ();",
        "x = (1,);",
        "const a = [1,;",
        "function f() { return 1",
        "const x = a\n=>a;",
        "obj?.;",
        "const pi = 1_",
        "function f(,){}",
        "x = { : 2 };",
        "let z = new ;",
        "if () {}",
        "x ** ;",
        "const q = 'a' 'b';",
        "let x = 3 ? 1;",
        "import {a b} from 't'",
        "class {}",
        "const a = (x y) => y;",
        "let x = a ?? ;",
        "import { a, } from ;",
        "export * as a \"x\";",
    ] {
        let tree = parse_javascript(source);
        assert!(!tree.diagnostics.is_empty(), "{source:?}");
        assert_eq!(tree.live_root.text(ast::static_token_text), source);
    }
}

#[test]
fn line_breaks_separate_updates_but_allow_addition() {
    use ast::SyntaxKind;
    let root = lignin_lang_javascript::parse_javascript_root("x\n++y\nz\n+1").unwrap();
    assert_eq!(root.statements().len(), 3);
    let tree = parse_javascript("x\n++y\nz\n+1");
    let count = |kind: SyntaxKind| {
        tree.live_root
            .arena
            .nodes
            .iter()
            .filter(|n| n.kind == kind as u16)
            .count()
    };
    assert_eq!(count(SyntaxKind::UpdateExpr), 0);
    assert_eq!(count(SyntaxKind::UnaryExpr), 1);
    assert_eq!(count(SyntaxKind::AddExpr), 1);
}

#[test]
fn conditional_optional_and_regex_division_have_distinct_nodes() {
    use ast::SyntaxKind::*;
    let tree = parse_javascript("const x = a?.test(/x/) ? a.value / 2 : 0;");
    for kind in [
        OptionalExpr,
        RegExpLiteral,
        ConditionalExpr,
        MulExpr,
        MemberExpr,
    ] {
        assert!(
            tree.live_root
                .arena
                .nodes
                .iter()
                .any(|n| n.kind == kind as u16),
            "{kind:?}"
        );
    }
}
