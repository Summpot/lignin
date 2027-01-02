use lignin_std::highlight::HighlightStep;
use lignin_syntax::{SyntaxNode, SyntaxToken};

use crate::{HighlightKind, Highlighter};

/// The edge from a named ancestor to the matched token or inner node.
#[derive(Clone)]
struct Edge {
    node: SyntaxNode,
    slot: usize,
    sub_slot: Option<usize>,
    first: bool,
}

impl Highlighter {
    fn edge(&self, mut node: SyntaxNode, mut slot: usize) -> Option<Edge> {
        let first = slot == 0;
        let mut sub_slot = None;
        while self.table.nodes.binary_search(&node.kind()).is_err() {
            sub_slot = Some(slot);
            slot = node.parent_slot_index()?;
            node = node.parent()?;
        }
        Some(Edge {
            node,
            slot,
            sub_slot,
            first,
        })
    }

    fn matches(&self, edge: &Edge, step: HighlightStep) -> bool {
        let kind = edge.node.kind();
        match step {
            HighlightStep::Any => true,
            HighlightStep::Node(id) => kind == id,
            HighlightStep::First(id) => kind == id && edge.first,
            HighlightStep::Field(id, slot, inner) => {
                kind == id
                    && edge.slot == usize::from(slot)
                    && inner.is_none_or(|i| edge.sub_slot == Some(usize::from(i)))
            }
            HighlightStep::Has(id, child) => {
                kind == id
                    && edge
                        .node
                        .children(self.text)
                        .iter()
                        .any(|n| n.kind() == child)
            }
        }
    }

    pub(super) fn classify(&self, token: &SyntaxToken) -> Option<HighlightKind> {
        let kind = token.kind();
        if kind == lignin_base::FIRST_RESERVED_KIND {
            return Some(HighlightKind::Invalid);
        }
        let fallback = *self.table.tokens.get(usize::from(kind))?;
        if self.table.rules.is_empty() {
            return fallback;
        }
        let Some(parent) = self.edge(token.parent().clone(), token.parent_slot_index()) else {
            return fallback;
        };
        'rules: for rule in self.table.rules {
            if rule.token.is_some_and(|id| id != kind) {
                continue;
            }
            let Some((&first, rest)) = rule.path.split_first() else {
                continue;
            };
            if !self.matches(&parent, first) {
                continue;
            }
            let mut edge = parent.clone();
            for &step in rest {
                let (Some(node), Some(slot)) = (edge.node.parent(), edge.node.parent_slot_index())
                else {
                    continue 'rules;
                };
                let Some(next) = self.edge(node, slot) else {
                    continue 'rules;
                };
                if !self.matches(&next, step) {
                    continue 'rules;
                }
                edge = next;
            }
            return rule.role;
        }
        fallback
    }
}
