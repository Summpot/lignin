use lignin_lang_go::{ast::SyntaxKind as Go, parse_go};
use lignin_lang_python::{ast::SyntaxKind as Py, parse_python};
use lignin_syntax::GreenSubtree;

fn count(root: &GreenSubtree, kind: u16) -> usize {
    root.arena.nodes.iter().filter(|n| n.kind == kind).count()
        + root
            .arena
            .externals
            .iter()
            .map(|ext| count(ext, kind))
            .sum::<usize>()
}

#[test]
fn distinguishes_keyword_from_expression_and_stops_inline_suite() {
    for (src, matches, calls, aliases) in [
        ("match (x):\n    case _:\n        pass\n", 1, 0, 0),
        ("match (a, b):\n    case (x, y):\n        pass\n", 1, 0, 0),
        (
            "match: str | None\nmatch ...:\n    case _:\n        pass\n",
            1,
            0,
            0,
        ),
        ("match(x)\nmatch[x]\nmatch + 1\n", 0, 1, 0),
        ("def f(): ...\n\ntype Alias = int\n", 0, 0, 1),
        ("def f(): print(1); print(2)\nprint(3)\n", 0, 3, 0),
    ] {
        let t = parse_python(src);
        assert!(t.diagnostics.is_empty(), "{src} {:?}", t.diagnostics);
        assert_eq!(
            t.live_root.text(lignin_lang_python::ast::static_token_text),
            src
        );
        assert_eq!(count(&t.live_root, Py::MatchStmt as u16), matches, "{src}");
        assert_eq!(count(&t.live_root, Py::CallExpr as u16), calls, "{src}");
        assert_eq!(
            count(&t.live_root, Py::TypeAliasStmt as u16),
            aliases,
            "{src}"
        );
        assert!(!t.live_root.header().is_incomplete(), "{src}");
    }
}

#[test]
fn go_cover_shapes_and_nested_commas() {
    let src = "package p\nfunc f(a, b int, c string) { g[A, B](); g[T](); m[h(a,b)]++ }\nfunc g(int, string) {}\n";
    let t = parse_go(src);
    assert!(t.diagnostics.is_empty(), "{:?}", t.diagnostics);
    assert_eq!(
        t.live_root.text(lignin_lang_go::ast::static_token_text),
        src
    );
    for (kind, n) in [
        (Go::ParamName, 3),
        (Go::NamedParamList, 1),
        (Go::UnnamedTypeParamList, 1),
        (Go::IndexListExpr, 1),
        (Go::IndexOrTypeArgsExpr, 2),
    ] {
        assert_eq!(count(&t.live_root, kind as u16), n, "{kind:?}");
    }
    assert!(
        parse_go("package p\nfunc f(b int, iv [N]byte) {}\n")
            .diagnostics
            .is_empty()
    );
    assert!(
        parse_go("package p\nfunc f(b int, string) {}\n")
            .diagnostics
            .iter()
            .any(|d| d.message.contains("mixed named"))
    );
}

#[test]
fn only_assignment_targets_are_checked() {
    for src in [
        "1 + 2 = 3\n",
        "a, 1 + 2 = 3, 4\n",
        "f() += 1\n",
        "def f():\n    1 + 2 = 3\n",
        "(1 + 2) = 3\n",
        "[x, 1] = items\n",
        "a = f() = 0\n",
        "a = (b, [c, 1]) = value\n",
        "a = b = 1 = value\n",
        "(x for x in xs) = 1\n",
    ] {
        let t = parse_python(src);
        assert!(
            t.diagnostics
                .iter()
                .any(|d| d.message.contains("left-hand side")),
            "{src} {:?}",
            t.diagnostics
        );
        assert!(t.live_root.header().has_error());
    }
    for src in [
        "1 + 2 = 3",
        "a, 1 + 2 = 3, 4",
        "f() += 1",
        "(1+2)=3",
        "((f()))++",
    ] {
        let t = parse_go(&format!("package p\nfunc f(){{ {src} }}\n"));
        assert!(
            t.diagnostics
                .iter()
                .any(|d| d.message.contains("left-hand side")),
            "{src} {:?}",
            t.diagnostics
        );
    }
    let p = parse_python(
        "self.items[i].val, *rest = f()\n[x,(y, *z)] = t = f()\n(x, obj.foo, m[i+1]) = g()\nf(x=0)\n1 + 2\n",
    );
    assert!(p.diagnostics.is_empty(), "{:?}", p.diagnostics);
    let g =
        parse_go("package p\nfunc f(){ a[i], b = g(); *x = 2; (*x) = 3; (a[i+1]) = 4; f(1) }\n");
    assert!(g.diagnostics.is_empty(), "{:?}", g.diagnostics);
}

#[test]
fn go_header_slots_separate_initializers_conditions_and_steps() {
    use lignin_lang_go::ast::{ForStmt, IfStmt, SwitchStmt, static_token_text};
    use lignin_std::{AstNode, traits::Branch};
    use lignin_syntax::SyntaxNode;
    let src = "package p\nfunc f(){ if x {}; if start(); x {}; for x {}; for i:=0; i<n; i++ {}; for range xs {}; switch start(); x {} }\n";
    let tree = parse_go(src);
    assert!(tree.diagnostics.is_empty(), "{:?}", tree.diagnostics);
    assert_eq!(tree.live_root.text(static_token_text), src);
    let mut visit = vec![SyntaxNode::new_root(tree.live_root)];
    let text = |n: &SyntaxNode| n.green().text(static_token_text).trim().to_owned();
    let mut branches = Vec::new();
    let mut loops = Vec::new();
    let mut switches = Vec::new();
    while let Some(node) = visit.pop() {
        visit.extend(node.children(static_token_text).into_iter().rev());
        if let Some(stmt) = IfStmt::cast(node.clone()) {
            assert_eq!(text(&stmt.condition_node().unwrap()), "x");
            assert_eq!(text(stmt.cond().unwrap().syntax()), "x");
            branches.push(stmt.init().map(|n| text(n.syntax())));
        }
        if let Some(stmt) = ForStmt::cast(node.clone()) {
            loops.push((
                stmt.init().map(|n| text(n.syntax())),
                stmt.cond().map(|n| text(n.syntax())),
                stmt.post().map(|n| text(n.syntax())),
            ));
        }
        if let Some(stmt) = SwitchStmt::cast(node) {
            switches.push((
                stmt.init().map(|n| text(n.syntax())),
                stmt.cond().map(|n| text(n.syntax())),
            ));
        }
    }
    assert_eq!(branches, [None, Some("start()".to_owned())]);
    assert_eq!(
        loops,
        [
            (None, Some("x".into()), None),
            (Some("i:=0".into()), Some("i<n".into()), Some("i++".into())),
            (None, Some("range xs".into()), None)
        ]
    );
    assert_eq!(switches, [(Some("start()".into()), Some("x".into()))]);
    for bad in ["if {}", "if x:=1 {}", "for i:=0; i<10 {}", "if init(); {}"] {
        let t = parse_go(&format!("package p\nfunc f(){{ {bad} }}\n"));
        assert!(!t.diagnostics.is_empty(), "{bad}");
    }
}

#[test]
fn go_index_cover_accepts_composites_conversions_and_channel_types() {
    for subscript in [
        "struct { a int }{a: 1}",
        "func() int { return 0 }()",
        "interface{}(x)",
        "<-ch",
        "[2]int{1, 2}",
        "chan int(x)",
        "chan int",
        "<-chan int",
        "(<-chan int)(ch)",
        "map[string]int{\"a\":1}",
    ] {
        let src = format!("package p\nfunc f(){{ g[{subscript}]() }}\n");
        let t = parse_go(&src);
        assert!(t.diagnostics.is_empty(), "{src} {:?}", t.diagnostics);
        assert!(!t.live_root.header().is_incomplete(), "{src}");
        assert_eq!(
            t.live_root.text(lignin_lang_go::ast::static_token_text),
            src
        );
        assert_eq!(
            count(&t.live_root, Go::IndexOrTypeArgsExpr as u16),
            1,
            "{src}"
        );
        if subscript == "chan int(x)" {
            assert_eq!(count(&t.live_root, Go::CallExpr as u16), 2, "{src}");
        }
    }
}
