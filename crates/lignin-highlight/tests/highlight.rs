use lignin_highlight::{
    HighlightKind::{self, *},
    HighlightSpan, Highlighter, highlight_query,
};
use lignin_std::StaticSyntaxLanguage;

fn pieces<'a>(source: &'a str, spans: &[HighlightSpan]) -> Vec<(&'a str, HighlightKind)> {
    let mut end = 0;
    spans
        .iter()
        .map(|span| {
            let start = span.range.start.to_usize();
            assert!(start >= end);
            end = span.range.end.to_usize();
            assert!(end > start);
            (&source[start..end], span.kind)
        })
        .collect()
}

fn parse<L: StaticSyntaxLanguage>(source: &str) -> Vec<(&str, HighlightKind)> {
    pieces(
        source,
        &Highlighter::new::<L>().highlight(&L::parse_file(source, None)),
    )
}

#[test]
fn python_names_follow_grammar_slots() {
    use lignin_lang_python::PythonLanguage;
    let src = "class A:\n    def f(self, x):\n        return self.n + g (x)\nint = 1\nobj.f(int)";
    let spans = parse::<PythonLanguage>(src);
    let names = spans
        .into_iter()
        .filter(|(_, k)| {
            matches!(
                k,
                Type | Variable | Function | Method | Parameter | Property
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        [
            ("A", Type),
            ("f", Function),
            ("self", Parameter),
            ("x", Parameter),
            ("self", Variable),
            ("n", Property),
            ("g", Function),
            ("x", Variable),
            ("int", Variable),
            ("obj", Variable),
            ("f", Method),
            ("int", Variable)
        ]
    );
}

#[test]
fn names_in_member_and_object_positions_override_keywords() {
    use lignin_lang_javascript::JavascriptLanguage;
    let src = "const fn = 1; const from = {return: fn}; obj.return + obj.call (fn);";
    let parts = parse::<JavascriptLanguage>(src);
    assert_eq!(
        parts.iter().filter(|p| **p == ("return", Property)).count(),
        2
    );
    for expected in [
        ("const", Keyword),
        ("fn", Variable),
        ("from", Variable),
        ("call", Method),
    ] {
        assert!(parts.contains(&expected), "{parts:?}");
    }
}

#[test]
fn comments_use_real_trivia_including_eof_and_exclude_continuations() {
    use lignin_lang_python::PythonLanguage;
    let src = "# 前 🌱\nx = 1 + \\\n    2  # 后\n# EOF";
    let spans = parse::<PythonLanguage>(src);
    let comments = spans
        .iter()
        .filter_map(|(s, k)| (*k == Comment).then_some(*s))
        .collect::<Vec<_>>();
    assert_eq!(comments, ["# 前 🌱", "# 后", "# EOF"]);
    assert_eq!(
        parse::<PythonLanguage>("# 单行 🌿"),
        [("# 单行 🌿", Comment)]
    );
}

#[test]
fn nested_block_comment_string_and_boundary_offsets() {
    use lignin_lang_rust::RustLanguage;
    let src = "fn first() {} // hi\nfn next() { /* a /* 🌿 */ b */ f(\"//\"); }";
    let spans = parse::<RustLanguage>(src);
    for expected in [
        ("// hi", Comment),
        ("/* a /* 🌿 */ b */", Comment),
        ("\"//\"", String),
        ("f", Function),
    ] {
        assert!(spans.contains(&expected), "{spans:?}");
    }
}

#[test]
fn query_fields_qualified_names_comments_and_incomplete_strings() {
    let src =
        "(; 🪵\nmatch ?调用 (python::CallExpr callee: \"a;\\\"b\" args: (?x))) :node \"未闭合\\";
    assert_eq!(
        pieces(src, &highlight_query(src)),
        [
            ("(", Punctuation),
            ("; 🪵", Comment),
            ("match", Keyword),
            ("?调用", Variable),
            ("(", Punctuation),
            ("python", Namespace),
            ("::", Operator),
            ("CallExpr", Type),
            ("callee:", Property),
            ("\"a;\\\"b\"", String),
            ("args:", Property),
            ("(", Punctuation),
            ("?x", Variable),
            (")", Punctuation),
            (")", Punctuation),
            (")", Punctuation),
            (":node", Property),
            ("\"未闭合\\", String),
        ]
    );
}

#[test]
fn jsx_names_survive_anonymous_list_wrappers() {
    use lignin_lang_javascript::JavascriptLanguage;
    let src = r#"const view = <UI.Card data-name="hey">{obj?.call(4)}</UI.Card>;"#;
    let spans = parse::<JavascriptLanguage>(src);
    for expected in [
        ("UI", Tag),
        ("Card", Tag),
        ("data", Attribute),
        ("name", Attribute),
        ("call", Method),
    ] {
        assert!(spans.contains(&expected), "{spans:?}");
    }
}

#[test]
fn soft_keywords_only_apply_at_their_grammar_positions() {
    use lignin_lang_python::PythonLanguage;
    let src = "case = 1\nmatch case:\n    case 1: match = 0";
    let parts = parse::<PythonLanguage>(src);
    for expected in [
        ("match", Keyword),
        ("case", Keyword),
        ("match", Variable),
        ("case", Variable),
    ] {
        assert!(parts.contains(&expected), "{parts:?}");
    }
}

#[test]
fn visiting_tokens_and_looking_up_slots_give_identical_ranges() {
    use lignin_lang_javascript::{ast, parse_javascript};
    use lignin_syntax::{SyntaxElement, SyntaxNode};
    let src = "/* first */ function f(x) { return x; } // end\n";
    let tree = parse_javascript(src);
    let mut pending = vec![SyntaxNode::new_root(tree.live_root)];
    let mut comments = Vec::new();
    while let Some(node) = pending.pop() {
        for child in node.children_with_tokens(ast::static_token_text) {
            match child {
                SyntaxElement::Node(n) => pending.push(n),
                SyntaxElement::Token(t) => {
                    let slot = t.parent_slot_index();
                    let copy = node.token_at_slot(slot, ast::static_token_text).unwrap();
                    assert_eq!(copy, t);
                    assert_eq!(copy.parent_slot_index(), slot);
                    let body = t.token_text_range(ast::static_token_text);
                    for (_, range) in copy
                        .leading_trivia()
                        .chain(copy.trailing_trivia(ast::static_token_text))
                    {
                        assert!(range.end <= body.start || body.end <= range.start);
                        let text = &src[range.start.to_usize()..range.end.to_usize()];
                        if !text.trim().is_empty() {
                            comments.push(text);
                        }
                    }
                }
            }
        }
    }
    comments.sort_unstable();
    assert_eq!(comments, ["/* first */", "// end"]);
}

#[test]
fn rust_shebang_is_comment_trivia_but_an_inner_attribute_is_code() {
    use lignin_lang_rust::RustLanguage;
    use lignin_syntax::TriviaKind;

    let line = "#!/usr/bin/env rust";
    let source = "#!/usr/bin/env rust\n#![allow(dead_code)]\nfn main() {}";
    let tree = RustLanguage::parse_file(source, None);
    assert!(tree.diagnostics.is_empty(), "{:?}", tree.diagnostics);
    let spans = pieces(source, &Highlighter::new::<RustLanguage>().highlight(&tree));
    assert_eq!(
        spans
            .iter()
            .copied()
            .filter(|(_, k)| *k == Comment)
            .collect::<Vec<_>>(),
        [(line, Comment)]
    );
    assert!(spans.contains(&("main", Function)));
    assert!(spans.contains(&("#", Operator)));
    assert_eq!(parse::<RustLanguage>(line), [(line, Comment)]);
    assert_eq!(
        tree.live_root.arena.trivia[0].kind(),
        TriviaKind::Shebang as u8
    );
}

#[test]
fn numeric_rules_for_an_unrelated_language() {
    use lignin_std::highlight::{HighlightRule, HighlightStep::*, HighlightTable};
    use lignin_syntax::{HostRuntime, LigninFileTree, TreeSink, TreeSinkConfig};

    // ZzzHead has two QuxLeaf children separated by a BlorbOp. Only
    // the left child's signal field is a callee. The same field in
    // the right child is a parameter. Remaining signals use token roles.
    const ZZZ_HEAD: u16 = 841;
    const QUX_LEAF: u16 = 670;
    const SIGNAL: u16 = 1;
    const BLORB_OP: u16 = 2;
    static TABLE: HighlightTable = HighlightTable {
        nodes: &[QUX_LEAF, ZZZ_HEAD],
        tokens: &[None, Some(Variable), Some(Operator)],
        rules: &[
            HighlightRule {
                token: Some(SIGNAL),
                path: &[Field(QUX_LEAF, 1, None), Field(ZZZ_HEAD, 0, None)],
                role: Some(Function),
            },
            HighlightRule {
                token: Some(SIGNAL),
                path: &[Field(QUX_LEAF, 1, None), Node(ZZZ_HEAD)],
                role: Some(Parameter),
            },
        ],
    };
    let src = "ab|cd";
    let mut rt = HostRuntime::new();
    rt.start_node(ZZZ_HEAD, false, 0);
    for offset in [0, 3] {
        if offset != 0 {
            rt.push_token(BLORB_OP, 2, 1, true);
        }
        rt.start_node(QUX_LEAF, false, 0);
        rt.push_token(SIGNAL, offset, 1, true);
        rt.push_token(SIGNAL, offset + 1, 1, true);
        rt.finish_node();
    }
    rt.finish_node();
    let output =
        TreeSink::build_dual_view(src, &rt.events, &[], &[], TreeSinkConfig::simple(|_| None));
    let tree = LigninFileTree {
        live_root: output.live_root,
        erased_skeleton: output.erased_skeleton,
        skeleton_ast_ids: output.skeleton_ast_ids,
        boundaries: output.boundaries,
        diagnostics: output.diagnostics.into(),
    };
    let spans = Highlighter::from_table(&TABLE, |_| None).highlight(&tree);
    assert_eq!(
        pieces(src, &spans),
        [
            ("a", Variable),
            ("b", Function),
            ("|", Operator),
            ("c", Variable),
            ("d", Parameter),
        ]
    );
}

#[test]
fn methods_and_imports_follow_named_ancestors() {
    use lignin_lang_javascript::JavascriptLanguage;
    let src = "import {x as y} from 'm'; class C { f() {} } const obj = {g() {}, h: y};";
    let spans = parse::<JavascriptLanguage>(src);
    for expected in [
        ("x", Variable),
        ("as", Keyword),
        ("y", Variable),
        ("from", Keyword),
        ("f", Method),
        ("g", Method),
        ("h", Property),
    ] {
        assert!(spans.contains(&expected), "{spans:?}");
    }
}
