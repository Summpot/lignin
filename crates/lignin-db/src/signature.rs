//! Syntax-only signature extraction. The snapshot resolves names against
//! its own module layout, so these rows are independent of session interners.
use crate::LanguageBundle;
use lignin_base::NodeId;
use lignin_syntax::{DecodedSlot, GreenArena, LocalAstIdMap};
use rkyv::{Archive, Deserialize, Serialize};

#[derive(Archive, Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Signature {
    pub local: u32,
    pub name: String,
    pub owner: String,
    pub is_type: bool,
    pub is_property: bool,
    /// Whether the first source parameter is the receiver of an instance method.
    pub has_receiver_parameter: bool,
    pub static_fields: Vec<u32>,
    pub bases: Vec<String>,
    pub import: Option<SignatureImport>,
    pub type_params: Vec<(String, u32)>,
    pub fields: Vec<(String, String, u32)>,
    pub parameters: Vec<(String, String, u32)>,
    pub result: String,
    pub body: Option<u64>,
}

#[derive(Archive, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SignatureImport {
    pub module: String,
    pub relative_level: u8,
    pub item: Option<String>,
}

pub struct Tree<'a> {
    pub arena: &'a GreenArena,
    pub ids: &'a LocalAstIdMap,
    pub lang: &'a LanguageBundle,
}

impl<'a> Tree<'a> {
    pub fn kind(&self, n: NodeId) -> &str {
        self.lang
            .facts
            .as_ref()
            .and_then(|f| f.node_schema(self.arena.nodes[n.0 as usize].kind))
            .map_or("", |s| s.0)
    }
    pub fn field(&self, n: NodeId, field: &str) -> Option<DecodedSlot> {
        let (_, fields) = self
            .lang
            .facts
            .as_ref()?
            .node_schema(self.arena.nodes[n.0 as usize].kind)?;
        let idx = fields.iter().find(|f| f.0 == field)?.1;
        Some(self.arena.node_slots(n).get(idx)?.decode())
    }
    pub fn child(&self, n: NodeId, field: &str) -> Option<NodeId> {
        match self.field(n, field)? {
            DecodedSlot::LocalNode(k) => Some(NodeId(k)),
            _ => None,
        }
    }
    pub fn children(&self, n: NodeId) -> impl DoubleEndedIterator<Item = NodeId> + '_ {
        self.arena
            .node_slots(n)
            .iter()
            .filter_map(|s| match s.decode() {
                DecodedSlot::LocalNode(id) => Some(NodeId(id)),
                _ => None,
            })
    }
    pub fn matching(&self, n: NodeId, kind: &str) -> Vec<NodeId> {
        let mut nodes = Vec::new();
        let mut work = vec![n];
        while let Some(node) = work.pop() {
            if self.kind(node) == kind {
                nodes.push(node);
                continue;
            }
            work.extend(self.children(node).rev());
        }
        nodes
    }
    fn token(&self, t: u32) -> &str {
        self.arena
            .token_str(t, |k| self.lang.syntax.static_token_text(k))
    }
    pub fn tokens(&self, n: NodeId) -> Vec<&str> {
        let mut out = Vec::new();
        let mut todo = vec![DecodedSlot::LocalNode(n.0)];
        while let Some(s) = todo.pop() {
            match s {
                DecodedSlot::LocalNode(k) => todo.extend(
                    self.arena
                        .node_slots(NodeId(k))
                        .iter()
                        .rev()
                        .map(|s| s.decode()),
                ),
                DecodedSlot::LocalToken(t) => {
                    let text = self.token(t);
                    if !text.is_empty() {
                        out.push(text);
                    }
                }
                _ => {}
            }
        }
        out
    }
    pub fn text(&self, n: NodeId, field: &str) -> String {
        match self.field(n, field) {
            Some(DecodedSlot::LocalToken(t)) => self.token(t).to_owned(),
            Some(DecodedSlot::LocalNode(k)) => self.tokens(NodeId(k)).concat(),
            _ => String::new(),
        }
    }

    pub fn body(&self, n: NodeId) -> Option<u64> {
        self.arena
            .node_slots(n)
            .iter()
            .find_map(|slot| match slot.decode() {
                DecodedSlot::BoundaryStub(i) => {
                    Some(self.arena.boundary_stubs[i as usize].boundary_id.0)
                }
                _ => None,
            })
    }

    /// Return the name, local identity and remaining tokens of each named item.
    pub fn named_items<'t>(
        &'t self,
        n: NodeId,
        item_kind: &str,
        name_kind: &'t str,
        label: &'t str,
    ) -> impl Iterator<Item = (String, u32, Vec<&'t str>)> + 't {
        self.matching(n, item_kind)
            .into_iter()
            .filter_map(move |item| {
                let name = self.children(item).find(|&c| self.kind(c) == name_kind)?;
                let local = self.ids.local_of(name)?;
                let id = self.text(name, label);
                let mut tokens = self.tokens(item);
                let at = tokens.iter().position(|&s| s == id)?;
                tokens.drain(..=at);
                Some((id, local.0, tokens))
            })
    }

    pub fn bracket_parameters(&self, n: NodeId) -> Vec<(String, u32)> {
        let mut out = Vec::new();
        let Some(local) = self.ids.local_of(n) else {
            return out;
        };
        let tokens = self.tokens(n);
        let mut depth = 0usize;
        let mut next = false;
        for s in tokens {
            match s {
                "[" => {
                    depth += 1;
                    next = depth == 1;
                }
                "]" => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        break;
                    }
                }
                "," if depth == 1 => next = true,
                "*" | "**" => {}
                _ if next && depth == 1 => {
                    if s.starts_with(|c: char| c == '_' || c.is_alphabetic()) {
                        out.push((s.to_owned(), local.0));
                    }
                    next = false;
                }
                _ => {}
            }
        }
        out
    }

    pub fn signatures(&self, root: NodeId) -> Vec<Signature> {
        self.lang
            .typing
            .map_or_else(Vec::new, |policy| policy.signatures(self, root))
    }
}
