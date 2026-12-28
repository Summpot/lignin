use std::sync::Arc;
uniffi::setup_scaffolding!();

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum Error {
    #[error("{message}")]
    InvalidInput { message: String },
}
impl From<String> for Error {
    fn from(message: String) -> Self {
        Self::InvalidInput { message }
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
    pub fn add_file(&self, path: String, text: String) -> Result<u32, Error> {
        Ok(self.0.add_file(&path, &text)?)
    }
    pub fn add_disk_file(&self, path: String) -> Result<u32, Error> {
        Ok(self.0.add_disk_file(&path)?)
    }
    pub fn attach_cache(&self, path: String) -> Result<(), Error> {
        Ok(self.0.attach_cache(&path)?)
    }
    pub fn transaction(&self, files: String) -> Result<Vec<u32>, Error> {
        Ok(self.0.transaction(&files)?)
    }
    pub fn edit(&self, file: u32, start: u32, end: u32, text: String) -> Result<(), Error> {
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
    pub fn root(&self, file: u32) -> Result<Arc<AstNodeHandle>, Error> {
        Ok(Arc::new(AstNodeHandle(self.0.root(file)?)))
    }
    pub fn diagnostics(&self) -> String {
        self.0.diagnostics()
    }
    pub fn position(&self, file: u32, byte: u32) -> Result<Vec<u32>, Error> {
        Ok(self.0.position(file, byte)?)
    }
    pub fn resolve_spans(&self, ids: String) -> Result<String, Error> {
        Ok(self.0.resolve_spans(&ids)?)
    }
    pub fn query(&self, source: String) -> Result<Arc<QuerySession>, Error> {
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
