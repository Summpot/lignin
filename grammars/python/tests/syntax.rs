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
        (
            "match not in xs\nmatch not flag:\n    case _:\n        pass\n",
            1,
            0,
            0,
        ),
        ("match\nvalue = 1\ntype\nName = int\n", 0, 0, 0),
        (
            "match # a name\nother()\ntype # also a name\nName = str\n",
            0,
            1,
            0,
        ),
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
    let p = parse_python(
        "self.items[i].val, *rest = f()\n[x,(y, *z)] = t = f()\n(x, obj.foo, m[i+1]) = g()\nf(x=0)\n1 + 2\n",
    );
    assert!(p.diagnostics.is_empty(), "{:?}", p.diagnostics);
}
