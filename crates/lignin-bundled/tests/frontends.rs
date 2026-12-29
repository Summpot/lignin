//! Shared contracts for the bundled frontends.
use lignin_lang_go::GoLanguage;
use lignin_lang_python::PythonLanguage;

#[test]
fn generated_ast_traits_expose_real_parameters_members_and_arguments() {
    use lignin_std::{
        AstNode,
        traits::{CallExpr, FunctionDecl, MemberAccess},
    };
    use lignin_syntax::SyntaxNode;
    fn nodes(
        root: lignin_syntax::GreenSubtree,
        text: lignin_syntax::StaticTokenTextFn,
    ) -> Vec<SyntaxNode> {
        let mut stack = vec![SyntaxNode::new_root(root)];
        let mut out = Vec::new();
        while let Some(node) = stack.pop() {
            stack.extend(node.children(text));
            out.push(node);
        }
        out
    }
    use lignin_lang_python::ast as py;
    let tree = lignin_lang_python::parse_python("def run(a, b):\n    return obj.method(a, b)\n");
    let all = nodes(tree.live_root, py::static_token_text);
    let func = all.iter().cloned().find_map(py::FuncDef::cast).unwrap();
    assert_eq!(func.param_nodes().len(), 2);
    assert!(func.body_node().is_some());
    let call = all.iter().cloned().find_map(py::CallExpr::cast).unwrap();
    assert_eq!(call.arg_nodes().len(), 2);
    let member = py::AttrExpr::cast(call.callee_node().unwrap()).unwrap();
    assert_eq!(member.member_name().unwrap(), "method");
    assert_eq!(
        member
            .receiver_node()
            .unwrap()
            .text(py::static_token_text)
            .trim(),
        "obj"
    );

    use lignin_lang_go::ast as go;
    let tree = lignin_lang_go::parse_go("package p\nfunc run(a int, b int) { obj.method(a, b) }\n");
    let all = nodes(tree.live_root, go::static_token_text);
    let func = all.iter().cloned().find_map(go::FuncDecl::cast).unwrap();
    assert_eq!(func.param_nodes().len(), 2);
    assert!(func.body_node().is_some());
    let call = all.iter().cloned().find_map(go::CallExpr::cast).unwrap();
    assert_eq!(call.arg_nodes().len(), 2);
    let member = go::SelectorOrTypeAssertExpr::cast(call.callee_node().unwrap()).unwrap();
    assert_eq!(member.member_name().unwrap(), "method");
    assert_eq!(
        member
            .receiver_node()
            .unwrap()
            .text(go::static_token_text)
            .trim(),
        "obj"
    );

    use lignin_lang_java::ast as java;
    let tree = lignin_lang_java::parse_java(
        "class T { int run(int a, int b) { return obj.method(a, b); } }",
    );
    let all = nodes(tree.live_root, java::static_token_text);
    let func = all
        .iter()
        .cloned()
        .find_map(java::MethodDecl::cast)
        .unwrap();
    assert_eq!(func.param_nodes().len(), 2);
    assert!(func.body_node().is_some());
    let call = all.iter().cloned().find_map(java::CallExpr::cast).unwrap();
    assert_eq!(call.arg_nodes().len(), 2);
    let member = java::MemberExpr::cast(call.callee_node().unwrap()).unwrap();
    assert_eq!(member.member_name().unwrap(), "method");
    assert_eq!(
        member
            .receiver_node()
            .unwrap()
            .text(java::static_token_text)
            .trim(),
        "obj"
    );

    use lignin_lang_javascript::ast as javascript;
    let tree =
        lignin_lang_javascript::parse_javascript("function run(a, b) { return obj.method(a, b); }");
    let all = nodes(tree.live_root, javascript::static_token_text);
    let func = all
        .iter()
        .cloned()
        .find_map(javascript::FuncDecl::cast)
        .unwrap();
    assert_eq!(func.param_nodes().len(), 2);
    assert!(func.body_node().is_some());
    let call = all
        .iter()
        .cloned()
        .find_map(javascript::CallExpr::cast)
        .unwrap();
    assert_eq!(call.arg_nodes().len(), 2);
    let member = javascript::MemberExpr::cast(call.callee_node().unwrap()).unwrap();
    assert_eq!(member.member_name().unwrap(), "method");
    assert_eq!(
        member
            .receiver_node()
            .unwrap()
            .text(javascript::static_token_text)
            .trim(),
        "obj"
    );
    use lignin_lang_rust::ast as rust;
    let tree = lignin_lang_rust::parse_rust("fn run(a: A, b: B) { a.send(b, 42); }");
    let all = nodes(tree.live_root, rust::static_token_text);
    let function = all
        .iter()
        .cloned()
        .find_map(rust::FunctionItem::cast)
        .unwrap();
    assert_eq!(function.param_nodes().len(), 2);
    let call = all.iter().cloned().find_map(rust::CallExpr::cast).unwrap();
    assert_eq!(call.arg_nodes().len(), 2);
    let member = rust::FieldExpr::cast(call.callee_node().unwrap()).unwrap();
    assert_eq!(member.member_name().unwrap(), "send");
}

#[test]
fn interface_parsers_preserve_offsets_without_building_function_bodies() {
    use lignin_std::StaticSyntaxLanguage;
    let py = "class Class:\n    def foo(self):\n        unseen()\n    def bar(self):\n        return 2\n\ndef tail(): pass\n";
    let rust = "pub fn f() { let s = r#\"}\"#; } fn g() -> i32 { 42 }";
    let go = "package api\nfunc F(){ if ok { g(\"}\") } }\nfunc G() { h() }\n";
    for (tree, src, lookup, count) in [
        (
            PythonLanguage::parse_interface(py),
            py,
            lignin_lang_python::ast::static_token_text as fn(u16) -> Option<&'static str>,
            3,
        ),
        (
            lignin_lang_rust::RustLanguage::parse_interface(rust),
            rust,
            lignin_lang_rust::ast::static_token_text as fn(u16) -> Option<&'static str>,
            2,
        ),
        (
            GoLanguage::parse_interface(go),
            go,
            lignin_lang_go::ast::static_token_text as fn(u16) -> Option<&'static str>,
            2,
        ),
    ] {
        assert_eq!(tree.live_root.text(lookup), src);
        assert!(tree.diagnostics.is_empty(), "{:?}", tree.diagnostics);
        assert_eq!(tree.boundaries.entries.len(), count);
        for b in &tree.boundaries.entries {
            assert_eq!(b.subtree.arena.nodes.len(), 1);
        }
    }
}

#[test]
fn body_edits_preserve_sibling_boundaries_and_match_a_fresh_parse() {
    use lignin_base::{TextRange, TextSize};
    use lignin_bundled::workspace;
    use lignin_db::{RootKind, VfsPath};
    type Parse = fn(&str) -> lignin_syntax::LigninFileTree;
    for (path, source, parse) in [
        (
            "calc.rs",
            "pub fn f(n: i32) -> i32 { n + 1 } fn g() -> i32 { 2 }",
            lignin_lang_rust::parse_rust as Parse,
        ),
        (
            "Calc.java",
            "class Calc { int f(int x) { return x + 1; } int g() { return 2; } }",
            lignin_lang_java::parse_java as Parse,
        ),
        (
            "calc.js",
            "export function f(x) { return x + 1; }\nfunction g() { return 2; }",
            lignin_lang_javascript::parse_javascript as Parse,
        ),
    ] {
        let mut ws = workspace();
        let lang = ws
            .languages()
            .by_extension(path.rsplit_once('.').unwrap().1)
            .unwrap();
        let id = ws.add_file(VfsPath::new(path), RootKind::Workspace, lang, source);
        let before = ws.snapshot();
        let tree = before.tree(id).unwrap();
        assert_eq!(tree.boundaries.entries.len(), 2, "{path}");
        let at = source.find('1').unwrap() as u32;
        let count = ws.parse_count();
        ws.edit_file(id, TextRange::new(TextSize(at), TextSize(at + 1)), "100");
        let after = ws.snapshot();
        let current = after.tree(id).unwrap();
        let full = parse(&source.replace('1', "100"));
        assert_eq!(ws.parse_count(), count + 1, "{path}");
        assert!(current.diagnostics.is_empty(), "{path}");
        assert_eq!(
            current.live_root.arena.structural_digest, full.live_root.arena.structural_digest,
            "{path}"
        );
        assert_eq!(
            tree.erased_skeleton.arena.structural_digest,
            current.erased_skeleton.arena.structural_digest
        );
        assert_eq!(
            tree.boundaries.entries[1].id,
            current.boundaries.entries[1].id
        );
    }
}
