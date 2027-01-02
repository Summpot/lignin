use super::TargetFile;
use crate::{DatalogSession, WorkspaceSnapshot, materialize_body_scope_graph};
use lignin_base::{BoundaryId, CanonicalAstId, FileId, LocalNodeIndex, NodeId, ScopeId, SymbolId};
use lignin_ql::{FactValue, RewriteAction, RewritePlan, SlotRewriteMeta};
use lignin_sem::{BodyScopeGraph, Namespace, ScopeTag};
use lignin_std::SyntaxDriver;
use lignin_syntax::{DecodedSlot, GreenSubtree, LocalAstIdMap, NodeOrigin};
use std::collections::{BTreeMap, BTreeSet};

pub fn slot_guards(
    syntax: &dyn SyntaxDriver,
    tree: &GreenSubtree,
    ids: &LocalAstIdMap,
) -> BTreeMap<(LocalNodeIndex, usize), SlotRewriteMeta> {
    let guards = syntax.rewrite_syntax().slots;
    let mut result = BTreeMap::new();
    for (i, &node) in ids.local_to_node.iter().enumerate() {
        let kind = tree.arena.nodes[node.0 as usize].kind;
        for &(_, slot, min_bp, ctx_mask) in guards.iter().filter(|entry| entry.0 == kind) {
            result.insert(
                (LocalNodeIndex(i as u32), slot),
                SlotRewriteMeta { min_bp, ctx_mask },
            );
        }
    }
    result
}

/// Reparse only exact expression fragments, preserving their context masks and
/// binding powers. A declaration or statement stays in its own grammar context.
pub fn parse_replacements(
    syntax: &dyn SyntaxDriver,
    plan: &mut RewritePlan,
) -> BTreeMap<LocalNodeIndex, u32> {
    let mut result = BTreeMap::new();
    let text = |kind| syntax.static_token_text(kind);
    for action in &mut plan.actions {
        let RewriteAction::Replace {
            target,
            replacement,
            ..
        } = action
        else {
            continue;
        };
        let source = replacement.text(text);
        if let Some((root, bp)) = lignin_ql::rewrite::parse_expression(syntax, &source) {
            result.insert(target.local, bp);
            *replacement = root;
        }
    }
    result
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum LexicalScope {
    Entry,
    Owner(BoundaryId),
    Local(ScopeTag, u32),
}

// ScopeId is allocated in traversal order, including synthetic import modules.
// Function parameters in the skeleton belong to the scope of the body stub.
fn lexical_scopes(body: &BodyScopeGraph) -> BTreeMap<ScopeId, LexicalScope> {
    let mut keys = BTreeMap::from([(body.entry_port, LexicalScope::Entry)]);
    for (&owner, &scope) in &body.stub_entry_scopes {
        keys.entry(scope).or_insert(LexicalScope::Owner(owner));
    }
    let mut counts = BTreeMap::<ScopeTag, u32>::new();
    for (&scope, &tag) in &body.graph.scope_tags {
        if keys.contains_key(&scope) {
            continue;
        }
        let ordinal = counts.entry(tag).or_default();
        keys.insert(scope, LexicalScope::Local(tag, *ordinal));
        *ordinal += 1;
    }
    keys
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Definition(FileId, BoundaryId, LexicalScope, Namespace, SymbolId);

#[derive(Default)]
pub struct SemanticState {
    definitions: BTreeMap<Definition, Vec<CanonicalAstId>>,
    bindings: BTreeMap<CanonicalAstId, (SymbolId, CanonicalAstId)>,
}

struct OriginLocation {
    old: CanonicalAstId,
    offset: u32,
    kind: u16,
}

/// Offsets in the compacted overlay are local to each block. Parsing a replacement
/// fragment can expand one text token into many nodes, so local ordinals alone do
/// not identify the corresponding declaration in the post-state.
#[derive(Default)]
pub struct Origins {
    blocks: BTreeMap<(FileId, BoundaryId), Vec<OriginLocation>>,
    migrated: BTreeMap<(FileId, BoundaryId), BoundaryId>,
    nodes: BTreeMap<CanonicalAstId, CanonicalAstId>,
    exempt: BTreeSet<CanonicalAstId>,
}

impl Origins {
    pub fn record(
        &mut self,
        file: FileId,
        result: &lignin_ql::RewriteResult,
        original: &GreenSubtree,
        ids: &LocalAstIdMap,
        syntax: &dyn lignin_std::SyntaxDriver,
    ) {
        let map = &result.origin_map;
        let (offsets, _) = crate::workspace::node_offsets(&result.compacted, 0, syntax, |_| 0);
        let mut original_offsets = None;
        let mut rows = Vec::new();
        for (origin, node) in map.origins.iter().zip(&result.ast_ids.local_to_node) {
            let old = match origin {
                NodeOrigin::Preserved(id) => id,
                NodeOrigin::ReplacedFrom {
                    old_id,
                    allow_rebind,
                } => {
                    if *allow_rebind {
                        self.exempt.insert(*old_id);
                    }
                    old_id
                }
                NodeOrigin::Synthesized => continue,
            };
            let Some(old_node) = ids.node_of(old.local) else {
                continue;
            };
            let kind = original.arena.nodes[old_node.0 as usize].kind;
            rows.push(OriginLocation {
                old: *old,
                offset: offsets[node.0 as usize],
                kind,
            });
            // A text replacement has only a root origin, even when it wraps
            // the entire old declaration. Keep the offsets of its descendants
            // if the captured source occurs verbatim and unambiguously.
            if !matches!(origin, NodeOrigin::ReplacedFrom { .. }) {
                continue;
            }
            let capture = |root: &GreenSubtree, node| {
                let sub = GreenSubtree {
                    arena: root.arena.clone(),
                    node,
                };
                lignin_ql::rewrite::capture_text(&sub, syntax)
            };
            let source = capture(original, old_node);
            if source.is_empty() {
                continue;
            }
            let replacement = capture(&result.compacted, *node);
            let mut matches = replacement.match_indices(&source);
            let Some((prefix, _)) = matches.next() else {
                continue;
            };
            if matches.next().is_some() {
                continue;
            }
            let before = original_offsets.get_or_insert_with(|| {
                crate::workspace::node_offsets(original, 0, syntax, |_| 0).0
            });
            let start = offsets[node.0 as usize] + prefix as u32;
            let mut pending = vec![old_node];
            while let Some(parent) = pending.pop() {
                for slot in original.arena.node_slots(parent) {
                    if let DecodedSlot::LocalNode(child) = slot.decode()
                        && let Some(local) = ids.local_of(NodeId(child))
                    {
                        pending.push(NodeId(child));
                        rows.push(OriginLocation {
                            old: CanonicalAstId::new(file, map.boundary_id, local),
                            offset: start
                                + before[child as usize]
                                    .saturating_sub(before[old_node.0 as usize]),
                            kind: original.arena.nodes[child as usize].kind,
                        });
                    }
                }
            }
        }
        for &(from, to) in &map.renamed_boundaries {
            self.migrated.insert((file, from), to);
        }
        self.blocks.insert((file, map.boundary_id), rows);
    }

    pub fn reconcile(
        &mut self,
        file: FileId,
        before: &WorkspaceSnapshot,
        after: &WorkspaceSnapshot,
    ) -> Result<(), String> {
        let old = before.tree(file).ok_or("missing source tree")?;
        let tree = after.tree(file).ok_or("missing post-state tree")?;
        let lang = *after.file_skeleton_input(file).unwrap().language(&after.db);
        let syntax = after.languages()[&lang].syntax.clone();
        let a = &old.boundaries.entries;
        let b = &tree.boundaries.entries;
        if a.len() == b.len() {
            for (prev, next) in a.iter().zip(b.iter()) {
                if prev.rule_id == next.rule_id && prev.id != next.id {
                    self.migrated.insert((file, prev.id), next.id);
                }
            }
        }
        for (&(fid, bid), rows) in self
            .blocks
            .range((file, BoundaryId::ROOT)..=(file, BoundaryId(u64::MAX)))
        {
            let post = self.migrated.get(&(fid, bid)).copied().unwrap_or(bid);
            let (root, ids) = if post == BoundaryId::ROOT {
                (&tree.live_root, &tree.skeleton_ast_ids)
            } else if let Some(entry) = tree.boundaries.find_by_id(post) {
                (&entry.subtree, &entry.ast_ids)
            } else {
                continue;
            };
            let (offsets, _) = crate::workspace::node_offsets(root, 0, syntax.as_ref(), |_| 0);
            let mut by_start = BTreeMap::new();
            for (local, node) in ids.local_to_node.iter().enumerate() {
                let kind = root.arena.nodes[node.0 as usize].kind;
                let id = CanonicalAstId::new(file, post, LocalNodeIndex(local as u32));
                by_start
                    .entry((offsets[node.0 as usize], kind))
                    .or_insert(id);
            }
            for row in rows {
                if let Some(&next) = by_start.get(&(row.offset, row.kind)) {
                    self.nodes.insert(row.old, next);
                }
            }
        }
        Ok(())
    }

    fn mapped(&self, mut id: CanonicalAstId) -> Option<CanonicalAstId> {
        if self.blocks.contains_key(&(id.file, id.boundary)) {
            return self.nodes.get(&id).copied();
        }
        if let Some(&next) = self.migrated.get(&(id.file, id.boundary)) {
            id.boundary = next;
        }
        Some(id)
    }
}

impl SemanticState {
    pub fn capture(snapshot: &WorkspaceSnapshot, files: &[TargetFile]) -> Result<Self, String> {
        let prog = lignin_ql::parse_ligq(
            r#"(query (resolves_to ?ref ?decl) (emit-diagnostic :kind "binding" :node ?ref))"#,
        )?;
        let session = DatalogSession::run_program(snapshot, &prog).map_err(|e| e.to_string())?;
        let mut refs = BTreeMap::new();
        let mut state = Self::default();
        for &(file, _, _) in files {
            for bid in snapshot.boundary_ids_for_file(file) {
                let Some(block) = snapshot.boundary_block_input(file, bid) else {
                    continue;
                };
                let Some(handle) = snapshot.body_scope_graph(file, bid) else {
                    continue;
                };
                let body = materialize_body_scope_graph(&snapshot.db, block, &handle);
                let scopes = lexical_scopes(&body);
                for decl in body.graph.decls.values() {
                    let key = Definition(file, bid, scopes[&decl.scope], decl.namespace, decl.name);
                    state
                        .definitions
                        .entry(key)
                        .or_default()
                        .push(decl.canonical_ast_id);
                }
                refs.extend(body.members.iter().map(|(&site, &(_, name))| (site, name)));
                refs.extend(body.graph.refs.iter().map(|r| (r.canonical_ast_id, r.name)));
            }
        }
        let interns = &session.bridge.interns;
        for row in session.engine.relation("resolves_to") {
            if let [FactValue::Ast(src), FactValue::Ast(dst)] = row.0.as_slice()
                && let (Some(src), Some(dst)) = (
                    interns.resolve_canonical(*src),
                    interns.resolve_canonical(*dst),
                )
                && let Some(&name) = refs.get(&src)
            {
                state.bindings.insert(src, (name, dst));
            }
        }
        Ok(state)
    }

    pub fn verify(
        &self,
        after: &Self,
        ws: &crate::Workspace,
        origins: &Origins,
        before: &WorkspaceSnapshot,
        post: &WorkspaceSnapshot,
    ) -> Result<(), String> {
        let location = |snap: &WorkspaceSnapshot, id| {
            snap.resolve_spans(&[id])
                .into_iter()
                .next()
                .map(|s| {
                    format!(
                        "{}:{}:{}: ",
                        s.path.as_str(),
                        s.line_col.line + 1,
                        s.line_col.col + 1
                    )
                })
                .unwrap_or_default()
        };
        for (key, sites) in &after.definitions {
            if sites.len() > 1 && self.definitions.get(key).map_or(0, Vec::len) < sites.len() {
                let old = self.definitions.get(key);
                let conflict = sites
                    .iter()
                    .copied()
                    .find(|id| {
                        old.is_some_and(|prev| {
                            !prev.iter().any(|&old| origins.mapped(old) == Some(*id))
                        })
                    })
                    .unwrap_or(sites[1]);
                return Err(format!(
                    "{}duplicate definition of {}",
                    location(post, conflict),
                    ws.shared().interner.resolve(key.4)
                ));
            }
        }
        for (&id, &(name, decl)) in &self.bindings {
            if origins.exempt.contains(&id) {
                continue;
            }
            let Some(new_ref) = origins.mapped(id) else {
                // A deleted reference has no post-state. An explicit replacement still
                // has to satisfy the original binding unless it allowed rebinding.
                let replaced = origins
                    .blocks
                    .get(&(id.file, id.boundary))
                    .is_some_and(|rows| rows.iter().any(|row| row.old == id));
                if !replaced {
                    continue;
                }
                return Err(format!(
                    "{}binding changed for {}",
                    location(before, id),
                    ws.shared().interner.resolve(name)
                ));
            };
            let expected = origins.mapped(decl);
            let actual = after.bindings.get(&new_ref).map(|row| row.1);
            if expected.is_none() || expected != actual {
                let location = location(before, id);
                return Err(format!(
                    "{location}binding changed for {}",
                    ws.shared().interner.resolve(name)
                ));
            }
        }
        Ok(())
    }
}

pub fn indent_frames(
    snap: &WorkspaceSnapshot,
    syntax: &dyn SyntaxDriver,
    plan: &RewritePlan,
) -> BTreeMap<LocalNodeIndex, lignin_ql::LayoutIndentFrame> {
    use lignin_ql::{IndentStyle, LayoutIndentFrame};
    let mut frames = BTreeMap::new();
    if !syntax.rewrite_syntax().layout {
        return frames;
    }
    let ids: Vec<_> = plan
        .actions
        .iter()
        .filter_map(|act| match act {
            RewriteAction::Replace {
                target,
                replacement,
                ..
            } if replacement
                .text(|k| syntax.static_token_text(k))
                .contains('\n') =>
            {
                Some(*target)
            }
            _ => None,
        })
        .collect();
    let Some(source) = ids.first().and_then(|id| snap.vfs.text(id.file)) else {
        return frames;
    };
    let lines = source.lines().collect::<Vec<_>>();
    for (id, span) in ids.iter().zip(snap.resolve_spans(&ids)) {
        let Some(line) = lines.get(span.line_col.line as usize) else {
            continue;
        };
        let prefix = &line[..line.len() - line.trim_start_matches([' ', '\t']).len()];
        let frame = if prefix.starts_with('\t') {
            LayoutIndentFrame {
                style: IndentStyle::Tabs,
                depth: prefix.bytes().take_while(|&b| b == b'\t').count(),
            }
        } else {
            LayoutIndentFrame {
                style: IndentStyle::Spaces(1),
                depth: prefix.len(),
            }
        };
        frames.insert(id.local, frame);
    }
    frames
}
