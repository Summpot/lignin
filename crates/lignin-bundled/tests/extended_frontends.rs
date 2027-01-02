//! Syntax and ambiguity tests shared by related frontends.
use lignin_base::{TextRange, TextSize};
use lignin_bundled::{source_extension, workspace};
use lignin_db::{RootKind, VfsPath};
use lignin_lang_agda::AgdaLanguage;
use lignin_lang_bash::{BashLanguage, ast as bash};
use lignin_lang_c::{CLanguage, ast as c, parse_c_written};
use lignin_lang_cpp::{CppLanguage, ast as cpp, parse_cpp_written};
use lignin_lang_csharp::{CsharpLanguage, ast as cs};
use lignin_lang_embedded_template::{EmbeddedTemplateLanguage, ast as embedded_template};
use lignin_lang_fluent::FluentLanguage;
use lignin_lang_haskell::HaskellLanguage;
use lignin_lang_jsdoc::{JsdocLanguage, ast as jsdoc};
use lignin_lang_julia::{JuliaLanguage, ast as julia};
use lignin_lang_ocaml::OcamlLanguage;
use lignin_lang_php::{PhpLanguage, ast as php};
use lignin_lang_ql::{QlLanguage, ast as ql};
use lignin_lang_ql_dbscheme::{QlDbschemeLanguage, ast as ql_dbscheme};
use lignin_lang_regex::{RegexLanguage, ast as regex};
use lignin_lang_ruby::{RubyLanguage, ast as ruby};
use lignin_lang_scala::ScalaLanguage;
use lignin_lang_tsx::{TsxLanguage, ast as tsx};
use lignin_lang_typescript::{TypescriptLanguage, ast as ts};
use lignin_lang_verilog::VerilogLanguage;
use lignin_std::{
    AstNode, StaticSyntaxLanguage,
    traits::{CallExpr, FunctionDecl, MemberAccess, SymbolDecl},
};
use lignin_syntax::{LigninFileTree, SyntaxNode};

fn parse<L: StaticSyntaxLanguage>(source: &str, valid: bool) -> Vec<SyntaxNode> {
    check_tree::<L>(source, L::parse_file(source, None), valid)
}

fn check_tree<L: StaticSyntaxLanguage>(
    source: &str,
    tree: LigninFileTree,
    valid: bool,
) -> Vec<SyntaxNode> {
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
        (
            ws.language::<BashLanguage>(),
            &[
                "sh",
                "bash",
                "bashrc",
                "bash_profile",
                "bash_aliases",
                "ebuild",
                "eclass",
            ],
        ),
        (
            ws.language::<RubyLanguage>(),
            &["rb", "rbw", "rake", "gemspec", "ru"],
        ),
        (
            ws.language::<PhpLanguage>(),
            &[
                "php", "phtml", "php3", "php4", "php5", "php7", "php8", "phps",
            ],
        ),
        (ws.language::<JuliaLanguage>(), &["jl"]),
        (ws.language::<RegexLanguage>(), &["regex", "regexp"]),
        (ws.language::<JsdocLanguage>(), &["jsdoc"]),
        (
            ws.language::<EmbeddedTemplateLanguage>(),
            &["erb", "ejs", "etlua"],
        ),
        (ws.language::<QlLanguage>(), &["ql", "qll"]),
        (ws.language::<QlDbschemeLanguage>(), &["dbscheme"]),
        (ws.language::<OcamlLanguage>(), &["ml", "mli"]),
        (ws.language::<ScalaLanguage>(), &["scala", "sc", "sbt"]),
        (ws.language::<HaskellLanguage>(), &["hs", "hs-boot", "hsc"]),
        (ws.language::<VerilogLanguage>(), &["v", "vh", "sv", "svh"]),
        (ws.language::<AgdaLanguage>(), &["agda", "lagda"]),
        (ws.language::<FluentLanguage>(), &["ftl"]),
    ] {
        for ext in extensions {
            assert_eq!(ws.languages().by_extension(ext), Some(id.unwrap()), "{ext}");
        }
    }
}

#[test]
fn conventional_script_names_select_only_their_own_frontends() {
    use std::path::Path;
    let ws = workspace();
    let for_path = |file: &str| {
        source_extension(Path::new(file)).and_then(|ext| ws.languages().by_extension(ext))
    };
    for name in [".bashrc", "home/.bash_profile", ".bash_aliases"] {
        assert_eq!(for_path(name), ws.language::<BashLanguage>());
    }
    for name in ["Gemfile", "src/Rakefile"] {
        assert_eq!(for_path(name), ws.language::<RubyLanguage>());
    }
    assert_eq!(for_path("Gemfile.lock"), None);
    assert_eq!(for_path("Makefile"), None);
    assert_eq!(for_path(".profile"), None);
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
fn c_family_annotations_preserve_parameter_types_names_and_following_functions() {
    let src = concat!(
        "#define OUT\r\ntypedef int D;\r\n",
        "typedef void (*fn_t)(IN const A *first, IN OUT void *data, OUT D *result);\r\n",
        "struct S { DATA_ALIGN UINT8 bytes[1]; };\r\n",
        "// 接收\r\nEXPORT BOOL Recv(__in HANDLE handle, __out_opt D *packet,\r\n",
        "    __in UINT64 seed\r\n#ifdef __cplusplus\r\n    = 0\r\n#endif\r\n);\r\n",
        "static INLINE int next(float *HWY_RESTRICT dst, D IN, D *OUT, D *ptr OPTIONAL,\r\n",
        "    IN D value OPTIONAL, const D other OPTIONAL, D *PTR OPTIONAL, D OPTIONAL) {\r\n",
        "    const wchar_t label[] = DEVICE_NAME VERSION_LSTR;\r\n",
        "    use((const char*)&ptr);\r\n",
        "    return (UINT64)(ULONG_PTR)dst;\r\n}\r\n"
    );
    macro_rules! check {
        ($lang:ty, $ast:ident) => {{
            let nodes = parse::<$lang>(src, true);
            let text = $ast::static_token_text;
            let functions: Vec<_> = nodes
                .iter()
                .cloned()
                .filter_map($ast::FuncDecl::cast)
                .collect();
            assert_eq!(functions.len(), 2);
            for (func, name) in functions.iter().zip(["Recv", "next"]) {
                let token = func.name().unwrap();
                assert_eq!(token.text(text), name);
                assert_eq!(
                    token.token_text_range(text).start.0 as usize,
                    src.find(name).unwrap()
                );
            }
            let decl = functions[0].syntax().trimmed_range(text).unwrap();
            assert_eq!(
                decl.slice_str(src),
                &src[src.find("EXPORT").unwrap()..src.find(");\r\nstatic").unwrap() + 2]
            );
            assert_eq!(texts::<$ast::Variable>(&nodes), ["bytes", "label"]);
            let params: Vec<_> = nodes
                .iter()
                .cloned()
                .filter_map($ast::Parameter::cast)
                .collect();
            assert_eq!(params.len(), 14);
            for (p, (ty, name)) in params.iter().zip([
                ("const A", "first"),
                ("void", "data"),
                ("D", "result"),
                ("HANDLE", "handle"),
                ("D", "packet"),
                ("UINT64", "seed"),
                ("float", "dst"),
                ("D", "IN"),
                ("D", "OUT"),
                ("D", "ptr"),
                ("D", "value"),
                ("const D", "other"),
                ("D", "PTR"),
                ("D", "OPTIONAL"),
            ]) {
                assert_eq!(p.field_type().unwrap().syntax().text(text).trim(), ty);
                assert_eq!(p.name().unwrap().text(text), name);
            }
            assert_eq!(params[5].default().unwrap().syntax().text(text).trim(), "0");
            assert_eq!(
                texts::<$ast::CastExpr>(&nodes),
                [
                    "(const char*)&ptr",
                    "(UINT64)(ULONG_PTR)dst",
                    "(ULONG_PTR)dst"
                ]
            );
        }};
    }
    check!(CLanguage, c);
    check!(CppLanguage, cpp);
    parse::<CLanguage>("int f(int value = 0);", false);
    parse::<CppLanguage>("int f(int value = 0);", true);
}

#[test]
fn c_family_recovers_at_independent_declarations() {
    for bad in [
        "typedef void (*fn_t)(OUT D @bad);",
        "typedef void (*fn_t)(int));",
        "int bad = ?;",
        "void bad(",
        "void bad(int n",
        "void bad( {",
        "void bad() { call(?, nested(1, 2)); }",
        "struct S { int @bad; };",
    ] {
        let src = format!("int before(void);\n{bad}\nint after(void) {{ return 2; }}");
        macro_rules! check {
            ($lang:ty, $ast:ident) => {{
                let nodes = parse::<$lang>(&src, false);
                let root = $ast::TranslationUnit::cast(nodes[0].clone()).unwrap();
                let last = root.items().last().unwrap().unwrap();
                let f = $ast::FuncDecl::cast(last.syntax().clone()).expect("following function");
                assert!(!f.is_incomplete(), "{bad}");
                let name = f.name().unwrap();
                assert_eq!(name.text($ast::static_token_text), "after");
                assert_eq!(
                    name.token_text_range($ast::static_token_text).start.0 as usize,
                    src.find("after").unwrap()
                );
            }};
        }
        check!(CLanguage, c);
        check!(CppLanguage, cpp);
    }
    let nested = "namespace N { struct S { int bad = ?; int method() { return 1; } }; }";
    let nodes = parse::<CppLanguage>(nested, false);
    assert_eq!(
        texts::<cpp::FuncDecl>(&nodes),
        ["int method() { return 1; }"]
    );
    parse::<CppLanguage>("Widget w({ Foo(1), Foo(2) });", true);
    let multiline = "int apply(\nint callback(int),\nint value\n) { return callback(value); }";
    parse::<CLanguage>(multiline, true);
    parse::<CppLanguage>(multiline, true);
}

#[test]
fn c_family_written_view_parses_nested_disabled_code_at_original_offsets() {
    let src = concat!(
        "/* #if 0 */\r\n# if  0 // 关闭\r\n",
        "int hidden(int i) { return i; }\r\n",
        "#if 0\r\nint inner(void);\r\n#endif\r\n",
        "#else\r\nint visible(void) { return 1; }\r\n#endif\r\n",
        "void run(void) {\r\n#if 0\r\nhidden(2);\r\n#endif\r\n}\r\n",
    );
    macro_rules! check {
        ($lang:ty, $ast:ident, $written:ident) => {{
            let normal = parse::<$lang>(src, true);
            assert_eq!(texts::<$ast::FuncDecl>(&normal).len(), 2);
            assert!(texts::<$ast::CallExpr>(&normal).is_empty());
            let nodes = check_tree::<$lang>(src, $written(src), true);
            assert!(texts::<$ast::DisabledRegion>(&nodes).is_empty());
            assert_eq!(texts::<$ast::CallExpr>(&nodes), ["hidden(2)"]);
            let functions: Vec<_> = nodes
                .iter()
                .cloned()
                .filter_map($ast::FuncDecl::cast)
                .collect();
            assert_eq!(functions.len(), 4);
            let hidden = functions[0]
                .syntax()
                .trimmed_range($ast::static_token_text)
                .unwrap();
            assert_eq!(hidden.slice_str(src), "int hidden(int i) { return i; }");
            let edited = src.replace("return i;", "/* edit */ return i;");
            let nodes = check_tree::<$lang>(&edited, $written(&edited), true);
            let changed: Vec<_> = nodes
                .iter()
                .cloned()
                .filter_map($ast::FuncDecl::cast)
                .zip(&functions)
                .filter_map(|(new, old)| {
                    let text = $ast::static_token_text;
                    let before = old.syntax().trimmed_range(text).unwrap().slice_str(src);
                    let after = new.syntax().trimmed_range(text).unwrap().slice_str(&edited);
                    (before != after).then_some(after)
                })
                .collect();
            assert_eq!(changed, ["int hidden(int i) { /* edit */ return i; }"]);
            for (f, name) in functions.iter().zip(["hidden", "inner", "visible", "run"]) {
                let token = f.name().unwrap();
                assert_eq!(token.text($ast::static_token_text), name);
                assert_eq!(
                    token.token_text_range($ast::static_token_text).start.0 as usize,
                    src.find(name).unwrap()
                );
            }
            let bad = "#if 0\n@;\n#endif\nint after(void);";
            parse::<$lang>(bad, true);
            let nodes = check_tree::<$lang>(bad, $written(bad), false);
            assert_eq!(texts::<$ast::FuncDecl>(&nodes), ["int after(void);"]);
        }};
    }
    check!(CLanguage, c, parse_c_written);
    check!(CppLanguage, cpp, parse_cpp_written);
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
    check::<BashLanguage>(
        "run.sh",
        "run() { echo \"$name\"; }\nrun\n",
        "$name",
        "${name:-$(whoami)}",
    );
    check::<RubyLanguage>(
        "view.rb",
        "def view(user)\n  \"Hello #{user.name}\"\nend\n",
        "user.name",
        "user&.display_name",
    );
    check::<PhpLanguage>(
        "card.phtml",
        "<b><?= $name ?></b><?php echo 1; ?>",
        "$name",
        "$user?->name ?? 'guest'",
    );
    check::<JuliaLanguage>(
        "plot.jl",
        "y = sin(x)\nz = y + 1",
        "sin(x)",
        "sin.(x[1:end])",
    );
    check::<RegexLanguage>(
        "id.regex",
        r"^(?<id>[a-z]+)|\d+$",
        "[a-z]",
        r"[\p{Letter}_]",
    );
    check::<JsdocLanguage>(
        "doc.jsdoc",
        "/** @param {number} x\n * @returns {number} */",
        "{number} x",
        "{{x: number}} point",
    );
    check::<EmbeddedTemplateLanguage>(
        "view.erb",
        "<b><%= name %></b>",
        "name",
        "user.display_name",
    );
    check::<QlLanguage>(
        "file.ql",
        "from File f select f",
        "select f",
        "where f.getName() = \"app\" select f",
    );
    check::<QlDbschemeLanguage>(
        "db.dbscheme",
        "items(int id: @item);\n@asset = @item | @page;",
        "int id",
        "unique int id",
    );
    check::<OcamlLanguage>("calc.ml", "let double x = x + x\n", "x + x", "2 * x");
    check::<ScalaLanguage>("Demo.scala", "object Demo { val x = 1 }", "1", "Some(1)");
    check::<HaskellLanguage>("Main.hs", "main = do\n  print 1\n", "1", "(1 + 2)");
    check::<VerilogLanguage>(
        "top.sv",
        "module top; assign y = a; endmodule",
        "a;",
        "a & b;",
    );
    check::<AgdaLanguage>(
        "Demo.agda",
        "id : Set → Set\nid x = x\n",
        "Set → Set",
        "∀ {A : Set} → A → A",
    );
    check::<FluentLanguage>("app.ftl", "hello = Hello!\n", "Hello", "Hello, { $name }");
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
    let invocation = nodes
        .iter()
        .cloned()
        .find_map(cpp::MacroInvocation::cast)
        .unwrap();
    assert_eq!(
        invocation.name().unwrap().text(cpp::static_token_text),
        "ASSERT_TRUE"
    );
    assert_eq!(
        invocation
            .arguments()
            .unwrap()
            .syntax()
            .text(cpp::static_token_text),
        "(ok)"
    );
    assert_eq!(
        texts::<cpp::CallExpr>(&nodes),
        ["EXPECT_EQ(1, obj.value())", "obj.value()"]
    );
    assert_eq!(texts::<cpp::ShiftExpr>(&nodes).len(), 1);
    let nodes = parse::<CppLanguage>(
        "BEGIN_NS(test)\nUINT32 value;\nvoid f() { call(1); }\nEND_NS\n",
        true,
    );
    let names: Vec<_> = nodes
        .iter()
        .cloned()
        .filter_map(cpp::MacroLine::cast)
        .map(|m| m.name().unwrap().text(cpp::static_token_text).to_owned())
        .collect();
    assert_eq!(names, ["BEGIN_NS", "END_NS"]);
    assert_eq!(texts::<cpp::Variable>(&nodes), ["value"]);
    assert_eq!(texts::<cpp::CallExpr>(&nodes), ["call(1)"]);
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

fn first<T: AstNode>(nodes: &[SyntaxNode]) -> T {
    nodes
        .iter()
        .cloned()
        .find_map(T::cast)
        .unwrap_or_else(|| panic!("missing {}", std::any::type_name::<T>()))
}

#[test]
fn bash_words_keep_nested_expansions_pipelines_and_heredocs_separate() {
    let source = r#"greet() {
  local name=${1:-guest}
  echo "$(printf "%s" "$name")" | tr a-z A-Z
  echo $((i + 2 * n))
}
cat <<-'END'
	hello $USER
	END
"#;
    let nodes = parse::<BashLanguage>(source, true);
    let func = first::<bash::FuncDecl>(&nodes);
    assert_eq!(func.name().unwrap().text(bash::static_token_text), "greet");
    assert!(func.body_node().is_some());
    assert_eq!(texts::<bash::Expansion>(&nodes), ["${1:-guest}"]);
    let sub = first::<bash::CommandSubstitution>(&nodes);
    assert_eq!(sub.stmts().len(), 1);
    assert_eq!(texts::<bash::SimpleExpansion>(&nodes), ["$name"]);
    assert_eq!(texts::<bash::MulExpr>(&nodes), ["2 * n"]);
    let bash::Documents::DocBody(doc) = first::<bash::Heredoc>(&nodes).body().unwrap() else {
        panic!("expected a single document");
    };
    assert_eq!(doc.close().unwrap().text(bash::static_token_text), "END");
    assert_eq!(doc.lines().len(), 2);
    parse::<BashLanguage>("cat <<END\nhello\nend\n", false);
}

#[test]
fn bash_reads_paired_heredocs_in_order_and_preserves_comments_between_items() {
    let source = r#"args=(a # first
  b)
case "${arg:-"x}y"}" in
  x) echo x ;; # keep this
  *) echo z ;;
esac
cat <<FIRST 3<<-'SECOND' # input
a
FIRST
	b
	SECOND
"#;
    let nodes = parse::<BashLanguage>(source, true);
    let array = first::<bash::Array>(&nodes);
    let mut items = array.items().map(Result::unwrap);
    assert!(matches!(items.next(), Some(bash::ArrayItem::Word(_))));
    assert!(matches!(items.next(), Some(bash::ArrayItem::Comment(_))));
    assert!(matches!(items.next(), Some(bash::ArrayItem::Word(_))));
    assert!(items.next().is_none());
    let cases = first::<bash::CaseStmt>(&nodes);
    let mut clauses = cases.cases().map(Result::unwrap);
    assert!(matches!(
        clauses.next(),
        Some(bash::CaseItem::CaseClause(_))
    ));
    assert!(matches!(clauses.next(), Some(bash::CaseItem::Comment(_))));
    assert!(matches!(
        clauses.next(),
        Some(bash::CaseItem::CaseClause(_))
    ));
    assert!(clauses.next().is_none());
    assert_eq!(texts::<bash::Expansion>(&nodes), [r#"${arg:-"x}y"}"#]);
    let bash::Documents::PairedDocs(pair) = first::<bash::Heredoc>(&nodes).body().unwrap() else {
        panic!("expected two document bodies");
    };
    let close = |doc: bash::DocBody| {
        doc.close()
            .unwrap()
            .text(bash::static_token_text)
            .to_owned()
    };
    assert_eq!(close(pair.left().unwrap()), "FIRST");
    assert_eq!(close(pair.right().unwrap()), "SECOND");
    parse::<BashLanguage>("cat <<A <<B\nfoo\nB\nbar\nA\n", false);
}

#[test]
fn bash_continued_lines_stay_inside_backticks_and_ansi_quotes() {
    let source = r#"url=`fetch \
  | trim`
echo "`fetch \
  | trim`" $'one\
two'"#;
    let nodes = parse::<BashLanguage>(source, true);
    assert_eq!(texts::<bash::Pipeline>(&nodes).len(), 2);
    assert_eq!(first::<bash::StringExpr>(&nodes).parts().len(), 1);
    parse::<BashLanguage>("url=`fetch", false);
}

#[test]
fn ruby_blocks_and_interpolations_keep_their_own_statements() {
    let src = r##"module Shop
  class Cart
    def names(items, prefix)
      items.map { |item| "#{prefix}: #{item.name}" }
    end
  end
end"##;
    let nodes = parse::<RubyLanguage>(src, true);
    assert_eq!(texts::<ruby::BraceBlock>(&nodes).len(), 1);
    assert_eq!(
        texts::<ruby::MemberExpr>(&nodes),
        ["items.map", "item.name"]
    );
    assert_eq!(first::<ruby::Interpolation>(&nodes).stmts().len(), 1);
    assert_eq!(first::<ruby::StringExpr>(&nodes).parts().len(), 3);
    let docs = parse::<RubyLanguage>("puts <<-ONE.size, <<-TWO.size\none\nONE\ntwo\nTWO\n", true);
    let closes: Vec<_> = docs
        .iter()
        .cloned()
        .filter_map(ruby::DocBody::cast)
        .map(|doc| {
            doc.close()
                .unwrap()
                .text(ruby::static_token_text)
                .to_owned()
        })
        .collect();
    assert_eq!(closes, ["ONE", "TWO"]);
}

#[test]
fn ruby_receivers_and_namespace_calls_do_not_shift_declaration_fields() {
    let source = "class store()::Cart < Base\n  def self.total(x) = x + 1\nend";
    let nodes = parse::<RubyLanguage>(source, true);
    let class = first::<ruby::ClassDecl>(&nodes);
    assert_eq!(
        class
            .base()
            .unwrap()
            .name()
            .unwrap()
            .text(ruby::static_token_text),
        "store"
    );
    assert_eq!(class.name().unwrap().text(ruby::static_token_text), "Cart");
    assert_eq!(class.body().unwrap().stmts().len(), 1);
    let method = first::<ruby::MethodDecl>(&nodes);
    let receiver = method.receiver().unwrap();
    assert_eq!(
        receiver.name().unwrap().text(ruby::static_token_text),
        "self"
    );
    assert_eq!(method.name_text().unwrap(), "total");
    assert_eq!(method.param_nodes().len(), 1);
    let ruby::MethodDeclBody::EndlessBody(body) = method.body().unwrap() else {
        panic!("expected an endless method");
    };
    assert_eq!(
        body.expr()
            .unwrap()
            .syntax()
            .text(ruby::static_token_text)
            .trim(),
        "x + 1"
    );
}

#[test]
fn php_switches_between_html_interpolation_and_declarations() {
    let src = r#"<p><?= $user?->name ?? "guest" ?></p>
<?php function greet(string $name): string { return "Hello {$name}"; }"#;
    let nodes = parse::<PhpLanguage>(src, true);
    let root = first::<php::Program>(&nodes);
    assert_eq!(root.open().unwrap().text(php::static_token_text), "<?=");
    assert_eq!(root.statements().len(), 3);
    assert_eq!(texts::<php::InlineHtml>(&nodes), ["<p>", "</p>"]);
    assert_eq!(texts::<php::MemberExpr>(&nodes), ["$user?->name"]);
    let expr = first::<php::Interpolation>(&nodes).value().unwrap();
    assert_eq!(expr.syntax().text(php::static_token_text), "$name");
    let nodes = parse::<PhpLanguage>("<?php echo <<<'DOC'\nhello\nDOC;", true);
    let doc = first::<php::Heredoc>(&nodes);
    assert_eq!(doc.lines().len(), 1);
    assert_eq!(doc.close().unwrap().text(php::static_token_text), "DOC");
    parse::<PhpLanguage>("<?php echo <<<DOC\nhello\ndoc;", false);
}

#[test]
fn php_named_arguments_match_arms_and_switch_cases_own_their_values() {
    let src = "<?php f(match: 42, limit: 3); $v = match ($x) { 1, 2 => 'a', default => 'b' };
        switch ($x) { case 1: echo $v; break; default: break; }";
    let nodes = parse::<PhpLanguage>(src, true);
    let arg = first::<php::Argument>(&nodes);
    assert_eq!(
        arg.label()
            .unwrap()
            .name()
            .unwrap()
            .text(php::static_token_text),
        "match"
    );
    assert_eq!(
        arg.value()
            .unwrap()
            .syntax()
            .text(php::static_token_text)
            .trim(),
        "42"
    );
    let patterns = first::<php::MatchPatterns>(&nodes);
    assert_eq!(patterns.rest().count(), 1);
    let arms: Vec<_> = first::<php::MatchExpr>(&nodes)
        .arms()
        .map(|arm| {
            arm.unwrap()
                .result()
                .unwrap()
                .syntax()
                .text(php::static_token_text)
                .trim()
                .to_owned()
        })
        .collect();
    assert_eq!(arms, ["'a'", "'b'"]);
    assert_eq!(first::<php::CaseClause>(&nodes).stmts().len(), 2);
}

#[test]
fn julia_short_and_long_methods_have_distinct_bodies() {
    let src = r#"module Stats
twice(x::T) where {T <: Number} = 2x
function format(a, b)
    values = [twice(i) for i in a:b]
    return "count = $(length(values))"
end
end"#;
    let nodes = parse::<JuliaLanguage>(src, true);
    assert_eq!(texts::<julia::ShortBody>(&nodes), ["2x"]);
    assert_eq!(texts::<julia::CoefficientExpr>(&nodes), ["2x"]);
    assert_eq!(texts::<julia::Generator>(&nodes), ["for i in a:b"]);
    assert_eq!(
        texts::<julia::CallExpr>(&nodes),
        ["twice(i)", "length(values)"]
    );
    assert_eq!(first::<julia::FuncDecl>(&nodes).param_nodes().len(), 2);
}

#[test]
fn julia_string_macros_keep_dollars_literal_and_capture_flags() {
    let src = r#"s = "Here is a \
    long string"
pattern = r"^\d+$"im
path = raw"$HOME/data""#;
    let nodes = parse::<JuliaLanguage>(src, true);
    let tail = first::<julia::StringMacroTail>(&nodes);
    assert_eq!(tail.flags().unwrap().text(julia::static_token_text), "im");
    assert_eq!(texts::<julia::StringMacro>(&nodes).len(), 2);
    assert!(texts::<julia::Substitution>(&nodes).is_empty());
}

#[test]
fn regex_classes_quantifiers_and_group_names_have_typed_fields() {
    let source = r"^(?<word>[^0-9_]{2,5}?)\s+\k<word>(?!\w)$";
    let nodes = parse::<RegexLanguage>(source, true);
    let group = first::<regex::NamedGroup>(&nodes);
    assert_eq!(group.name().unwrap().text(regex::static_token_text), "word");
    assert_eq!(group.body().unwrap().first().unwrap().items().len(), 1);
    let class = first::<regex::CharacterClass>(&nodes);
    assert!(class.negated().is_some());
    assert_eq!(class.items().len(), 2);
    assert_eq!(texts::<regex::ClassRange>(&nodes), ["0-9"]);
    assert_eq!(texts::<regex::NamedReference>(&nodes), [r"\k<word>"]);
    assert!(first::<regex::Quantifier>(&nodes).lazy().is_some());
    assert_eq!(texts::<regex::Lookaround>(&nodes), [r"(?!\w)"]);
}

#[test]
fn jsdoc_keeps_parameter_names_record_types_and_links() {
    let src = "/** See {@link User}.\n * @param {{x: number}} point - Origin\n * @param {string} [name='a']\n * @returns {number}\n */";
    let nodes = parse::<JsdocLanguage>(src, true);
    let comment = first::<jsdoc::Comment>(&nodes);
    assert_eq!(comment.tags().len(), 3);
    assert_eq!(texts::<jsdoc::InlineTag>(&nodes), ["{@link User}"]);
    let params: Vec<_> = nodes
        .iter()
        .cloned()
        .filter_map(jsdoc::ParamTag::cast)
        .map(|tag| {
            tag.parameter()
                .unwrap()
                .syntax()
                .text(jsdoc::static_token_text)
                .trim()
                .to_owned()
        })
        .collect();
    assert_eq!(params, ["point", "[name='a']"]);
    assert_eq!(texts::<jsdoc::RecordType>(&nodes), ["{x: number}"]);
    let result = first::<jsdoc::TypeTag>(&nodes);
    assert_eq!(
        result.tag().unwrap().text(jsdoc::static_token_text),
        "@returns"
    );
    assert_eq!(
        result
            .field_type()
            .unwrap()
            .syntax()
            .text(jsdoc::static_token_text)
            .trim(),
        "{number}"
    );
}

#[test]
fn jsdoc_optional_parameters_can_default_to_nested_objects() {
    let src = "/** @param {Object} [options={items: [1, 2], extra: {}}] - Settings */";
    let nodes = parse::<JsdocLanguage>(src, true);
    assert_eq!(texts::<jsdoc::Object>(&nodes).len(), 2);
    assert_eq!(texts::<jsdoc::Array>(&nodes), ["[1, 2]"]);
    let first_property = first::<jsdoc::Property>(&nodes);
    assert_eq!(
        first_property
            .name()
            .unwrap()
            .text(jsdoc::static_token_text),
        "items"
    );
    parse::<JsdocLanguage>("/** @param {Object} [options={a:}] */", false);
}

#[test]
fn embedded_templates_expose_trim_markers_without_parsing_the_host() {
    let src = "<div><% if user %><%= user.name -%><% end %></div><%# note %>";
    let nodes = parse::<EmbeddedTemplateLanguage>(src, true);
    let output = first::<embedded_template::OutputDirective>(&nodes);
    assert_eq!(
        output
            .open()
            .unwrap()
            .text(embedded_template::static_token_text),
        "<%="
    );
    assert_eq!(
        output
            .close()
            .unwrap()
            .text(embedded_template::static_token_text),
        "-%>"
    );
    assert_eq!(
        output
            .code()
            .unwrap()
            .syntax()
            .text(embedded_template::static_token_text),
        " user.name "
    );
    assert_eq!(texts::<embedded_template::Comment>(&nodes), ["note"]);
    assert_eq!(
        texts::<embedded_template::Content>(&nodes),
        ["<div>", "</div>"]
    );
    let escaped = parse::<EmbeddedTemplateLanguage>("<%%= raw %>", true);
    assert!(texts::<embedded_template::OutputDirective>(&escaped).is_empty());
}

#[test]
fn codeql_separates_predicate_calls_aggregates_and_ranges() {
    let src = r#"import javascript
predicate positive(int count) { count > 0 }
from int i where i in [1..10] and positive(i)
select i, count(int x | positive(x) | x) as total"#;
    let nodes = parse::<QlLanguage>(src, true);
    assert_eq!(first::<ql::PredicateDecl>(&nodes).param_nodes().len(), 1);
    assert_eq!(
        texts::<ql::CallExpr>(&nodes),
        ["positive(i)", "positive(x)"]
    );
    assert_eq!(texts::<ql::SetExpr>(&nodes), ["[1..10]"]);
    let select = first::<ql::SelectStmt>(&nodes);
    assert_eq!(select.columns().unwrap().rest().len(), 1);
    assert_eq!(
        first::<ql::AggregateExpr>(&nodes)
            .name()
            .unwrap()
            .text(ql::static_token_text),
        "count"
    );
}

#[test]
fn database_schemas_expose_column_constraints_unions_and_cases() {
    let src = "items(unique int id: @item, varchar(20) label: string ref);\n\
               @file = @source | @header;\n\
               case @item.kind of 0 = @file | 1 = @folder;";
    let nodes = parse::<QlDbschemeLanguage>(src, true);
    let table = first::<ql_dbscheme::Table>(&nodes);
    assert!(table.first().unwrap().unique().is_some());
    let label = table.rest().next().unwrap().unwrap();
    assert!(label.reference().is_some());
    assert_eq!(
        label.name().unwrap().text(ql_dbscheme::static_token_text),
        "label"
    );
    let contextual = parse::<QlDbschemeLanguage>(
        "#keyset[string] strings(varchar(255) string: string ref);",
        true,
    );
    let column = first::<ql_dbscheme::Column>(&contextual);
    assert_eq!(
        column.name().unwrap().text(ql_dbscheme::static_token_text),
        "string"
    );
    assert_eq!(first::<ql_dbscheme::UnionDecl>(&nodes).rest().len(), 1);
    assert_eq!(
        texts::<ql_dbscheme::Branch>(&nodes),
        ["0 = @file", "1 = @folder"]
    );
}

#[test]
fn script_function_traits_keep_method_names_and_parameter_lists() {
    fn check<F: FunctionDecl>(f: F, name: &str, arity: usize) {
        assert_eq!(f.name_text().unwrap(), name);
        assert_eq!(f.param_nodes().len(), arity, "{name}");
        assert!(f.body_node().is_some(), "{name}");
    }
    let ruby = parse::<RubyLanguage>(
        "def ready?(x)\n  !x.nil? && x.size > 0\nend\ndef run a, b, c\n a.send(b, c)\nend",
        true,
    );
    let mut methods = ruby.iter().cloned().filter_map(ruby::MethodDecl::cast);
    check(methods.next().unwrap(), "ready?", 1);
    check(methods.next().unwrap(), "run", 3);
    let call = first::<ruby::CallExpr>(&ruby);
    let member = ruby::MemberExpr::cast(call.callee_node().unwrap()).unwrap();
    assert_eq!(member.member_name().unwrap(), "send");
    assert_eq!(call.arg_nodes().len(), 2);

    let php = parse::<PhpLanguage>("<?php class C { function match($v) { return $v; } }", true);
    check(first::<php::MethodDecl>(&php), "match", 1);

    let julia = parse::<JuliaLanguage>(
        "function scale(x::T, y::T) where T\n x * y\nend\nupdate!(x) = x .+= 1",
        true,
    );
    check(first::<julia::FuncDecl>(&julia), "scale", 2);
    check(first::<julia::ShortFuncDecl>(&julia), "update!", 1);
    let ql = parse::<QlLanguage>("predicate valid(int i) { i >= 0 }", true);
    check(first::<ql::PredicateDecl>(&ql), "valid", 1);
}

#[test]
fn julia_index_bounds_broadcast_and_bang_names_have_distinct_operators() {
    let src = "x!=y && return zero(T)\npush!(xs, sin.(a[begin+1:end]))";
    let nodes = parse::<JuliaLanguage>(src, true);
    assert_eq!(texts::<julia::CompareExpr>(&nodes), ["x!=y"]);
    assert_eq!(texts::<julia::MutatingName>(&nodes), ["push!"]);
    assert_eq!(texts::<julia::IndexBound>(&nodes), ["begin", "end"]);
    assert_eq!(
        texts::<julia::BroadcastCall>(&nodes),
        ["sin.(a[begin+1:end])"]
    );
}

#[test]
fn comments_and_documents_preserve_language_boundaries() {
    let nodes = parse::<BashLanguage>("echo x | # pipe\n  sort && # next\n  echo done\n", true);
    assert_eq!(texts::<bash::Comment>(&nodes), ["# pipe", "# next"]);
    parse::<BashLanguage>(";;", false);
    let src = "puts(<<~A, <<~B)\n  hello\nA\n  world\nB\nSTDOUT.write(<<~TEXT).strip\n  Hi\nTEXT";
    assert_eq!(
        texts::<ruby::DocBody>(&parse::<RubyLanguage>(src, true)).len(),
        3
    );
    let nodes = parse::<PhpLanguage>("<?php echo 1 // why? ?>ok<?php // done?", true);
    assert_eq!(texts::<php::InlineHtml>(&nodes), ["ok"]);
    let jsdoc = parse::<JsdocLanguage>("/**/", true);
    assert_eq!(texts::<jsdoc::EmptyComment>(&jsdoc), ["/**/"]);
}

#[test]
fn truncated_scripts_and_fragments_report_diagnostics_losslessly() {
    parse::<BashLanguage>("if [[ -f $1 ]]; then echo \"$(cat \"$1\")\";", false);
    parse::<RubyLanguage>("def greet(x)\n  \"Hi #{x}\"\n", false);
    parse::<PhpLanguage>("<?php function f(int $x) { return $x + ;", false);
    parse::<JuliaLanguage>("struct Point{T}\n    x::T\n", false);
    parse::<RegexLanguage>("(?<word>[a-z]+", false);
    parse::<JsdocLanguage>("/** @type {{x: number} */", false);
    parse::<EmbeddedTemplateLanguage>("<b><%= name", false);
    parse::<QlLanguage>("from int i where i = select i", false);
    parse::<QlDbschemeLanguage>("items(int id: );", false);
    parse::<OcamlLanguage>("let f = function | Some x ->", false);
    parse::<ScalaLanguage>("object A { def f(x: Int) = ", false);
    parse::<HaskellLanguage>("f x = case x of\n  Just a ->", false);
    parse::<VerilogLanguage>(
        "module missing; always_ff @(posedge clk) begin if (en) q <=",
        false,
    );
    parse::<AgdaLanguage>("id : ∀ {A : Set} →", false);
    parse::<FluentLanguage>("items = { $n ->\n   *[other] { $n }", false);
}
