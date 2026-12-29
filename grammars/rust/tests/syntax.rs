use lignin_lang_rust::{ast, parse_rust, parse_rust_root};

#[test]
fn accepts_complete_inputs_losslessly() {
    for source in [
        "",
        "/* nested /* block */ ok */",
        "fn f() { if cond { log!() } &mut value }",
        "fn f() { if match a { _ => true } && match b { _ => false } {} }",
        "fn f() { if cond { log!() } (n + 1) as u16 }",
        "fn f() { unsafe { obj.as_mut() }.value = 1; }",
        "fn f() { while valid { next(); } !done }",
        "fn f() { if control == gen { *x = State { count: 0 }; } }",
        "fn f() { if value == 0. { return; } }",
        "unsafe extern \"C\" { safe fn get() -> u64; }",
        "macro_rules! accept { (~) => { true }; }",
        "fn main() { let s = r###\"foo \"# bar\"###; }",
        "pub(crate) async fn foo<'a, T: Send + 'a>(x: &'a T) -> &'a T { x }",
        "mod α { pub struct Array<const N: usize>(pub [i64; N]); }",
        "fn f() { let x: Vec<u8>=vec![]; let a=3>=2; }",
        "fn f() { let x: Vec<Vec<u8>>=vec![]; }",
        "fn f() { let s = a::<Vec<_>>(); foo.bar::<u8>(s); }",
        "use crate::lib::{Foo as F, Bar};",
        "fn f() { if (Point { x: 2 }).x == 2 { return; } }",
        "fn f() { let n = 1..; for i in 0..n.len() { println!(\"{} {i}\", x); } }",
        "fn main() { let f = |x: i32| -> i32 { x + 1 }; std::println!(\"{}\", f(42)) }",
        "enum E { A(i32), B { field: T } } impl E { fn id(&self) -> &Self { self } }",
        "fn f() { let Some(x) = load() else { return }; }",
        "fn f() { match x {a if a >= 2 => true, _ => false} }",
        "fn f(){ cfg_if::cfg_if!{ if true {} } let i = 3; }",
        "macro_rules! gen_id { ($name:ident) => { fn $name() {} } }",
        "fn f() { match x { [a, b] => { a } [a, ..] => a, _ => 0 } }",
        "fn f() { let x = 2. * y; }",
        "#[derive(Debug)] pub enum Opt<T> { Some(T), None }",
        "fn f() { let r#match = c\"str\"; let b = br##\"data\"##; }",
        "fn f() { let Some(x) = read() else { return }; }",
    ] {
        let tree = parse_rust(source);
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
        "fn (x: i32) {}",
        "fn test( {",
        "struct Missing { pub bad: }",
        "fn main() { let = 3; }",
        "fn bad() { let x = ; }",
        "fn bad() { let x = 1 }",
        "enum E { A( }",
        "fn f() { if { foo(); } }",
        "fn foo(x: ) {}",
        "fn x() { if x }",
        "let a = \"bad",
        "let a = r#\"bad\";",
        "/* missing */ */",
        "/* unclosed",
        "fn f(){ a b }",
        "use crate::;",
        "fn foo()",
        "fn f(){call!(1, 2];}",
        "type X = Vec<T;",
        "struct X { a: i32 b: u32 }",
        "fn f() { let a = 1 + ; }",
        "fn f() { foo(1 2); }",
        "fn f() { return x } }",
        "fn f() { let x: = 3; }",
        "let x = (1, 2;",
        "fn f(){ match t { 1 =>, } }",
        "fn f(){let x = [1 2 3];}",
        "fn x(,) {}",
        "fn f() { foo!([1, 2) }",
        "fn f(){let = }",
        "fn f() { a@; }",
    ] {
        let tree = parse_rust(source);
        assert!(!tree.diagnostics.is_empty(), "{source:?}");
        assert_eq!(tree.live_root.text(ast::static_token_text), source);
    }
}

#[test]
fn typed_items_expose_generics_parameters_and_the_function_body() {
    use ast::{Item, ItemBody, ParamKind, Stmt};
    let file = parse_rust_root("pub fn first<T: Copy>(a: T, _: T) -> T { let x = a; x }").unwrap();
    let Stmt::VisibleItem(item) = file.items().next().unwrap().unwrap() else {
        panic!("visible item")
    };
    let Item::FunctionItem(function) = item.item().unwrap() else {
        panic!("function")
    };
    assert_eq!(
        function.name().unwrap().text(ast::static_token_text),
        "first"
    );
    assert_eq!(function.generics().unwrap().params().len(), 1);
    assert!(function.result().is_some());
    let mut parameters = function.params().unwrap().items();
    assert_eq!(parameters.len(), 2);
    let ParamKind::NamedParam(a) = parameters.next().unwrap().unwrap().value().unwrap() else {
        panic!("named parameter")
    };
    assert_eq!(a.name().unwrap().text(ast::static_token_text), "a");
    let ItemBody::Block(block) = function.body().unwrap() else {
        panic!("body")
    };
    let mut stmts = block.stmts();
    assert!(matches!(stmts.next(), Some(Ok(Stmt::LetStmt(_)))));
    assert!(matches!(stmts.next(), Some(Ok(Stmt::ExprStmt(_)))));
}

#[test]
fn parses_its_own_adapter_and_syntax_tests() {
    for source in [include_str!("../src/lib.rs"), include_str!("syntax.rs")] {
        let tree = parse_rust(source);
        assert!(
            tree.diagnostics.is_empty(),
            "{:?}",
            tree.diagnostics.first()
        );
        assert_eq!(tree.live_root.text(ast::static_token_text), source);
    }
}

#[test]
fn receiver_heads_do_not_capture_qualified_type_paths() {
    use ast::SyntaxKind::*;
    let source =
        "type F = fn(self::T, &self::T, &'a mut self::T); impl T { fn f(&'a mut self) {} }";
    let tree = parse_rust(source);
    assert!(tree.diagnostics.is_empty(), "{:?}", tree.diagnostics);
    assert_eq!(tree.live_root.text(ast::static_token_text), source);
    let count = |kind| {
        tree.live_root
            .arena
            .nodes
            .iter()
            .filter(|n| n.kind == kind as u16)
            .count()
    };
    assert_eq!(count(ReceiverParam), 1);
    assert_eq!(count(UnnamedParam), 3);
}

#[test]
fn item_heads_distinguish_qualifiers_from_constants_and_extern_blocks() {
    use ast::SyntaxKind::*;
    for (source, kind) in [
        (
            "pub const default unsafe extern \"C\" fn f() {}",
            FunctionItem,
        ),
        ("pub const unsafe extern \"C\" fn f() {}", FunctionItem),
        ("const default: T = x;", ConstItem),
        ("unsafe extern \"C\" { safe fn f(); }", ExternBlock),
    ] {
        let tree = parse_rust(source);
        assert!(
            tree.diagnostics.is_empty(),
            "{source}: {:?}",
            tree.diagnostics
        );
        assert_eq!(tree.live_root.text(ast::static_token_text), source);
        assert!(
            tree.live_root
                .arena
                .nodes
                .iter()
                .any(|n| n.kind == kind as u16)
        );
    }
}

#[test]
fn a_colon_commits_a_destructured_parameter_before_a_missing_type() {
    let source = "fn f((a,b): ) {}";
    let tree = parse_rust(source);
    assert_eq!(tree.diagnostics.len(), 1);
    assert_eq!(tree.live_root.text(ast::static_token_text), source);
    assert!(
        tree.live_root
            .arena
            .nodes
            .iter()
            .any(|n| n.kind == ast::SyntaxKind::PatternParam as u16)
    );
}
