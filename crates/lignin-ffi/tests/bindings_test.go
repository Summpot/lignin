package lignin_ffi_uniffi

import (
	"strings"
	"testing"
)

func findKind(node *AstNodeHandle, kind string) *AstNodeHandle {
	if node.Kind() == kind {
		return node
	}
	for i := uint32(0); i < node.SlotCount(); i++ {
		if child := node.Child(i); child != nil {
			if result := findKind(*child, kind); result != nil {
				return result
			}
		}
	}
	return nil
}

func TestTypedViews(t *testing.T) {
	must := func(err error) {
		t.Helper()
		if err != nil {
			t.Fatal(err)
		}
	}
	ws := NewWorkspace()
	py, err := ws.AddFile("m.py", "def greet(name):\n    return name\n")
	must(err)
	goFile, err := ws.AddFile("m.go", "package p\nfunc Say(x int) int { return x }\n")
	must(err)
	lig, err := ws.AddFile("m.lig", "(value (nested))\n")
	must(err)
	snap := ws.Snapshot()
	find := func(file uint32, kind string) *AstNodeHandle {
		t.Helper()
		root, err := snap.Root(file)
		must(err)
		n := findKind(root, kind)
		if n == nil {
			t.Fatalf("missing %s", kind)
		}
		return n
	}
	def, err := PythonFuncDefCast(find(py, "FuncDef"))
	must(err)
	name, err := def.Name()
	must(err)
	body, err := def.Body()
	must(err)
	if name != "greet" || def.Ret() != nil || !strings.Contains(body.Node().Text(), "return name") {
		t.Fatal("incorrect Python function")
	}
	if _, err := GoFuncDeclCast(def.Node()); err == nil {
		t.Fatal("expected cross-language cast to fail")
	}
	fn, err := GoFuncDeclCast(find(goFile, "FuncDecl"))
	must(err)
	name, err = fn.Name()
	must(err)
	if name != "Say" || fn.Receiver() != nil || fn.Result() == nil {
		t.Fatal("incorrect Go function")
	}
	list, err := LigListCast(find(lig, "List"))
	must(err)
	items, err := list.Items()
	must(err)
	if len(items) != 2 || strings.TrimSpace(items[0].Node().Text()) != "value" {
		t.Fatal("incorrect Lig list")
	}
	nested, err := LigListCast(items[1].Node())
	must(err)
	inner, err := nested.Items()
	must(err)
	if len(inner) != 1 || strings.TrimSpace(inner[0].Node().Text()) != "nested" {
		t.Fatal("incorrect nested list")
	}
}
