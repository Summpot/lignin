use super::{TargetFile, go_ast, lig_ast, py_ast};
use lignin_base::{
    BoundaryId, CanonicalAstId, FileId, LanguageId, LocalNodeIndex, NodeId, ScopeId, SymbolId,
};
use lignin_db::{DatalogSession, WorkspaceSnapshot, materialize_body_scope_graph};
use lignin_ql::{FactValue, RewriteAction, RewritePlan, SlotRewriteMeta};
use lignin_sem::{BodyScopeGraph, Namespace, ScopeTag};
use lignin_syntax::{DecodedSlot, GreenSubtree, LocalAstIdMap};
use std::collections::{BTreeMap, BTreeSet};

pub fn slot_guards(
    lang: LanguageId,
    tree: &GreenSubtree,
    ids: &LocalAstIdMap,
) -> BTreeMap<(LocalNodeIndex, usize), SlotRewriteMeta> {
    let guards = match lang.0 {
        0 => lig_ast::SLOT_GUARDS,
        1 => py_ast::SLOT_GUARDS,
        2 => go_ast::SLOT_GUARDS,
        _ => &[],
    };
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

pub fn replacement_bps(lang: LanguageId, plan: &RewritePlan) -> BTreeMap<LocalNodeIndex, u8> {
    let Some((text, _)) = super::language(lang) else {
        return BTreeMap::new();
    };
    let mut result = BTreeMap::new();
    for action in &plan.actions {
        let RewriteAction::Replace {
            target,
            replacement,
            ..
        } = action
        else {
            continue;
        };
        let source = replacement.text(text);
        let expr = source.trim();
        let (tree, bps) = match lang.0 {
            1 => (
                lignin_lang_python::parse_python(&format!("value = {expr}\n")),
                py_ast::OPERATOR_BPS,
            ),
            2 => (
                lignin_lang_go::parse_go(&format!("package p\nvar value = {expr}\n")),
                go_ast::OPERATOR_BPS,
            ),
            _ => continue,
        };
        if !tree.diagnostics.is_empty() {
            continue;
        }
        let arena = &tree.live_root.arena;
        for (i, hdr) in arena.nodes.iter().enumerate().rev() {
            if (hdr.text_len as usize) < expr.len() {
                continue;
            }
            if let Some(&(_, bp)) = bps.iter().find(|(kind, _)| *kind == hdr.kind) {
                let mut buf = String::new();
                arena.write_node_text(NodeId(i as u32), &mut buf, &text);
                if buf.trim() == expr {
                    result.insert(target.local, bp);
                    break;
                }
            }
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
    definitions: BTreeMap<Definition, usize>,
    bindings: BTreeMap<
        (FileId, BoundaryId, Namespace, SymbolId),
        Vec<(CanonicalAstId, Option<Definition>)>,
    >,
}

impl SemanticState {
    pub fn capture(snapshot: &WorkspaceSnapshot, files: &[TargetFile]) -> Result<Self, String> {
        let prog = lignin_ql::parse_ligq(
            r#"(query (resolves_to ?ref ?decl) (emit-diagnostic :kind "binding" :node ?ref))"#,
        )?;
        let session = DatalogSession::run_program(snapshot, &prog).map_err(|e| e.to_string())?;
        let mut targets = BTreeMap::new();
        let mut refs = Vec::new();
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
                    *state.definitions.entry(key).or_default() += 1;
                    targets.insert(decl.canonical_ast_id, key);
                }
                refs.extend(
                    body.graph
                        .refs
                        .iter()
                        .map(|r| (r.canonical_ast_id, r.namespace, r.name)),
                );
            }
        }
        let mut resolved = BTreeMap::new();
        let interns = &session.bridge.interns;
        for row in session.engine.relation("resolves_to") {
            if let [FactValue::Ast(src), FactValue::Ast(dst)] = row.0.as_slice()
                && let (Some(src), Some(dst)) = (
                    interns.resolve_canonical(*src),
                    interns.resolve_canonical(*dst),
                )
                && let Some(&decl) = targets.get(&dst)
            {
                resolved.insert(src, decl);
            }
        }
        refs.sort_unstable_by_key(|r| r.0);
        for (id, ns, name) in refs {
            state
                .bindings
                .entry((id.file, id.boundary, ns, name))
                .or_default()
                .push((id, resolved.get(&id).copied()));
        }
        Ok(state)
    }

    pub fn verify(
        &self,
        after: &Self,
        ws: &lignin_db::Workspace,
        exempt: &BTreeSet<CanonicalAstId>,
    ) -> Result<(), String> {
        for (key, &count) in &after.definitions {
            if count > 1 && self.definitions.get(key).copied().unwrap_or_default() < count {
                return Err(format!(
                    "duplicate definition of {}",
                    ws.shared().interner.resolve(key.4)
                ));
            }
        }
        for (key, refs) in &self.bindings {
            let Some(new) = after.bindings.get(key) else {
                continue;
            };
            let preserved = refs.iter().filter(|(id, _)| !exempt.contains(id));
            let mut cursor = 0;
            for (_, before) in preserved {
                let Some(expected) = before else { continue };
                let Some(i) = new[cursor..]
                    .iter()
                    .position(|(_, target)| *target == Some(*expected))
                else {
                    return Err(format!(
                        "binding changed for {}",
                        ws.shared().interner.resolve(key.3)
                    ));
                };
                cursor += i + 1;
            }
        }
        Ok(())
    }
}

pub fn collect_exemptions(
    snapshot: &WorkspaceSnapshot,
    plan: &RewritePlan,
) -> BTreeSet<CanonicalAstId> {
    let mut exempt = BTreeSet::new();
    for action in &plan.actions {
        let (RewriteAction::Replace {
            target,
            allow_rebind: true,
            ..
        }
        | RewriteAction::Delete { target }) = action
        else {
            continue;
        };
        let Some(tree) = snapshot.tree(target.file) else {
            continue;
        };
        let (root, ids) = if target.boundary == BoundaryId::ROOT {
            (&tree.live_root, &tree.skeleton_ast_ids)
        } else if let Some(entry) = tree.boundaries.find_by_id(target.boundary) {
            (&entry.subtree, &entry.ast_ids)
        } else {
            continue;
        };
        let Some(node) = ids.node_of(target.local) else {
            continue;
        };
        let mut stack = vec![node];
        while let Some(node) = stack.pop() {
            if let Some(local) = ids.local_of(node) {
                exempt.insert(CanonicalAstId::new(target.file, target.boundary, local));
            }
            for slot in root.arena.node_slots(node) {
                if let DecodedSlot::LocalNode(child) = slot.decode() {
                    stack.push(NodeId(child));
                }
            }
        }
    }
    exempt
}

pub fn raw_probe(lang: LanguageId) -> fn(&str) -> usize {
    match lang.0 {
        1 => lignin_lang_python::generated::parser_lir::raw_first_len,
        2 => lignin_lang_go::generated::parser_lir::raw_first_len,
        _ => lignin_lang_lig::generated::parser_lir::raw_first_len,
    }
}

pub fn indent_frames(
    snap: &WorkspaceSnapshot,
    lang: LanguageId,
    plan: &RewritePlan,
) -> BTreeMap<LocalNodeIndex, lignin_ql::LayoutIndentFrame> {
    use lignin_ql::{IndentStyle, LayoutIndentFrame};
    let mut frames = BTreeMap::new();
    if lang != LanguageId(1) {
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
            } if replacement.text(py_ast::static_token_text).contains('\n') => Some(*target),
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
