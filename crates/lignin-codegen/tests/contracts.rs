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
    for source in [
        include_str!("../../../grammars/lig/lig.lig"),
        include_str!("../../../grammars/go/go.lig"),
        include_str!("../../../grammars/python/python.lig"),
    ] {
        compile_codegen(source).unwrap();
    }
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
