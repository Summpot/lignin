//! Syntax and ambiguity tests shared by related frontends.
use lignin_base::{TextRange, TextSize};
use lignin_bundled::workspace;
use lignin_db::{RootKind, VfsPath};
use lignin_lang_c::{CLanguage, ast as c};
use lignin_lang_cpp::{CppLanguage, ast as cpp};
use lignin_lang_csharp::{CsharpLanguage, ast as cs};
use lignin_lang_tsx::{TsxLanguage, ast as tsx};
use lignin_lang_typescript::{TypescriptLanguage, ast as ts};
use lignin_std::{
    AstNode, StaticSyntaxLanguage,
    traits::{CallExpr, FunctionDecl, MemberAccess},
};
use lignin_syntax::SyntaxNode;

fn parse<L: StaticSyntaxLanguage>(source: &str, valid: bool) -> Vec<SyntaxNode> {
    let tree = L::parse_file(source, None);
    assert_eq!(tree.live_root.text(L::static_token_text), source);
    assert_eq!(
        tree.diagnostics.is_empty() && !tree.is_incomplete(),
        valid,
        "{}: {source}\n{:?}",
        L::PARSER.name,
        tree.diagnostics
    );
    let mut stack = vec![SyntaxNode::new_root(tree.live_root)];
    assert!(L::RootNode::cast(stack[0].clone()).is_some());
    let mut nodes = Vec::new();
    while let Some(node) = stack.pop() {
        stack.extend(node.children(L::static_token_text).into_iter().rev());
        nodes.push(node);
    }
    nodes
}

fn texts<T: AstNode>(nodes: &[SyntaxNode]) -> Vec<String> {
    nodes
        .iter()
        .cloned()
        .filter_map(T::cast)
        .map(|n| {
            n.syntax()
                .text(T::Lang::static_token_text)
                .trim()
                .to_owned()
        })
        .collect()
}

#[test]
fn file_extensions_select_distinct_frontends() {
    let ws = workspace();
    for (id, extensions) in [
        (ws.language::<CLanguage>(), &["c", "h"][..]),
        (
            ws.language::<CppLanguage>(),
            &[
                "cpp", "cc", "cxx", "c++", "hpp", "hh", "hxx", "h++", "ipp", "tpp", "ixx", "cppm",
            ],
        ),
        (ws.language::<CsharpLanguage>(), &["cs", "csx"]),
        (ws.language::<TypescriptLanguage>(), &["ts", "cts", "mts"]),
        (ws.language::<TsxLanguage>(), &["tsx"]),
    ] {
        for ext in extensions {
            assert_eq!(ws.languages().by_extension(ext), Some(id.unwrap()), "{ext}");
        }
    }
}

#[test]
fn c_declarations_shadow_typedefs_until_the_scope_ends() {
    let src = r#"
typedef int T;
void f(int T) { T *param; }
void g(void) {
    T *before;
    { int T; T *inner; }
    for (int T = 0; T < 1; ++T) T *loop;
    { typedef float T; T *nested; }
    T *after;
}"#;
    let nodes = parse::<CLanguage>(src, true);
    assert_eq!(
        texts::<c::MulExpr>(&nodes),
        ["T *param", "T *inner", "T *loop"]
    );
    assert_eq!(texts::<c::TypedefName>(&nodes), ["T", "T"]);
    assert_eq!(
        texts::<c::Variable>(&nodes),
        ["before", "T", "T", "nested", "after"]
    );
    let src = "#define ADD(x) \\\r\n  ((x)+1)\r\ntypedef int (*Op)(int);\n\
               struct S { Op op; int values[2]; };\n\
               int f(const struct S *p) { return p->op((int){ ADD(p->values[0]) }); }";
    let nodes = parse::<CLanguage>(src, true);
    assert_eq!(texts::<c::Directive>(&nodes).len(), 1);
    assert_eq!(texts::<c::TypedefName>(&nodes), ["Op"]);
    assert_eq!(texts::<c::CastExpr>(&nodes).len(), 1);
}

#[test]
fn cpp_templates_and_operators_have_distinct_trees() {
    let src = r#"
#include <vector>
namespace demo {
    template<class T> concept Value = requires(T t) { t.get(); };
    template<typename T> struct Box {
        explicit Box(T v) : value{v} {}
        T value;
    };
    void f(int a, int b, int c) {
        auto v = make<std::vector<Box<int>>>(a);
        bool test = a < b > c;
        auto half = a >> 1;
        auto first = []<class U>(U n) { return n; };
        for (const auto& [x,y] : v) { use(x,y); }
    }
}"#;
    let nodes = parse::<CppLanguage>(src, true);
    assert_eq!(
        texts::<cpp::InstantiationExpr>(&nodes),
        ["make<std::vector<Box<int>>>"]
    );
    assert_eq!(texts::<cpp::RelationalExpr>(&nodes), ["a < b"]);
    assert_eq!(texts::<cpp::GreaterExpr>(&nodes), ["a < b > c"]);
    assert_eq!(texts::<cpp::RightShiftExpr>(&nodes), ["a >> 1"]);
    assert_eq!(texts::<cpp::ConstructorDecl>(&nodes).len(), 1);
    assert_eq!(texts::<cpp::LambdaExpr>(&nodes).len(), 1);
    assert_eq!(texts::<cpp::StructuredBinding>(&nodes), ["[x,y]"]);
    let raw = r#"auto s = R"tag(one )" two )bad" three)tag";"#;
    assert_eq!(
        texts::<cpp::RawString>(&parse::<CppLanguage>(raw, true)).len(),
        1
    );
    parse::<CppLanguage>(r#"auto s = R"tag(abc)wrong";"#, false);
}

#[test]
fn csharp_queries_patterns_and_interpolation_preserve_subexpressions() {
    let src = r#"using System;
namespace Demo;
public record User<T>(T Id, string Name) where T : class;
public class View {
    public string Name { get; init; } = "";
    public async Task<string> Render(object o) {
        var xs = from x in items where x.Count > 0 orderby x.Id select x.Name;
        var n = await Load<List<int>>(xs);
        return o switch { int i when i > 0 => $"n={i:X2}", _ => n?.ToString() ?? "" };
    }
}"#;
    let nodes = parse::<CsharpLanguage>(src, true);
    assert_eq!(texts::<cs::RecordDecl>(&nodes).len(), 1);
    assert_eq!(texts::<cs::QueryExpr>(&nodes).len(), 1);
    assert_eq!(texts::<cs::InstantiationExpr>(&nodes), ["Load<List<int>>"]);
    assert_eq!(texts::<cs::Interpolation>(&nodes), ["i:X2}"]);
    assert_eq!(texts::<cs::SwitchArm>(&nodes).len(), 2);
    parse::<CsharpLanguage>(
        "class C {\n#if A\nvoid Run() {}\n#else\nvoid Run(int i) {}\n#endif\n}",
        true,
    );
}

#[test]
fn typescript_and_tsx_choose_their_own_angle_syntax() {
    let src = r#"
export interface Row<T> { value: T }
type Resolve<T> = T extends null | undefined ? T : T extends Promise<infer U> ? U : T;
const x = f<Map<string, Array<number>>>(input);
const y = a < b > c;
const z = <Row<string>>other;
const id = <T>(x: T) => x;
"#;
    let nodes = parse::<TypescriptLanguage>(src, true);
    assert_eq!(
        texts::<ts::InstantiationExpr>(&nodes),
        ["f<Map<string, Array<number>>>"]
    );
    assert_eq!(texts::<ts::RelationalExpr>(&nodes), ["a < b > c", "a < b"]);
    assert_eq!(texts::<ts::TypeAssertion>(&nodes), ["<Row<string>>other"]);
    assert_eq!(texts::<ts::GenericParameters>(&nodes), ["<T>(x: T)"]);
    let src = r#"const render = <T,>(x: T) => <><UI.Card id="α"><Row<T> data={x}/></UI.Card></>;"#;
    let nodes = parse::<TsxLanguage>(src, true);
    let tags: Vec<_> = nodes
        .iter()
        .cloned()
        .filter_map(tsx::JsxTag::cast)
        .collect();
    assert_eq!(tags.len(), 2);
    assert!(tags[0].content().is_some() && tags[0].slash().is_none());
    assert!(tags[1].content().is_none() && tags[1].slash().is_some());
    assert!(tags[1].types().is_some());
    assert!(texts::<tsx::JsxNested>(&nodes).contains(&"<Row<T> data={x}/>".to_owned()));
    assert_eq!(texts::<tsx::GenericParameters>(&nodes), ["<T,>(x: T)"]);
    for bad in [
        "const a = <T>value;",
        "const f = <T>(x: T) => x;",
        "const x = <A.B></A.C>;",
        "const x = <Item></item>;",
        "const x = <A><B></A>;",
    ] {
        parse::<TsxLanguage>(bad, false);
    }
}

#[test]
fn generated_traits_expose_function_parameters_and_member_calls() {
    macro_rules! check {
        ($lang:ty, $ast:ident, $function:ident, $source:literal) => {{
            let nodes = parse::<$lang>($source, true);
            let f = nodes
                .iter()
                .cloned()
                .find_map($ast::$function::cast)
                .unwrap();
            assert_eq!(f.name().unwrap().text($ast::static_token_text), "run");
            assert_eq!(f.param_nodes().len(), 2);
            assert!(f.body_node().is_some());
            let call = nodes
                .iter()
                .cloned()
                .find_map($ast::CallExpr::cast)
                .unwrap();
            assert_eq!(call.arg_nodes().len(), 2);
            let member = $ast::MemberExpr::cast(call.callee_node().unwrap()).unwrap();
            assert_eq!(member.member_name().unwrap(), "send");
            assert_eq!(
                member
                    .receiver_node()
                    .unwrap()
                    .text($ast::static_token_text)
                    .trim(),
                "obj"
            );
        }};
    }
    check!(
        CLanguage,
        c,
        FuncDecl,
        "int run(int a, int b) { return obj->send(a,b); }"
    );
    check!(
        CppLanguage,
        cpp,
        FuncDecl,
        "int run(int a, int b) { return obj.send(a,b); }"
    );
    check!(
        CsharpLanguage,
        cs,
        MethodDecl,
        "class C { int run(int a, int b) { return obj.send(a,b); } }"
    );
    check!(
        TypescriptLanguage,
        ts,
        FuncDecl,
        "function run(a: A,b: B) { return obj.send(a,b); }"
    );
    check!(
        TsxLanguage,
        tsx,
        FuncDecl,
        "function run(a: A,b: B) { return <Box>{obj.send(a,b)}</Box>; }"
    );
}

#[test]
fn edits_keep_the_same_tree_as_a_full_parse() {
    fn check<L: StaticSyntaxLanguage>(path: &str, source: &str, before: &str, replacement: &str) {
        let mut ws = workspace();
        let lang = ws.language::<L>().unwrap();
        let id = ws.add_file(VfsPath::new(path), RootKind::Workspace, lang, source);
        let old = ws.snapshot();
        let old_tree = old.tree(id).unwrap();
        assert!(
            old_tree.diagnostics.is_empty(),
            "{path}: {:?}",
            old_tree.diagnostics
        );
        let start = source.find(before).unwrap();
        let end = start + before.len();
        ws.edit_file(
            id,
            TextRange::new(TextSize(start as u32), TextSize(end as u32)),
            replacement,
        );
        let expected = source.replacen(before, replacement, 1);
        let fresh = L::parse_file(&expected, None);
        let snapshot = ws.snapshot();
        let updated = snapshot.tree(id).unwrap();
        assert_eq!(old_tree.live_root.text(L::static_token_text), source);
        assert!(
            fresh.diagnostics.is_empty(),
            "{path}: {:?}",
            fresh.diagnostics
        );
        assert!(
            updated.diagnostics.is_empty(),
            "{path}: {:?}",
            updated.diagnostics
        );
        assert_eq!(updated.live_root.text(L::static_token_text), expected);
        assert_eq!(
            updated.live_root.arena.structural_digest, fresh.live_root.arena.structural_digest,
            "{path}"
        );
    }
    check::<CLanguage>(
        "main.c",
        "typedef int T; void f(void){ int x; T *p; }",
        "int x",
        "int T",
    );
    check::<CppLanguage>(
        "lib.cpp",
        "auto f(int x) { return x >> 1; }",
        "x >> 1",
        "g<A<B>>(x)",
    );
    check::<CsharpLanguage>(
        "Demo.cs",
        "class C { int F(int x) { return x; } int G() => 3; }",
        "return x",
        "return x + 1",
    );
    check::<CsharpLanguage>(
        "Calc.cs",
        "class C { int F(int x) => x + 1; int G() => 3; }",
        "x + 1",
        "f<List<int>>(x)",
    );
    check::<TypescriptLanguage>(
        "main.ts",
        "function f(x: T) { return x; } const y = 1;",
        "return x",
        "return g<A<B>>(x)",
    );
    check::<TsxLanguage>(
        "main.tsx",
        "function f(x: T) { return <A>{x}</A>; }",
        "{x}",
        "<B>{x}</B>",
    );
}

#[test]
fn incomplete_inputs_report_diagnostics_without_losing_source() {
    for s in [
        "int x = ;",
        "int (*f)(int;",
        "void f() { x = g(,); }",
        "int f() { return a + ; }",
    ] {
        parse::<CLanguage>(s, false);
        parse::<CppLanguage>(s, false);
    }
    for s in [
        "template<class T struct Bad {};",
        "auto l = [] { return x + ; };",
        "int y = a > > b;",
    ] {
        parse::<CppLanguage>(s, false);
    }
    for s in [
        "class C { int M() { return 1 } }",
        "class C { void M(int) {} }",
        "class C { void M(int x,) {} }",
        "class C { ~C(int x) {} }",
        "class C { void M() { int = 0; } }",
        "var r = call(1,);",
        "var s = $\"{x\";",
        "var x = F<List<int>>(;",
    ] {
        parse::<CsharpLanguage>(s, false);
    }
    for s in [
        "type T = { value: };",
        "const name;",
        "interface X { p: Map<string, ; }",
        "const f = (a: T) => ;",
    ] {
        parse::<TypescriptLanguage>(s, false);
        parse::<TsxLanguage>(s, false);
    }
}

#[test]
fn nested_disabled_regions_preserve_text_and_resume_at_the_sibling_branch() {
    let source = "#if 0\nbad !?\n#if N\n{\n#else\n@\n#endif\n#else\nint n = 1;\n#endif";
    let c = parse::<CLanguage>(source, true);
    let cpp = parse::<CppLanguage>(source, true);
    assert_eq!(texts::<c::Variable>(&c), ["n"]);
    assert_eq!(texts::<cpp::Variable>(&cpp), ["n"]);
    assert_eq!(texts::<c::IgnoredConditional>(&c).len(), 1);
    assert_eq!(texts::<cpp::IgnoredConditional>(&cpp).len(), 1);
    let source = source
        .replace("#if 0", "#if false")
        .replace("int n = 1;", "class C {}");
    let nodes = parse::<CsharpLanguage>(&source, true);
    assert_eq!(texts::<cs::SkippedCondition>(&nodes).len(), 1);
    assert_eq!(texts::<cs::ClassDecl>(&nodes), ["class C {}"]);
    parse::<CsharpLanguage>("#if false\nunclosed conditional", false);
    parse::<CLanguage>("#if 0\nunclosed conditional", false);
}

#[test]
fn cpp_member_pointers_and_chained_macro_calls_keep_their_operands() {
    let nodes = parse::<CppLanguage>(
        r#"
        int (C::*method)(double) const = &C::value;
        TEST(Calculation, Valid) {
            EXPECT_EQ(1, obj.value()) << "unexpected value";
            ASSERT_TRUE(ok);
        }
    "#,
        true,
    );
    assert_eq!(texts::<cpp::MemberPointer>(&nodes), ["C::"]);
    assert_eq!(texts::<cpp::MacroInvocation>(&nodes), ["ASSERT_TRUE(ok);"]);
    assert_eq!(
        texts::<cpp::CallExpr>(&nodes),
        ["EXPECT_EQ(1, obj.value())", "obj.value()"]
    );
    assert_eq!(texts::<cpp::ShiftExpr>(&nodes).len(), 1);
}

#[test]
fn csharp_raw_interpolation_and_nameless_receivers_are_distinct_from_method_parameters() {
    let source = r####"
        file sealed class Service<T>(T model) {
            public string ToJson() => $$"""{"id": {{model.Id}}, "name": "{{model.Name}}"}""";
        }
        static class Extensions {
            extension<T>(IEnumerable<T>) { public static bool Ok() => true; }
        }
        public union Result<T>(T, Exception);
    "####;
    let nodes = parse::<CsharpLanguage>(source, true);
    assert_eq!(
        texts::<cs::RawHole>(&nodes),
        ["{{model.Id}}", "{{model.Name}}"]
    );
    assert_eq!(texts::<cs::MemberExpr>(&nodes), ["model.Id", "model.Name"]);
    assert_eq!(texts::<cs::ExtensionReceiver>(&nodes), ["IEnumerable<T>"]);
    assert_eq!(texts::<cs::UnionCases>(&nodes), ["(T, Exception)"]);
    assert_eq!(texts::<cs::Parameter>(&nodes), ["T model"]);
    parse::<CsharpLanguage>(r####"var s = $$"""{{x + }}""";"####, false);
}

#[test]
fn raw_interpolation_uses_the_dollar_count_and_innermost_quote_delimiter() {
    let source = r####"
        var x = $$$"""{{text}} {{{user.Name}}} {{{call(p, q), -12:0.00}}}""";
        var y = $"""left { $$""""inner """ {{z}} """" } right""";
    "####;
    let nodes = parse::<CsharpLanguage>(source, true);
    let values: Vec<_> = nodes
        .iter()
        .cloned()
        .filter_map(cs::RawHole::cast)
        .map(|hole| {
            hole.value()
                .unwrap()
                .syntax()
                .text(cs::static_token_text)
                .trim()
                .to_owned()
        })
        .collect();
    assert_eq!(
        values,
        [
            "user.Name",
            "call(p, q)",
            r####"$$""""inner """ {{z}} """""####,
            "z"
        ]
    );
    let width = 320;
    let wide = format!(
        r####"var s = {}"""{}item.Id{}""";"####,
        "$".repeat(width),
        "{".repeat(width),
        "}".repeat(width)
    );
    let nodes = parse::<CsharpLanguage>(&wide, true);
    assert_eq!(texts::<cs::MemberExpr>(&nodes), ["item.Id"]);
    for bad in [
        r####"var s = $$$"""{{{x + }}}""";"####,
        r####"var s = $$$"""{{{x}}""";"####,
        r####"var s = $$$"""{{{x} }}""";"####,
        r####"var s = $$$"""{{{{{{x}}}""";"####,
        r####"var s = $$$"""{{{x}}}}}}""";"####,
        r####"var s = $$$"""text}}}""";"####,
        r####"var s = $$"not raw";"####,
    ] {
        parse::<CsharpLanguage>(bad, false);
    }
}

#[test]
fn typescript_annotations_and_initializers_are_independently_addressable() {
    let nodes = parse::<TypescriptLanguage>(
        r#"
        declare const raw: string | number | undefined;
        const id = <T,>(arg: T): (() => T) => () => arg;
        const value: Map<string, number> = create();
    "#,
        true,
    );
    let bindings: Vec<_> = nodes
        .iter()
        .cloned()
        .filter_map(ts::ConstBinding::cast)
        .collect();
    assert_eq!(bindings.len(), 3);
    let ty = bindings[0].annotation().unwrap().value().unwrap();
    assert_eq!(ty.rest().count(), 2);
    assert!(bindings[0].value().is_none());
    assert!(bindings[1].annotation().is_none());
    assert!(bindings[1].value().is_some());
    assert!(bindings[2].annotation().is_some());
    let value = bindings[2].value().unwrap();
    assert_eq!(
        value.syntax().text(ts::static_token_text).trim(),
        "create()"
    );
    let args = nodes.iter().cloned().find_map(ts::TypeArgs::cast).unwrap();
    assert_eq!(
        args.rest()
            .next()
            .unwrap()
            .unwrap()
            .syntax()
            .text(ts::static_token_text)
            .trim(),
        "number"
    );
}

#[test]
fn tsx_tags_expose_both_names_attributes_and_children() {
    let source = "const v = <UI.Card<T> {...props} icon=<Photo />><Row/>{title}</UI . Card>;";
    let nodes = parse::<TsxLanguage>(source, true);
    let pair = nodes.iter().cloned().find_map(tsx::JsxTag::cast).unwrap();
    let content = pair.content().unwrap();
    assert_eq!(
        pair.name().unwrap().syntax().text(tsx::static_token_text),
        "UI.Card"
    );
    assert_eq!(
        content
            .closing()
            .unwrap()
            .syntax()
            .text(tsx::static_token_text),
        "UI . Card"
    );
    assert_eq!(pair.attributes().len(), 2);
    assert_eq!(content.children().unwrap().items().len(), 2);
    let attr = nodes
        .iter()
        .cloned()
        .find_map(tsx::JsxNamedAttribute::cast)
        .unwrap();
    assert!(attr.value().is_some());
    assert_eq!(texts::<tsx::JsxAttributeElement>(&nodes), ["<Photo />"]);
    for bad in ["<p>unescaped > text</p>", "<Row data={}/>", "<A {value}/>"] {
        parse::<TsxLanguage>(bad, false);
    }
}

#[test]
fn returned_pointer_signatures_keep_the_defining_functions_scope() {
    let source = r#"
typedef int T;
int (*get(int T))(int) { T *product; return id; }
int (*other(int x))(int T) { T *ptr; return id; }
static double (*matrix(int n))[4] { return data; }
int (*fp)(int);
T *after;
"#;
    let c = parse::<CLanguage>(source, true);
    let cpp = parse::<CppLanguage>(source, true);
    assert_eq!(texts::<c::IndirectFuncDecl>(&c).len(), 3);
    assert_eq!(texts::<cpp::IndirectFuncDecl>(&cpp).len(), 3);
    assert_eq!(texts::<c::MulExpr>(&c), ["T *product"]);
    assert_eq!(texts::<cpp::MulExpr>(&cpp), ["T *product"]);
    assert_eq!(texts::<c::Variable>(&c), ["ptr", "fp", "after"]);
    assert_eq!(texts::<cpp::Variable>(&cpp), ["ptr", "fp", "after"]);
}

#[test]
fn tsx_does_not_retry_nested_attribute_expressions() {
    let input = format!(
        "const tree = {}<Leaf/>{};",
        "<Box item={".repeat(20),
        "}></Box>".repeat(20)
    );
    let nodes = parse::<TsxLanguage>(&input, true);
    assert_eq!(texts::<tsx::JsxNamedAttribute>(&nodes).len(), 20);
    assert_eq!(texts::<tsx::JsxTag>(&nodes).len(), 21);
}

#[test]
fn declaration_and_call_decisions_can_look_past_256_tokens() {
    let args = (0..160)
        .map(|i| format!("T{i}"))
        .collect::<Vec<_>>()
        .join(",");
    let head = format!("run<{args}>");
    let ts = format!("const result = {head}(value);");
    let cs = format!("var result = {head}(value);");
    let cpp = format!("void f() {{ auto result = {head}(value); }}");
    assert_eq!(
        texts::<ts::InstantiationExpr>(&parse::<TypescriptLanguage>(&ts, true)),
        [head.as_str()]
    );
    assert_eq!(
        texts::<tsx::InstantiationExpr>(&parse::<TsxLanguage>(&ts, true)),
        [head.as_str()]
    );
    assert_eq!(
        texts::<cs::InstantiationExpr>(&parse::<CsharpLanguage>(&cs, true)),
        [head.as_str()]
    );
    assert_eq!(
        texts::<cpp::InstantiationExpr>(&parse::<CppLanguage>(&cpp, true)),
        [head.as_str()]
    );

    let params = (0..160)
        .map(|i| format!("int p{i}"))
        .collect::<Vec<_>>()
        .join(",");
    let nodes = parse::<CLanguage>(&format!("void f({params}) {{ return; }}"), true);
    let function = nodes.into_iter().find_map(c::FuncDecl::cast).unwrap();
    assert_eq!(function.param_nodes().len(), 160);
}
