//! Lossless rewriting with template interpolation, unified diffs and four safety checks before
//! committing edits.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use lignin_base::{BoundaryId, CanonicalAstId, DeclId, FileId, LocalNodeIndex, NodeId, RuleId};
use lignin_sem::{ExpansionMap, Namespace};
use lignin_std::{SyntaxDriver, TemplateSigil};
use lignin_syntax::{
    DecodedSlot, GreenArena, GreenSubtree, LocalAstIdMap, NodeHeader, NodeOrigin, OverlayBuilder,
    RewriteOriginMap, TaggedSlot, TokenData, TokenFlags, TriviaData, TriviaKind,
    compact_with_origin_map, compute_structural_digest,
};
use thiserror::Error;

use crate::engine::DatalogEngine;
use crate::fact::{BoundaryInternTable, FactValue};
use crate::lang::{LigqRewrite, PipelineStep, RewriteActionSpec, TemplateSpec};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlotRewriteMeta {
    pub min_bp: u32,
    pub ctx_mask: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SourceEncodingGuard {
    #[default]
    Utf8,
    LossyTranscoded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum NewlineFilterKind {
    #[default]
    None,
    LexicalAsi,
    LayoutBlock,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NewlineGuardResult {
    Safe,
    WrapInParens,
    Reject(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndentStyle {
    Spaces(usize),
    Tabs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayoutIndentFrame {
    pub style: IndentStyle,
    pub depth: usize,
}

impl LayoutIndentFrame {
    pub fn render(self) -> String {
        match self.style {
            IndentStyle::Spaces(w) => " ".repeat(w * self.depth),
            IndentStyle::Tabs => "\t".repeat(self.depth),
        }
    }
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

impl RewriteAction {
    pub fn target(&self) -> CanonicalAstId {
        match self {
            Self::Replace { target, .. } | Self::Delete { target } => *target,
            Self::InsertBefore { anchor, .. } | Self::InsertAfter { anchor, .. } => *anchor,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct RewritePlan {
    pub actions: Vec<RewriteAction>,
}

/// Guard 1 checks whether the child's binding power or context hazards require parentheses.
#[inline]
pub const fn needs_parens(
    child_bp: u32,
    child_ctx_hazard_mask: u8,
    slot_meta: SlotRewriteMeta,
) -> bool {
    child_bp < slot_meta.min_bp || (child_ctx_hazard_mask & slot_meta.ctx_mask) != 0
}

/// Guard 2 checks for tokens that would merge, such as `return` and `x` or two `>` tokens.
pub fn needs_token_separator(left: &str, right: &str) -> bool {
    let (Some(lc), Some(rc)) = (left.chars().last(), right.chars().next()) else {
        return false;
    };
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    if is_word(lc) && is_word(rc) {
        return true;
    }
    matches!(
        (lc, rc),
        ('-', '-')
            | ('+', '+')
            | ('>', '>')
            | ('<', '<')
            | ('=', '=')
            | ('/', '/')
            | ('/', '*')
            | ('!', '=')
            | ('<', '=')
            | ('>', '=')
            | ('&', '&')
            | ('|', '|')
            | (':', '=')
            | ('.', '.')
            | ('<', '-')
            | ('-', '>')
            | ('*', '*')
    )
}

/// Guard 2 also checks whether an inserted newline could change Go semicolon insertion or Python
/// block layout.
pub fn check_newline_hazard(
    filter: NewlineFilterKind,
    left_ctx: &str,
    inserted: &str,
    _right_ctx: &str,
    inside_parens: bool,
) -> NewlineGuardResult {
    if !inserted.contains('\n') || inside_parens {
        return NewlineGuardResult::Safe;
    }
    match filter {
        NewlineFilterKind::None => NewlineGuardResult::Safe,
        NewlineFilterKind::LexicalAsi => {
            let last_tok = left_ctx.split_whitespace().last().unwrap_or("");
            if matches!(last_tok, "return" | "break" | "continue" | "fallthrough") {
                return NewlineGuardResult::Reject(format!(
                    "LexicalAsi hazard: newline after `{last_tok}` would insert an illegal semicolon"
                ));
            }
            if inserted.starts_with('\n')
                && !last_tok.is_empty()
                && (last_tok.ends_with(')')
                    || last_tok.ends_with(']')
                    || last_tok.ends_with('}')
                    || last_tok.ends_with("++")
                    || last_tok.ends_with("--")
                    || last_tok
                        .chars()
                        .last()
                        .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_'))
            {
                NewlineGuardResult::WrapInParens
            } else {
                NewlineGuardResult::Safe
            }
        }
        NewlineFilterKind::LayoutBlock => {
            if !left_ctx.trim().is_empty() {
                NewlineGuardResult::WrapInParens
            } else {
                NewlineGuardResult::Safe
            }
        }
    }
}

/// Guard 3 shifts relative indentation while preserving lines inside Python triple-quoted strings
/// and Go raw strings. Left shifts stop at column zero.
pub fn reindent_snippet(snippet: &str, target_indent: &str, delta_spaces: isize) -> String {
    let mut out = String::with_capacity(snippet.len() + 32);
    let mut in_triple_double = false;
    let mut in_triple_single = false;
    let mut in_backtick = false;
    let lines: Vec<&str> = snippet.split('\n').collect();
    for (idx, line) in lines.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let in_raw = in_triple_double || in_triple_single || in_backtick;
        if in_raw {
            out.push_str(line);
        } else if line.trim().is_empty() {
            // Leave blank lines free of trailing whitespace.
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

        // Track multiline delimiters, skipping escapes, short strings and line comments.
        let bytes = line.as_bytes();
        let mut i = 0usize;
        let mut in_single = false;
        let mut in_double = false;
        while i < bytes.len() {
            if in_triple_double {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i..].starts_with(b"\"\"\"") {
                    in_triple_double = false;
                    i += 3;
                    continue;
                }
                i += 1;
            } else if in_triple_single {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i..].starts_with(b"'''") {
                    in_triple_single = false;
                    i += 3;
                    continue;
                }
                i += 1;
            } else if in_backtick {
                if bytes[i] == b'`' {
                    in_backtick = false;
                }
                i += 1;
            } else if in_double {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    in_double = false;
                }
                i += 1;
            } else if in_single {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'\'' {
                    in_single = false;
                }
                i += 1;
            } else {
                if bytes[i] == b'#' || bytes[i..].starts_with(b"//") {
                    break;
                }
                if bytes[i..].starts_with(b"\"\"\"") {
                    in_triple_double = true;
                    i += 3;
                } else if bytes[i..].starts_with(b"'''") {
                    in_triple_single = true;
                    i += 3;
                } else if bytes[i] == b'`' {
                    in_backtick = true;
                    i += 1;
                } else if bytes[i] == b'"' {
                    in_double = true;
                    i += 1;
                } else if bytes[i] == b'\'' {
                    in_single = true;
                    i += 1;
                } else {
                    i += 1;
                }
            }
        }
    }
    out
}

/// Applies guard 3 using the target scope's indentation depth and style.
pub fn reindent_to_frame(
    snippet: &str,
    target: LayoutIndentFrame,
    source_leading_cols: usize,
) -> String {
    let target_indent = target.render();
    let target_cols = match target.style {
        IndentStyle::Spaces(w) => w * target.depth,
        IndentStyle::Tabs => target.depth * 4,
    };
    let delta = target_cols as isize - source_leading_cols as isize;
    let mut out = reindent_snippet(snippet, &target_indent, delta);
    if target.style == IndentStyle::Tabs {
        // Convert groups of four leading spaces to tabs outside multiline strings.
        let mut converted = String::with_capacity(out.len());
        let mut in_raw = false;
        for (i, line) in out.split('\n').enumerate() {
            if i > 0 {
                converted.push('\n');
            }
            if in_raw {
                converted.push_str(line);
            } else {
                let sp = line.bytes().take_while(|&b| b == b' ').count();
                let tabs = sp / 4;
                let rem = sp % 4;
                for _ in 0..tabs {
                    converted.push('\t');
                }
                for _ in 0..rem {
                    converted.push(' ');
                }
                converted.push_str(&line[sp..]);
            }
            let toggles = (line.matches("\"\"\"").count() % 2 == 1)
                || (line.matches("'''").count() % 2 == 1)
                || (line.bytes().filter(|&b| b == b'`').count() % 2 == 1);
            if toggles {
                in_raw = !in_raw;
            }
        }
        out = converted;
    }
    out
}

/// Only exact expression fragments have a meaningful root binding power. Use the
/// same grammar metadata for a capture in a template and for the final edit.
pub fn parse_expression(syntax: &dyn SyntaxDriver, source: &str) -> Option<(GreenSubtree, u32)> {
    if source.is_empty() || source.trim() != source {
        return None;
    }
    let rules = syntax.rewrite_syntax();
    for &rule in rules.expressions {
        let Ok(parsed) = syntax.parse_template_fragment(RuleId(rule), source, None) else {
            continue;
        };
        let root = parsed.root;
        if root.header().has_error()
            || root.header().is_incomplete()
            || root.text(|kind| syntax.static_token_text(kind)) != source
        {
            continue;
        }
        let bp = rules
            .operators
            .iter()
            .find(|(kind, _)| *kind == root.header().kind)
            .map_or(u32::MAX, |&(_, bp)| bp);
        return Some((root, bp));
    }
    None
}

fn template_slots(
    syntax: &dyn SyntaxDriver,
    body: &str,
    sigil: &TemplateSigil,
) -> BTreeMap<usize, SlotRewriteMeta> {
    let rules = syntax.rewrite_syntax();
    let mut guards = BTreeMap::new();
    if rules.slots.is_empty() {
        return guards;
    }
    // Parse before interpolation. The same capture can occur in an argument,
    // a callee and the right operand of a subtraction in one template.
    for rule in rules
        .expressions
        .iter()
        .copied()
        .chain(rules.statement)
        .chain([0])
    {
        let Ok(template) = syntax.parse_template_fragment(RuleId(rule), body, Some(sigil)) else {
            continue;
        };
        let root = template.root;
        if root.header().has_error()
            || root.header().is_incomplete()
            || template.meta_var_slots.is_empty()
        {
            continue;
        }
        for &(start, node) in &template.meta_var_slots {
            let Some((parent, slot)) = find_parent_and_slot(&root.arena, root.node, node) else {
                continue;
            };
            let kind = root.arena.nodes[parent.0 as usize].kind;
            if let Some(&(_, _, min_bp, ctx_mask)) = rules
                .slots
                .iter()
                .find(|&&(k, s, _, _)| k == kind && s == slot)
            {
                guards.insert(start, SlotRewriteMeta { min_bp, ctx_mask });
            }
        }
        break;
    }
    guards
}

pub fn render_native_template(
    syntax: &dyn SyntaxDriver,
    body: &str,
    sigil: &TemplateSigil,
    bindings: &BTreeMap<String, String>,
) -> Result<String, RewriteError> {
    let holes = sigil
        .holes(body)
        .map_err(|e| RewriteError::Template(e.message))?;
    if holes.is_empty() {
        return Ok(body.to_owned());
    }
    let guards = template_slots(syntax, body, sigil);
    Ok(interpolate(body, &holes, bindings, |range, value| {
        let Some(&slot) = guards.get(&range.start) else {
            return false;
        };
        parse_expression(syntax, value).is_some_and(|(child, bp)| {
            let right = &body[range.end..];
            needs_parens(bp, child.header().ctx_hazard_mask(), slot)
                || needs_token_separator(&body[..range.start], value)
                || (!right.is_empty()
                    && check_token_fusion(value, right, Some(&|s| syntax.raw_first_len(s))))
        })
    }))
}

fn interpolate(
    body: &str,
    holes: &[lignin_std::ast::TemplateHole<'_>],
    bindings: &BTreeMap<String, String>,
    wrap: impl Fn(&std::ops::Range<usize>, &str) -> bool,
) -> String {
    let mut out = String::with_capacity(body.len());
    let mut offset = 0;
    for hole in holes {
        out.push_str(&body[offset..hole.range.start]);
        let name = hole.name.strip_prefix('?').unwrap_or(hole.name);
        if let Some(val) = bindings
            .get(&format!("?{name}"))
            .or_else(|| bindings.get(name))
        {
            if wrap(&hole.range, val) {
                out.push('(');
                out.push_str(val);
                out.push(')');
            } else {
                out.push_str(val);
            }
        } else {
            out.push_str(&body[hole.range.clone()]);
        }
        offset = hole.range.end;
    }
    out.push_str(&body[offset..]);
    out
}

/// Produces a unified diff.
pub fn generate_unified_diff(path: &str, old_src: &str, new_src: &str) -> String {
    if old_src == new_src {
        return String::new();
    }
    let old_lines: Vec<&str> = old_src.lines().collect();
    let new_lines: Vec<&str> = new_src.lines().collect();

    let mut prefix = 0usize;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }

    let mut suffix = 0usize;
    while suffix < old_lines.len().saturating_sub(prefix)
        && suffix < new_lines.len().saturating_sub(prefix)
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let ctx_before = prefix.saturating_sub(3);
    let old_end = old_lines.len() - suffix;
    let new_end = new_lines.len() - suffix;
    let ctx_after_old = (old_end + 3).min(old_lines.len());
    let ctx_after_new = (new_end + 3).min(new_lines.len());

    let old_start_1 = ctx_before + 1;
    let old_len = ctx_after_old.saturating_sub(ctx_before);
    let new_start_1 = ctx_before + 1;
    let new_len = ctx_after_new.saturating_sub(ctx_before);

    let mut out = String::new();
    out.push_str(&format!("--- a/{path}\n+++ b/{path}\n"));
    out.push_str(&format!(
        "@@ -{old_start_1},{old_len} +{new_start_1},{new_len} @@\n"
    ));
    for line in &old_lines[ctx_before..prefix] {
        out.push(' ');
        out.push_str(line);
        out.push('\n');
    }
    for line in &old_lines[prefix..old_end] {
        out.push('-');
        out.push_str(line);
        out.push('\n');
    }
    for line in &new_lines[prefix..new_end] {
        out.push('+');
        out.push_str(line);
        out.push('\n');
    }
    for line in &old_lines[old_end..ctx_after_old] {
        out.push(' ');
        out.push_str(line);
        out.push('\n');
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum HygieneError {
    #[error(
        "accidental capture/shadowing on ref {ref_id:?}: expected {expected:?}, got {actual:?}"
    )]
    BindingChanged {
        ref_id: CanonicalAstId,
        expected: Option<DeclId>,
        actual: Option<DeclId>,
    },
    #[error("duplicate definition in scope for namespace {namespace:?} name `{name}`")]
    DuplicateDefinition { namespace: Namespace, name: String },
}

/// Read-only binding information for guard 4. The rewrite origin map connects preserved
/// references to their bindings after the edit.
#[derive(Clone, Debug, Default)]
pub struct ShadowSemanticOverlay {
    pub pre_bindings: BTreeMap<CanonicalAstId, DeclId>,
    pub post_bindings: BTreeMap<CanonicalAstId, DeclId>,
    pub decl_remaps: BTreeMap<DeclId, DeclId>,
    pub post_defs: Vec<(u32, Namespace, String)>,
}

impl ShadowSemanticOverlay {
    /// Returns the boundary ID after applying `renamed_boundaries`.
    pub fn resolve_post_boundary(
        &self,
        origin_map: &RewriteOriginMap,
        old_b: BoundaryId,
    ) -> BoundaryId {
        for &(from, to) in origin_map.renamed_boundaries.iter() {
            if from == old_b {
                return to;
            }
        }
        old_b
    }

    pub fn verify_hygiene(&self, origin_map: &RewriteOriginMap) -> Result<(), Vec<HygieneError>> {
        let mut errors = Vec::new();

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
                let expected = self.decl_remaps.get(&old_decl).copied().unwrap_or(old_decl);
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

    /// Checks rewritten bindings using the `LocalNodeIndex` values assigned during compaction.
    pub fn verify_hygiene_post_compaction(
        &self,
        file_id: FileId,
        origin_map: &RewriteOriginMap,
        post_bindings_by_new_id: &BTreeMap<CanonicalAstId, DeclId>,
    ) -> Result<(), Vec<HygieneError>> {
        let mut errors = Vec::new();
        let post_boundary = self.resolve_post_boundary(origin_map, origin_map.boundary_id);

        for (new_idx, origin) in origin_map.origins.iter().enumerate() {
            let old_ref = match origin {
                NodeOrigin::Preserved(id) => *id,
                NodeOrigin::ReplacedFrom {
                    old_id,
                    allow_rebind: false,
                } => *old_id,
                _ => continue,
            };
            if let Some(&old_decl) = self.pre_bindings.get(&old_ref) {
                let expected = self.decl_remaps.get(&old_decl).copied().unwrap_or(old_decl);
                let new_cid =
                    CanonicalAstId::new(file_id, post_boundary, LocalNodeIndex(new_idx as u32));
                let actual = post_bindings_by_new_id.get(&new_cid).copied();
                if actual != Some(expected) {
                    errors.push(HygieneError::BindingChanged {
                        ref_id: old_ref,
                        expected: Some(expected),
                        actual,
                    });
                }
            }
        }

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

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum RewriteError {
    #[error("invalid rewrite template: {0}")]
    Template(Box<str>),
    #[error("refusing to rewrite lossy-transcoded non-UTF-8 source file `{0}`")]
    LossyEncodingRefused(String),
    #[error("conflicting rewrite actions targeting the same AST node {0:?}")]
    Conflict(CanonicalAstId),
    #[error("refusing to rewrite node {0:?} inside macro-expanded span")]
    MacroSpanRefused(CanonicalAstId),
    #[error("newline/ASI guard rejected edit: {0}")]
    NewlineHazard(String),
    #[error("semantic hygiene guard rejected rewrite plan: {0:?}")]
    Hygiene(Vec<HygieneError>),
    #[error("target AST node {0:?} not found in subtree")]
    TargetNotFound(CanonicalAstId),
}

pub type HygieneVerifier<'a> =
    &'a dyn Fn(&GreenSubtree, &LocalAstIdMap, &RewriteOriginMap) -> Result<(), Vec<HygieneError>>;

pub struct RewriteContext<'a, 's> {
    pub file_id: FileId,
    pub boundary_id: BoundaryId,
    pub file_path: &'a str,
    pub root: &'a GreenSubtree,
    pub ast_ids: &'a LocalAstIdMap,
    pub static_text: &'a dyn Fn(u16) -> Option<&'s str>,
    pub encoding: SourceEncodingGuard,
    pub newline_filter: NewlineFilterKind,
    pub target_indent: Option<&'a dyn Fn(LocalNodeIndex) -> Option<LayoutIndentFrame>>,
    pub slot_metas: BTreeMap<(LocalNodeIndex, usize), SlotRewriteMeta>,
    /// Binding power of each replacement expression, keyed by target node. Missing values are
    /// inferred from the text.
    pub node_bps: BTreeMap<LocalNodeIndex, u32>,
    pub expansion_map: Option<&'a ExpansionMap>,
    pub hygiene_verifier: Option<HygieneVerifier<'a>>,
    /// Optional stateless lexer probe. Given concatenated fragments, it returns the first token's
    /// length in bytes.
    pub raw_lex_probe: Option<&'a dyn Fn(&str) -> usize>,
}

/// Infers missing `node_bps` entries from operators outside parentheses at the top level.
fn infer_replacement_bp(text: &str) -> u32 {
    let t = text.trim();
    if t.starts_with('(') && t.ends_with(')') {
        return u32::MAX;
    }
    let bytes = t.as_bytes();
    let mut depth = 0i32;
    let mut min_bp = u32::MAX;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = (depth - 1).max(0),
            _ if depth == 0 => {
                if bytes[i..].starts_with(b"||") {
                    min_bp = min_bp.min(10);
                    i += 2;
                    continue;
                } else if bytes[i..].starts_with(b"&&") {
                    min_bp = min_bp.min(20);
                    i += 2;
                    continue;
                } else if bytes[i..].starts_with(b"==")
                    || bytes[i..].starts_with(b"!=")
                    || bytes[i..].starts_with(b"<=")
                    || bytes[i..].starts_with(b">=")
                {
                    min_bp = min_bp.min(30);
                    i += 2;
                    continue;
                } else if matches!(bytes[i], b'+' | b'-') && i > 0 {
                    min_bp = min_bp.min(40);
                } else if matches!(bytes[i], b'*' | b'/' | b'%') && i > 0 {
                    min_bp = min_bp.min(50);
                }
            }
            _ => {}
        }
        i += 1;
    }
    min_bp
}

fn check_token_fusion(left: &str, right: &str, probe: Option<&dyn Fn(&str) -> usize>) -> bool {
    if let Some(lex_first_len) = probe {
        let mut last = left;
        while !last.is_empty() {
            let end = lex_first_len(last);
            if end == last.len() {
                let joined = format!("{last}{right}");
                return lex_first_len(&joined) > end;
            }
            if end == 0 || !last.is_char_boundary(end) {
                break;
            }
            last = &last[end..];
        }
    }
    needs_token_separator(left, right)
}

fn subtree_has_macro_descendant(
    arena: &GreenArena,
    ast_ids: &LocalAstIdMap,
    file_id: FileId,
    boundary_id: BoundaryId,
    root: NodeId,
    exp: &ExpansionMap,
) -> Option<CanonicalAstId> {
    let mut stack = vec![root];
    while let Some(nid) = stack.pop() {
        if let Some(local) = ast_ids.local_of(nid) {
            let cid = CanonicalAstId::new(file_id, boundary_id, local);
            if exp.is_macro_synthesized(cid) {
                return Some(cid);
            }
        }
        for s in arena.node_slots(nid) {
            if let DecodedSlot::LocalNode(c) = s.decode() {
                stack.push(NodeId(c));
            }
        }
    }
    None
}

/// Converts Datalog `(rewrite ...)` matches into a `RewritePlan` by resolving boundary IDs and
/// interpolating templates.
pub fn build_rewrite_plan_from_engine(
    rewrites: &[LigqRewrite],
    engine: &DatalogEngine,
    interns: &BoundaryInternTable,
    resolve_text: &dyn Fn(CanonicalAstId) -> Option<String>,
    resolve_syntax: &dyn Fn(FileId) -> Option<Arc<dyn SyntaxDriver>>,
) -> Result<RewritePlan, RewriteError> {
    let mut ordered: Vec<&LigqRewrite> = rewrites.iter().collect();
    ordered.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| a.name.cmp(&b.name))
    });

    let mut plan = RewritePlan::default();
    let mut claimed: BTreeMap<CanonicalAstId, i32> = BTreeMap::new();

    for rw in ordered {
        let rows = engine.relation(&rw.when_rule.head.predicate);
        for row in rows {
            if row.0.len() != rw.head_vars.len() {
                continue;
            }
            let mut ast_bindings: BTreeMap<String, CanonicalAstId> = BTreeMap::new();
            let mut str_bindings: BTreeMap<String, String> = BTreeMap::new();
            for (var, val) in rw.head_vars.iter().zip(row.0.iter()) {
                match val {
                    FactValue::Ast(sid) => {
                        if let Some(cid) = interns.resolve_canonical(*sid) {
                            ast_bindings.insert(var.clone(), cid);
                            let text =
                                resolve_text(cid).ok_or(RewriteError::TargetNotFound(cid))?;
                            str_bindings.insert(var.clone(), text);
                        }
                    }
                    FactValue::Str(s) => {
                        str_bindings.insert(var.clone(), s.to_string());
                    }
                    FactValue::Int(i) => {
                        str_bindings.insert(var.clone(), i.to_string());
                    }
                    _ => {}
                }
            }

            let resolve_template = |tpl: &TemplateSpec,
                                    target: CanonicalAstId|
             -> Result<GreenSubtree, RewriteError> {
                let parse_snippet = |text: &str| build_synthetic_text_node(text, 0x0fe1, 0x0fe0);
                Ok(match tpl {
                    TemplateSpec::Var(v) => {
                        parse_snippet(str_bindings.get(v).map_or(v.as_str(), String::as_str))
                    }
                    TemplateSpec::Native { sigil, body, .. } => {
                        let syntax = resolve_syntax(target.file)
                            .ok_or(RewriteError::TargetNotFound(target))?;
                        let rendered =
                            render_native_template(&*syntax, body, sigil, &str_bindings)?;
                        parse_snippet(&rendered)
                    }
                    TemplateSpec::SExpr(sexpr) => {
                        let mut rendered = sexpr.clone();
                        for (k, v) in &str_bindings {
                            rendered = rendered.replace(k, v);
                        }
                        parse_snippet(&rendered)
                    }
                })
            };

            for act in &rw.actions {
                match act {
                    RewriteActionSpec::Replace {
                        target_var,
                        template,
                        allow_rebind,
                    } => {
                        let Some(&target) = ast_bindings.get(target_var) else {
                            continue;
                        };
                        if let Some(&prev_prio) = claimed.get(&target) {
                            if prev_prio == rw.priority {
                                return Err(RewriteError::Conflict(target));
                            }
                            continue;
                        }
                        claimed.insert(target, rw.priority);
                        plan.actions.push(RewriteAction::Replace {
                            target,
                            replacement: resolve_template(template, target)?,
                            allow_rebind: *allow_rebind,
                        });
                    }
                    RewriteActionSpec::Delete { target_var } => {
                        let Some(&target) = ast_bindings.get(target_var) else {
                            continue;
                        };
                        if let Some(&prev_prio) = claimed.get(&target) {
                            if prev_prio == rw.priority {
                                return Err(RewriteError::Conflict(target));
                            }
                            continue;
                        }
                        claimed.insert(target, rw.priority);
                        plan.actions.push(RewriteAction::Delete { target });
                    }
                    RewriteActionSpec::InsertBefore {
                        anchor_var,
                        template,
                    } => {
                        if let Some(&anchor) = ast_bindings.get(anchor_var) {
                            plan.actions.push(RewriteAction::InsertBefore {
                                anchor,
                                snippet: resolve_template(template, anchor)?,
                            });
                        }
                    }
                    RewriteActionSpec::InsertAfter {
                        anchor_var,
                        template,
                    } => {
                        if let Some(&anchor) = ast_bindings.get(anchor_var) {
                            plan.actions.push(RewriteAction::InsertAfter {
                                anchor,
                                snippet: resolve_template(template, anchor)?,
                            });
                        }
                    }
                }
            }
        }
    }
    Ok(plan)
}

#[derive(Clone, Debug)]
pub struct RewriteResult {
    pub compacted: GreenSubtree,
    pub ast_ids: LocalAstIdMap,
    pub origin_map: RewriteOriginMap,
    pub new_source: String,
    pub unified_diff: String,
}

fn find_parent_and_slot(
    arena: &GreenArena,
    root: NodeId,
    target: NodeId,
) -> Option<(NodeId, usize)> {
    let mut stack = vec![root];
    while let Some(nid) = stack.pop() {
        for (idx, slot) in arena.node_slots(nid).iter().enumerate() {
            if let DecodedSlot::LocalNode(c) = slot.decode() {
                let cid = NodeId(c);
                if cid == target {
                    return Some((nid, idx));
                }
                stack.push(cid);
            }
        }
    }
    None
}

fn build_synthetic_text_node(text: &str, kind: u16, tok_kind: u16) -> GreenSubtree {
    let tok = TokenData::new(tok_kind, TokenFlags::HAS_DYNAMIC_TEXT, text.len() as u32, 0);
    let slot = TaggedSlot::local_token(0);
    let hdr = NodeHeader::new(kind, 0, 0, text.len() as u32, 1);
    let nodes = vec![hdr];
    let slots = vec![slot];
    let tokens = vec![tok];
    let digest = compute_structural_digest(&nodes, &slots, &tokens, &[], text, "", &[], &[]);
    GreenSubtree {
        arena: Arc::new(GreenArena {
            structural_digest: digest,
            nodes: nodes.into_boxed_slice(),
            slots: slots.into_boxed_slice(),
            tokens: tokens.into_boxed_slice(),
            trivia: Box::new([]),
            token_text: text.into(),
            trivia_text: "".into(),
            externals: Box::new([]),
            boundary_stubs: Box::new([]),
        }),
        node: NodeId(0),
    }
}

fn wrap_subtree_in_parens<'s>(
    sub: &GreenSubtree,
    static_text: &dyn Fn(u16) -> Option<&'s str>,
) -> GreenSubtree {
    let inner = sub.text(static_text);
    let hdr = sub.arena.nodes[sub.node.0 as usize];
    build_synthetic_text_node(&format!("({inner})"), hdr.kind, 0x0FE0)
}

fn extract_outer_trivia(
    sub: &GreenSubtree,
) -> (Vec<(TriviaKind, String)>, Vec<(TriviaKind, String)>) {
    let arena = &sub.arena;
    let mut lead = Vec::new();
    let mut trail = Vec::new();
    let mut first_tok: Option<u32> = None;
    let mut last_tok: Option<u32> = None;

    fn collect_toks(
        arena: &GreenArena,
        nid: NodeId,
        first: &mut Option<u32>,
        last: &mut Option<u32>,
    ) {
        for slot in arena.node_slots(nid) {
            match slot.decode() {
                DecodedSlot::LocalToken(t) => {
                    if first.is_none() {
                        *first = Some(t);
                    }
                    *last = Some(t);
                }
                DecodedSlot::LocalNode(c) => collect_toks(arena, NodeId(c), first, last),
                _ => {}
            }
        }
    }
    collect_toks(arena, sub.node, &mut first_tok, &mut last_tok);

    if let Some(ft) = first_tok {
        let (l, _) = arena.split_token_trivia(ft);
        for i in l {
            let td = arena.trivia[i];
            lead.push((
                TriviaKind::from_u8(td.kind()),
                arena.trivia_str(i).to_string(),
            ));
        }
    }
    if let Some(lt) = last_tok {
        let (_, tr) = arena.split_token_trivia(lt);
        for i in tr {
            let td = arena.trivia[i];
            trail.push((
                TriviaKind::from_u8(td.kind()),
                arena.trivia_str(i).to_string(),
            ));
        }
    }
    (lead, trail)
}

fn attach_outer_trivia<'s>(
    sub: &GreenSubtree,
    lead: &[(TriviaKind, String)],
    trail: &[(TriviaKind, String)],
    static_text: &dyn Fn(u16) -> Option<&'s str>,
) -> GreenSubtree {
    if lead.is_empty() && trail.is_empty() {
        return sub.clone();
    }
    let (existing_lead, existing_trail) = extract_outer_trivia(sub);
    if !existing_lead.is_empty() || !existing_trail.is_empty() {
        return sub.clone();
    }
    let mut trivia = Vec::new();
    let mut trivia_text = String::new();
    let mut text_len = 0u32;
    for (k, s) in lead {
        trivia_text.push_str(s);
        text_len += s.len() as u32;
        trivia.push(TriviaData::new(*k, false, trivia_text.len() as u32));
    }
    let inner = sub.text(static_text);
    text_len += inner.len() as u32;
    for (k, s) in trail {
        trivia_text.push_str(s);
        text_len += s.len() as u32;
        trivia.push(TriviaData::new(*k, true, trivia_text.len() as u32));
    }
    let tokens = vec![TokenData::new(
        0x0FE0,
        TokenFlags::HAS_DYNAMIC_TEXT,
        inner.len() as u32,
        trivia.len() as u32,
    )];
    let slots = vec![TaggedSlot::local_token(0)];
    let hdr = sub.arena.nodes[sub.node.0 as usize];
    let nodes = vec![NodeHeader::new(
        hdr.kind,
        (hdr.flags & 0x00FF) as u8,
        hdr.ctx_hazard_mask(),
        text_len,
        1,
    )];
    let digest = compute_structural_digest(
        &nodes,
        &slots,
        &tokens,
        &trivia,
        &inner,
        &trivia_text,
        &[],
        &[],
    );
    GreenSubtree {
        arena: Arc::new(GreenArena {
            structural_digest: digest,
            nodes: nodes.into_boxed_slice(),
            slots: slots.into_boxed_slice(),
            tokens: tokens.into_boxed_slice(),
            trivia: trivia.into_boxed_slice(),
            token_text: inner.into_boxed_str(),
            trivia_text: trivia_text.into_boxed_str(),
            externals: Box::new([]),
            boundary_stubs: Box::new([]),
        }),
        node: NodeId(0),
    }
}

fn build_parent_with_slot_edits<'s>(
    arena: &Arc<GreenArena>,
    parent_nid: NodeId,
    deleted: &BTreeSet<usize>,
    inserts_before: &BTreeMap<usize, Vec<GreenSubtree>>,
    inserts_after: &BTreeMap<usize, Vec<GreenSubtree>>,
    static_text: &dyn Fn(u16) -> Option<&'s str>,
) -> GreenSubtree {
    let orig_slots = arena.node_slots(parent_nid);
    let mut new_parts: Vec<GreenSubtree> = Vec::new();
    let mut has_comma_sep = false;

    for slot in orig_slots {
        if let DecodedSlot::LocalToken(t) = slot.decode() {
            let txt = arena.token_str(t, static_text);
            if txt.trim() == "," {
                has_comma_sep = true;
            }
        }
    }

    let mut skip_next_sep = false;
    for (idx, slot) in orig_slots.iter().enumerate() {
        if let Some(before) = inserts_before.get(&idx) {
            for b in before {
                new_parts.push(b.clone());
            }
        }
        if deleted.contains(&idx) {
            // When deleting a list item, skip the comma or semicolon that follows it.
            if has_comma_sep {
                skip_next_sep = true;
            }
            continue;
        }
        match slot.decode() {
            DecodedSlot::LocalNode(c) => {
                skip_next_sep = false;
                new_parts.push(GreenSubtree {
                    arena: Arc::clone(arena),
                    node: NodeId(c),
                });
            }
            DecodedSlot::External(idx) => {
                skip_next_sep = false;
                new_parts.push(arena.externals[idx as usize].clone());
            }
            DecodedSlot::LocalToken(t) => {
                let txt = arena.token_str(t, static_text);
                if skip_next_sep && matches!(txt.trim(), "," | ";") {
                    skip_next_sep = false;
                    continue;
                }
                skip_next_sep = false;
                let (lead, trail) = arena.split_token_trivia(t);
                let mut full = String::new();
                for i in lead {
                    full.push_str(arena.trivia_str(i));
                }
                full.push_str(txt);
                for i in trail {
                    full.push_str(arena.trivia_str(i));
                }
                new_parts.push(build_synthetic_text_node(
                    &full,
                    0x0FE1,
                    arena.tokens[t as usize].kind(),
                ));
            }
            _ => {}
        }
        if let Some(after) = inserts_after.get(&idx) {
            for a in after {
                new_parts.push(a.clone());
            }
        }
    }

    // Retain original child identities through compaction, including siblings
    // of deleted entries and nested edits in an insertion's anchor.
    let mut parts = Vec::new();
    let mut previous = String::new();
    let mut len = 0;
    for part in new_parts {
        let piece = part.text(static_text);
        if !previous.is_empty()
            && !piece.is_empty()
            && !previous.ends_with(char::is_whitespace)
            && !piece.starts_with(char::is_whitespace)
            && needs_token_separator(&previous, &piece)
        {
            parts.push(build_synthetic_text_node(" ", 0x0FE1, 0x0FE0));
            len += 1;
        }
        len += part.text_len().0;
        parts.push(part);
        if !piece.is_empty() {
            previous = piece;
        }
    }
    let slots = (0..parts.len())
        .map(|i| TaggedSlot::external(i as u32))
        .collect::<Vec<_>>();
    let parent = arena.nodes[parent_nid.0 as usize];
    let nodes = [NodeHeader::new(
        parent.kind,
        parent.flags as u8,
        parent.ctx_hazard_mask(),
        len,
        slots.len() as u32,
    )];
    let digest = compute_structural_digest(&nodes, &slots, &[], &[], "", "", &parts, &[]);
    GreenSubtree {
        arena: Arc::new(GreenArena {
            structural_digest: digest,
            nodes: Box::new(nodes),
            slots: slots.into(),
            tokens: Box::new([]),
            trivia: Box::new([]),
            token_text: "".into(),
            trivia_text: "".into(),
            externals: parts.into(),
            boundary_stubs: Box::new([]),
        }),
        node: NodeId(0),
    }
}

/// Applies a `RewritePlan` from the leaves up, checks all four guards, compacts the overlay once
/// and returns a unified diff.
pub fn execute_rewrite_plan(
    ctx: &RewriteContext<'_, '_>,
    plan: &RewritePlan,
) -> Result<RewriteResult, RewriteError> {
    if ctx.encoding == SourceEncodingGuard::LossyTranscoded {
        return Err(RewriteError::LossyEncodingRefused(
            ctx.file_path.to_string(),
        ));
    }

    let old_source = ctx.root.text(ctx.static_text);
    let mut seen_targets: BTreeSet<CanonicalAstId> = BTreeSet::new();
    for act in &plan.actions {
        let target = act.target();
        if target.file != ctx.file_id || target.boundary != ctx.boundary_id {
            return Err(RewriteError::TargetNotFound(target));
        }
        if matches!(
            act,
            RewriteAction::Replace { .. } | RewriteAction::Delete { .. }
        ) && !seen_targets.insert(target)
        {
            return Err(RewriteError::Conflict(target));
        }
        if let Some(exp) = ctx.expansion_map {
            if exp.is_macro_synthesized(target) {
                return Err(RewriteError::MacroSpanRefused(target));
            }
            if let Some(&nid) = ctx.ast_ids.local_to_node.get(target.local.0 as usize)
                && let Some(bad_desc) = subtree_has_macro_descendant(
                    &ctx.root.arena,
                    ctx.ast_ids,
                    ctx.file_id,
                    ctx.boundary_id,
                    nid,
                    exp,
                )
            {
                return Err(RewriteError::MacroSpanRefused(bad_desc));
            }
        }
    }

    let mut overlay = OverlayBuilder::new(ctx.file_id, ctx.boundary_id);

    // Group deletions and insertions by parent so each affected parent is rebuilt once.
    #[derive(Default)]
    struct ParentEdits {
        deleted: BTreeSet<usize>,
        inserts_before: BTreeMap<usize, Vec<GreenSubtree>>,
        inserts_after: BTreeMap<usize, Vec<GreenSubtree>>,
    }
    let mut parent_edits: BTreeMap<NodeId, ParentEdits> = BTreeMap::new();

    // Descending `LocalNodeIndex` order visits children before parents.
    let mut sorted_actions: Vec<&RewriteAction> = plan.actions.iter().collect();
    sorted_actions.sort_by_key(|a| {
        let local = match a {
            RewriteAction::Replace { target, .. } | RewriteAction::Delete { target } => {
                target.local.0
            }
            RewriteAction::InsertBefore { anchor, .. }
            | RewriteAction::InsertAfter { anchor, .. } => anchor.local.0,
        };
        std::cmp::Reverse(local)
    });

    for act in sorted_actions {
        match act {
            RewriteAction::Replace {
                target,
                replacement,
                allow_rebind,
            } => {
                let &target_nid = ctx
                    .ast_ids
                    .local_to_node
                    .get(target.local.0 as usize)
                    .ok_or(RewriteError::TargetNotFound(*target))?;
                let target_sub = GreenSubtree {
                    arena: Arc::clone(&ctx.root.arena),
                    node: target_nid,
                };
                let (lead, trail) = extract_outer_trivia(&target_sub);

                let mut rep = replacement.clone();
                // Guard 1. Add parentheses if precedence or context requires them.
                if let Some((parent_nid, slot_idx)) =
                    find_parent_and_slot(&ctx.root.arena, ctx.root.node, target_nid)
                    && let Some(parent_local) = ctx.ast_ids.local_of(parent_nid)
                    && let Some(&meta) = ctx.slot_metas.get(&(parent_local, slot_idx))
                {
                    let rep_txt_for_bp = rep.text(ctx.static_text);
                    let child_bp = ctx
                        .node_bps
                        .get(&target.local)
                        .copied()
                        .unwrap_or_else(|| infer_replacement_bp(&rep_txt_for_bp));
                    let hazard = rep.arena.nodes[rep.node.0 as usize].ctx_hazard_mask();
                    if needs_parens(child_bp, hazard, meta) {
                        rep = wrap_subtree_in_parens(&rep, ctx.static_text);
                    }
                }

                // Guard 3. Align indentation with the target.
                let mut rep_text = rep.text(ctx.static_text);
                if let Some(frame) = ctx.target_indent.and_then(|get| get(target.local))
                    && rep_text.contains('\n')
                {
                    // The target's own trivia retains the indentation on the first line.
                    let source_cols = rep_text
                        .bytes()
                        .take_while(|&b| matches!(b, b' ' | b'\t'))
                        .map(|b| if b == b'\t' { 4 } else { 1 })
                        .sum();
                    rep_text = reindent_to_frame(&rep_text, frame, source_cols)
                        .trim_start_matches([' ', '\t'])
                        .to_owned();
                    let hdr = rep.arena.nodes[rep.node.0 as usize];
                    rep = build_synthetic_text_node(&rep_text, hdr.kind, 0x0FE0);
                }

                // Guard 2. Preserve token boundaries and newline semantics.
                if let Some((parent_nid, slot_idx)) =
                    find_parent_and_slot(&ctx.root.arena, ctx.root.node, target_nid)
                {
                    let slots = ctx.root.arena.node_slots(parent_nid);
                    let left_txt = if slot_idx > 0 {
                        match slots[slot_idx - 1].decode() {
                            DecodedSlot::LocalToken(t) => {
                                ctx.root.arena.token_str(t, ctx.static_text).to_string()
                            }
                            DecodedSlot::LocalNode(c) => GreenSubtree {
                                arena: Arc::clone(&ctx.root.arena),
                                node: NodeId(c),
                            }
                            .text(ctx.static_text),
                            _ => String::new(),
                        }
                    } else {
                        String::new()
                    };
                    let right_txt = if slot_idx + 1 < slots.len() {
                        match slots[slot_idx + 1].decode() {
                            DecodedSlot::LocalToken(t) => {
                                ctx.root.arena.token_str(t, ctx.static_text).to_string()
                            }
                            DecodedSlot::LocalNode(c) => GreenSubtree {
                                arena: Arc::clone(&ctx.root.arena),
                                node: NodeId(c),
                            }
                            .text(ctx.static_text),
                            _ => String::new(),
                        }
                    } else {
                        String::new()
                    };

                    let mut adjusted = rep_text.clone();
                    // Earlier statements on another physical line cannot force continuation.
                    let line_prefix = if lead.iter().any(|(_, text)| text.contains('\n')) {
                        ""
                    } else {
                        left_txt.rsplit('\n').next().unwrap_or("")
                    };
                    match check_newline_hazard(
                        ctx.newline_filter,
                        line_prefix,
                        &adjusted,
                        &right_txt,
                        false,
                    ) {
                        NewlineGuardResult::Safe => {}
                        NewlineGuardResult::WrapInParens => {
                            adjusted = format!("({adjusted})");
                        }
                        NewlineGuardResult::Reject(msg) => {
                            return Err(RewriteError::NewlineHazard(msg));
                        }
                    }
                    if lead.is_empty()
                        && !left_txt.is_empty()
                        && !left_txt.ends_with([' ', '\t', '\r', '\n'])
                        && !adjusted.starts_with([' ', '\t', '\r', '\n'])
                        && check_token_fusion(&left_txt, &adjusted, ctx.raw_lex_probe)
                    {
                        adjusted.insert(0, ' ');
                    }
                    if trail.is_empty()
                        && !right_txt.is_empty()
                        && !adjusted.ends_with([' ', '\t', '\r', '\n'])
                        && !right_txt.starts_with([' ', '\t', '\r', '\n'])
                        && check_token_fusion(&adjusted, &right_txt, ctx.raw_lex_probe)
                    {
                        adjusted.push(' ');
                    }
                    if adjusted != rep_text {
                        let hdr = rep.arena.nodes[rep.node.0 as usize];
                        rep = build_synthetic_text_node(&adjusted, hdr.kind, 0x0FE0);
                    }
                }

                // Inherit the target's surrounding trivia.
                rep = attach_outer_trivia(&rep, &lead, &trail, ctx.static_text);
                overlay.replace(target.local, rep, *allow_rebind);
            }
            RewriteAction::Delete { target } => {
                let &target_nid = ctx
                    .ast_ids
                    .local_to_node
                    .get(target.local.0 as usize)
                    .ok_or(RewriteError::TargetNotFound(*target))?;
                if let Some((parent_nid, slot_idx)) =
                    find_parent_and_slot(&ctx.root.arena, ctx.root.node, target_nid)
                {
                    parent_edits
                        .entry(parent_nid)
                        .or_default()
                        .deleted
                        .insert(slot_idx);
                }
            }
            RewriteAction::InsertBefore { anchor, snippet } => {
                let &anchor_nid = ctx
                    .ast_ids
                    .local_to_node
                    .get(anchor.local.0 as usize)
                    .ok_or(RewriteError::TargetNotFound(*anchor))?;
                if let Some((parent_nid, slot_idx)) =
                    find_parent_and_slot(&ctx.root.arena, ctx.root.node, anchor_nid)
                {
                    parent_edits
                        .entry(parent_nid)
                        .or_default()
                        .inserts_before
                        .entry(slot_idx)
                        .or_default()
                        .push(snippet.clone());
                }
            }
            RewriteAction::InsertAfter { anchor, snippet } => {
                let &anchor_nid = ctx
                    .ast_ids
                    .local_to_node
                    .get(anchor.local.0 as usize)
                    .ok_or(RewriteError::TargetNotFound(*anchor))?;
                if let Some((parent_nid, slot_idx)) =
                    find_parent_and_slot(&ctx.root.arena, ctx.root.node, anchor_nid)
                {
                    parent_edits
                        .entry(parent_nid)
                        .or_default()
                        .inserts_after
                        .entry(slot_idx)
                        .or_default()
                        .push(snippet.clone());
                }
            }
        }
    }

    if !parent_edits.is_empty() {
        overlay.register_external_ast_ids(
            ctx.root.arena.structural_digest,
            ctx.boundary_id,
            Arc::new(ctx.ast_ids.clone()),
        );
    }
    for (parent_nid, pe) in parent_edits {
        if let Some(parent_local) = ctx.ast_ids.local_of(parent_nid) {
            let rebuilt = build_parent_with_slot_edits(
                &ctx.root.arena,
                parent_nid,
                &pe.deleted,
                &pe.inserts_before,
                &pe.inserts_after,
                ctx.static_text,
            );
            overlay.replace(parent_local, rebuilt, false);
        }
    }

    // Compact the complete overlay in one linear pass.
    let (compacted, ast_ids, origin_map) =
        compact_with_origin_map(ctx.root, ctx.ast_ids, &overlay, ctx.static_text);

    // Guard 4. Check bindings after the rewrite using the origin map.
    if let Some(verifier) = ctx.hygiene_verifier
        && let Err(errs) = verifier(&compacted, &ast_ids, &origin_map)
    {
        return Err(RewriteError::Hygiene(errs));
    }

    let new_source = compacted.text(ctx.static_text);
    let unified_diff = generate_unified_diff(ctx.file_path, &old_source, &new_source);
    Ok(RewriteResult {
        compacted,
        ast_ids,
        origin_map,
        new_source,
        unified_diff,
    })
}

/// Runs a rewrite pipeline with bounded fixed-point steps such as `(fixpoint :max N ...)`.
pub fn run_rewrite_pipeline<F>(
    steps: &[PipelineStep],
    initial_tree: GreenSubtree,
    initial_ids: LocalAstIdMap,
    static_text: fn(u16) -> Option<&'static str>,
    mut apply_step: F,
) -> Result<(GreenSubtree, LocalAstIdMap, usize), RewriteError>
where
    F: FnMut(
        &str,
        &GreenSubtree,
        &LocalAstIdMap,
    ) -> Result<Option<(GreenSubtree, LocalAstIdMap)>, RewriteError>,
{
    let mut tree = initial_tree;
    let mut ids = initial_ids;
    let mut applied = 0usize;

    fn exec_steps<F>(
        steps: &[PipelineStep],
        tree: &mut GreenSubtree,
        ids: &mut LocalAstIdMap,
        applied: &mut usize,
        static_text: fn(u16) -> Option<&'static str>,
        apply_step: &mut F,
    ) -> Result<bool, RewriteError>
    where
        F: FnMut(
            &str,
            &GreenSubtree,
            &LocalAstIdMap,
        ) -> Result<Option<(GreenSubtree, LocalAstIdMap)>, RewriteError>,
    {
        let mut any_changed = false;
        for step in steps {
            match step {
                PipelineStep::Rewrite(name) => {
                    if let Some((nt, ni)) = apply_step(name, tree, ids)? {
                        if nt.text(static_text) != tree.text(static_text) {
                            any_changed = true;
                            *applied += 1;
                        }
                        *tree = nt;
                        *ids = ni;
                    }
                }
                PipelineStep::Fixpoint {
                    max_iters,
                    steps: inner,
                } => {
                    for _ in 0..*max_iters {
                        let changed =
                            exec_steps(inner, tree, ids, applied, static_text, apply_step)?;
                        if !changed {
                            break;
                        }
                        any_changed = true;
                    }
                }
            }
        }
        Ok(any_changed)
    }

    exec_steps(
        steps,
        &mut tree,
        &mut ids,
        &mut applied,
        static_text,
        &mut apply_step,
    )?;
    Ok((tree, ids, applied))
}

#[cfg(test)]
mod tests {
    use super::*;
    use lignin_base::{TextRange, TextSize};
    use lignin_sem::ExpansionEntry;
    use lignin_syntax::{HostRuntime, TreeSink, TreeSinkConfig};

    fn no_static(_: u16) -> Option<&'static str> {
        None
    }

    #[test]
    fn guard_1_parens_bp_and_ctx() {
        let meta = SlotRewriteMeta {
            min_bp: 50,
            ctx_mask: 0b0001,
        };
        assert!(needs_parens(40, 0, meta));
        assert!(needs_parens(100, 0b0001, meta));
        assert!(!needs_parens(60, 0, meta));
    }

    #[test]
    fn guard_2_token_fusion_and_go_asi_newline() {
        assert!(needs_token_separator("return", "x"));
        assert!(needs_token_separator("-", "-a"));
        assert!(needs_token_separator(">", ">"));
        assert!(needs_token_separator(":", "="));
        assert!(!needs_token_separator("(", "x"));

        assert!(matches!(
            check_newline_hazard(NewlineFilterKind::LexicalAsi, "return", "\nx", "", false),
            NewlineGuardResult::Reject(_)
        ));
        assert_eq!(
            check_newline_hazard(NewlineFilterKind::LexicalAsi, "return", "\nx", "", true),
            NewlineGuardResult::Safe
        );
    }

    #[test]
    fn guard_3_reindent_preserves_python_triple_and_go_raw_strings() {
        let py = "def f():\n    s = \"\"\"\nkeep_col_0\n\"\"\"\n    return s";
        let py_out = reindent_snippet(py, "    ", 4);
        assert!(py_out.contains("\nkeep_col_0\n"));
        assert!(py_out.starts_with("    def f():"));

        let go = "s := `\nraw_col_0\n`\nreturn s";
        let go_out = reindent_to_frame(
            go,
            LayoutIndentFrame {
                style: IndentStyle::Tabs,
                depth: 1,
            },
            0,
        );
        assert!(go_out.contains("\nraw_col_0\n"));
        assert!(go_out.starts_with("\ts := `"));
    }

    #[test]
    fn guard_4_hygiene_blocks_capture_and_allows_coordinated_rename() {
        let ref_id = CanonicalAstId::new(FileId(1), BoundaryId::ROOT, LocalNodeIndex(1));
        let origin_map = RewriteOriginMap {
            boundary_id: BoundaryId::ROOT,
            origins: Box::new([NodeOrigin::Preserved(ref_id)]),
            renamed_boundaries: Box::new([]),
        };

        let mut bad = ShadowSemanticOverlay::default();
        bad.pre_bindings.insert(ref_id, DeclId(1));
        bad.post_bindings.insert(ref_id, DeclId(2));
        assert!(bad.verify_hygiene(&origin_map).is_err());

        let mut good = ShadowSemanticOverlay::default();
        good.pre_bindings.insert(ref_id, DeclId(1));
        good.decl_remaps.insert(DeclId(1), DeclId(2));
        good.post_bindings.insert(ref_id, DeclId(2));
        assert!(good.verify_hygiene(&origin_map).is_ok());

        // Post-compaction verification using renamed boundary
        let mut by_new = BTreeMap::new();
        let renamed_map = RewriteOriginMap {
            boundary_id: BoundaryId(10),
            origins: Box::new([NodeOrigin::Preserved(ref_id)]),
            renamed_boundaries: Box::new([(BoundaryId(10), BoundaryId(20))]),
        };
        by_new.insert(
            CanonicalAstId::new(FileId(1), BoundaryId(20), LocalNodeIndex(0)),
            DeclId(2),
        );
        assert!(
            good.verify_hygiene_post_compaction(FileId(1), &renamed_map, &by_new)
                .is_ok()
        );
    }

    #[test]
    fn native_template_interpolation_and_unified_diff() {
        let mut b = BTreeMap::new();
        b.insert("?client".into(), "db".into());
        b.insert("?sql".into(), "\"SELECT 1\"".into());
        for (body, sigil, expected) in [
            (
                "$?client.Exec($?sql)",
                TemplateSigil::default(),
                "db.Exec(\"SELECT 1\")",
            ),
            (
                "@{client}.Exec(`raw`, @{sql})",
                TemplateSigil {
                    open: "@{".into(),
                    close: "}".into(),
                },
                "db.Exec(`raw`, \"SELECT 1\")",
            ),
        ] {
            let holes = sigil.holes(body).unwrap();
            assert_eq!(interpolate(body, &holes, &b, |_, _| false), expected);
        }

        let diff = generate_unified_diff("a.go", "line1\nold\nline3\n", "line1\nnew\nline3\n");
        assert!(diff.contains("--- a/a.go"));
        assert!(diff.contains("-old"));
        assert!(diff.contains("+new"));
    }

    #[test]
    fn executor_refuses_lossy_encoding_macro_span_and_conflicts() {
        let mut rt = HostRuntime::new();
        rt.start_node(1, false, 0);
        rt.start_node(2, false, 0);
        rt.push_token(10, 0, 3, true);
        rt.finish_node();
        rt.finish_node();
        let orig = TreeSink::build("foo", &rt.events, TreeSinkConfig::simple(no_static));
        let rep = build_synthetic_text_node("bar", 2, 10);
        let target = CanonicalAstId::new(FileId(1), BoundaryId::ROOT, LocalNodeIndex(1));

        // LossyTranscoded
        let lossy_ctx = RewriteContext {
            file_id: FileId(1),
            boundary_id: BoundaryId::ROOT,
            file_path: "x.py",
            root: &orig.subtree,
            ast_ids: &orig.ast_ids,
            static_text: &no_static,
            encoding: SourceEncodingGuard::LossyTranscoded,
            newline_filter: NewlineFilterKind::None,
            target_indent: None,
            slot_metas: BTreeMap::new(),
            node_bps: BTreeMap::new(),
            expansion_map: None,
            hygiene_verifier: None,
            raw_lex_probe: None,
        };
        let plan = RewritePlan {
            actions: vec![RewriteAction::Replace {
                target,
                replacement: rep.clone(),
                allow_rebind: false,
            }],
        };
        assert!(matches!(
            execute_rewrite_plan(&lossy_ctx, &plan),
            Err(RewriteError::LossyEncodingRefused(_))
        ));

        // Conflict
        let ok_ctx = RewriteContext {
            encoding: SourceEncodingGuard::Utf8,
            ..lossy_ctx
        };
        let conflict_plan = RewritePlan {
            actions: vec![
                RewriteAction::Replace {
                    target,
                    replacement: rep.clone(),
                    allow_rebind: false,
                },
                RewriteAction::Delete { target },
            ],
        };
        assert!(matches!(
            execute_rewrite_plan(&ok_ctx, &conflict_plan),
            Err(RewriteError::Conflict(_))
        ));

        // Macro expansion span guard
        let mut exp = ExpansionMap::default();
        exp.register(ExpansionEntry {
            expanded_id: target,
            call_site: TextRange::new(TextSize(0), TextSize(3)),
            def_site: TextRange::new(TextSize(0), TextSize(3)),
        });
        let macro_ctx = RewriteContext {
            expansion_map: Some(&exp),
            ..ok_ctx
        };
        assert!(matches!(
            execute_rewrite_plan(&macro_ctx, &plan),
            Err(RewriteError::MacroSpanRefused(_))
        ));
    }

    #[test]
    fn executor_applies_guard_1_and_emits_unified_diff() {
        let mut rt = HostRuntime::new();
        rt.start_node(1, false, 0); // if cond
        rt.push_token(10, 0, 3, true); // "if "
        rt.start_node(2, false, 0); // cond expr
        rt.push_token(11, 3, 2, true); // "ok"
        rt.finish_node();
        rt.finish_node();
        let orig = TreeSink::build("if ok", &rt.events, TreeSinkConfig::simple(no_static));
        let mut rep = build_synthetic_text_node("T{}", 2, 11);
        // Mark ctx_hazard_mask = 0b0001 on replacement root
        let mut nodes = rep.arena.nodes.to_vec();
        nodes[0] = NodeHeader::new(2, 0, 0b0001, nodes[0].text_len, nodes[0].slots_end);
        let arena = Arc::new(GreenArena {
            structural_digest: rep.arena.structural_digest,
            nodes: nodes.into_boxed_slice(),
            slots: rep.arena.slots.clone(),
            tokens: rep.arena.tokens.clone(),
            trivia: rep.arena.trivia.clone(),
            token_text: rep.arena.token_text.clone(),
            trivia_text: rep.arena.trivia_text.clone(),
            externals: Box::new([]),
            boundary_stubs: Box::new([]),
        });
        rep = GreenSubtree {
            arena,
            node: NodeId(0),
        };

        let mut slot_metas = BTreeMap::new();
        slot_metas.insert(
            (LocalNodeIndex(0), 1),
            SlotRewriteMeta {
                min_bp: 0,
                ctx_mask: 0b0001,
            },
        );

        let ctx = RewriteContext {
            file_id: FileId(1),
            boundary_id: BoundaryId::ROOT,
            file_path: "main.go",
            root: &orig.subtree,
            ast_ids: &orig.ast_ids,
            static_text: &no_static,
            encoding: SourceEncodingGuard::Utf8,
            newline_filter: NewlineFilterKind::LexicalAsi,
            target_indent: None,
            slot_metas,
            node_bps: BTreeMap::new(),
            expansion_map: None,
            hygiene_verifier: None,
            raw_lex_probe: None,
        };
        let plan = RewritePlan {
            actions: vec![RewriteAction::Replace {
                target: CanonicalAstId::new(FileId(1), BoundaryId::ROOT, LocalNodeIndex(1)),
                replacement: rep,
                allow_rebind: false,
            }],
        };
        let res = execute_rewrite_plan(&ctx, &plan).unwrap();
        assert_eq!(res.new_source, "if (T{})");
        assert!(res.unified_diff.contains("-if ok"));
        assert!(res.unified_diff.contains("+if (T{})"));
    }

    #[test]
    fn fixpoint_pipeline_stops_when_unchanged() {
        let orig = build_synthetic_text_node("aaa", 1, 10);
        let ids = LocalAstIdMap::build(BoundaryId::ROOT, &orig);
        let steps = vec![PipelineStep::Fixpoint {
            max_iters: 10,
            steps: vec![PipelineStep::Rewrite("strip_one_a".into())],
        }];
        let (final_tree, _, applied) =
            run_rewrite_pipeline(&steps, orig, ids, no_static, |name, t, _ids| {
                assert_eq!(name, "strip_one_a");
                let s = t.text(no_static);
                if let Some(rest) = s.strip_prefix('a') {
                    let nt = build_synthetic_text_node(rest, 1, 10);
                    let ni = LocalAstIdMap::build(BoundaryId::ROOT, &nt);
                    Ok(Some((nt, ni)))
                } else {
                    Ok(None)
                }
            })
            .unwrap();
        assert_eq!(final_tree.text(no_static), "");
        assert_eq!(applied, 3);
    }
}
