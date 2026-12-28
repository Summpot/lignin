use lignin_ffi::{AstNodeHandle, QuerySession, SnapshotHandle, WorkspaceHandle};
use serde_json::{Value, json};

#[test]
fn bindings_return_english_io_errors_with_the_requested_path() {
    let ws = WorkspaceHandle::default();
    let path = std::env::temp_dir().join(format!("lignin-missing-{}.py", std::process::id()));
    let path = path.to_str().unwrap();
    let message = ws.add_disk_file(path).unwrap_err();
    assert!(
        message.starts_with(&format!("{path}: file or directory not found (os error ")),
        "{message}"
    );
}

#[test]
fn handles_are_shareable_and_snapshot_reads_are_isolated() {
    fn shareable<T: 'static + Send + Sync>() {}
    shareable::<WorkspaceHandle>();
    shareable::<SnapshotHandle>();
    shareable::<AstNodeHandle>();
    shareable::<QuerySession>();

    let ws = WorkspaceHandle::default();
    let source = "def f(x):\n    return old(x)\n";
    let ids = ws
        .transaction(&json!({"a.py":source,"b.go":"package p\nfunc b() {}\n"}).to_string())
        .unwrap();
    assert_eq!(ids.len(), 2);
    let snap = ws.snapshot();
    let file = ids[0];
    let offset = source.find("old").unwrap() as u32;
    ws.edit(file, offset, offset + 3, "new").unwrap();
    assert_eq!(snap.root(file).unwrap().text(), source);
    assert_eq!(
        ws.snapshot().root(file).unwrap().text(),
        source.replace("old", "new")
    );
    let readers=(0..4).map(|_|{
        let snap=snap.clone();
        std::thread::spawn(move||{
            let result=snap.query(r#"(query (match ?n (CallExpr callee: "old")) (emit-diagnostic :kind "hit" :node ?n))"#).unwrap();
            let rows:Value=serde_json::from_str(&result.rows).unwrap();
            let ids=json!([rows[0]["bindings"][0]["ast"]]);
            let spans:Value=serde_json::from_str(&snap.resolve_spans(&ids.to_string()).unwrap()).unwrap();
            assert_eq!(spans[0],json!({"file":file,"path":"a.py","line":1,"column":11}));
        })
    }).collect::<Vec<_>>();
    for thread in readers {
        thread.join().unwrap();
    }
    let changes = snap
        .query(r#"(rewrite fix (when (match ?n (CallExpr callee: "old"))) (replace ?n "done()"))"#)
        .unwrap();
    assert!(changes.diff.contains("done()"));
    assert_eq!(snap.root(file).unwrap().text(), source);
    let id = ws.add_file("utf.py", "# 中🐋\n").unwrap();
    assert_eq!(ws.snapshot().position(id, 9).unwrap(), [0, 9, 5, 4]);
    assert!(ws.edit(id, 6, 7, "").is_err());
    assert!(ws.snapshot().position(id, 6).is_err());
}
