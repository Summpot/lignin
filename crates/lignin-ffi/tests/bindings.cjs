const assert = require("node:assert/strict");
const path = require("node:path");
const api = require(path.resolve(process.argv[2]));
const wasm = process.argv[3] === "--wasm";
const ws = new api.Workspace();
const source = "package p\nfunc f() { old() }\n";
const file = wasm ? ws.add_file("f.go", source) : ws.addFile("f.go", source);
const snap = ws.snapshot();
const index = source.indexOf("old");
ws.edit(file, index, index + 3, "next");
assert.equal(snap.root(file).text(), source);
assert.equal(ws.snapshot().root(file).text(), source.replace("old", "next"));
assert.deepEqual(JSON.parse(snap.diagnostics()), []);
const result = snap.query('(query (match ?n (CallExpr)) (emit-diagnostic :kind "hit" :node ?n))');
const ids = JSON.stringify(JSON.parse(result.rows()).map(row => row.bindings[0].ast));
const spans = wasm ? snap.resolve_spans(ids) : snap.resolveSpans(ids);
assert.deepEqual(JSON.parse(spans), [{file, path: "f.go", line: 1, column: 11}]);
assert.match(snap.query('(rewrite fix (when (match ?n (CallExpr))) (replace ?n "done()"))').diff(), /done\(\)/);

if (wasm) {
    const fs = require("node:fs");
    const {createHash} = require("node:crypto");
    const host = new api.LanguageHost();
    assert.match(host.typeshed("builtins.pyi"), /class int/);
    const pack = fs.readFileSync(process.argv[4]);
    assert.equal(host.load_language_pack("lig", pack), "lig");
    assert.ok(WebAssembly.validate(pack));
    for (const src of ["(example α 123)\n", "(oops", "", ";; unicode 中文\n(a (b))\n"]) {
        assert.equal(host.round_trip("lig", src), src);
        assert.deepEqual(host.parse("lig",src), api.parse_summary("lig",src));
    }
    for (const [language,src] of [["go",source],["python","def total(value):\n    return value + 1\n"]]) {
        const bytes=fs.readFileSync(path.join(path.dirname(process.argv[4]),language+".wasm"));
        assert.equal(host.load_language_pack(language,bytes),language);
        assert.deepEqual(host.parse(language,src), api.parse_summary(language,src));
        assert.equal(host.round_trip(language,src), src);
    }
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
    const looping = Uint8Array.from([
        0,97,115,109,1,0,0,0,
        1,7,1,96,2,127,127,1,127,
        3,2,1,0,
        7,18,1,14,...Buffer.from("resolve_member"),0,0,
        10,11,1,9,0,3,64,12,0,11,65,0,11,
    ]);
    const digest = createHash("sha256").update(looping).digest("hex");
    const pluginWs = new api.Workspace();
    assert.throws(() => pluginWs.install_member_plugin("test", looping, "00".repeat(32), 500n));
    pluginWs.install_member_plugin("test", looping, digest, 500n);
    pluginWs.add_file("plugin.py", "def use(x):\n    return x.foo() + x.bar()\n");
    const faults = pluginWs.snapshot().query(
        '(query (plugin_fault ?n ?message) (emit-diagnostic :kind "fault" :node ?n))'
    );
    assert.equal(JSON.parse(faults.rows()).length, 2);
    const typeLoop = Uint8Array.from([
        0,97,115,109,1,0,0,0,
        1,6,1,96,1,127,1,127,
        3,2,1,0,
        7,15,1,11,...Buffer.from("reduce_type"),0,0,
        10,11,1,9,0,3,64,12,0,11,65,0,11,
    ]);
    const typed = new api.Workspace();
    const typeDigest = createHash("sha256").update(typeLoop).digest("hex");
    typed.install_type_plugin("bad-type", typeLoop, typeDigest, 500n);
    typed.add_file("types.py", "def use(x):\n    return x.foo()\n");
    const typeFaults = typed.snapshot().query(
        '(query (plugin_fault ?n "PLUGIN_FAULT[bad-type]: sandbox trap") (emit-diagnostic :kind "fault" :node ?n))'
    );
    assert.equal(JSON.parse(typeFaults.rows()).length, 1);
}
