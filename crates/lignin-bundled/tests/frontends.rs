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
}

#[test]
fn interface_parsers_preserve_offsets_without_building_function_bodies() {
    use lignin_std::StaticSyntaxLanguage;
    let py = "class Class:\n    def foo(self):\n        unseen()\n    def bar(self):\n        return 2\n\ndef tail(): pass\n";
    let go = "package api\nfunc F(){ if ok { g(\"}\") } }\nfunc G() { h() }\n";
    for (tree, src, lookup, count) in [
        (
            PythonLanguage::parse_interface(py),
            py,
            lignin_lang_python::ast::static_token_text as fn(u16) -> Option<&'static str>,
            3,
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
