import uniffi.lignin_ffi_uniffi.*

private fun AstNodeHandle.findKind(name: String): AstNodeHandle? {
    if (kind() == name) return this
    for (i in 0u until slotCount()) {
        child(i)?.findKind(name)?.let { return it }
    }
    return null
}

fun main() {
    val ws = Workspace()
    val py = ws.addFile("m.py", "def greet(name):\n    return name\n")
    val go = ws.addFile("m.go", "package p\nfunc Say(x int) int { return x }\n")
    val lig = ws.addFile("m.lig", "(value (nested))\n")
    val snap = ws.snapshot()
    val def = PythonFuncDef.cast(checkNotNull(snap.root(py).findKind("FuncDef")))
    check(def.name() == "greet" && def.ret() == null)
    check(def.body().node().text().contains("return name"))
    val badCast = runCatching { GoFuncDecl.cast(def.node()) }.exceptionOrNull()
    check(badCast is LigninException.InvalidInput && badCast.detail.isNotBlank())
    val fn = GoFuncDecl.cast(checkNotNull(snap.root(go).findKind("FuncDecl")))
    check(fn.name() == "Say" && fn.receiver() == null && fn.result() != null)
    val list = LigList.cast(checkNotNull(snap.root(lig).findKind("List")))
    val items = list.items()
    check(items.size == 2 && items[0].node().text().trim() == "value")
    check(LigList.cast(items[1].node()).items().single().node().text().trim() == "nested")
    println("Kotlin UniFFI typed Python, Go and Lig views passed")
}
