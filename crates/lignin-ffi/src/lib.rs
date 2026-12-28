//! Owned, thread-safe entry points shared by native and WebAssembly language bindings.
use lignin_base::diag::io_error;
use lignin_base::{CanonicalAstId, FileId, LanguageId, LineIndex, TextRange, TextSize};
use lignin_db::{
    DatalogSession, DiskCache, LanguageBundle, LigninDb, RootKind, VfsPath, Workspace,
};
use lignin_lang_go::{GoLanguage, ast as go_ast};
use lignin_lang_lig::{LigLanguage, ast as lig_ast};
use lignin_lang_python::{PythonLanguage, ast as py_ast};
use lignin_ql::FactValue;
use lignin_sem::{CfgSyntaxKinds, StaticSemanticLanguage, TableDrivenSemanticDriver};
use lignin_std::StaticSyntaxAdapter;
use lignin_syntax::{GreenSubtree, SyntaxNode};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

mod builtins;
pub mod rewrite;
pub use builtins::builtin_workspace;
pub type TargetFile = (FileId, PathBuf, LanguageId);

fn language(path: &str) -> Result<LanguageId, String> {
    match Path::new(path).extension().and_then(|v| v.to_str()) {
        Some("lig") => Ok(LanguageId(0)),
        Some("py" | "pyi") => Ok(LanguageId(1)),
        Some("go") => Ok(LanguageId(2)),
        _ => Err(format!("unsupported source path {path}")),
    }
}

#[derive(Clone)]
pub struct WorkspaceHandle(Arc<Mutex<Workspace>>);

impl Default for WorkspaceHandle {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(builtin_workspace())))
    }
}

pub fn parse_summary(tree: &lignin_syntax::LigninFileTree) -> Vec<u32> {
    let mut summary = vec![
        tree.live_root.text_len().0,
        tree.boundaries.entries.len() as u32,
        tree.diagnostics.len() as u32,
    ];
    for chunk in tree.live_root.arena.structural_digest.0.chunks_exact(4) {
        summary.push(u32::from_le_bytes(chunk.try_into().unwrap()));
    }
    summary
}

impl WorkspaceHandle {
    pub fn parse_summary(&self, lang: LanguageId, text: &str) -> Result<Vec<u32>, String> {
        let driver = self
            .0
            .lock()
            .shared()
            .languages
            .read()
            .get(&lang)
            .ok_or("unknown language")?
            .syntax
            .clone();
        let tree = driver.parse_file(text, None);
        Ok(parse_summary(&tree))
    }

    pub fn add_pack_file(
        &self,
        syntax: Arc<dyn lignin_std::SyntaxDriver>,
        tables: &lignin_std::OwnedSemFactTables,
        schema: &BTreeMap<u16, (String, Vec<(String, usize)>)>,
        path: &str,
        text: &str,
    ) -> Result<u32, String> {
        let id = syntax.language_id();
        if id.0 < 3 || text.len() > u32::MAX as usize {
            return Err("invalid language ID or source length".into());
        }
        let mut ws = self.0.lock();
        let installed = ws
            .shared()
            .languages
            .read()
            .get(&id)
            .map(|l| l.syntax.digest());
        match installed {
            None => ws.register_table_language(syntax, Arc::new(tables.clone()), schema.clone()),
            Some(digest) if digest != syntax.digest() => return Err("language ID conflict".into()),
            _ => {}
        }
        Ok(ws
            .add_file(VfsPath::new(path), RootKind::Workspace, id, text)
            .0)
    }

    pub fn register_member_hook(
        &self,
        hook: Arc<dyn lignin_sem::MemberResolutionHook>,
    ) -> Result<(), String> {
        let mut ws = self.0.lock();
        if ws.snapshot().vfs.files().next().is_some() {
            return Err("register hooks before loading source files".into());
        }
        ws.register_member_hook(hook);
        Ok(())
    }
    pub fn register_type_hook(
        &self,
        hook: Arc<dyn lignin_sem::TypeReductionHook>,
    ) -> Result<(), String> {
        let mut ws = self.0.lock();
        if ws.snapshot().vfs.files().next().is_some() {
            return Err("register hooks before loading source files".into());
        }
        ws.register_type_hook(hook);
        Ok(())
    }

    pub fn attach_cache(&self, path: &str) -> Result<(), String> {
        let cache = DiskCache::open_shared(Path::new(path)).map_err(|e| io_error(path, e))?;
        self.0.lock().attach_disk_cache(cache);
        Ok(())
    }
    pub fn add_file(&self, path: &str, text: &str) -> Result<u32, String> {
        let lang = language(path)?;
        if text.len() > u32::MAX as usize {
            return Err("source exceeds 32-bit offsets".into());
        }
        Ok(self
            .0
            .lock()
            .add_file(VfsPath::new(path), RootKind::Workspace, lang, text)
            .0)
    }
    pub fn add_disk_file(&self, path: &str) -> Result<u32, String> {
        self.0
            .lock()
            .add_disk_file(Path::new(path), RootKind::Workspace, language(path)?)
            .map(|id| id.0)
            .map_err(|e| io_error(path, e))
    }
    pub fn transaction(&self, files: &str) -> Result<Vec<u32>, String> {
        let batch: BTreeMap<String, String> =
            serde_json::from_str(files).map_err(|e| e.to_string())?;
        let inputs = batch
            .into_iter()
            .map(|(path, text)| Ok((language(&path)?, VfsPath::new(path), text)))
            .collect::<Result<Vec<_>, String>>()?;
        Ok(self
            .0
            .lock()
            .transaction(move |tx| {
                for (lang, path, text) in inputs {
                    tx.set_file(path, RootKind::Workspace, lang, text);
                }
            })
            .into_iter()
            .map(|id| id.0)
            .collect())
    }
    pub fn edit(&self, file: u32, start: u32, end: u32, text: &str) -> Result<(), String> {
        let mut ws = self.0.lock();
        let file = FileId(file);
        let snap = ws.snapshot();
        if !snap.vfs.allows_rewrite(file) {
            return Err("unknown or read-only file".into());
        }
        let source = snap.vfs.text(file).ok_or("file text not resident")?;
        if source.get(start as usize..end as usize).is_none() {
            return Err("invalid UTF-8 byte range".into());
        }
        if source.len() - (end - start) as usize + text.len() > u32::MAX as usize {
            return Err("source exceeds 32-bit offsets".into());
        }
        drop(snap);
        ws.edit_file(file, TextRange::new(TextSize(start), TextSize(end)), text);
        Ok(())
    }
    pub fn snapshot(&self) -> SnapshotHandle {
        SnapshotHandle(Arc::new(Mutex::new(self.0.lock().snapshot())))
    }
}

#[derive(Clone)]
pub struct SnapshotHandle(Arc<Mutex<lignin_db::WorkspaceSnapshot>>);

impl SnapshotHandle {
    pub fn root(&self, file: u32) -> Result<AstNodeHandle, String> {
        let snap = self.0.lock().clone();
        let fid = FileId(file);
        let input = snap.file_skeleton_input(fid).ok_or("unknown file")?;
        let lang = *input.language(&snap.db);
        let green = if let Some(tree) = snap.tree(fid) {
            tree.live_root.clone()
        } else {
            let text = snap
                .vfs
                .load_analysis_text(fid)
                .map_err(|e| e.to_string())?;
            snap.db.shared().languages.read()[&lang]
                .syntax
                .parse_file(&text, None)
                .live_root
        };
        let bundle = snap.db.shared().languages.read()[&lang].clone();
        Ok(AstNodeHandle {
            syntax: bundle.syntax,
            facts: bundle.facts.ok_or("missing syntax schema")?,
            green,
            offset: 0,
        })
    }
    pub fn diagnostics(&self) -> String {
        let snap = self.0.lock().clone();
        let mut out = Vec::new();
        for (&file, entry) in snap.vfs.files() {
            for d in snap.diagnostics(file) {
                out.push(json!({"file":file.0,"path":entry.path.as_str(),"code":d.code.0,"message":d.message.as_ref(),"start":d.range.start.0,"end":d.range.end.0,"severity":format!("{:?}",d.severity)}));
            }
        }
        Value::Array(out).to_string()
    }
    pub fn position(&self, file: u32, byte: u32) -> Result<Vec<u32>, String> {
        let text = self
            .0
            .lock()
            .vfs
            .text(FileId(file))
            .ok_or("missing source")?;
        if !text.is_char_boundary(byte as usize) {
            return Err("invalid UTF-8 offset".into());
        }
        let index = LineIndex::new(&text);
        let off = TextSize(byte);
        let pos = index.line_col_utf8(off);
        Ok(vec![
            pos.line,
            pos.col,
            index.line_col_utf16(&text, off).col,
            index.line_col_scalar(&text, off).col,
        ])
    }
    pub fn resolve_spans(&self, ids: &str) -> Result<String, String> {
        let snap = self.0.lock().clone();
        let keys: Vec<String> = serde_json::from_str(ids).map_err(|e| e.to_string())?;
        let mut ids = Vec::new();
        for key in keys {
            let Some((file, rest)) = key.split_once(':') else {
                return Err("invalid AST id".into());
            };
            let Some((block, local)) = rest.split_once(':') else {
                return Err("invalid AST id".into());
            };
            ids.push(CanonicalAstId::new(
                FileId(file.parse().map_err(|_| "invalid file")?),
                lignin_base::BoundaryId(block.parse().map_err(|_| "invalid block")?),
                lignin_base::LocalNodeIndex(local.parse().map_err(|_| "invalid node")?),
            ));
        }
        let spans = snap.resolve_spans(&ids);
        if spans.len() != ids.len() {
            return Err("AST id missing from this snapshot".into());
        }
        Ok(Value::Array(spans.into_iter().map(|s|json!({"file":s.file.0,"path":s.path.as_str(),"line":s.line_col.line,"column":s.line_col.col})).collect()).to_string())
    }
    pub fn query(&self, source: &str) -> Result<QuerySession, String> {
        let prog = lignin_ql::parse_ligq(source)?;
        let snap = self.0.lock().clone();
        let sess = DatalogSession::run_program(&snap, &prog).map_err(|e| e.to_string())?;
        let mut rows = Vec::new();
        for query in &prog.queries {
            for tuple in sess.engine.relation(&query.rule.head.predicate) {
                let values=tuple.0.iter().map(|value|match value{
                    FactValue::Ast(id)=>sess.bridge.interns.resolve_canonical(*id).map_or(Value::Null,|id|json!({"ast":format!("{}:{}:{}",id.file.0,id.boundary.0,id.local.0)})),
                    FactValue::Int(i)=>json!(i),
                    FactValue::Str(s)=>json!(s.as_ref()),
                    FactValue::Sym(sym)=>json!(snap.db.shared().interner.resolve(*sym).as_ref()),
                    FactValue::Type(ty)=>json!({"type":ty.0}),
                }).collect::<Vec<_>>();
                rows.push(json!({"kind":query.emit.kind,"bindings":values}));
            }
        }
        let mut diff = String::new();
        if !prog.rewrites.is_empty() {
            let mut workspace = builtin_workspace();
            let mut targets = Vec::new();
            for (&id, entry) in snap.vfs.files() {
                let Some(input) = snap.file_skeleton_input(id) else {
                    continue;
                };
                let lang = *input.language(&snap.db);
                if lang.0 >= 3 {
                    return Err("rewrite requires a typed syntax adapter".into());
                }
                let text = snap
                    .vfs
                    .load_or_verify_text(id)
                    .map_err(|e| e.to_string())?;
                let fid = workspace.add_file(
                    entry.path.clone(),
                    if snap.vfs.allows_rewrite(id) {
                        RootKind::Workspace
                    } else {
                        RootKind::Library
                    },
                    lang,
                    &text,
                );
                targets.push((fid, PathBuf::from(entry.path.as_str()), lang));
            }
            for change in rewrite::plan(&mut workspace, &targets, &prog)? {
                diff.push_str(&change.diff);
            }
        }
        Ok(QuerySession {
            rows: Value::Array(rows).to_string(),
            diff,
        })
    }
}

#[derive(Clone)]
pub struct QuerySession {
    pub rows: String,
    pub diff: String,
}

#[derive(Clone)]
pub struct AstNodeHandle {
    green: GreenSubtree,
    offset: u32,
    syntax: Arc<dyn lignin_std::SyntaxDriver>,
    facts: Arc<dyn lignin_ql::FactProjector>,
}

impl AstNodeHandle {
    pub fn text(&self) -> String {
        self.green.text(|kind| self.syntax.static_token_text(kind))
    }
    pub fn kind(&self) -> String {
        self.facts
            .node_schema(self.green.kind())
            .map_or("Unknown", |(name, _)| name)
            .to_owned()
    }
    pub fn start(&self) -> u32 {
        self.offset
    }
    pub fn end(&self) -> u32 {
        self.offset + self.green.text_len().0
    }
    pub fn slot_count(&self) -> u32 {
        self.green.arena.node_slots(self.green.node).len() as u32
    }
    pub fn child(&self, idx: u32) -> Option<Self> {
        let node = SyntaxNode::new_root(self.green.clone())
            .child_at_slot(idx as usize, |kind| self.syntax.static_token_text(kind))?;
        Some(Self {
            green: node.green().clone(),
            offset: self.offset + node.text_range().start.0,
            syntax: self.syntax.clone(),
            facts: self.facts.clone(),
        })
    }
    fn slot(&self, field: &str) -> Option<usize> {
        self.facts
            .node_schema(self.green.kind())?
            .1
            .iter()
            .find(|t| t.0 == field)
            .map(|t| t.1)
    }
    pub fn field(&self, name: &str) -> Option<Self> {
        self.child(self.slot(name)? as u32)
    }
    pub fn field_text(&self, name: &str) -> Option<String> {
        let index = self.slot(name)?;
        if let Some(child) = self.child(index as u32) {
            return Some(child.text());
        }
        let text = |kind| self.syntax.static_token_text(kind);
        Some(
            SyntaxNode::new_root(self.green.clone())
                .token_at_slot(index, text)?
                .text(text)
                .to_owned(),
        )
    }
}

mod exports;
