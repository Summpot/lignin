use std::sync::Arc;
uniffi::setup_scaffolding!();

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum LigninError {
    #[error("{detail}")]
    InvalidInput { detail: String },
}
impl From<String> for LigninError {
    fn from(detail: String) -> Self {
        Self::InvalidInput { detail }
    }
}

#[derive(uniffi::Object)]
pub struct Workspace(lignin_ffi::WorkspaceHandle);
#[uniffi::export]
impl Workspace {
    #[uniffi::constructor]
    pub fn new() -> Arc<Self> {
        Arc::new(Self(Default::default()))
    }
    pub fn add_file(&self, path: String, text: String) -> Result<u32, LigninError> {
        Ok(self.0.add_file(&path, &text)?)
    }
    pub fn add_disk_file(&self, path: String) -> Result<u32, LigninError> {
        Ok(self.0.add_disk_file(&path)?)
    }
    pub fn attach_cache(&self, path: String) -> Result<(), LigninError> {
        Ok(self.0.attach_cache(&path)?)
    }
    pub fn transaction(&self, files: String) -> Result<Vec<u32>, LigninError> {
        Ok(self.0.transaction(&files)?)
    }
    pub fn edit(&self, file: u32, start: u32, end: u32, text: String) -> Result<(), LigninError> {
        Ok(self.0.edit(file, start, end, &text)?)
    }
    pub fn snapshot(&self) -> Arc<WorkspaceSnapshot> {
        Arc::new(WorkspaceSnapshot(self.0.snapshot()))
    }
}

#[derive(uniffi::Object)]
pub struct WorkspaceSnapshot(lignin_ffi::SnapshotHandle);
#[uniffi::export]
impl WorkspaceSnapshot {
    pub fn root(&self, file: u32) -> Result<Arc<AstNodeHandle>, LigninError> {
        Ok(Arc::new(AstNodeHandle(self.0.root(file)?)))
    }
    pub fn diagnostics(&self) -> String {
        self.0.diagnostics()
    }
    pub fn position(&self, file: u32, byte: u32) -> Result<Vec<u32>, LigninError> {
        Ok(self.0.position(file, byte)?)
    }
    pub fn resolve_spans(&self, ids: String) -> Result<String, LigninError> {
        Ok(self.0.resolve_spans(&ids)?)
    }
    pub fn query(&self, source: String) -> Result<Arc<QuerySession>, LigninError> {
        Ok(Arc::new(QuerySession(self.0.query(&source)?)))
    }
}

#[derive(uniffi::Object)]
pub struct AstNodeHandle(lignin_ffi::AstNodeHandle);
#[uniffi::export]
impl AstNodeHandle {
    pub fn text(&self) -> String {
        self.0.text()
    }
    pub fn kind(&self) -> String {
        self.0.kind()
    }
    pub fn start(&self) -> u32 {
        self.0.start()
    }
    pub fn end(&self) -> u32 {
        self.0.end()
    }
    pub fn slot_count(&self) -> u32 {
        self.0.slot_count()
    }
    pub fn child(&self, index: u32) -> Option<Arc<Self>> {
        self.0.child(index).map(|inner| Arc::new(Self(inner)))
    }
    pub fn field(&self, name: String) -> Option<Arc<Self>> {
        self.0.field(&name).map(|inner| Arc::new(Self(inner)))
    }
    pub fn field_text(&self, name: String) -> Option<String> {
        self.0.field_text(&name)
    }
}

#[derive(uniffi::Object)]
pub struct QuerySession(lignin_ffi::QuerySession);
#[uniffi::export]
impl QuerySession {
    pub fn rows(&self) -> String {
        self.0.rows.clone()
    }
    pub fn diff(&self) -> String {
        self.0.diff.clone()
    }
}

impl From<lignin_ffi::views::SyntaxError> for LigninError {
    fn from(error: lignin_ffi::views::SyntaxError) -> Self {
        Self::from(error.to_string())
    }
}

macro_rules! bind_views {
    ([] $lang:ident {
        $($class:ident $rust:ident
            [$($text:ident)*] [$($opt_text:ident)*]
            [$($child:ident $ty:ident)*] [$($opt:ident $optional:ident)*]
            [$($list:ident $item:ident)*]
        )*
    })=>{
        $(
            #[derive(uniffi::Object)]
            pub struct $class(lignin_ffi::views::TypedNode<lignin_ffi::views::$lang::$rust>);
            #[uniffi::export]
            impl $class {
                #[uniffi::constructor]
                pub fn cast(node:Arc<AstNodeHandle>)->Result<Arc<Self>,LigninError>{
                    Ok(Arc::new(Self(lignin_ffi::views::TypedNode::cast(&node.0)?)))
                }
                pub fn node(&self)->Arc<AstNodeHandle>{Arc::new(AstNodeHandle(self.0.node()))}
                $(
                    pub fn $text(&self)->Result<String,LigninError>{
                        Ok(self.0.token(self.0.ast.$text()?))
                    }
                )*
                $(
                    pub fn $opt_text(&self)->Option<String>{
                        self.0.ast.$opt_text().map(|t|self.0.token(t))
                    }
                )*
                $(
                    pub fn $child(&self)->Result<Arc<$ty>,LigninError>{
                        Ok(Arc::new($ty(self.0.child(self.0.ast.$child()?))))
                    }
                )*
                $(
                    pub fn $opt(&self)->Option<Arc<$optional>>{
                        self.0.ast.$opt().map(|child|Arc::new($optional(self.0.child(child))))
                    }
                )*
                $(
                    pub fn $list(&self)->Result<Vec<Arc<$item>>,LigninError>{
                        self.0.ast.$list().map(|entry|Ok(Arc::new($item(self.0.child(entry?))))).collect()
                    }
                )*
            }
        )*
    };
}

lignin_ffi::export_views!(bind_views []);
