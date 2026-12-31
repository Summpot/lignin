use lignin_base::{FileId, LocalNodeIndex, TextRange, TextSize};
use lignin_lang_csharp::{
    CsharpDeclaration as Decl, CsharpLanguage, CsharpPreprocessor, ast::static_token_text as text,
    executable_bodies, parse_csharp,
};
use lignin_std::StaticSyntaxLanguage;
use lignin_syntax::{BoundaryReuseCtx, TextEdit, Tier1Outcome, reparse_tier1};
use std::collections::BTreeSet;

#[test]
fn executable_declarations_have_unique_snapshot_ids_and_file_offsets() {
    let source = r#"interface I { int X { get; set; } void N(); }
        class 示例 {
            public 示例() : this(42) {}
            public 示例(int p) { Run(p); }
            ~示例() {}
            int Count => Read();
            int P { get { return Read(); } set => Update(value); }
            event Action E { add { Add(value); } remove { Remove(value); } }
            int M(int p) {
                int L(int a) => a;
                Func<int,int> f = x => L(x);
                Func<int> g = delegate { return p; };
                return f(g());
            }
            int M(string p) => p.Length;
            public static 示例 operator +(示例 a, 示例 b) => a;
            public static explicit operator int(示例 a) => 0;
        }"#;
    let t = parse_csharp(source);
    assert!(t.diagnostics.is_empty(), "{:?}", t.diagnostics.first());
    let bodies = executable_bodies(FileId(7), &t);
    assert_eq!(bodies.len(), 15);
    assert_eq!(
        bodies.iter().map(|b| b.id).collect::<BTreeSet<_>>().len(),
        bodies.len()
    );
    assert!(matches!(bodies[0].declaration, Decl::Constructor(_)));
    assert!(matches!(bodies[2].declaration, Decl::Destructor(_)));
    assert!(matches!(bodies[3].declaration, Decl::ExpressionGetter(_)));
    assert!(
        bodies[4..8]
            .iter()
            .all(|b| matches!(b.declaration, Decl::Accessor(_)))
    );
    assert!(matches!(bodies[8].declaration, Decl::Method(_)));
    assert!(matches!(bodies[9].declaration, Decl::LocalFunction(_)));
    assert!(matches!(bodies[10].declaration, Decl::Lambda(_)));
    assert!(matches!(bodies[11].declaration, Decl::AnonymousMethod(_)));
    assert!(bodies[9..12].iter().all(|b| b.parent == Some(bodies[8].id)));
    assert!(matches!(bodies[13].declaration, Decl::Operator(_)));
    assert!(matches!(bodies[14].declaration, Decl::Conversion(_)));
    for b in bodies {
        assert_eq!(b.id.file, FileId(7));
        assert_eq!(b.nodes().next().unwrap().0, LocalNodeIndex(0));
        for (local, node) in b.nodes() {
            assert_eq!(b.ast_ids.node_of(local), Some(node.green().node));
            let range = node.text_range();
            assert_eq!(
                node.text(text),
                source[range.start.0 as usize..range.end.0 as usize]
            );
        }
    }
}

#[test]
fn edited_bodies_and_nested_lambdas_match_fresh_parse() {
    let src = "class C { int M(int p) { Func<int> f = () => p + 1; return f(); } int M() => 5; }";
    let original = parse_csharp(src);
    let at = src.find('1').unwrap() as u32;
    let edit = TextEdit {
        range: TextRange::new(TextSize(at), TextSize(at + 1)),
        replacement: "Count()".to_owned(),
    };
    let changed = edit.apply(src);
    let reuse = BoundaryReuseCtx::new(&original, edit.range, edit.delta_bytes()).unwrap();
    let actual = CsharpLanguage::parse_file(&changed, Some(&reuse));
    let fresh = parse_csharp(&changed);
    assert_eq!(actual.live_root.text(text), changed);
    assert!(actual.diagnostics.is_empty());
    let bodies = executable_bodies(FileId(3), &actual);
    assert_eq!(bodies.len(), 3);
    for ((old, updated), new) in executable_bodies(FileId(3), &original)
        .iter()
        .zip(&bodies)
        .zip(executable_bodies(FileId(3), &fresh))
    {
        assert_eq!(old.id, updated.id);
        assert_eq!(updated.id, new.id);
        assert_eq!(updated.parent, new.parent);
        assert_eq!(updated.syntax.text_range(), new.syntax.text_range());
        assert_eq!(updated.syntax.text(text), new.syntax.text(text));
        #[cfg(feature = "sem")]
        assert_eq!(updated.cfg(), new.cfg());
    }
}

#[test]
fn project_symbol_edits_invalidate_unchanged_bodies() {
    let src = "#define A\nclass C { int M() {\n#if A\n return First();\n#else\n return Other();\n#endif\n} }";
    let pp = CsharpPreprocessor::default();
    let before = pp.parse(src);
    let edit = TextEdit {
        range: TextRange::new(TextSize(8), TextSize(9)),
        replacement: "B".into(),
    };
    let after = edit.apply(src);
    assert!(matches!(
        reparse_tier1(
            &after,
            &before.boundaries,
            &edit,
            CsharpLanguage::PARSER.parse_boundary
        ),
        Tier1Outcome::Escalate { .. }
    ));
    let after = pp.parse(&after);
    assert_eq!(executable_bodies(FileId(0), &after).len(), 1);
    #[cfg(feature = "sem")]
    for (tree, expected) in [(&before, "First"), (&after, "Other")] {
        let cfg = executable_bodies(FileId(0), tree)[0].cfg();
        let calls: Vec<_> = cfg
            .instructions
            .values()
            .filter_map(|op| match &op.op {
                lignin_sem::Opcode::Call { name, .. } => Some(name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(calls, [expected]);
    }
}

#[cfg(feature = "sem")]
#[test]
fn configured_body_uses_file_symbols_and_allows_bound_site_overrides() {
    use lignin_sem::Opcode;
    let pre = lignin_lang_csharp::CsharpPreprocessor::new(["DEBUG"]);
    let (tree, symbols) = pre.parse_with_symbols(
        "#undef DEBUG\nusing System.Diagnostics; class C { void Run() { Debug.Assert(Check()); } }",
    );
    assert!(!symbols.contains("DEBUG"));
    let b = &executable_bodies(FileId(1), &tree)[0];
    let mut context = b.context(&symbols);
    let has_check = |cfg: lignin_sem::BodyCfg| {
        cfg.instructions
            .values()
            .any(|i| matches!(&i.op, Opcode::Call { name, .. } if name == "Check"))
    };
    assert!(has_check(b.cfg()));
    assert!(!has_check(b.cfg_with_context(context.clone())));
    let site = *context.conditional_calls.first_key_value().unwrap().0;
    context.conditional_calls.insert(site, true);
    assert!(has_check(b.cfg_with_context(context)));
}

#[cfg(feature = "sem")]
#[test]
fn capture_uses_enclosing_parameters_and_ignores_static_qualifiers() {
    use lignin_sem::{Opcode, Operand};
    let src = r#"class C { void M(Action<int> f, int p) {
        int x = 1;
        Action a = () => { Console.WriteLine(x); f(p); };
        Func<int,int> g = static n => Math.Abs(n);
        Func<Func<int>> h = () => () => x;
        Action z = delegate { this.Update(); };
    } }"#;
    let t = parse_csharp(src);
    assert!(t.diagnostics.is_empty(), "{:?}", t.diagnostics.first());
    let bodies = executable_bodies(FileId(1), &t);
    assert_eq!(bodies.len(), 6);
    let captures = |i: usize| {
        bodies[i]
            .cfg()
            .instructions
            .into_values()
            .filter_map(|op| match op.op {
                Opcode::Capture => Some(
                    op.inputs
                        .into_iter()
                        .map(|p| match p {
                            Operand::Local(p) if p.name != "this" => p.name,
                            Operand::Receiver => "this".into(),
                            _ => unreachable!(),
                        })
                        .collect::<Vec<_>>(),
                ),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        captures(0),
        [vec!["f", "p", "x"], vec![], vec!["x"], vec!["this"]]
    );
    assert_eq!(captures(3), [vec!["x"]]);
    assert_eq!(bodies[4].parent, Some(bodies[3].id));
}
