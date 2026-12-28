import json
import sys

if '--uniffi' in sys.argv:
    import lignin_ffi_uniffi as lignin
else:
    import lignin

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

result = snap.query('(query (match ?n (CallExpr)) (emit-diagnostic :kind "hit" :node ?n))')
ids = [r["bindings"][0]["ast"] for r in json.loads(result.rows())]
assert json.loads(snap.resolve_spans(json.dumps(ids))) == [
    {"file": file, "path": "f.py", "line": 1, "column": 11}
]
assert "done()" in snap.query(
    '(rewrite change (when (match ?n (CallExpr))) (replace ?n "done()"))'
).diff()
