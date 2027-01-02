use lignin_codegen::{compile_codegen, compile_codegen_wasm};

fn check(body: &str, expected: Option<&str>) {
    let source =
        format!(r#"(grammar demo (lexer (mode default (token A "a") (token B "b"))) {body})"#);
    for result in [
        compile_codegen(&source).map(drop),
        compile_codegen_wasm(&source).map(drop),
    ] {
        match expected {
            Some(msg) => assert!(
                result.as_ref().is_err_and(|e| e.contains(msg)),
                "{body} -> {result:?}"
            ),
            None => result.unwrap(),
        }
    }
}

#[test]
fn binding_schema_keeps_word_boundaries_in_the_language_id() {
    let source = r#"(grammar demo_lang (lexer (mode default (token A "a"))) (node File A))"#;
    let (ast, _, _) = compile_codegen(source).unwrap();
    assert!(ast.contains("macro_rules! lignin_demo_lang_schema"));
    assert!(ast.contains("$args demo_lang {"));
    assert!(ast.contains("DemoLangFile File"));
}

#[test]
fn expression_binding_powers_require_explicit_unsigned_values() {
    check(
        "(node File Expr) (pratt Expr (atom A) (prec (infix 40 :assoc)))",
        Some("invalid :assoc"),
    );
    check(
        "(node File (Ordinary :min-bp 5)) (node Ordinary A)",
        Some("unknown callee"),
    );
    check(
        "(node File (@binding-power -1) A)",
        Some("nonnegative binding power"),
    );
    check(
        "(node File (@binding-power 4) (@binding-power 5) A)",
        Some("duplicate @binding-power"),
    );
    check(
        "(node File (Expr :min-bp invalid)) (pratt Expr (atom A))",
        Some("invalid :min-bp"),
    );
    check("(node File (Expr :min-bp 5)) (pratt Expr (atom A))", None);
}

#[test]
fn grammar_calls_supply_the_initial_pratt_binding_power_directly() {
    use lignin_grammar_ir::{LirExpr, LirStmt};
    let src = r#"(grammar demo
        (lexer (mode default (token A "a") (token B "b")))
        (node File Expr (Expr :min-bp 5))
        (pratt Expr (atom A) (prec (infix 40 Join B))))"#;
    let ir = lignin_codegen::lower_source(src, None).unwrap().lir;
    let root = ir
        .functions
        .iter()
        .find(|f| f.name == ir.root_func)
        .unwrap();
    let calls = root
        .body
        .iter()
        .filter_map(|stmt| match stmt {
            LirStmt::Call { func_name, args } => Some((func_name.as_str(), args.clone())),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        calls,
        [
            ("parse_expr_bp", vec![LirExpr::Const32(0)]),
            ("parse_expr_bp", vec![LirExpr::Const32(5)]),
        ]
    );
    assert!(
        ir.functions
            .iter()
            .any(|f| f.name == "parse_expr" && f.params.is_empty())
    );
}

#[test]
fn layout_queries_use_the_declared_column_metric() {
    let source = r#"(grammar demo
        (lexer (virtual-token OPEN CLOSE END) (mode default (token A "a")))
        (node Block (@layout-block :metric col-1 :open OPEN :close CLOSE)
            (+ Line))
        (node Line A (virtual END :anchor before-trivia :when (at-layout-close))))"#;
    let (_, parser, _) = compile_codegen(source).unwrap();
    assert!(parser.contains("layout_enter(LayoutMetric::Col1"));
    assert!(parser.contains("self.rt.layout_metric()"));
    assert!(parser.contains("layout_check(MisalignPolicy::ErrorOnly"));
}

#[test]
fn template_entries_are_explicit_and_resolve_to_parser_rules() {
    check(
        "(node File A) (rewrite-entry Missing)",
        Some("invalid or duplicate rewrite entry"),
    );
    check(
        "(node File A) (rewrite-entry File) (rewrite-entry File)",
        Some("invalid or duplicate rewrite entry"),
    );
    check(
        "(node File A) (rewrite-entry)",
        Some("requires one parser rule"),
    );
    let source = r#"(grammar demo (lexer (mode default (token A "a") (token B "b")))
        (node File Stmt) (node Stmt A) (choice Action A B) (rewrite-entry Action))"#;
    let ir = lignin_codegen::lower_source(source, None).unwrap().compiled;
    let action = ir.rules.iter().find(|r| r.name == "Action").unwrap();
    assert_eq!(ir.rewrite_syntax().entries, [action.syntax_kind]);
}

#[test]
fn pratt_context_flags_are_explicit_and_checked() {
    check(
        "(node File Expr) (pratt Expr (:ctx (stopped bool false)) (:line-continuation stopped) (atom A) (prec (infix 40 :unless stopped :assoc left Op B)))",
        None,
    );
    check(
        "(node File Expr) (pratt Expr (atom A) (prec (infix 40 :unless missing Op B)))",
        Some("declared boolean context flag"),
    );
    check(
        "(node File Expr) (pratt Expr (:line-continuation missing) (atom A))",
        Some("declared boolean context flag"),
    );
    check(
        "(node File Expr) (pratt Expr (atom A) (prec (infix 40 :unless)))",
        Some("expected a context flag"),
    );
    check(
        "(node File Expr) (pratt Expr (atom A) (prec (infix 40 :unless x :unless y Op B)))",
        Some("duplicate operator option"),
    );
}

#[test]
fn pratt_guards_depend_on_declarations_instead_of_context_names() {
    let source = r#"(grammar demo
        (lexer (mode default (token A "a") (token IN "in")))
        (node File Expr)
        (pratt Expr (:ctx (no-in bool false)) (atom A)
            (prec (infix 40 Join IN))))"#;
    let compile = |s: &str| lignin_codegen::lower_source(s, None).unwrap().compiled;
    assert!(compile(source).context_rules().is_empty());
    let guarded = source
        .replace("no-in", "stop")
        .replace("40 Join", "40 :unless stop Join");
    for fixity in ["prefix", "infix"] {
        let ir = compile(&guarded.replace("infix", fixity));
        let rules = ir.context_rules();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].1, 1);
        assert!(!rules[0].2);
    }
}

#[test]
fn nested_and_nullable_choices() {
    check("(node File (alt A B))", None);
    check("(node File (alt A (seq A B)))", Some("check 1"));
    check(
        "(node File Item A) (choice Item Empty A) (node Empty (? B))",
        Some("check 1"),
    );
    check(
        "(node File (alt Empty A) More) (node Empty (? B)) (node More A)",
        Some("check 1"),
    );
    check("(node File (alt (guard (peek A B) (seq A B)) A))", None);
    check(
        "(node File Item B) (choice Item Empty A) (node Empty (? B))",
        None,
    );
}

#[test]
fn check_projection_types() {
    for ret in ["(List Param)", "Block", "(List Identifier)"] {
        check(
            &format!(
                "(node FuncDef (field name A)) (impl FunctionDecl :for FuncDef (fn name () :ret {ret} (. self name)))"
            ),
            Some("check 6"),
        );
    }
    check(
        "(node FuncDef (field name (* A))) (impl FunctionDecl :for FuncDef (fn name () :ret Identifier (. self name)))",
        Some("check 6"),
    );
    check(
        "(node FuncDef (field name A)) (impl FunctionDecl :for FuncDef (fn name () :ret Identifier (. self name)))",
        Some("missing method body"),
    );
    check(
        "(node FuncDef (field name A) (field body Block)) (node Block B) (impl FunctionDecl :for FuncDef (fn name () :ret Identifier (. self name)) (fn body () :ret Block (. self body)))",
        None,
    );
}

#[test]
fn erased_field_identity() {
    for (field, err) in [
        ("body", Some("check 8")),
        ("bodyname", None),
        ("name", None),
    ] {
        check(
            &format!(
                "(node FuncDef (@boundary :mode erased :target body :anchor name) (field name A) (field bodyname B) (field body Body)) (node Body A) (scope example (export FuncDef {field}))"
            ),
            err,
        );
    }
}

#[test]
fn builtins_satisfy_contracts() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../grammars");
    let mut grammars = 0;
    for entry in std::fs::read_dir(root).unwrap() {
        let dir = entry.unwrap().path();
        if dir.join("Cargo.toml").is_file() {
            let path = dir.join(dir.file_name().unwrap()).with_extension("lig");
            let source = std::fs::read_to_string(&path).unwrap();
            lignin_codegen::lower_source(&source, Some(&path))
                .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            grammars += 1;
        }
    }
    assert!(grammars > 0);
}

#[test]
fn cleanup_scope_requires_an_explicit_policy() {
    check(
        "(node File A) (impl CleanupScope :for File (fn call () :ret Expr self))",
        Some("cleanup-kind"),
    );
    check(
        "(node File A) (impl CleanupScope :for File (fn cleanup-kind () :ret CleanupKind Other))",
        Some("cleanup-kind"),
    );
    check(
        "(node File A) (impl CleanupScope :for File (fn cleanup-kind () :ret CleanupKind DeferLifo))",
        None,
    );
}

#[test]
fn semantic_actions_require_real_nodes_and_fields() {
    let node = "(node File (field start A) (field name B))";
    for (rule, error) in [
        ("(scope s (declare File missing))", "File.missing"),
        (
            "(scope s (reference Unknown name))",
            "unknown node `Unknown`",
        ),
        (
            "(scope s (narrowing-guard File name missing))",
            "File.missing",
        ),
        (
            "(scope s (member-access File missing name))",
            "File.missing",
        ),
        ("(scope s (declare File name :viss private))", ":viss"),
        ("(scope s (open-scope File funciton))", "open-scope"),
        ("(typing s (literal File \"\"))", "invalid typing action"),
        ("(scope s (reference File))", "invalid scope action"),
        ("(scope s (declrae File name))", "declrae"),
        ("(typing s (annotation File missing))", "File.missing"),
        (
            "(typing s (literal Unknown bool))",
            "unknown node `Unknown`",
        ),
        ("(typing s (assign-flow File name missing))", "File.missing"),
        (
            "(typing s (assign-flow File name start :receiver obj))",
            "invalid typing action",
        ),
        (
            "(typing s (assign-flow File name start :separator .))",
            "invalid typing action",
        ),
        (
            "(typing s (assign-flow File name start :receiver obj :separator ..))",
            "single boundary marker",
        ),
        ("(scope s (import File name :local yes))", ":local"),
        (
            "(scope s (import File name :relative .))",
            "invalid scope action",
        ),
        (
            "(scope s (import File name :local true :relative ..))",
            "single boundary marker",
        ),
        ("(typing s (member-type File missing name))", "File.missing"),
        (
            "(typing s (self-attr-write File name))",
            "invalid typing action",
        ),
    ] {
        check(&format!("{node} {rule}"), Some(error));
    }
    check(
        &format!("{node} (scope s (reference File start)) (typing s (annotation File name))"),
        None,
    );
}

#[test]
fn semantic_imports_use_the_consuming_grammars_schema() {
    use lignin_codegen::{compile_codegen_to_dir, compile_codegen_wasm_to_file, lower_source};
    use std::fs;
    let dir = std::env::temp_dir().join(format!("lignin-semantics-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let main = dir.join("main.lig");
    let lib = dir.join("semantics.lig");
    let rules = "(scope tiny (declare File name)) (typing tiny (annotation File start))";
    let grammar = |forms: &str| {
        format!(
            r#"(grammar demo (lexer (mode default (token A "a") (token B "b"))) {forms} (node File (field start A) (field name B)))"#
        )
    };
    let tables = |forms: &str| {
        lower_source(&grammar(forms), Some(&main))
            .unwrap()
            .compiled
            .sem_tables
    };
    fs::write(&main, grammar(r#"(import "semantics" *)"#)).unwrap();
    fs::write(&lib, format!("(grammar lib {rules})")).unwrap();
    let expected = tables(rules);
    assert_eq!(tables(r#"(import "semantics" *)"#), expected);
    assert_eq!(tables(r#"(import "semantics" tiny)"#), expected);
    let out = dir.join("rust");
    compile_codegen_to_dir(&main, &out).unwrap();
    let rust = fs::read_to_string(out.join("sem_tables.rs")).unwrap();
    assert!(rust.contains("Declare { name_slot: 1") && rust.contains("Annotation { type_slot: 0"));
    let wasm = dir.join("main.wasm");
    compile_codegen_wasm_to_file(&main, &wasm).unwrap();
    let bytes = fs::read(&wasm).unwrap();
    let offset = bytes.windows(4).position(|w| w == b"LGSM").unwrap();
    let sem = lignin_std::OwnedSemFactTables::decode_lgsm(&bytes[offset..]).unwrap();
    assert!(matches!(
        sem.scope_rules[0].action,
        lignin_std::OwnedScopeAction::Declare { name_slot: 1, .. }
    ));
    assert!(matches!(
        sem.typing_rules[0].action,
        lignin_std::OwnedTypingAction::Annotation { type_slot: 0 }
    ));
    fs::write(
        &lib,
        format!("(grammar lib {rules} (scope unused (declare File missing)))"),
    )
    .unwrap();
    fs::write(
        dir.join("middle.lig"),
        r#"(grammar middle (import "semantics" tiny))"#,
    )
    .unwrap();
    assert_eq!(tables(r#"(import "middle" *)"#), expected);
    assert!(
        compile_codegen_to_dir(&main, &out)
            .unwrap_err()
            .contains("File.missing")
    );
    assert!(
        compile_codegen_wasm_to_file(&main, &wasm)
            .unwrap_err()
            .contains("File.missing")
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn template_imports_are_scoped_and_hashed() {
    use lignin_codegen::{compile_codegen_to_dir, compile_codegen_wasm_to_file};
    use std::fs;
    let dir = std::env::temp_dir().join(format!("lignin-template-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let main = dir.join("main.lig");
    let lib = dir.join("lib.lig");
    let dep = dir.join("dep.lig");
    let output = dir.join("rust");
    let write = |imports: &str| {
        fs::write(&main,format!(r#"(grammar demo (lexer (mode default (token A "a"))) {imports} (node File (pair A)))"#)).unwrap()
    };
    write(r#"(import "lib" pair) (import std/layout *) (import std/traits FunctionDecl)"#);
    fs::write(
        &lib,
        r#"(grammar lib (import "dep" helper) (template pair (X) :pub true (helper X) X))"#,
    )
    .unwrap();
    fs::write(&dep, "(grammar dep (template helper (X) :pub true X))").unwrap();
    let build = || {
        compile_codegen_to_dir(&main, &output).unwrap();
        compile_codegen_wasm_to_file(&main, &dir.join("main.wasm")).unwrap();
        fs::read(output.join("parser_lir.rs")).unwrap()
    };
    let original = build();
    fs::write(&dep, "(grammar dep (template helper (X) :pub true X X))").unwrap();
    assert_ne!(original, build());
    fs::write(&dep, r#"(grammar dep (import "lib" pair))"#).unwrap();
    assert!(
        compile_codegen_to_dir(&main, &output)
            .unwrap_err()
            .contains("cyclic")
    );
    fs::write(&dep, "(grammar dep (template helper (X) X))").unwrap();
    assert!(
        compile_codegen_to_dir(&main, &output)
            .unwrap_err()
            .contains("does not export")
    );
    write(r#"(import "missing" other)"#);
    assert!(
        compile_codegen_to_dir(&main, &output)
            .unwrap_err()
            .contains("missing")
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn lhs_rules_require_real_fields_and_known_kinds() {
    check(
        "(node File (@validate-lhs :field absent :allowed (Name)) (field lhs Name)) (node Name A)",
        Some("unknown field absent"),
    );
    check(
        "(node File (@validate-lhs :field lhs :allowed (Unknown)) (field lhs Name)) (node Name A)",
        Some("unknown rule Unknown"),
    );
}

#[test]
fn compound_fields_have_typed_variants_and_one_slot() {
    let source = r#"(grammar demo
(lexer (mode default (token A "a") (token B "b") (token C "c")))
(node File (field item (alt Alpha Beta)) (field pair (seq A B)) (field last C))
(node Alpha A)
(node Beta B))"#;
    let generated = lignin_codegen::lower_source(source, None).unwrap();
    let schema = |name: &str| {
        generated
            .compiled
            .node_schemas
            .iter()
            .find(|schema| schema.name == name)
            .unwrap()
    };
    let file = schema("File");
    let choice = schema(&file.fields[0].type_name);
    assert!(choice.is_choice);
    assert_eq!(choice.variants, ["Alpha", "Beta"]);
    let group = schema(&file.fields[1].type_name);
    assert!(!group.is_choice);
    assert!(
        generated
            .compiled
            .rules
            .iter()
            .any(|r| r.name == group.name)
    );
    assert_eq!(file.fields[2].slot_index, 2);
    assert!(file.fields[2].is_token);
    compile_codegen_wasm(source).unwrap();
}

#[test]
fn pratt_operators_can_share_a_trigger_with_a_conditional_suffix() {
    check(
        r#"(node File Expr) (node Double B B)
           (pratt Expr (atom A) (prec
             (postfix 30 :when (peek B B) (Twice Double))
             (infix 10 Binary B)))"#,
        None,
    );
    check(
        "(node File Expr) (pratt Expr (:ctx (flag bool false)) (atom A)
            (prec (postfix 10 :when (and flag (after A)) Op B)))",
        None,
    );
    for predicate in [
        "(typo)",
        "(peek)",
        "(not)",
        "(and (at-eof) (unknown))",
        "(after)",
        "(after A B)",
        "(after \"a\")",
        "undeclared",
    ] {
        check(
            &format!(
                "(node File Expr) (pratt Expr (atom A) (prec (postfix 10 :when {predicate} Op B)))"
            ),
            Some("invalid operator :when predicate"),
        );
    }
}

#[test]
fn list_type_and_accessor_name_are_independent_of_surface_tokens() {
    let source = r#"(grammar demo
        (lexer (mode default (token A "a") (token SEP ",")))
        (node File (field type Item) (field rest (* (seq SEP Item)))
            (field class Item) (field constructor Item))
        (node Item A))"#;
    let output = lignin_codegen::lower_source(source, None).unwrap();
    let fields = &output
        .compiled
        .node_schemas
        .iter()
        .find(|schema| schema.name == "File")
        .unwrap()
        .fields;
    assert_eq!(fields[0].name, "type");
    assert_eq!(fields[0].rust_name, "field_type");
    assert_eq!(fields[1].type_name, "Item");
    assert!(!fields[1].is_token);
    assert_eq!(fields[2].name, "class");
    assert_eq!(fields[2].rust_name, "field_class");
    assert_eq!(fields[3].name, "constructor");
    assert_eq!(fields[3].rust_name, "field_constructor");
}

#[test]
fn matching_names_require_token_paths_and_explicit_comparison_rules() {
    for mode in ["ascii-insensitive", "exact"] {
        check(
            &format!(
                "(node File (@cover matching open.name close.name {mode})
                (field open Tag) (field close (? Tag))) (node Tag (field name A))"
            ),
            None,
        );
    }
    for (path, mode, reason) in [
        ("open.missing", "exact", "expected token path"),
        ("open", "exact", "expected token path"),
        ("items.name", "exact", "expected token path"),
        (
            "open.name",
            "unicode",
            "expected exact or ascii-insensitive",
        ),
    ] {
        check(
            &format!(
                "(node File (@cover matching {path} closing {mode})
                (field open Tag) (field items (* Tag)) (field closing B))
                (node Tag (field name A))"
            ),
            Some(reason),
        );
    }
}

#[test]
fn predicates_check_parameters_termination_and_operators() {
    for (body, error) in [
        ("(predicate P P)", "left recursion"),
        (
            "(predicate P (ahead Q)) (predicate Q (? B) P)",
            "left recursion",
        ),
        ("(predicate P (* (not A)))", "nullable repetition"),
        (
            "(predicate P (+ Q)) (predicate Q (? A))",
            "nullable repetition",
        ),
        ("(predicate P A) (predicate P B)", "duplicate rule"),
        ("(predicate P Missing)", "unknown predicate"),
        ("(predicate P (cut) A)", "enclosing alt"),
        ("(predicate P (:param x int) A)", "expected (:param"),
        ("(predicate P (:param x scalar) (same x))", "expected Text"),
        (
            "(predicate P (:param x scalar) (at-top x))",
            "expected Symbols",
        ),
        (
            "(predicate P (:param x text) (shorter-than x))",
            "expected Scalar",
        ),
        (
            "(predicate P (:param x scalar) (shorter-than x 0))",
            "positive length",
        ),
        (
            "(predicate P (:param x scalar) (* (shorter-than x)))",
            "nullable repetition",
        ),
        (
            "(predicate P (:param x symbols) (+ (at-top x)))",
            "nullable repetition",
        ),
        (
            "(predicate P (:param x text) (has x 1))",
            "expected Symbols",
        ),
        (
            "(predicate P (:param x text) (same x)) (predicate Q P)",
            "wrong argument",
        ),
        (
            "(predicate P (:param x scalar) A) (predicate Q (P (text)))",
            "wrong argument",
        ),
        ("(predicate P A) (predicate Q (P 1 2))", "zero or one"),
        (
            "(predicate P A) (node N (guard (matches P 3) B))",
            "wrong argument",
        ),
        ("(node N (guard (not (matches Z)) A))", "unknown predicate"),
        ("(node N (bind A))", "expected (bind"),
        ("(node N (cut) A)", "after a node prefix"),
        (
            r#"(node N (@cover followed-by B X Y bad) A)"#,
            "same-line or any-line",
        ),
        (
            "(node N (@cover followed-by B X Y same-line bindings) A)",
            "allowed node kinds",
        ),
        (
            "(node N (@cover followed-by B X Y any-line bindings Unknown) A)",
            "unknown rule Unknown",
        ),
        (
            "(predicate P (* (is-joint-with-prev)))",
            "nullable repetition",
        ),
        (
            "(predicate P (+ (has-preceding-newline)))",
            "nullable repetition",
        ),
    ] {
        check(&format!("(node Root A) {body}"), Some(error));
    }
}

#[test]
fn tree_rule_parameters_and_guard_lengths_are_checked() {
    for (body, error) in [
        (
            "(node Root (:param v scalar) A)",
            "entry Root requires an argument",
        ),
        (
            "(node Root N) (node N (:param v scalar) A)",
            "expected scalar, found no argument",
        ),
        (
            "(node Root (N 42)) (node N A)",
            "expected no argument, found scalar",
        ),
        (
            "(node Root (N (symbols))) (choice N (:param x text) A B)",
            "expected text, found symbols",
        ),
        (
            "(node Root (N (kind))) (node N (:param x scalar) (X x)) (pratt X (:param y text) (atom A))",
            "expected text, found scalar",
        ),
        (
            "(node Root (N 0 1)) (node N (:param x scalar) A)",
            "zero or one",
        ),
        (
            "(node Root A) (pratt N (:param x text) (:param y scalar) (atom A))",
            "at most one :param",
        ),
        ("(node Root A (:param x symbols))", "after the rule name"),
        (
            "(node Root A) (predicate P A) (choice X (guard (matchesX P) A) B)",
            "unknown guard",
        ),
        ("(node Root (guard (matches) A))", "unknown guard"),
    ] {
        check(body, Some(error));
    }
    let long = "A ".repeat(257);
    check(
        &format!("(node Root (guard (peek {long}) A))"),
        Some("1 to 256 tokens"),
    );
    check(
        &format!("(node Root X) (choice X (guard (peek {long}) A) B)"),
        Some("1 to 256 tokens"),
    );
    check(
        &format!("(predicate P {long}) (node Root (guard (matches P) A))"),
        None,
    );
}

#[test]
fn only_recursive_read_only_predicates_need_cursor_memoization() {
    use lignin_base::peg::Op;
    let src = r#"(grammar demo
        (lexer (mode default (token A "a") (token B "b")))
        (predicate Leaf A)
        (predicate Parent (:param x scalar) (eq x 1) A (? (Parent x)))
        (predicate First A (? Second))
        (predicate Second B (? First))
        (predicate Mutation (bind A 0))
        (predicate Writer Mutation (? Writer))
        (node Root (guard (matches Parent 1) A)))"#;
    let out = lignin_codegen::lower_source(src, None).unwrap();
    let memo = |name: &str| {
        let id = out.compiled.predicates.entries[name].0;
        matches!(out.lir.predicates[id as usize], Op::Rule { memo: true, .. })
    };
    assert!(memo("Parent") && memo("First") && memo("Second"));
    assert!(!memo("Leaf") && !memo("Writer"));
}

#[test]
fn pratt_predicate_entries_and_binding_slots_are_checked() {
    check(
        "(node Root E) (pratt E (atom A) (prec (infix 10 :when (matches Missing) Join B)))",
        Some("unknown predicate"),
    );
    check(
        "(predicate Next B) (node Root E) (pratt E (atom A) (prec (infix 10 :when (matches Next) Join B)))",
        None,
    );
    let src = r#"(grammar demo
        (lexer (mode default (token A "a") (token B "b")))
        (node Root (@symbol-scope) (field a (bind A 7)) (cut) (field b B)))"#;
    let out = lignin_codegen::lower_source(src, None).unwrap();
    let fields = &out.compiled.node_schemas[0].fields;
    assert!(fields[0].is_token && fields[1].slot_index == 1);
}

#[test]
fn covered_fields_keep_their_declared_type_and_choices_expose_concrete_variants() {
    let source = r#"(grammar demo
        (lexer (mode default (token A "a") (token B "b") (token C "c")))
        (node File (field item Covered) (? B) (field other Item) (? B))
        (choice Item Covered Other)
        (node Covered (@cover followed-by B Selected Ordinary any-line) (field name A))
        (node Other C))"#;
    let out = lignin_codegen::lower_source(source, None).unwrap();
    let schema = |name: &str| {
        out.compiled
            .node_schemas
            .iter()
            .find(|s| s.name == name)
            .unwrap()
    };
    assert_eq!(schema("File").fields[0].type_name, "Covered");
    assert_eq!(schema("Covered").variants, ["Selected", "Ordinary"]);
    assert_eq!(schema("Item").variants, ["Other", "Selected", "Ordinary"]);
    for name in ["Selected", "Ordinary"] {
        assert_eq!(schema(name).fields[0].name, "name");
        assert_eq!(schema(name).fields[0].slot_index, 0);
    }
}

#[test]
fn dialects_override_rules_and_hash_the_whole_inheritance_chain() {
    use lignin_codegen::lower_source;
    use std::fs;
    use std::path::Path;

    let dir = std::env::temp_dir().join(format!("lignin-dialects-{}", std::process::id()));
    let base = r#"(grammar base
        (lexer (mode default (token IDENT #rx"[a-z]+") (token SHR ">>") (token GT ">")))
        (node File (* Item))
        (node Item IDENT SHR))"#;
    let middle = r#"(grammar middle (extends "../base.lig" :omit-tokens (SHR))
        (node Item IDENT GT GT))"#;
    let dialect = r#"(grammar dialect (extends "middle")
        (lexer (mode default (token KW_LET "let")))
        (node Item "let" (field name IDENT) GT GT))"#;
    let build = |dir: &Path| {
        let path = dir.join("child/main.lig");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(dir.join("base.lig"), base).unwrap();
        fs::write(dir.join("child/middle.lig"), middle).unwrap();
        fs::write(&path, dialect).unwrap();
        lower_source(dialect, Some(&path)).unwrap().compiled
    };
    let compiled = build(&dir);
    assert_eq!(compiled, build(&dir.join("copy")));
    assert_eq!(compiled.language_name, "dialect");
    assert_eq!(compiled.root_rule.as_deref(), Some("File"));
    assert!(!compiled.token_kind_by_name.contains_key("SHR"));
    let item = compiled
        .node_schemas
        .iter()
        .find(|s| s.name == "Item")
        .unwrap();
    assert_eq!(item.fields[0].name, "name");
    assert_eq!(
        compiled.first_sets["Item"]
            .iter()
            .copied()
            .collect::<Vec<_>>(),
        [compiled.token_kind_by_name["KW_LET"]]
    );
    let path = dir.join("child/main.lig");
    let load = |source| lower_source(source, Some(&path));
    fs::write(dir.join("base.lig"), format!("{base}\n;; changed")).unwrap();
    assert_ne!(
        compiled.grammar_hash_hex,
        load(dialect).unwrap().compiled.grammar_hash_hex
    );
    for (source, message) in [
        (
            r#"(grammar test (extends "middle" :omit-tokens (UNKNOWN)))"#,
            "unknown inherited token",
        ),
        (r#"(grammar test (extends "main"))"#, "cyclic"),
        (r#"(grammar test (extends "missing"))"#, "cannot find"),
        (
            r#"(grammar test (extends "middle") (extends "middle"))"#,
            "expected one",
        ),
        (
            r#"(grammar test (extends "middle") (node Item GT) (node Item IDENT))"#,
            "duplicate declaration",
        ),
    ] {
        let error = load(source).err().expect("invalid dialect");
        assert!(error.contains(message), "{error}");
    }
    assert!(
        lower_source(dialect, None)
            .err()
            .unwrap()
            .contains("source path")
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn virtual_token_conditions_resolve_peg_predicates() {
    let source = r#"(grammar test
        (lexer (virtual-token END) (mode default (token A "a")))
        (node File A (virtual END :when (or (at-eof) (matches Unknown)))))"#;
    assert!(compile_codegen(source).unwrap_err().contains("Unknown"));
    assert!(
        compile_codegen_wasm(source)
            .unwrap_err()
            .contains("Unknown")
    );
}

#[test]
fn template_expansion_counts_all_slots_before_fields_and_cut() {
    let source = r#"(grammar test
        (lexer (mode default (token A "a") (token B "b")))
        (template pair () A B)
        (node File (pair) (seq (pair) A) (cut) (field last B)))"#;
    let ir = lignin_codegen::lower_source(source, None).unwrap().compiled;
    let file = ir.rules.iter().find(|r| r.name == "File").unwrap();
    assert_eq!(file.cut_after, Some(5));
    assert_eq!(ir.node_schemas[0].fields[0].slot_index, 5);
}

#[test]
fn matching_names_require_consistent_paths() {
    check(
        "(node File (@cover matching start end exact) (field start Name) (field end Name)) (node Name A B)",
        None,
    );
    check(
        "(node File (@cover matching start end exact) (field start Name) (field end B)) (node Name A)",
        Some("expected token paths or two matching node paths"),
    );
}

#[test]
fn rejects_unresolved_token_references_and_invalid_trivia() {
    for (body, message) in [
        (
            "(node File (@recover :until (MISSING)) A)",
            "unknown recovery token",
        ),
        (
            "(node File (@recover :until (A 4)) A)",
            "expected token name",
        ),
        ("(node File (guard (peek MISSING) A))", "unknown peek token"),
        (
            "(choice File (guard (peek (tok MISSING \"a\")) A))",
            "unknown peek token",
        ),
        (
            "(asi :token UNKNOWN :triggers (A)) (node File A)",
            "undeclared token",
        ),
        (
            "(asi :token B :triggers (UNKNOWN)) (node File A)",
            "undeclared token",
        ),
        (
            "(recovery-delimiters (A A)) (node File A)",
            "ambiguous recovery",
        ),
        (
            "(recovery-delimiters (A UNKNOWN)) (node File A)",
            "invalid recovery",
        ),
        ("(lexer (trivia WS \" \")) (node File A)", "explicit :kind"),
        (
            "(lexer (trivia WS \" \" :kind bogus)) (node File A)",
            "unknown trivia",
        ),
        (
            r#"(lexer (token T (delimited :open "x(##*)q" :close "q$1"))) (node File A)"#,
            "expected prefix",
        ),
    ] {
        check(body, Some(message));
    }
}

#[test]
fn rejects_oversized_grammars_before_packing() {
    for (count, decl, message) in [
        (512, "(virtual-token V#)", "token (511)"),
        (1024, "(mode M#)", "lexer mode (1023)"),
        (3582, "(node N#)", "12-bit syntax kind"),
    ] {
        let body: String = (0..count)
            .map(|i| decl.replace('#', &i.to_string()))
            .collect();
        let body = if decl.starts_with("(node") {
            body
        } else {
            format!("(lexer {body})")
        };
        let result = lignin_codegen::lower_source(&format!("(grammar huge {body})"), None);
        assert!(
            result.err().is_some_and(|s| s.contains(message)),
            "{message}"
        );
    }
    let body = "(* A)".repeat(3581);
    let src = format!("(grammar huge (lexer (token A \"a\")) (node File {body}))");
    assert!(
        lignin_codegen::lower_source(&src, None)
            .err()
            .unwrap()
            .contains("12-bit syntax kind")
    );
}

#[test]
fn misleading_trivia_names_never_control_classification() {
    let source = r##"(grammar trivia (lexer (mode default (trivia BLOCK_COMMENT " " :kind space)
       (trivia WS "#!" :kind shebang) (token A "a"))) (node File A))"##;
    let out = lignin_codegen::lower_source(source, None).unwrap();
    assert_eq!(out.compiled.tokens[0].trivia_kind, 0);
    assert_eq!(out.compiled.tokens[1].trivia_kind, 5);
}

#[test]
fn operator_and_choice_peek_share_the_full_u8_lookahead_range() {
    for count in [256, 257] {
        let peek = "A ".repeat(count);
        for body in [
            format!("(choice File (guard (peek {peek}) A))"),
            format!("(pratt File (atom A) (prec (infix 10 :when (peek {peek}) Join B)))"),
        ] {
            let source = format!(r#"(grammar demo (lexer (token A "a") (token B "b")) {body})"#);
            assert_eq!(
                lignin_codegen::decode_codegen(&source).is_ok(),
                count == 256
            );
        }
    }
}

#[test]
fn template_depth_is_reported_as_recursion() {
    let mut grammar = String::from(r#"(grammar demo (lexer (token A "a")) (node File (T0))"#);
    for i in 0..65 {
        grammar.push_str(&format!("(template T{i} () (T{}))", i + 1));
    }
    grammar.push_str("(template T65 () A))");
    let err = lignin_codegen::lower_source(&grammar, None).err().unwrap();
    assert!(err.contains("template recursion"), "{err}");
}

#[test]
fn highlights_reject_unknown_roles_tokens_nodes_and_fields() {
    for (form, message) in [
        ("(default vivid)", "unknown highlight role 'vivid'"),
        ("(tokens type Missing)", "unknown token 'Missing'"),
        ("(rule none Missing File)", "unknown token 'Missing'"),
        ("(rule keyword A File Missing)", "unknown node 'Missing'"),
        (
            "(rule keyword * (File :has Missing))",
            "unknown node 'Missing'",
        ),
        (
            "(rule keyword A (File missing))",
            "unknown field 'File.missing'",
        ),
        ("(rule type A)", "expected (default ROLE)"),
    ] {
        check(
            &format!("(highlight {form}) (node File (field item A))"),
            Some(message),
        );
    }
}

#[test]
fn highlight_inheritance_resolves_final_kinds_and_nested_slots() {
    use lignin_grammar_ir::{HighlightKind::*, HighlightStep::*};
    use std::fs;

    let dir = std::env::temp_dir().join(format!("lignin-highlight-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("child.lig");
    fs::write(
        dir.join("base.lig"),
        r#"(grammar base
        (highlight (default operator) (tokens variable QuxLeaf) (rule type QuxLeaf (ZzzHead key)))
        (lexer (mode default (token QuxLeaf "x") (token BlorbOp "+")))
        (node ZzzHead (field key QuxLeaf)))"#,
    )
    .unwrap();
    let src = r#"(grammar child (extends "base")
        (highlight (tokens none QuxLeaf) (rule method QuxLeaf (ZzzHead key)))
        (lexer (mode default (token EXTRA "!")))
        (node ZzzHead EXTRA (? (seq BlorbOp (field key QuxLeaf)))))"#;
    fs::write(&path, src).unwrap();
    let compiled = lignin_codegen::lower_source(src, Some(&path))
        .unwrap()
        .compiled;
    let table = &compiled.highlights;
    let leaf = compiled.token_kind_by_name["QuxLeaf"];
    assert_eq!(table.tokens[leaf as usize], None);
    assert_eq!(
        table.tokens[compiled.token_kind_by_name["EXTRA"] as usize],
        Some(Operator)
    );
    assert_eq!(table.rules.len(), 2);
    assert_eq!(table.rules[0].role, Some(Method));
    assert_eq!(table.rules[1].role, Some(Type));
    for rule in &table.rules {
        assert_eq!(rule.token, Some(leaf));
        assert_eq!(
            rule.path,
            [Field(compiled.node_schemas[0].syntax_kind, 1, Some(1))]
        );
    }
    let invalid = src
        .replace("(field key QuxLeaf)", "(field other QuxLeaf)")
        .replace("(rule method QuxLeaf (ZzzHead key))", "");
    let err = lignin_codegen::lower_source(&invalid, Some(&path))
        .err()
        .unwrap();
    assert!(err.contains("unknown field 'ZzzHead.key'"), "{err}");
    fs::remove_dir_all(dir).unwrap();
}
