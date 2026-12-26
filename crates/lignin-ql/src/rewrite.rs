//! 无损重写原语与四重提交安全守卫（规格 05 §4.3）

use std::collections::{BTreeMap, BTreeSet};

use lignin_base::{CanonicalAstId, DeclId};
use lignin_sem::Namespace;
use lignin_syntax::{GreenSubtree, NodeOrigin, RewriteOriginMap};
use thiserror::Error;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlotRewriteMeta {
    pub min_bp: u8,
    pub ctx_mask: u8,
}

#[derive(Clone, Debug)]
pub enum RewriteAction {
    Replace {
        target: CanonicalAstId,
        replacement: GreenSubtree,
        allow_rebind: bool,
    },
    Delete {
        target: CanonicalAstId,
    },
    InsertBefore {
        anchor: CanonicalAstId,
        snippet: GreenSubtree,
    },
    InsertAfter {
        anchor: CanonicalAstId,
        snippet: GreenSubtree,
    },
}

#[derive(Clone, Debug, Default)]
pub struct RewritePlan {
    pub actions: Vec<RewriteAction>,
}

/// 守卫一：运算符优先级 + 子树级 ctx 禁令双重自动加括号判定（规格 05 §4.3）
#[inline]
pub const fn needs_parens(child_bp: u8, child_ctx_hazard_mask: u8, slot_meta: SlotRewriteMeta) -> bool {
    child_bp < slot_meta.min_bp || (child_ctx_hazard_mask & slot_meta.ctx_mask) != 0
}

/// 守卫二：Token 粘连边界探针（检测 `return`+`x`、`-`+`-a`、`>`+`>` 等融合风险）
pub fn needs_token_separator(left: &str, right: &str) -> bool {
    let (Some(lc), Some(rc)) = (left.chars().last(), right.chars().next()) else {
        return false;
    };
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    if is_word(lc) && is_word(rc) {
        return true;
    }
    matches!(
        (lc, rc),
        ('-', '-') | ('+', '+') | ('>', '>') | ('<', '<') | ('=', '=') | ('/', '/') | ('/', '*')
    )
}

/// 守卫三：缩进语言相对缩进重排（跳过多行字符串内部物理换行，负向平移 saturating_sub）
pub fn reindent_snippet(snippet: &str, target_indent: &str, delta_spaces: isize) -> String {
    let mut out = String::with_capacity(snippet.len() + 32);
    let mut in_triple_quote = false;
    let lines: Vec<&str> = snippet.split('\n').collect();
    for (idx, line) in lines.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        if in_triple_quote {
            out.push_str(line);
        } else if line.trim().is_empty() {
            // 空行不加多余尾空白
        } else if idx == 0 {
            out.push_str(target_indent);
            out.push_str(line.trim_start_matches([' ', '\t']));
        } else if delta_spaces >= 0 {
            out.push_str(&" ".repeat(delta_spaces as usize));
            out.push_str(line);
        } else {
            let strip = (-delta_spaces) as usize;
            let leading = line.bytes().take_while(|&b| b == b' ').count();
            let remove = leading.min(strip);
            out.push_str(&line[remove..]);
        }
        // 简单跟踪三引号多行字符串
        let triples = line.matches("\"\"\"").count() + line.matches("'''").count();
        if triples % 2 == 1 {
            in_triple_quote = !in_triple_quote;
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum HygieneError {
    #[error("accidental capture/shadowing on ref {ref_id:?}: expected {expected:?}, got {actual:?}")]
    BindingChanged {
        ref_id: CanonicalAstId,
        expected: Option<DeclId>,
        actual: Option<DeclId>,
    },
    #[error("duplicate definition in scope for namespace {namespace:?} name `{name}`")]
    DuplicateDefinition {
        namespace: Namespace,
        name: String,
    },
}

/// 守卫四：基于 RewriteOriginMap 与只读 ShadowSemanticOverlay 的事务后态语义卫生校验
#[derive(Clone, Debug, Default)]
pub struct ShadowSemanticOverlay {
    pub pre_bindings: BTreeMap<CanonicalAstId, DeclId>,
    pub post_bindings: BTreeMap<CanonicalAstId, DeclId>,
    pub decl_remaps: BTreeMap<DeclId, DeclId>,
    pub post_defs: Vec<(u32, Namespace, String)>,
}

impl ShadowSemanticOverlay {
    pub fn verify_hygiene(&self, origin_map: &RewriteOriginMap) -> Result<(), Vec<HygieneError>> {
        let mut errors = Vec::new();

        // 1. 校验所有 Preserved 与 ReplacedFrom { allow_rebind: false } 的引用决议未被意外改变
        for origin in origin_map.origins.iter() {
            let old_ref = match origin {
                NodeOrigin::Preserved(id) => *id,
                NodeOrigin::ReplacedFrom {
                    old_id,
                    allow_rebind: false,
                } => *old_id,
                _ => continue,
            };
            if let Some(&old_decl) = self.pre_bindings.get(&old_ref) {
                let expected = self
                    .decl_remaps
                    .get(&old_decl)
                    .copied()
                    .unwrap_or(old_decl);
                let actual = self.post_bindings.get(&old_ref).copied();
                if actual != Some(expected) {
                    errors.push(HygieneError::BindingChanged {
                        ref_id: old_ref,
                        expected: Some(expected),
                        actual,
                    });
                }
            }
        }

        // 2. 检查同作用域同命名空间新增重定义冲突
        let mut seen: BTreeSet<(u32, Namespace, &str)> = BTreeSet::new();
        for (scope, ns, name) in &self.post_defs {
            if !seen.insert((*scope, *ns, name.as_str())) {
                errors.push(HygieneError::DuplicateDefinition {
                    namespace: *ns,
                    name: name.clone(),
                });
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lignin_base::{BoundaryId, FileId, LocalNodeIndex};

    #[test]
    fn guard_1_parens_bp_and_ctx() {
        let meta = SlotRewriteMeta { min_bp: 50, ctx_mask: 0b0001 };
        assert!(needs_parens(40, 0, meta));
        assert!(needs_parens(100, 0b0001, meta)); // Go `if (T{}) {}`
        assert!(!needs_parens(60, 0, meta));
    }

    #[test]
    fn guard_2_token_fusion() {
        assert!(needs_token_separator("return", "x"));
        assert!(needs_token_separator("-", "-a"));
        assert!(needs_token_separator(">", ">"));
        assert!(!needs_token_separator("(", "x"));
    }

    #[test]
    fn guard_3_reindent_preserves_multiline_string() {
        let snippet = "def f():\n    s = \"\"\"\nkeep_col_0\n\"\"\"\n    return s";
        let out = reindent_snippet(snippet, "    ", 4);
        assert!(out.contains("\nkeep_col_0\n"));
        assert!(out.starts_with("    def f():"));
    }

    #[test]
    fn guard_4_hygiene_blocks_capture_and_allows_coordinated_rename() {
        let ref_id = CanonicalAstId::new(FileId(1), BoundaryId::ROOT, LocalNodeIndex(1));
        let origin_map = RewriteOriginMap {
            boundary_id: BoundaryId::ROOT,
            origins: Box::new([NodeOrigin::Preserved(ref_id)]),
            renamed_boundaries: Box::new([]),
        };

        // Accidental capture
        let mut bad = ShadowSemanticOverlay::default();
        bad.pre_bindings.insert(ref_id, DeclId(1));
        bad.post_bindings.insert(ref_id, DeclId(2));
        assert!(bad.verify_hygiene(&origin_map).is_err());

        // Coordinated rename (decl 1 -> decl 2)
        let mut good = ShadowSemanticOverlay::default();
        good.pre_bindings.insert(ref_id, DeclId(1));
        good.decl_remaps.insert(DeclId(1), DeclId(2));
        good.post_bindings.insert(ref_id, DeclId(2));
        assert!(good.verify_hygiene(&origin_map).is_ok());
    }
}
