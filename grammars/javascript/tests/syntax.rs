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
        "const a = async (x + y) => y;",
        "const a = async\n(x) => x;",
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
fn missing_function_body_does_not_capture_later_declarations() {
    use lignin_std::AstNode;

    for header in ["function broken( { }", "function broken()"] {
        let src = format!("function before(){{}}; {header}; function after(){{}};");
        let tree = parse_javascript(&src);
        assert_eq!(tree.live_root.text(ast::static_token_text), src);
        assert!(!tree.diagnostics.is_empty());
        let root = ast::Program::cast(lignin_syntax::SyntaxNode::new_root(tree.live_root)).unwrap();
        let functions: Vec<_> = root
            .statements()
            .filter_map(|s| match s.unwrap() {
                ast::Stmt::FuncDecl(f) => Some((
                    f.name().unwrap().text(ast::static_token_text).to_owned(),
                    f.is_incomplete(),
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            functions,
            [
                ("before".to_owned(), false),
                ("broken".to_owned(), true),
                ("after".to_owned(), false)
            ]
        );
    }
}

#[test]
fn async_arrows_have_parameters_and_async_calls_have_arguments() {
    use ast::{Expr, Stmt};
    let src = concat!(
        "async (path, opts = get({}), ...args) => path; async(path);",
        "async (re = /[)]/, text = `x)`) => re; async(re = /[)]/);",
        "async (outer = async (re = /[)]/) => re) => outer; async(s = `x)=>abc`);",
    );
    let tree = parse_javascript(src);
    assert!(tree.diagnostics.is_empty(), "{:?}", tree.diagnostics);
    let root = lignin_lang_javascript::parse_javascript_root(src).unwrap();
    let mut exprs = root.statements().map(|stmt| {
        let Stmt::ExprStmt(s) = stmt.unwrap() else {
            panic!("expected an expression statement")
        };
        s.expr().unwrap().first().unwrap()
    });
    for arity in [3, 2, 1] {
        let Expr::ArrowExpr(arrow) = exprs.next().unwrap() else {
            panic!("expected an arrow")
        };
        let Expr::AsyncParameters(head) = arrow.lhs().unwrap() else {
            panic!("expected async parameters")
        };
        assert_eq!(head.params().unwrap().items().len(), arity);
        assert!(matches!(exprs.next(), Some(Expr::CallExpr(_))));
    }
    assert_eq!(
        tree.live_root
            .arena
            .nodes
            .iter()
            .filter(|n| n.kind == ast::SyntaxKind::AsyncParameters as u16)
            .count(),
        4
    );
    let nested = format!("{}x{};", "async(x = ".repeat(24), ")".repeat(24));
    let tree = parse_javascript(&nested);
    assert!(tree.diagnostics.is_empty(), "{:?}", tree.diagnostics);
    assert_eq!(tree.live_root.text(ast::static_token_text), nested);
}

#[test]
fn trimmed_ranges_skip_comments_and_automatic_semicolons() {
    use lignin_std::AstNode;
    let text = ast::static_token_text;
    let src = "// 说明\r\nconst f = async (x) => /* keep */ x // trailing\r\n";
    let root = lignin_lang_javascript::parse_javascript_root(src).unwrap();
    let stmt = root.statements().next().unwrap().unwrap();
    for node in [root.syntax(), stmt.syntax()] {
        assert_eq!(
            node.trimmed_range(text).unwrap().slice_str(src),
            "const f = async (x) => /* keep */ x"
        );
    }
    let empty = lignin_lang_javascript::parse_javascript_root(" // only trivia\n").unwrap();
    assert_eq!(empty.syntax().trimmed_range(text), None);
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

#[test]
fn covers_classify_only_the_immediate_parentheses() {
    use ast::SyntaxKind::*;
    let source = "let f = (a, b,) /*ok*/ => (a + b); let g = () => ((x) => x);";
    let tree = parse_javascript(source);
    assert!(tree.diagnostics.is_empty(), "{:?}", tree.diagnostics);
    assert_eq!(tree.live_root.text(ast::static_token_text), source);
    // The parenthesized arrow inside g now lives in a separate body arena.
    let mut nodes = vec![lignin_syntax::SyntaxNode::new_root(tree.live_root.clone())];
    let mut kinds = Vec::new();
    while let Some(node) = nodes.pop() {
        kinds.push(node.kind());
        nodes.extend(node.children(ast::static_token_text));
    }
    let count = |k| kinds.iter().filter(|&&kind| kind == k as u16).count();
    assert_eq!(count(ArrowParameters), 3);
    assert_eq!(count(ParenExpr), 2);
    assert_eq!(count(ParenCover), 0);
    let split = parse_javascript("const f = (x)\n=> x;");
    assert!(!split.diagnostics.is_empty());
    assert!(
        !split
            .live_root
            .arena
            .nodes
            .iter()
            .any(|n| n.kind == ArrowParameters as u16)
    );
}

#[test]
fn only_the_arrow_variant_requires_binding_patterns() {
    for s in ["(a+b) => c;", "(a, f()) => c;", "(1) => c;"] {
        let t = parse_javascript(s);
        assert_eq!(t.live_root.text(ast::static_token_text), s);
        assert!(
            t.diagnostics
                .iter()
                .any(|d| d.message.contains("binding pattern")),
            "{s}: {:?}",
            t.diagnostics
        );
    }
    for s in [
        "(a+b);",
        "(a, f());",
        "(1);",
        "let f = ({x}, [y], z = x + y, ...rest) => z;",
    ] {
        let t = parse_javascript(s);
        assert_eq!(t.live_root.text(ast::static_token_text), s);
        assert!(t.diagnostics.is_empty(), "{s}: {:?}", t.diagnostics);
    }
}

#[test]
fn object_heads_balance_nested_keys_and_parameter_lists() {
    use ast::SyntaxKind::*;
    for source in [
        "{ method(x,y,z) { return x; } };",
        "{ [key(a,b)](x = f(1,2), y) { return x; } };",
        "{ [keys[index(1)]]: 1 };",
    ] {
        let tree = parse_javascript(source);
        assert_eq!(tree.live_root.text(ast::static_token_text), source);
        assert!(
            tree.diagnostics.is_empty(),
            "{source}: {:?}",
            tree.diagnostics
        );
        assert!(
            tree.live_root
                .arena
                .nodes
                .iter()
                .any(|n| n.kind == ObjectExpr as u16)
        );
    }
    let tree = parse_javascript("{ method(x,y,z); }");
    assert!(tree.diagnostics.is_empty());
    assert!(
        !tree
            .live_root
            .arena
            .nodes
            .iter()
            .any(|n| n.kind == ObjectExpr as u16)
    );
}

#[test]
fn typed_expressions_expose_the_selected_cover_variant() {
    use ast::{Expr, Stmt};
    let root = lignin_lang_javascript::parse_javascript_root("(x, y) => x; (a + b);").unwrap();
    let mut statements = root.statements();
    let mut next = || {
        let Stmt::ExprStmt(statement) = statements.next().unwrap().unwrap() else {
            panic!("expected an expression statement")
        };
        statement.expr().unwrap().first().unwrap()
    };
    let Expr::ArrowExpr(arrow) = next() else {
        panic!("expected an arrow")
    };
    assert!(matches!(arrow.lhs(), Ok(Expr::ArrowParameters(_))));
    assert!(matches!(next(), Expr::ParenExpr(_)));
}
