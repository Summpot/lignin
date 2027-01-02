const assert = require("node:assert/strict");
const path = require("node:path");
const api = require(path.resolve(process.argv[2]));
const wasm = process.argv[3] === "--wasm";
const dts = require("node:fs").readFileSync(
    path.resolve(__dirname, "../../lignin-ffi-node/lignin.d.ts"), "utf8"
);
for (const [, name, body] of dts.matchAll(/export class (\w+) \{([^}]*)\}/g)) {
    const cls = api[name];
    assert.equal(typeof cls, "function", name);
    if (!wasm) {
        for (const [, isStatic, method] of body.matchAll(/^    (static )?(\w+)\(/gm)) {
            assert.equal(typeof (isStatic ? cls : cls.prototype)[method], "function", name + "." + method);
        }
    }
}
const examples = [
    ["json", "config.json", '{"message": "ok", "items": [true, null]}', api.JsonDocument],
    ["javascript", "app.jsx", "export function render(x) { return <p>{x?.title}</p>; }", api.JavascriptProgram],
    ["java", "Demo.java", "class Demo { int half(int n) { return n >> 1; } }", api.JavaCompilationUnit],
    ["html", "home.html", "<!doctype html><main><p id=\"a\">Hi &amp; welcome<br></p></main>", api.HtmlDocument],
    ["css", "site.css", "a:hover { color: var(--color, #123); margin: 0 1em }", api.CssStylesheet],
    ["rust", "main.rs", "pub fn add<T: Copy>(a: T) -> T { /* nested /* comment */ */ a }", api.RustSourceFile],
    ["typescript", "lib.ts", "export function id<T extends { value: number }>(x: T): T { return x; }", api.TypescriptProgram],
    ["tsx", "ui.tsx", "const View = <T,>(x: T) => <UI.Card><Row data={x}/></UI.Card>;", api.TsxProgram],
    ["c", "calc.c", "int sum(int a, int b) { return a + b; }", api.CTranslationUnit],
    ["cpp", "generic.cpp", "template<typename T> T id(T x) { return x; }", api.CppTranslationUnit],
    ["csharp", "Box.cs", 'public record Box<T>(T Value) where T : class { string Show() => $$$"""{{{Value}}}"""; }', api.CsharpCompilationUnit],
    ["bash", ".bashrc", "greet() { printf \"%s\\n\" \"$1\"; }", api.BashProgram],
    ["ruby", "Gemfile", "gem \"rake\", \"~> 13\"", api.RubyProgram],
    ["php", "app.php", "<b><?php function total(int $x) { return $x + 1; }", api.PhpProgram],
    ["julia", "calc.jl", "twice(x::T) where {T <: Number} = 2x", api.JuliaSourceFile],
    ["regex", "token.regex", "(?<id>[a-z]+)|\\d+", api.RegexPattern],
    ["jsdoc", "doc.jsdoc", "/** @param {string} name */", api.JsdocDocument],
    ["embedded_template", "view.erb", "<b><%= name %></b>", api.EmbeddedTemplateTemplate],
    ["ql", "query.ql", "from File f where f.getName() = \"app.js\" select f", api.QlSourceFile],
    ["ql_dbscheme", "db.dbscheme", "items(unique int id: @item, varchar(20) label: string ref);", api.QlDbschemeSchema],
    ["ocaml", "types.ml", "type id = int and label = string\nexception Missing\nlet obj = new counter", api.OcamlSourceFile],
    ["scala", "Calc.scala", "object Calc { def twice(x: Int): Int = x * 2 }", api.ScalaSourceFile],
    ["haskell", "Calc.hs", "module Calc where\ntwice x = x + x\n", api.HaskellSourceFile],
    ["verilog", "gate.v", "primitive gate2(y, a, b); output y; input a, b; table 0 ? : 0; 1 1 : 1; endtable endprimitive", api.VerilogSourceFile],
    ["agda", "Types.agda", "A B C : Set\n", api.AgdaSourceFile],
    ["fluent", "app.ftl", "welcome = Hello, { $name }!\n", api.FluentResource],
];
const mixed = new api.Workspace();
for (const [, fileName, text, view] of examples) {
    const id = wasm ? mixed.add_file(fileName, text) : mixed.addFile(fileName, text);
    const root = view.cast(mixed.snapshot().root(id));
    assert.equal(root.node().text(), text);
    if (view === api.JsonDocument) {
        const obj = api.JsonObject.cast(root.value().node());
        assert.equal(obj.members().rest()[0].key(), '"items"');
    } else if (view === api.HtmlDocument) {
        assert.equal(root.children().length, 2);
    } else if (view === api.RegexPattern) {
        assert.equal(root.first().items().length, 1);
        assert.equal(root.alternatives().length, 1);
    } else if (view === api.JsdocDocument) {
        const tags = api.JsdocComment.cast(root.comment().node()).tags();
        assert.equal(api.JsdocParamTag.cast(tags[0].node()).parameter().node().text().trim(), "name");
    } else if (view === api.EmbeddedTemplateTemplate) {
        const output = api.EmbeddedTemplateOutputDirective.cast(root.parts()[1].node());
        assert.equal(output.code().node().text().trim(), "name");
        assert.equal(output.close(), "%>");
    } else if (view === api.QlDbschemeSchema) {
        assert.equal(api.QlDbschemeTable.cast(root.entries()[0].node()).rest()[0].name(), "label");
    } else if (view === api.OcamlSourceFile) {
        const types = api.OcamlTypeItem.cast(root.items()[0].node());
        assert.equal(types.rest()[0].binding().name(), "label");
        const exception = api.OcamlExceptionItem.cast(root.items()[1].node());
        const ctor = wasm ? exception.field_constructor() : exception.fieldConstructor();
        assert.equal(ctor.name().node().text().trim(), "Missing");
        const creation = api.OcamlNewExpr.cast(find(root.node(), "NewExpr"));
        assert.equal((wasm ? creation.field_class() : creation.fieldClass()).name(), "counter");
    } else if (view === api.HaskellSourceFile) {
        assert.equal(root.header().name().name(), "Calc");
        assert.equal(root.declarations().length, 1);
    } else if (view === api.VerilogSourceFile) {
        const row = api.VerilogTableEntry.cast(find(root.node(), "TableEntry"));
        assert.deepEqual(row.inputs().map(input => input.symbol()), ["0", "?"]);
    } else if (view === api.AgdaSourceFile) {
        const signature = api.AgdaTypeSignature.cast(root.declarations()[0].node());
        assert.deepEqual(signature.others().map(other => other.name()), ["B", "C"]);
    } else if (view === api.FluentResource) {
        assert.equal(api.FluentMessage.cast(root.entries()[0].node()).name(), "welcome");
    } else if (view === api.PhpProgram) {
        assert.equal(root.html().node().text(), "<b>");
        assert.equal(root.open(), "<?php");
        assert.equal(root.statements().length, 1);
    } else if ([
        api.JavascriptProgram, api.TypescriptProgram, api.TsxProgram,
        api.BashProgram, api.RubyProgram, api.JuliaSourceFile, api.ScalaSourceFile,
    ].includes(view)) {
        assert.equal(root.statements().length, 1);
    } else {
        assert.equal(root.items().length, 1);
    }
}
function find(node, kind) {
    if (node.kind() === kind) return node;
    const count = wasm ? node.slot_count() : node.slotCount();
    for (let i = 0; i < count; ++i) {
        const child = node.child(i);
        const found = child && find(child, kind);
        if (found) return found;
    }
}

const docs = "cat <<A 3<<'B' # inputs\none\nA\ntwo\nB\n";
const docsId = wasm ? mixed.add_file("docs.sh", docs) : mixed.addFile("docs.sh", docs);
const doc = api.BashHeredoc.cast(find(mixed.snapshot().root(docsId), "Heredoc"));
const pair = api.BashPairedDocs.cast(doc.body().node());
assert.deepEqual([pair.left().close(), pair.right().close()], ["A", "B"]);
const pattern = 'pattern = r"^\\d+$"im';
const patternId = wasm ? mixed.add_file("pattern.jl", pattern) : mixed.addFile("pattern.jl", pattern);
const tail = api.JuliaStringMacroTail.cast(find(mixed.snapshot().root(patternId), "StringMacroTail"));
assert.equal(tail.literal().node().text(), '"^\\d+$"');
assert.equal(tail.flags(), "im");
assert.deepEqual(JSON.parse(mixed.snapshot().diagnostics()), []);
const ws = new api.Workspace();
const source = "package p\nfunc f() { old() }\n";
const file = wasm ? ws.add_file("f.go", source) : ws.addFile("f.go", source);
const snap = ws.snapshot();
const index = source.indexOf("old");
ws.edit(file, index, index + 3, "next");
assert.equal(snap.root(file).text(), source);
assert.equal(ws.snapshot().root(file).text(), source.replace("old", "next"));
assert.deepEqual(JSON.parse(snap.diagnostics()), []);
const goFile = api.GoSourceFile.cast(snap.root(file));
assert.equal(goFile.package().name(), "p");
const decls = goFile.decls();
assert.equal(decls.length, 1);
const fn = api.GoFuncDecl.cast(decls[0].node());
assert.equal(fn.name(), "f");
assert.equal(fn.receiver(), wasm ? undefined : null);
const body = fn.body().node();
assert.equal(source.slice(body.start(), body.end()), body.text());
assert.match(body.text(), /old\(\)/);
assert.throws(() => api.PythonModule.cast(snap.root(file)));
const result = snap.query('(query (match ?n (CallExpr)) (emit-diagnostic :kind "hit" :node ?n))');
const ids = JSON.stringify(JSON.parse(result.rows()).map(row => row.bindings[0].ast));
const spans = wasm ? snap.resolve_spans(ids) : snap.resolveSpans(ids);
assert.deepEqual(JSON.parse(spans), [{file, path: "f.go", line: 1, column: 11}]);
assert.match(snap.query('(rewrite fix (when (match ?n (CallExpr))) (replace ?n "done()"))').diff(), /done\(\)/);

if (wasm) {
    const fs = require("node:fs");
    const {createHash} = require("node:crypto");
    const host = new api.LanguageHost();
    assert.match(host.embedded_source("python", "builtins.pyi"), /class int/);
    assert.match(host.embedded_source("lig", "std/traits.lig"), /grammar/);
    assert.equal(host.embedded_source("go", "builtins.pyi"), undefined);
    const pack = fs.readFileSync(process.argv[4]);
    assert.equal(host.load_language_pack("lig", pack), "lig");
    assert.ok(WebAssembly.validate(pack));
    for (const src of ["(example α 123)\n", "(oops", "", ";; unicode 中文\n(a (b))\n"]) {
        assert.equal(host.round_trip("lig", src), src);
        assert.deepEqual(host.parse("lig",src), api.parse_summary("lig",src));
    }
    for (const [language,src] of [
        ["go",source], ["python","def total(value):\n    return value + 1\n"],
        ...examples.map(([name, , text]) => [name, text]),
    ]) {
        const bytes=fs.readFileSync(path.join(path.dirname(process.argv[4]),language+".wasm"));
        assert.equal(host.load_language_pack(language,bytes),language);
        assert.deepEqual(host.parse(language,src), api.parse_summary(language,src));
        assert.equal(host.round_trip(language,src), src);
    }
    for (const [language, src] of [
        ["typescript", "interface T { value: Array<; }"],
        ["tsx", "const node = <List><Entry/>;"],
        ["c", "int f(void) { return (int) ;"],
        ["cpp", "template<class T> struct S { T value;"],
        ["csharp", "class C { void M(int n) { return n + ; }"],
        ["csharp", 'var s = $$$"""{{{value}}""";'],
        ["rust", "fn missing() { let x = ; }"],
        ["rust", "fn f() { if cond { log!() } (n + 1) as u16 }"],
        ["css", "article:hover { color: ; }"],
        ["html", "<article>oops</aside>"],
        ["bash", "if [[ -f $1 ]]; then echo \"$(cat \"$1\")\";"],
        ["ruby", "def greet(x)\n  \"Hi #{x}\"\n"],
        ["php", "<?php function f(int $x) { return $x + ;"],
        ["julia", "struct Point{T}\n    x::T\n"],
        ["regex", "(?<word>[a-z]+"],
        ["jsdoc", "/** @type {{x: number} */"],
        ["embedded_template", "<b><%= name"],
        ["ql", "from int i where i = select i"],
        ["ql_dbscheme", "items(int id: );"],
        ["ocaml", "let f = function | Some x ->"],
        ["scala", "object A { def f(x: Int) = "],
        ["haskell", "f x = case x of\n  Just a ->"],
        ["verilog", "module missing; always_ff @(posedge clk) begin if (en) q <="],
        ["agda", "id : ∀ {A : Set} →"],
        ["fluent", "items = { $n ->\n   *[other] { $n }"],
    ]) {
        assert.deepEqual(host.parse(language, src), api.parse_summary(language, src));
        assert.equal(host.round_trip(language, src), src);
    }
    // A pack's identity survives different host slots and local aliases.
    const extra = new api.LanguageHost();
    assert.equal(extra.load_language_pack("alias", pack), "lig");
    const duplicates = new api.Workspace();
    const first = duplicates.add_pack_file(host, "lig", "one.custom", "(a)");
    const second = duplicates.add_pack_file(extra, "alias", "two.custom", "(b)");
    extra.free();
    assert.equal(duplicates.snapshot().root(first).text(), "(a)");
    assert.equal(duplicates.snapshot().root(second).text(), "(b)");
    const inline = new api.Workspace();
    inline.add_pack_file(host, "go", "inline.custom-go", "package p\nfunc f(){ return 2 / twice(a + b) }\n");
    inline.add_pack_file(host, "python", "inline.custom-py", "def f():\n    return 2 / twice(a + b)\n");
    const edits = inline.snapshot().query(
        '(rewrite inline (when (match ?n (CallExpr callee: "twice" args: (?arg)))) (replace ?n "$?arg * 2"))'
    ).diff();
    assert.equal(edits.split("return 2 / ((a + b) * 2)").length - 1, 2, edits);
    const packs = new api.Workspace();
    const goId = packs.add_pack_file(host, "go", "file.custom-go", source);
    const pyText = "def g(value):\n    return old(value)\n";
    const pyId = packs.add_pack_file(host, "python", "file.custom-py", pyText);
    const before = packs.snapshot();
    assert.equal(before.root(goId).kind(), "SourceFile");
    assert.equal(before.root(goId).field("package").field_text("name"), "p");
    assert.equal(before.root(pyId).text(), pyText);
    assert.deepEqual(JSON.parse(before.diagnostics()), []);
    assert.throws(() => packs.add_pack_file(host, "missing", "none", ""));
    const callQuery = '(query (match ?n (CallExpr)) (emit-diagnostic :kind "hit" :node ?n))';
    const calls = JSON.parse(before.query(callQuery).rows());
    assert.equal(calls.length, 2);
    const locations = JSON.parse(before.resolve_spans(JSON.stringify(calls.map(r => r.bindings[0].ast))));
    assert.deepEqual(locations.sort((a,b)=>a.file-b.file), [
        {file:goId, path:"file.custom-go", line:1, column:11},
        {file:pyId, path:"file.custom-py", line:1, column:11},
    ]);
    host.free();
    packs.edit(goId, index, index + 5, "return");
    packs.edit(pyId, pyText.indexOf("old"), pyText.indexOf("old") + 3, "new_call");
    const after = packs.snapshot();
    assert.equal(JSON.parse(after.query(callQuery).rows()).length, 1);
    assert.equal(after.root(pyId).text(), pyText.replace("old", "new_call"));
    assert.equal(before.root(pyId).text(), pyText);
    assert.equal(before.root(goId).text(), source);
    assert.equal(after.root(goId).text(), source.replace("old()", "return"));
    assert.deepEqual(JSON.parse(after.diagnostics()), []);
    // Header edits take the full-file path with a reusable suffix. Exercise
    // both directions and check that the old snapshot remains independently usable.
    for (const [id, original, prefix] of [
        [goId, source.replace("old()", "return"), "// header\n"],
        [pyId, pyText.replace("old", "new_call"), "# header\n"],
    ]) {
        packs.edit(id, 0, 0, prefix);
        const shifted = packs.snapshot();
        assert.equal(shifted.root(id).text(), prefix + original);
        assert.deepEqual(JSON.parse(shifted.diagnostics()), []);
        packs.edit(id, 0, prefix.length, "");
        assert.equal(packs.snapshot().root(id).text(), original);
        assert.equal(shifted.root(id).text(), prefix + original);
    }
    function plugin(name, body) {
        const section = (id, bytes) => [id, bytes.length, ...bytes];
        const expose = (name, kind, i) => [name.length, ...Buffer.from(name), kind, i];
        const code = bytes => [bytes.length + 2, 0, ...bytes, 11];
        return Uint8Array.from([
            0,97,115,109,1,0,0,0,
            ...section(1, [2,96,1,127,1,127,96,2,127,127,1,127]),
            ...section(3, [2,0,1]),
            ...section(5, [1,1,1,1]),
            ...section(7, [3,...expose("memory",2,0),...expose("alloc",0,0),...expose(name,0,1)]),
            ...section(10, [2,...code([65,32]),...code(body)]),
        ]);
    }
    const loop = [3,64,12,0,11,65,0];
    const looping = plugin("resolve_member", loop);
    const digest = createHash("sha256").update(looping).digest("hex");
    const pluginWs = new api.Workspace();
    assert.throws(() => pluginWs.install_member_plugin("test", looping, "00".repeat(32), 500n));
    pluginWs.install_member_plugin("test", looping, digest, 500n);
    pluginWs.add_file("plugin.py", "def use(x):\n    return x.foo() + x.bar()\n");
    const faults = pluginWs.snapshot().query(
        '(query (plugin_fault ?n ?message) (emit-diagnostic :kind "fault" :node ?n))'
    );
    assert.equal(JSON.parse(faults.rows()).length, 2);
    const distinct = plugin("resolve_member", [
        32,0,45,0,20,65,0xe6,0,70,4,127,65,127,5,0,11,
    ]);
    const names = new api.Workspace();
    const pin = bytes => createHash("sha256").update(bytes).digest("hex");
    names.install_member_plugin("names", distinct, pin(distinct), 500n);
    names.add_file("names.py", "def use(x):\n    x.foo()\n    x.bar()\n");
    const namesSnap = names.snapshot();
    const nameHits = JSON.parse(namesSnap.query(
        '(query (plugin_fault ?n ?message) (emit-diagnostic :kind "fault" :node ?n))'
    ).rows());
    assert.equal(nameHits.length, 1);
    const nameIds = JSON.stringify(nameHits.map(row => row.bindings[0].ast));
    assert.equal(JSON.parse(namesSnap.resolve_spans(nameIds))[0].line, 2);
    // The UTF-8 name "foo" ends at byte 23. Copy both declaration IDs.
    const candidates = plugin("resolve_member", [
        65,0,65,8,54,2,0,
        65,0,32,0,40,0,27,54,2,4,
        65,0,32,0,40,0,39,54,2,8,
        65,0,
    ]);
    const multi = new api.Workspace();
    multi.install_member_plugin("multi", candidates, pin(candidates), 500n);
    multi.add_file("candidates.py", "def use(x):\n    a = 1\n    b = 2\n    x.foo()\n");
    const snapshot = multi.snapshot();
    const count = (snap, clause) => JSON.parse(snap.query(
        '(query ' + clause + ' (emit-diagnostic :kind "hit" :node ?n))'
    ).rows()).length;
    assert.equal(count(snapshot, "(match ?n (MemberAccess))"), 1);
    assert.equal(count(snapshot, "(plugin_fault ?n ?message)"), 0);
    assert.equal(count(snapshot, "(unresolved_member_access ?n ?r ?m)"), 0);
    assert.equal(count(snapshot, "(match ?n (MemberAccess)) (resolves_to ?n ?d)"), 0);

    // Return Optional[Dynamic]. The next hook checks the wrapper at the end
    // of the postorder receiver, before the empty argument list.
    const optional = plugin("reduce_type", [
        ...[28,2,0,0,0,2,2,1].flatMap((n,i)=>[65,0,65,n,54,2,i*4]),65,0
    ]);
    const checkTerm = plugin("resolve_member", [
        32,0,32,1,106,65,16,107,40,0,0,65,2,70,4,127,65,127,5,0,11,
    ]);
    const composed = new api.Workspace();
    composed.install_type_plugin("optional", optional, pin(optional), 500n);
    composed.install_member_plugin("check", checkTerm, pin(checkTerm), 500n);
    composed.add_file("composed.py", "def f(x):\n    x.foo()\n");
    assert.equal(count(composed.snapshot(), "(plugin_fault ?n ?message)"), 0);
    const typeLoop = plugin("reduce_type", loop);
    const typed = new api.Workspace();
    const typeDigest = createHash("sha256").update(typeLoop).digest("hex");
    typed.install_type_plugin("bad-type", typeLoop, typeDigest, 500n);
    typed.add_file("types.py", "def use(x):\n    return x.foo()\n");
    const typeFaults = typed.snapshot().query(
        '(query (plugin_fault ?n "PLUGIN_FAULT[bad-type]: sandbox trap") (emit-diagnostic :kind "fault" :node ?n))'
    );
    assert.equal(JSON.parse(typeFaults.rows()).length, 1);
    const broken = plugin("reduce_type", [65,0xff,0xff,3]);
    const bounds = new api.Workspace();
    bounds.install_type_plugin("bounds", broken, pin(broken), 500n);
    bounds.add_file("bounds.py", "def f(x):\n    x.foo()\n");
    assert.equal(JSON.parse(bounds.snapshot().query(
        '(query (plugin_fault ?n "PLUGIN_FAULT[bounds]: invalid response prefix") (emit-diagnostic :kind "fault" :node ?n))'
    ).rows()).length, 1);
}
