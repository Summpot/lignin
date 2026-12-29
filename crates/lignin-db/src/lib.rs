pub mod cache;
pub mod db;
mod expansion;
pub mod handle;
pub use expansion::ExpandedBlock;
mod portable;
pub mod project;
pub mod rewrite;
pub mod scc;
mod signature;
pub mod vfs;
pub mod workspace;

pub use cache::{
    BlockFactSliceEntry, CachedArtifactEnvelope, DiskCache, FileFactSlicePack,
    HydratedFileFactPack, HydratedPackCache, L1BoundaryMeta, L1CoreKey, L1FactSliceKey,
    L1FileHeader, L2BodyFactsKey, L2SccInterfaceKey, SerializedAstId, SerializedFactSlice,
    SerializedFactValue, SerializedSccInterface, SerializedTypeTerm, pack_fact_slice_envelope,
    relocate_fact_slice_envelope,
};
pub use db::{
    BoundaryBlockInput, DbSharedState, FileSkeletonInput, LanguageBundle, LigninDatabase, LigninDb,
    SkeletonBoundaryMeta, WorkspaceLayoutInput, body_scope_graph_query,
    body_semantic_resolution_query, boundary_cfg_query, boundary_edb_facts_query,
    boundary_interface_summary, file_import_edges_query, materialize_ast_ids,
    materialize_body_resolution, materialize_body_scope_graph, materialize_green,
    module_interface_graph_query, module_interface_query, package_scope_graph_query,
    resolve_scc_interfaces_query, unit_scc_key_query, workspace_scc_graph_query,
};
pub use handle::{
    ArenaBudgetLru, Evictable, EvictableAstIdMapHandle, EvictableBodySemHandle,
    EvictableGreenHandle, FileHandleRegistry, LruSlotKey,
};
pub use project::{
    CanonicalUnitKey, CompilationUnit, GoConfig, GoModInfo, GoProjectDiscoverer, ImportKind,
    ImportRequest, ImportResolution, LigProjectDiscoverer, LigninConfig, PluginConfig,
    ProjectDiscoverer, ProjectDiscovererHook, ProjectMapping, PythonConfig,
    PythonProjectDiscoverer, TargetProfile, UnresolvedReason, WorkspaceLayout,
    eval_go_build_constraint, matches_go_filename_constraints, parse_go_build_directives,
    parse_go_mod, parse_go_vendor_modules, parse_go_work, parse_pth_file,
};
pub use salsa::Cancelled;
pub use scc::{
    CanonicalSccKey, MAX_CYCLE_ITERS, SccInterfaceResult, condense_sccs, resolve_scc_interfaces,
};
pub use vfs::{EncodingStatus, RootKind, Vfs, VfsFileEntry, VfsPath, VfsRevision, VfsSnapshot};
pub use workspace::{
    DatalogBridge, DatalogSession, ResolvedSpan, Workspace, WorkspaceSnapshot, WorkspaceTransaction,
};
