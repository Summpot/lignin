//! Tier B hooks for pure semantic operations and safeguards for macro expansion.

use std::collections::BTreeMap;
use std::sync::Arc;

use lignin_base::{CanonicalAstId, DeclId, Diagnostic, TextRange};
use lignin_syntax::GreenSubtree;

use crate::scope::{ScopeGraph, ScopeLanguageConfig};
use crate::types::TypeTerm;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HookResolution {
    Resolved(Vec<DeclId>),
    Fallback,
    PluginFault(Diagnostic),
}

/// The active database handle owns this signal. The host can interrupt a running
/// synchronous hook without waiting for the next cooperative cancellation check.
#[derive(Clone)]
pub struct HookControl {
    cancelled: Arc<dyn Fn() -> bool + Send + Sync>,
    cancel: Arc<dyn Fn() + Send + Sync>,
    active: Arc<std::sync::Mutex<Vec<std::sync::Weak<Interrupt>>>>,
}

type Interrupt = dyn Fn() + Send + Sync;

impl HookControl {
    pub fn new(
        cancelled: impl Fn() -> bool + Send + Sync + 'static,
        cancel: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self {
            cancelled: Arc::new(cancelled),
            cancel: Arc::new(cancel),
            active: Default::default(),
        }
    }

    pub fn is_cancelled(&self) -> bool {
        (self.cancelled)()
    }

    pub fn cancel(&self) {
        (self.cancel)();
        let targets = self
            .active
            .lock()
            .unwrap()
            .iter()
            .filter_map(std::sync::Weak::upgrade)
            .collect::<Vec<_>>();
        for wake in targets {
            wake();
        }
    }

    /// Retain the returned registration for the lifetime of the synchronous invocation.
    pub fn on_interrupt(&self, wake: impl Fn() + Send + Sync + 'static) -> Arc<Interrupt> {
        let wake: Arc<Interrupt> = Arc::new(wake);
        {
            let mut active = self.active.lock().unwrap();
            active.retain(|entry| entry.strong_count() != 0);
            active.push(Arc::downgrade(&wake));
        }
        if self.is_cancelled() {
            wake();
        }
        wake
    }
}

impl Default for HookControl {
    fn default() -> Self {
        use std::sync::atomic::{AtomicBool, Ordering};
        let signal = Arc::new(AtomicBool::new(false));
        let flag = signal.clone();
        Self::new(
            move || flag.load(Ordering::Acquire),
            move || signal.store(true, Ordering::Release),
        )
    }
}

pub struct LocalSemanticView<'a> {
    pub control: &'a HookControl,
    pub graph: &'a ScopeGraph,
    pub cfg: &'a ScopeLanguageConfig,
}

/// Hook 1 handles argument-dependent lookup, overload resolution and Rust trait method lookup.
pub trait MemberResolutionHook: Send + Sync + 'static {
    fn resolve_member(
        &self,
        view: &LocalSemanticView<'_>,
        recv_type: &TypeTerm,
        arg_types: &[TypeTerm],
        member_name: &str,
    ) -> HookResolution;
}

pub struct TypeReductionContext<'a> {
    pub control: &'a HookControl,
    pub interfaces: &'a [&'a crate::ModuleInterfaceGraph],
}

/// Hook 2 reduces conditional, mapped and associated types.
pub trait TypeReductionHook: Send + Sync + 'static {
    fn reduce_type(
        &self,
        term: &TypeTerm,
        context: &TypeReductionContext<'_>,
    ) -> Result<TypeTerm, Diagnostic>;
}

/// Links an expanded node to its call and definition sites so diagnostics can trace its origin
/// and rewrites can reject synthesized spans.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExpansionEntry {
    pub expanded_id: CanonicalAstId,
    pub call_site: TextRange,
    pub def_site: TextRange,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExpansionMap {
    by_expanded: BTreeMap<CanonicalAstId, ExpansionEntry>,
}

impl ExpansionMap {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, entry: ExpansionEntry) {
        self.by_expanded.insert(entry.expanded_id, entry);
    }

    pub fn entries(&self) -> impl Iterator<Item = &ExpansionEntry> {
        self.by_expanded.values()
    }

    pub fn expanded_at(&self, call_site: TextRange) -> impl Iterator<Item = CanonicalAstId> + '_ {
        self.entries()
            .filter(move |entry| entry.call_site == call_site)
            .map(|entry| entry.expanded_id)
    }

    pub fn lookup(&self, expanded_id: CanonicalAstId) -> Option<&ExpansionEntry> {
        self.by_expanded.get(&expanded_id)
    }

    #[inline]
    pub fn is_macro_synthesized(&self, id: CanonicalAstId) -> bool {
        self.by_expanded.contains_key(&id)
    }
}

#[derive(Clone, Debug)]
pub struct MacroExpansionOutput {
    pub virtual_arena: GreenSubtree,
    pub expansion_map: ExpansionMap,
}

/// Hook 3 expands syntax or token trees while keeping the original `GreenArena` immutable.
pub trait MacroExpansionHook: Send + Sync + 'static {
    fn expand_macro(
        &self,
        call_node: &GreenSubtree,
        syntax: &dyn lignin_std::SyntaxDriver,
        control: &HookControl,
    ) -> Result<MacroExpansionOutput, Diagnostic>;
}

/// Output of preprocessing before lexing, such as C or C++ `#define` and `#ifdef` expansion.
/// Preprocessed sources are read-only by default.
#[derive(Clone, Debug)]
pub struct PreprocessedSource {
    pub text: Arc<str>,
    /// Effective compilation symbols after file-local directives, if known.
    pub symbols: Option<std::collections::BTreeSet<String>>,
    pub line_map: Box<[(u32, u32)]>,
    pub allows_rewrite: bool,
}

pub trait PreprocessSourceHook: Send + Sync + 'static {
    fn preprocess(&self, raw_source: &str) -> Result<PreprocessedSource, Diagnostic>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use lignin_base::{BoundaryId, FileId, LocalNodeIndex, TextSize};

    #[test]
    fn expansion_map_tracks_origin_and_flags_macro_nodes() {
        let mut map = ExpansionMap::new();
        let exp_id = CanonicalAstId::new(FileId(1), BoundaryId::ROOT, LocalNodeIndex(9));
        let plain_id = CanonicalAstId::new(FileId(1), BoundaryId::ROOT, LocalNodeIndex(2));
        let call_span = TextRange::new(TextSize(10), TextSize(20));
        let def_span = TextRange::new(TextSize(100), TextSize(130));
        map.register(ExpansionEntry {
            expanded_id: exp_id,
            call_site: call_span,
            def_site: def_span,
        });
        assert!(map.is_macro_synthesized(exp_id));
        assert!(!map.is_macro_synthesized(plain_id));
        assert_eq!(map.lookup(exp_id).unwrap().call_site, call_span);
        assert_eq!(map.lookup(exp_id).unwrap().def_site, def_span);
    }
}
