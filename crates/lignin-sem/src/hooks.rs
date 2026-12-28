//! Tier B 受控纯函数扩展槽与宏展开保护契约（规格 09 §2）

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

pub struct LocalSemanticView<'a> {
    pub graph: &'a ScopeGraph,
    pub cfg: &'a ScopeLanguageConfig,
}

/// 槽位 1：参数依赖查找（ADL）、重载决议、Rust Trait 方法查找
pub trait MemberResolutionHook: Send + Sync + 'static {
    fn resolve_member(
        &self,
        view: &LocalSemanticView<'_>,
        recv_type: &TypeTerm,
        arg_types: &[TypeTerm],
        member_name: &str,
    ) -> HookResolution;
}

/// 槽位 2：条件类型 / 映射类型 / 关联类型归约
pub trait TypeReductionHook: Send + Sync + 'static {
    fn reduce_type(&self, term: &TypeTerm) -> Result<TypeTerm, Diagnostic>;
}

/// 双向宏展开血缘表（保障诊断溯源并拦截对宏合成区间的 `(rewrite ...)`，规格 09 §2.1）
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

/// 槽位 3：语法 / Token-Tree 级宏展开（原始 GreenArena 保持不可变）
pub trait MacroExpansionHook: Send + Sync + 'static {
    fn expand_macro(
        &self,
        call_node: &GreenSubtree,
        syntax: &dyn lignin_std::SyntaxDriver,
    ) -> Result<MacroExpansionOutput, Diagnostic>;
}

/// Stage 0 词法前预处理器输出（如 C/C++ `#define` / `#ifdef`，默认禁止写回）
#[derive(Clone, Debug)]
pub struct PreprocessedSource {
    pub text: Arc<str>,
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
