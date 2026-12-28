/// Shared owned-value API for Python, Node and wasm-bindgen.
#[macro_export]
macro_rules! export_handles {
    ($class:meta, $methods:meta, $ctor:meta, [$($method:meta),*], $err:ty, $error:path) => {
        #[$class]
        pub struct Workspace { inner: $crate::WorkspaceHandle }
        #[$methods]
        impl Workspace {
            #[$ctor]
            pub fn new() -> Self { Self {inner: Default::default()} }
            $(#[$method])*
            pub fn add_file(&self,path:String,text:String)->Result<u32,$err>{
                self.inner.add_file(&path,&text).map_err($error)
            }
            #[cfg(not(target_arch="wasm32"))]
            $(#[$method])*
            pub fn add_disk_file(&self,path:String)->Result<u32,$err>{
                self.inner.add_disk_file(&path).map_err($error)
            }
            #[cfg(not(target_arch="wasm32"))]
            $(#[$method])*
            pub fn attach_cache(&self,path:String)->Result<(),$err>{
                self.inner.attach_cache(&path).map_err($error)
            }
            $(#[$method])*
            pub fn transaction(&self,files:String)->Result<Vec<u32>,$err>{
                self.inner.transaction(&files).map_err($error)
            }
            $(#[$method])*
            pub fn edit(&self,file:u32,start:u32,end:u32,text:String)->Result<(),$err>{
                self.inner.edit(file,start,end,&text).map_err($error)
            }
            $(#[$method])*
            pub fn snapshot(&self)->WorkspaceSnapshot{WorkspaceSnapshot{inner:self.inner.snapshot()}}
        }

        #[$class]
        pub struct WorkspaceSnapshot {inner:$crate::SnapshotHandle}
        #[$methods]
        impl WorkspaceSnapshot {
            $(#[$method])*
            pub fn root(&self,file:u32)->Result<AstNodeHandle,$err>{
                self.inner.root(file).map(|inner|AstNodeHandle{inner}).map_err($error)
            }
            $(#[$method])*
            pub fn diagnostics(&self)->String{self.inner.diagnostics()}
            $(#[$method])*
            pub fn position(&self,file:u32,byte:u32)->Result<Vec<u32>,$err>{
                self.inner.position(file,byte).map_err($error)
            }
            $(#[$method])*
            pub fn resolve_spans(&self,ids:String)->Result<String,$err>{
                self.inner.resolve_spans(&ids).map_err($error)
            }
            $(#[$method])*
            pub fn query(&self,source:String)->Result<QuerySession,$err>{
                self.inner.query(&source).map(|inner|QuerySession{inner}).map_err($error)
            }
        }

        #[$class]
        pub struct AstNodeHandle {inner:$crate::AstNodeHandle}
        #[$methods]
        impl AstNodeHandle {
            $(#[$method])*
            pub fn text(&self)->String{self.inner.text()}
            $(#[$method])*
            pub fn kind(&self)->String{self.inner.kind()}
            $(#[$method])*
            pub fn start(&self)->u32{self.inner.start()}
            $(#[$method])*
            pub fn end(&self)->u32{self.inner.end()}
            $(#[$method])*
            pub fn slot_count(&self)->u32{self.inner.slot_count()}
            $(#[$method])*
            pub fn child(&self,index:u32)->Option<AstNodeHandle>{self.inner.child(index).map(|inner|Self{inner})}
            $(#[$method])*
            pub fn field(&self,name:String)->Option<AstNodeHandle>{self.inner.field(&name).map(|inner|Self{inner})}
            $(#[$method])*
            pub fn field_text(&self,name:String)->Option<String>{self.inner.field_text(&name)}
        }

        #[$class]
        pub struct QuerySession {inner:$crate::QuerySession}
        #[$methods]
        impl QuerySession {
            $(#[$method])*
            pub fn rows(&self)->String{self.inner.rows.clone()}
            $(#[$method])*
            pub fn diff(&self)->String{self.inner.diff.clone()}
        }
    };
}
