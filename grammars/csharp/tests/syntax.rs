use lignin_lang_csharp::{
    CsharpLanguage, CsharpPreprocessor, CsharpSourceView,
    ast::{self, static_token_text as text},
    parse_csharp, parse_csharp_view, parse_csharp_written,
};
use lignin_std::{AstNode, StaticSyntaxLanguage};
use lignin_syntax::{LigninFileTree, SyntaxNode};

fn valid(source: &str, tree: &LigninFileTree) {
    assert_eq!(tree.live_root.text(text), source);
    assert!(
        tree.diagnostics.is_empty(),
        "{:?}",
        tree.diagnostics.first()
    );
    assert!(!tree.is_incomplete());
}

fn nodes<T: AstNode>(tree: &LigninFileTree) -> Vec<T> {
    let mut stack = vec![SyntaxNode::new_root(tree.live_root.clone())];
    let mut result = Vec::new();
    while let Some(n) = stack.pop() {
        stack.extend(n.children(text).into_iter().rev());
        result.extend(T::cast(n));
    }
    result
}

fn calls(tree: &LigninFileTree) -> Vec<String> {
    nodes::<ast::CallExpr>(tree)
        .into_iter()
        .map(|n| {
            let ast::Expr::NameExpr(name) = n.lhs().unwrap() else {
                panic!("expected a direct call")
            };
            name.name().unwrap().text(text).to_owned()
        })
        .collect()
}

#[test]
fn declarations_are_restricted_to_deconstruction_and_out_destinations() {
    let src = r#"unsafe class C {
        void M(int i, C x) {
            var a = (x.A * i);
            F(x.A * i, (x.A * i, i * i));
            F(out C* p);
            (C* q, (var r, x.A)) = Read();
            foreach ((int a, int b) in pairs) { F(a * b); }
        }
    }"#;
    let t = parse_csharp(src);
    valid(src, &t);
    assert_eq!(nodes::<ast::MulExpr>(&t).len(), 5);
    assert_eq!(nodes::<ast::Deconstruction>(&t).len(), 3);
    let declarations: Vec<_> = nodes::<ast::DeclaredValue>(&t)
        .iter()
        .map(|d| d.name().unwrap().text(text).to_owned())
        .collect();
    assert_eq!(declarations, ["p", "q", "r", "a", "b"]);
}

#[test]
fn nested_prefixes_keep_each_operator_and_the_following_declaration() {
    for (op, ty) in [("!", "bool"), ("~", "int"), ("+", "int")] {
        for trivia in ["", "/* note */"] {
            let depth = 110;
            let source = format!(
                "class C {{ {ty} M({ty} x) => {}(x){}; int Other(string s) => s.Length; }}",
                format!("{op}({trivia}").repeat(depth),
                ")".repeat(depth)
            );
            let tree = parse_csharp(&source);
            valid(&source, &tree);
            assert_eq!(nodes::<ast::UnaryExpr>(&tree).len(), depth);
            assert_eq!(nodes::<ast::ParenExpr>(&tree).len(), depth + 1);
            assert_eq!(nodes::<ast::MethodDecl>(&tree).len(), 2);
        }
    }
}

#[test]
fn named_casts_accept_type_queries_and_their_postfix_operations() {
    let src = r#"class C {
        System.Type M() => (System.Type)typeof(C);
        Size N() => (Size)sizeof(int);
        void Run() { ((Task)typeof(C).GetMethod("Run")!.Invoke(this, null)!).Wait(); }
    }"#;
    let t = parse_csharp(src);
    valid(src, &t);
    let casts = nodes::<ast::CastExpr>(&t);
    assert_eq!(casts.len(), 3);
    for (cast, keyword) in casts.iter().zip(["typeof", "sizeof"]) {
        let ast::Expr::TypeQuery(query) = cast.operand().unwrap() else {
            panic!("expected {keyword} as the cast operand")
        };
        assert_eq!(query.keyword().unwrap().text(text), keyword);
    }
    assert_eq!(
        casts[2].operand().unwrap().syntax().text(text).trim(),
        r#"typeof(C).GetMethod("Run")!.Invoke(this, null)!"#
    );
}

#[test]
fn declarations_keep_event_names_and_overload_details() {
    let src = r#"class C {
        event Action Opened;
        event Action Closed;
        void Run() {}
        void Run(params string[] args) {}
        void IFoo.Run<T, U>() { int Local(int x) => x; }
    }"#;
    let parsed = parse_csharp_written(src);
    assert!(!parsed.used_configuration);
    let t = &parsed.tree;
    valid(src, t);
    let events = nodes::<ast::EventDecl>(t);
    assert_eq!(
        events
            .iter()
            .map(|e| e.name().unwrap().text(text).to_owned())
            .collect::<Vec<_>>(),
        ["Opened", "Closed"]
    );
    let methods = nodes::<ast::MethodDecl>(t);
    assert_eq!(methods.len(), 4);
    assert!(methods[0].params().unwrap().items().is_empty());
    let ast::Param::Parameter(p) = methods[1]
        .params()
        .unwrap()
        .items()
        .next()
        .unwrap()
        .unwrap()
    else {
        panic!("expected params parameter")
    };
    assert_eq!(p.syntax().text(text).trim(), "params string[] args");
    assert_eq!(
        p.field_type().unwrap().syntax().text(text).trim(),
        "string[]"
    );
    assert_eq!(
        nodes::<ast::QualifierPart>(t)[0].name().unwrap().text(text),
        "IFoo"
    );
    assert_eq!(nodes::<ast::TypeParam>(t).len(), 2);
    assert_eq!(
        nodes::<ast::LocalFunction>(t)[0]
            .method()
            .unwrap()
            .name()
            .unwrap()
            .text(text),
        "Local"
    );
}

#[test]
fn directives_between_clauses_remain_visible_and_else_binds_to_the_inner_if() {
    let source = "class 示例 {\r\nvoid M() {\r\n#region 条件\r\nif(a) if(b) Yes(); // 好\r\n#endregion\r\n#region 否\r\nelse No();\r\n#endregion\r\nAfter();\r\n}\r\n}";
    let t = parse_csharp(source);
    valid(source, &t);
    assert_eq!(nodes::<ast::Directive>(&t).len(), 4);
    let branches = nodes::<ast::IfStmt>(&t);
    assert_eq!(branches.len(), 2);
    assert!(branches[0].other().is_none());
    let other = branches[1].other().unwrap();
    assert_eq!(other.syntax().text(text).trim(), "No();");
    let start = other.syntax().text_range().start.0 as usize;
    assert_eq!(
        start + other.syntax().text(text).find("No").unwrap(),
        source.find("No").unwrap()
    );
    assert_eq!(calls(&t), ["Yes", "No", "After"]);
}

#[test]
fn exception_clauses_and_following_method_survive_region_boundaries() {
    let src = "class C { void M() {\n#region A\ntry { A(); }\n#endregion\ncatch (E e) { B(); }\n#region C\ncatch { Cc(); }\n#endregion\nfinally { D(); }\n} int N() => 3; }";
    let t = parse_csharp(src);
    valid(src, &t);
    assert_eq!(nodes::<ast::CatchClause>(&t).len(), 2);
    assert_eq!(nodes::<ast::FinallyClause>(&t).len(), 1);
    assert_eq!(nodes::<ast::MethodDecl>(&t).len(), 2);
    assert_eq!(nodes::<ast::Directive>(&t).len(), 4);
    let bad = src.replace("A();", "A(,);");
    let t = parse_csharp(&bad);
    assert!(!t.diagnostics.is_empty());
    assert_eq!(t.live_root.text(text), bad);
    assert!(
        nodes::<ast::MethodDecl>(&t)
            .iter()
            .any(|m| m.name().is_ok_and(|name| name.text(text) == "N"))
    );
}

#[test]
fn region_directives_do_not_interrupt_accessor_lists() {
    let src = concat!(
        "class C {\n#region Property\nint Value {\n",
        "#region Read\nget { return x; }\n#endregion\n",
        "set { x = value; }\n#endregion\n}\n",
        "event Action E {\n#region Events\nadd { A(); }\nremove { B(); }\n#endregion\n}\n}",
    );
    let t = parse_csharp(src);
    valid(src, &t);
    let accessors = nodes::<ast::Accessors>(&t);
    assert_eq!(accessors.len(), 2);
    for (list, names) in accessors.iter().zip([["get", "set"], ["add", "remove"]]) {
        assert_eq!(
            list.items()
                .filter_map(|item| match item.unwrap() {
                    ast::AccessorItem::Accessor(a) => Some(a.name().unwrap().text(text).to_owned()),
                    ast::AccessorItem::Directive(_) => None,
                    ast::AccessorItem::ConditionalAccessors(_) => unreachable!(),
                })
                .collect::<Vec<_>>(),
            names
        );
    }
    assert_eq!(nodes::<ast::Directive>(&t).len(), 6);
    assert_eq!(t.boundaries.entries.len(), 4);
    assert_eq!(calls(&t), ["A", "B"]);
    let conditional = "class C { int Count { get => Read();\n#if MUTABLE\nset => Write(value);\n#else\ninit => Init(value);\n#endif\n} }";
    let t = parse_csharp(conditional);
    valid(conditional, &t);
    assert_eq!(nodes::<ast::ConditionalAccessors>(&t).len(), 1);
    assert_eq!(calls(&t), ["Read", "Write", "Init"]);
    assert_eq!(
        calls(&CsharpPreprocessor::new(["MUTABLE"]).parse(conditional)),
        ["Read", "Write"]
    );
    assert!(
        !parse_csharp("class C { int Value { } }")
            .diagnostics
            .is_empty()
    );
}

#[test]
fn parenthesized_constants_and_nested_member_initializers_are_typed() {
    let src = r#"class C { void M(Access k) {
        switch(k) {
            case (Access.Read | Access.Write): break;
            case ((Access.Read & mask) ^ Access.Write): break;
            case (1 | 2) when ok: break;
            case (int x, int y): break;
            default: break;
        }
        var config = new Options { Palette = { { "sea", 8 }, { "蓝", 11 } }, Style = { Sizes = { 1, 2, }, }, };
    }}"#;
    let t = parse_csharp(src);
    valid(src, &t);
    assert_eq!(nodes::<ast::BitOrExpr>(&t).len(), 2);
    assert_eq!(nodes::<ast::BitXorExpr>(&t).len(), 1);
    assert_eq!(nodes::<ast::BitAndExpr>(&t).len(), 1);
    let inits = nodes::<ast::MemberInit>(&t);
    assert_eq!(inits.len(), 3);
    assert_eq!(inits[0].value().unwrap().items().count(), 2);
    for invalid in ["case (1 | ):", "case (A &):"] {
        let bad = src.replace("case (Access.Read | Access.Write):", invalid);
        assert!(!parse_csharp(&bad).diagnostics.is_empty());
    }
}

#[test]
fn project_symbols_are_scoped_and_inactive_text_cannot_mask_a_directive() {
    let src = concat!(
        "#define LOCAL\r\n#undef SKIP\r\nclass 示例 { void M() {\r\n",
        "#if !SKIP && (DEBUG || TRACE) && LOCAL == true\r\n",
        "选中();\r\n#elif DEBUG != true\r\nOther();\r\n#else\r\nNever();\r\n#endif\r\n",
        "#if false\r\n@\"unterminated 中文\r\n#if X\r\n{\r\n#endif\r\n#endif\r\n",
        "Last();\r\n} }\r\n"
    );
    let pp = CsharpPreprocessor::new(["SKIP", "DEBUG"]);
    let selected = pp.parse(src);
    valid(src, &selected);
    assert_eq!(calls(&selected), ["选中", "Last"]);
    let other = CsharpPreprocessor::default().parse(src);
    valid(src, &other);
    assert_eq!(calls(&other), ["Other", "Last"]);
    let next = pp.parse("#if LOCAL\nWrong();\n#else\nRight();\n#endif");
    assert_eq!(calls(&next), ["Right"]);
}

#[test]
fn source_and_configuration_views_preserve_split_headers_and_other_conditionals() {
    let src = "class C {\n#if A\nvoid M(int x)\n#else\nvoid M(string x)\n#endif\n{\n#if B\nYes();\n#else\nNo();\n#endif\n#if false\nDisabled();\n#endif\n}\n}";
    for raw in [parse_csharp(src), CsharpLanguage::parse_file(src, None)] {
        assert_eq!(raw.live_root.text(text), src);
        assert!(!raw.diagnostics.is_empty());
    }
    let source = parse_csharp_view(src);
    valid(src, &source.tree);
    assert_eq!(source.view, CsharpSourceView::Source);
    assert!(source.used_configuration);
    assert_eq!(source.configured_ranges.len(), 1);
    assert_eq!(
        source.configured_ranges[0],
        src.find("#if A").unwrap()..src.find("\n{").unwrap()
    );
    assert_eq!(calls(&source.tree), ["Yes", "No"]);
    let written = parse_csharp_written(src);
    assert_eq!(written.view, CsharpSourceView::Written);
    assert_eq!(written.configured_ranges, source.configured_ranges);
    assert!(written.used_configuration);
    valid(src, &written.tree);
    assert_eq!(calls(&written.tree), ["Yes", "No", "Disabled"]);
    let active = CsharpPreprocessor::new(["A", "B"]).parse(src);
    valid(src, &active);
    assert_eq!(calls(&active), ["Yes"]);
    assert_eq!(
        nodes::<ast::Parameter>(&active)[0]
            .field_type()
            .unwrap()
            .syntax()
            .text(text)
            .trim(),
        "int"
    );
}

#[test]
fn written_parse_reports_selection_only_when_it_recovered_split_syntax() {
    let src = concat!(
        "#define Station\nclass Main { void Send(int[] values) {\n#if Station\n",
        "foreach (var v in values)\n#endif\n{ Receive(); } } int Receive() => 1; }"
    );
    let parsed = parse_csharp_written(src);
    assert!(parsed.used_configuration);
    valid(src, &parsed.tree);
    assert_eq!(nodes::<ast::MethodDecl>(&parsed.tree).len(), 2);
    assert_eq!(calls(&parsed.tree), ["Receive"]);

    let complete = "#if false\nHidden();\n#else\nVisible();\n#endif";
    let source = parse_csharp_view(complete);
    assert!(!source.used_configuration);
    assert!(source.configured_ranges.is_empty());
    assert_eq!(calls(&source.tree), ["Visible"]);
    let parsed = parse_csharp_written(complete);
    assert!(!parsed.used_configuration);
    valid(complete, &parsed.tree);
    assert_eq!(calls(&parsed.tree), ["Hidden", "Visible"]);
    for invalid in ["class C {", "#if X\nBad(,);\n#endif", "#if UNKNOWN\nX();"] {
        let parsed = parse_csharp_written(invalid);
        assert!(!parsed.used_configuration);
        assert!(!parsed.tree.diagnostics.is_empty());
        assert_eq!(parsed.tree.live_root.text(text), invalid);
    }
}

#[test]
fn directives_in_comments_and_multiline_literals_are_inert() {
    let source = "class C { void M(){ /*\n#if BAD\n*/\nvar x = @\"a\n#if FALSE\n\";\nvar y = \"\"\"\n#endif\n\"\"\";\n#if GOOD\nOk();\n#endif\n} }";
    let t = CsharpPreprocessor::new(["GOOD"]).parse(source);
    valid(source, &t);
    assert_eq!(calls(&t), ["Ok"]);
}

#[test]
fn incomplete_directives_and_nested_bodies_keep_original_byte_offsets() {
    let src = concat!(
        "class Garden {\r\nint Count {\r\n#region View\r\n",
        "get { using var box = Plant(\"花\");\r\n",
        "#if SPRING\r\ntry { return Grow(() => box.Size); }\r\n",
        "catch (Rain r) when (Dry(r)) { return 1; }\r\n",
        "finally { Water(); }\r\n#else\r\nreturn 0;\r\n#endif\r\n}\r\n",
        "#endregion\r\n}\r\n}",
    );
    let spring = CsharpPreprocessor::new(["SPRING"]);
    for end in src.char_indices().map(|(i, _)| i).chain([src.len()]) {
        let prefix = &src[..end];
        for tree in [
            parse_csharp(prefix),
            parse_csharp_view(prefix).tree,
            parse_csharp_written(prefix).tree,
            spring.parse(prefix),
            CsharpPreprocessor::default().parse(prefix),
        ] {
            assert_eq!(tree.live_root.text(text), prefix, "truncated at byte {end}");
            for d in tree.diagnostics.iter() {
                assert!(
                    prefix
                        .get(d.range.start.0 as usize..d.range.end.0 as usize)
                        .is_some()
                );
            }
            #[cfg(feature = "sem")]
            for body in lignin_lang_csharp::executable_bodies(lignin_base::FileId(0), &tree) {
                let graph = body.cfg();
                for id in graph.instructions.keys() {
                    assert!(graph.dom_intervals.contains_key(id));
                    assert!(body.ast_ids.node_of(graph.node_to_local[id]).is_some());
                }
            }
        }
    }
}

#[test]
fn malformed_conditional_compilation_reports_original_offsets() {
    for s in [
        "#if DEBUG\nA();",
        "#else\n",
        "#if (DEBUG || )\nA();\n#endif",
        "#if X\n#else\n#elif Y\n#endif",
        "#if X\n#else junk\n#endif",
        "#if X\n#endif junk",
    ] {
        let t = CsharpPreprocessor::default().parse(s);
        assert!(!t.diagnostics.is_empty(), "{s}");
        assert_eq!(t.live_root.text(text), s);
    }
    let src = "class 中文 {\r\n#if NEVER\r\n非活动\r\n#endif\r\nvoid M() { return @; }\r\n}";
    let t = CsharpPreprocessor::default().parse(src);
    assert_eq!(t.live_root.text(text), src);
    assert!(
        t.diagnostics
            .iter()
            .any(|d| d.range.start.0 as usize == src.find('@').unwrap()),
        "{:?}",
        t.diagnostics
    );
}

#[test]
fn conditional_expression_limit_is_diagnosed_in_every_preprocessed_view() {
    let source = |depth| {
        format!(
            "// 中文\r\n#if {}true{}\r\nOk();\r\n#endif",
            "(".repeat(depth),
            ")".repeat(depth)
        )
    };
    let limit = source(128);
    let pp = CsharpPreprocessor::default();
    valid(&limit, &pp.parse(&limit));
    let deep = source(129);
    for tree in [
        pp.parse(&deep),
        parse_csharp_view(&deep).tree,
        parse_csharp_written(&deep).tree,
    ] {
        assert_eq!(tree.live_root.text(text), deep);
        let error = tree
            .diagnostics
            .iter()
            .find(|d| d.message.contains("128 nested parentheses"))
            .unwrap();
        assert_eq!(error.range.start.0 as usize, deep.find("#if").unwrap());
        assert_eq!(error.range.end.0 as usize, deep.find("\r\nOk").unwrap());
    }
}

#[test]
fn written_views_cover_nested_and_correlated_arms_without_losing_project_selection() {
    let source = "class C { void M(bool b) {\n#if A\nFirst(); if (b) {\n#elif B\nSecond(); if (!b) {\n#else\nThird(); {\n#endif\n#if false\nFourth();\n#endif\n}\n#if A\nif(b) {\n#endif\nAlways();\n#if A\n}\n#endif\n} }";
    let mut views = Vec::new();
    let remaining = CsharpPreprocessor::new(["B"]).visit_written_branches(source, |tree| {
        valid(source, &tree);
        views.push(calls(&tree));
    });
    assert!(remaining.is_empty(), "{remaining:?}");
    assert_eq!(views[0], ["Second", "Always"]);
    for name in ["First", "Second", "Third", "Fourth"] {
        assert!(views.iter().flatten().any(|s| s == name), "{views:?}");
    }
    let invalid = "class C {\n#if false\nvoid Broken(\n#else\nvoid Ok() {}\n#endif\n}";
    let remaining =
        CsharpPreprocessor::default().visit_written_branches(invalid, |tree| valid(invalid, &tree));
    assert_eq!(remaining.len(), 1);
    assert_eq!(&invalid[remaining[0].clone()], "#if false\nvoid Broken(\n");
}

#[test]
fn written_views_re_evaluate_correlated_conditions_with_the_same_symbols() {
    for (open, close) in [
        ("A", "!A"),
        ("A == true", "A != true"),
        ("A && B", "!A || !B"),
        ("A || B", "!(B || A)"),
        ("!A && B", "A || !B"),
        ("(A || B) && (A || !B)", "!(A || B) || !(A || !B)"),
        ("(A == B) && (A != !B) && (A || B)", "!(A == B && (A || B))"),
    ] {
        let source = format!(
            "class C {{ void M(bool b) {{\n#if {open}\nFirst(); if (b) {{\n#endif\nAlways();\n#if {close}\nSecond();\n#else\n}}\n#endif\n}} }}"
        );
        let mut views = Vec::new();
        let uncovered = CsharpPreprocessor::default().visit_written_branches(&source, |tree| {
            valid(&source, &tree);
            views.push(calls(&tree));
        });
        assert!(uncovered.is_empty(), "{open}: {uncovered:?}");
        assert_eq!(views, [["Always", "Second"], ["First", "Always"]]);
    }
}

#[test]
fn depth_exhaustion_is_local_to_the_enclosing_expression() {
    for (open, close) in [("!(/* note */", ")"), ("(", ")"), ("f(", ")"), ("!", "")] {
        let value = format!("{}x{}", open.repeat(700), close.repeat(700));
        for body in [format!("=> {value};"), format!("{{ return {value}; }}")] {
            let src = format!(
                "class C {{ bool M(bool x) {body} void Other(string s) {{ Log(s.Length); }} }}"
            );
            let tree = parse_csharp(&src);
            assert_eq!(tree.live_root.text(text), src);
            let methods = nodes::<ast::MethodDecl>(&tree);
            assert_eq!(
                methods.len(),
                2,
                "{open}, {:?} {:?}",
                &body[..2],
                tree.diagnostics.first()
            );
            let trap = tree
                .diagnostics
                .iter()
                .find(|d| d.code == lignin_base::DiagnosticCode::TRAP_DEPTH_EXCEEDED)
                .unwrap();
            assert!((trap.range.start.0 as usize) < src.find("Other").unwrap());
            assert_eq!(methods[1].name().unwrap().text(text), "Other");
            assert!(!methods[1].syntax().header().has_error());
            assert!(methods[1].syntax().text(text).contains("Log(s.Length)"));
        }
    }
}

#[test]
fn written_literals_do_not_constrain_correlated_inner_groups() {
    for parent in [
        "#if false",
        "#if true\n#else",
        "#if NEVER && false",
        "#if NEVER && !NEVER",
    ] {
        let src = format!(
            "class C {{ void M(bool b) {{\n{parent}\n#if A\nStart(); if (b) {{\n#endif\nInside();\n#if !A\nAlternate();\n#else\n}}\n#endif\n#endif\n}} }}"
        );
        let mut views = Vec::new();
        let uncovered = CsharpPreprocessor::default().visit_written_branches(&src, |tree| {
            valid(&src, &tree);
            views.push(calls(&tree));
        });
        assert!(uncovered.is_empty(), "{parent}: {uncovered:?}");
        assert!(views[0].is_empty());
        assert!(views.iter().any(|v| v == &["Start", "Inside"]));
        assert!(views.iter().any(|v| v == &["Inside", "Alternate"]));
    }
}

#[test]
fn contradictory_directives_do_not_enumerate_irrelevant_symbols() {
    let mut test = (0..32)
        .map(|i| format!("(A{i} || !A{i})"))
        .collect::<Vec<_>>()
        .join(" && ");
    test.push_str(" && B && !B");
    let source =
        format!("class C {{void M() {{\n#if {test}\nWritten();\n#else\nActive();\n#endif\n}}}}");
    let mut views = Vec::new();
    let uncovered = CsharpPreprocessor::default().visit_written_branches(&source, |tree| {
        valid(&source, &tree);
        views.push(calls(&tree));
    });
    assert!(uncovered.is_empty());
    assert_eq!(views, [["Active"], ["Written"]]);
}
