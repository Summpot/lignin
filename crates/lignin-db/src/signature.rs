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
    fn token_ids(&self, n: NodeId) -> impl Iterator<Item = u32> + '_ {
        let mut todo = vec![DecodedSlot::LocalNode(n.0)];
        std::iter::from_fn(move || {
            loop {
                match todo.pop()? {
                    DecodedSlot::LocalNode(k) => todo.extend(
                        self.arena
                            .node_slots(NodeId(k))
                            .iter()
                            .rev()
                            .map(|s| s.decode()),
                    ),
                    DecodedSlot::LocalToken(t) if !self.arena.tokens[t as usize].is_virtual() => {
                        return Some(t);
                    }
                    _ => {}
                }
            }
        })
    }
    pub fn tokens(&self, n: NodeId) -> Vec<&str> {
        self.token_ids(n)
            .map(|t| self.token(t))
            .filter(|s| !s.is_empty())
            .collect()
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

    /// Accept a parameter list or the list immediately following a declaration's
    /// name. Only fixed grammar tokens can delimit items, never literal contents.
    pub fn bracket_parameters(&self, n: NodeId) -> Vec<(String, u32)> {
        let Some(local) = self.ids.local_of(n) else {
            return Vec::new();
        };
        let mut tokens = self.token_ids(n).peekable();
        let named = matches!(self.field(n, "name"), Some(DecodedSlot::LocalToken(t)) if tokens.peek() == Some(&t));
        if named {
            tokens.next();
        }
        let is_identifier = self.lang.semantic.as_ref().map_or(
            lignin_sem::driver::identifier as fn(&str) -> bool,
            |driver| driver.scope_config().is_identifier,
        );
        let tokens = tokens.map(|id| {
            let token = self.arena.tokens[id as usize];
            if token.has_dynamic_text() {
                ParameterToken::Value(self.token(id))
            } else {
                ParameterToken::Fixed(self.token(id))
            }
        });
        parameter_names(tokens, named, is_identifier)
            .into_iter()
            .map(|name| (name.to_owned(), local.0))
            .collect()
    }

    pub fn signatures(&self, root: NodeId) -> Vec<Signature> {
        self.lang
            .typing
            .map_or_else(Vec::new, |policy| policy.signatures(self, root))
    }
}

#[derive(PartialEq, Eq)]
enum ParameterToken<'a> {
    Fixed(&'a str),
    Value(&'a str),
}

fn parameter_names<'a>(
    mut tokens: impl Iterator<Item = ParameterToken<'a>>,
    named: bool,
    is_identifier: fn(&str) -> bool,
) -> Vec<&'a str> {
    use ParameterToken::{Fixed, Value};
    if tokens.next() != Some(Fixed("[")) {
        return Vec::new();
    }
    let mut names = Vec::new();
    let mut closers = Vec::new();
    let mut expect_name = true;
    let mut constrained = false;
    for token in tokens {
        match token {
            Fixed("]") if closers.is_empty() => {
                // In a named declaration a lone length such as N in Buffer[N]
                // is an array dimension. Type parameters there require a bound.
                return if named && !constrained {
                    Vec::new()
                } else {
                    names
                };
            }
            Fixed(",") if closers.is_empty() && !expect_name => expect_name = true,
            Fixed("*" | "**") if expect_name => {}
            Value(name) if expect_name && is_identifier(name) => {
                names.push(name);
                expect_name = false;
            }
            _ if expect_name => return Vec::new(),
            _ => {
                constrained = true;
                match token {
                    Fixed("[") => closers.push("]"),
                    Fixed("(") => closers.push(")"),
                    Fixed("{") => closers.push("}"),
                    Fixed(close @ ("]" | ")" | "}")) if closers.pop() != Some(close) => {
                        return Vec::new();
                    }
                    _ => {}
                }
            }
        }
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::{ParameterToken::*, parameter_names};
    use lignin_sem::driver::identifier;

    #[test]
    fn only_top_level_fixed_separators_start_parameters() {
        let tokens = [
            Fixed("["),
            Value("T"),
            Fixed(":"),
            Fixed("("),
            Value("A"),
            Fixed(","),
            Value("B"),
            Fixed(")"),
            Fixed(","),
            Fixed("**"),
            Value("参数"),
            Fixed("="),
            Value("]"),
            Fixed(","),
            Value("U"),
            Fixed("]"),
            Fixed("["),
            Value("V"),
        ];
        assert_eq!(
            parameter_names(tokens.into_iter(), false, identifier),
            ["T", "参数", "U"]
        );
        for tokens in [
            vec![Fixed("["), Value("N"), Fixed("]")],
            vec![Fixed("["), Value("T"), Value("Bound")],
            vec![Fixed("["), Value("T"), Fixed("("), Fixed("]")],
            vec![
                Value("body"),
                Fixed("["),
                Value("T"),
                Value("Bound"),
                Fixed("]"),
            ],
        ] {
            assert!(parameter_names(tokens.into_iter(), true, identifier).is_empty());
        }
    }
}
