import ast
import json
from pathlib import Path
import sys

if '--uniffi' in sys.argv:
    import lignin_ffi_uniffi as lignin
else:
    import lignin

stub = Path(__file__).resolve().parents[2] / "lignin-ffi-python/lignin.pyi"
schema = ast.parse(stub.read_text(encoding="utf-8-sig"))
for cls in schema.body:
    if isinstance(cls, ast.ClassDef):
        view = getattr(lignin, cls.name)
        for method in cls.body:
            if isinstance(method, ast.FunctionDef):
                assert callable(getattr(view, method.name)), (cls.name, method.name)


def find(node, kind):
    if node.kind() == kind:
        return node
    for i in range(node.slot_count()):
        child = node.child(i)
        if child is not None:
            result = find(child, kind)
            if result is not None:
                return result
    return None


mixed = lignin.Workspace()
for path, text, view in [
    ("config.json", '{"message": "ok", "items": [true, null]}', lignin.JsonDocument),
    ("app.mjs", "export function f(x) { return x?.name; }", lignin.JavascriptProgram),
    ("Demo.java", "class Demo { int half(int n) { return n >> 1; } }", lignin.JavaCompilationUnit),
    ("home.html", '<!doctype html><main><p id="a">Hi &amp; welcome<br></p></main>', lignin.HtmlDocument),
    ("site.css", 'a:hover { color: var(--color, #123); margin: 0 1em }', lignin.CssStylesheet),
    ("main.rs", 'pub fn add<T: Copy>(a: T) -> T { /* nested /* comment */ */ a }', lignin.RustSourceFile),
    ("lib.ts", 'export function id<T extends { value: number }>(x: T): T { return x; }', lignin.TypescriptProgram),
    ("ui.tsx", 'const View = <T,>(x: T) => <UI.Card><Row data={x}/></UI.Card>;', lignin.TsxProgram),
    ("calc.c", 'int sum(int a, int b) { return a + b; }', lignin.CTranslationUnit),
    ("generic.cpp", 'template<typename T> T id(T x) { return x; }', lignin.CppTranslationUnit),
    ("Box.cs", 'public record Box<T>(T Value) where T : class;', lignin.CsharpCompilationUnit),
    (".bashrc", "greet() { printf \"%s\\n\" \"$1\"; }", lignin.BashProgram),
    ("Gemfile", "gem \"rake\", \"~> 13\"", lignin.RubyProgram),
    ("app.php", "<b><?php function total(int $x) { return $x + 1; }", lignin.PhpProgram),
    ("calc.jl", "twice(x::T) where {T <: Number} = 2x", lignin.JuliaSourceFile),
    ("token.regex", "(?<id>[a-z]+)|\\d+", lignin.RegexPattern),
    ("doc.jsdoc", "/** @param {string} name */", lignin.JsdocDocument),
    ("view.erb", "<b><%= name %></b>", lignin.EmbeddedTemplateTemplate),
    ("query.ql", "from File f where f.getName() = \"app.js\" select f", lignin.QlSourceFile),
    ("db.dbscheme", "items(unique int id: @item, varchar(20) label: string ref);", lignin.QlDbschemeSchema),
    ("types.ml", "type id = int and label = string\nexception Missing\nlet obj = new counter", lignin.OcamlSourceFile),
    ("Calc.scala", "object Calc { def twice(x: Int): Int = x * 2 }", lignin.ScalaSourceFile),
    ("Calc.hs", "module Calc where\ntwice x = x + x\n", lignin.HaskellSourceFile),
    ("gate.v", "primitive gate2(y, a, b); output y; input a, b; table 0 ? : 0; 1 1 : 1; endtable endprimitive", lignin.VerilogSourceFile),
    ("Types.agda", "A B C : Set\n", lignin.AgdaSourceFile),
    ("app.ftl", "welcome = Hello, { $name }!\n", lignin.FluentResource),
]:
    ident = mixed.add_file(path, text)
    root = view.cast(mixed.snapshot().root(ident))
    assert root.node().text() == text
    if view == lignin.JsonDocument:
        obj = lignin.JsonObject.cast(root.value().node())
        assert obj.members().rest()[0].key() == '"items"'
    elif view == lignin.HtmlDocument:
        assert len(root.children()) == 2
    elif view == lignin.RegexPattern:
        assert len(root.first().items()) == 1
        assert len(root.alternatives()) == 1
    elif view == lignin.JsdocDocument:
        tags = lignin.JsdocComment.cast(root.comment().node()).tags()
        assert lignin.JsdocParamTag.cast(tags[0].node()).parameter().node().text().strip() == "name"
    elif view == lignin.EmbeddedTemplateTemplate:
        output = lignin.EmbeddedTemplateOutputDirective.cast(root.parts()[1].node())
        assert output.code().node().text().strip() == "name"
        assert output.close() == "%>"
    elif view == lignin.QlDbschemeSchema:
        assert lignin.QlDbschemeTable.cast(root.entries()[0].node()).rest()[0].name() == "label"
    elif view == lignin.OcamlSourceFile:
        types = lignin.OcamlTypeItem.cast(root.items()[0].node())
        assert types.rest()[0].binding().name() == "label"
        exception = lignin.OcamlExceptionItem.cast(root.items()[1].node())
        assert exception.field_constructor().name().node().text().strip() == "Missing"
        creation = lignin.OcamlNewExpr.cast(find(root.node(), "NewExpr"))
        assert creation.field_class().name() == "counter"
    elif view == lignin.HaskellSourceFile:
        assert root.header().name().name() == "Calc"
        assert len(root.declarations()) == 1
    elif view == lignin.VerilogSourceFile:
        row = lignin.VerilogTableEntry.cast(find(root.node(), "TableEntry"))
        assert [item.symbol() for item in row.inputs()] == ["0", "?"]
    elif view == lignin.AgdaSourceFile:
        signature = lignin.AgdaTypeSignature.cast(root.declarations()[0].node())
        assert [other.name() for other in signature.others()] == ["B", "C"]
    elif view == lignin.FluentResource:
        assert lignin.FluentMessage.cast(root.entries()[0].node()).name() == "welcome"
    elif view == lignin.PhpProgram:
        assert root.html().node().text() == "<b>"
        assert root.open() == "<?php"
        assert len(root.statements()) == 1
    elif view in (
        lignin.JavascriptProgram, lignin.TypescriptProgram, lignin.TsxProgram,
        lignin.BashProgram, lignin.RubyProgram, lignin.JuliaSourceFile, lignin.ScalaSourceFile,
    ):
        assert len(root.statements()) == 1
    else:
        assert len(root.items()) == 1
assert json.loads(mixed.snapshot().diagnostics()) == []

ws = lignin.Workspace()
source = "def f(x):\n    return old(x)\n"
file = ws.add_file("f.py", source)
snap = ws.snapshot()
index = source.index("old")
ws.edit(file, index, index + 3, "new")
assert snap.root(file).text() == source
assert ws.snapshot().root(file).text() == source.replace("old", "new")
assert json.loads(snap.diagnostics()) == []

nodes = [snap.root(file)]
names = []
while nodes:
    node = nodes.pop()
    if node.kind() == "FuncDef":
        names.append(node.field_text("name"))
    for slot in range(node.slot_count()):
        child = node.child(slot)
        if child is not None:
            nodes.append(child)
assert names == ["f"]
typed = lignin.PythonModule.cast(snap.root(file))
statements = typed.body()
assert len(statements) == 1
function = lignin.PythonFuncDef.cast(statements[0].node())
assert function.name() == "f"
assert function.type_params() is None
assert function.ret() is None
assert function.params().node().text().strip() == "x"
suite = function.body().node()
assert "old(x)" in suite.text()
assert source.encode()[suite.start():suite.end()].decode() == suite.text()
try:
    lignin.GoSourceFile.cast(snap.root(file))
except Exception as error:
    assert "grammar" in str(error)
else:
    raise AssertionError("a Python node was accepted as Go")

lig_id = ws.add_file("g.lig", "(alpha (beta))\n")
forms = lignin.LigSourceFile.cast(ws.snapshot().root(lig_id)).forms()
items = lignin.LigList.cast(forms[0].node()).items()
assert [item.node().text().strip() for item in items] == ["alpha", "(beta)"]

result = snap.query('(query (match ?n (CallExpr)) (emit-diagnostic :kind "hit" :node ?n))')
ids = [r["bindings"][0]["ast"] for r in json.loads(result.rows())]
assert json.loads(snap.resolve_spans(json.dumps(ids))) == [
    {"file": file, "path": "f.py", "line": 1, "column": 11}
]
assert "done()" in snap.query(
    '(rewrite change (when (match ?n (CallExpr))) (replace ?n "done()"))'
).diff()


docs = mixed.add_file("docs.sh", "cat <<A 3<<'B' # inputs\none\nA\ntwo\nB\n")
doc = lignin.BashHeredoc.cast(find(mixed.snapshot().root(docs), "Heredoc"))
pair = lignin.BashPairedDocs.cast(doc.body().node())
assert (pair.left().close(), pair.right().close()) == ("A", "B")

pattern = mixed.add_file("pattern.jl", r'pattern = r"^\d+$"im')
tail = lignin.JuliaStringMacroTail.cast(find(mixed.snapshot().root(pattern), "StringMacroTail"))
assert tail.literal().node().text() == r'"^\d+$"'
assert tail.flags() == "im"

raw = mixed.add_file("raw.cs", 'var text = $$$"""{{{model.Id}}}""";')
hole = lignin.CsharpRawHole.cast(find(mixed.snapshot().root(raw), "RawHole"))
assert hole.value().node().text() == "model.Id"

compound = ws.add_file("decorated.py", "@tag\nclass C:\n    pass\nvalue = 1\n")
root = ws.snapshot().root(compound)
target = lignin.PythonDecoratedDef.cast(find(root, "DecoratedDef")).target()
assert lignin.PythonClassDef.cast(target.node()).name() == "C"
assignment = lignin.PythonAssignStmt.cast(find(root, "AssignStmt"))
assert assignment.tail().node().text().strip() == "= 1"
for declaration, kind in [("type T int", "TypeSpec"), ("type (T int)", "TypeGroup")]:
    f = ws.add_file("types.go", "package p\n" + declaration + "\n")
    node = find(ws.snapshot().root(f), "TypeDecl")
    assert lignin.GoTypeDecl.cast(node).spec().node().kind() == kind
