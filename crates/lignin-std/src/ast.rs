use std::fmt::Debug;
use std::hash::Hash;
use std::marker::PhantomData;
use std::sync::Arc;

use lignin_base::{BoundaryId, Diagnostic, NodeId, RuleId, TextSize};
use lignin_syntax::{DecodedSlot, GreenSubtree, LocalAstIdMap, SyntaxNode, TaggedSlot};

use crate::driver::StaticSyntaxLanguage;
use crate::error::{SyntaxError, SyntaxResult};

pub trait RawSyntaxKind: Copy + Eq + Hash + Debug + Send + Sync + 'static {
    fn from_raw(raw: u16) -> Self;
    fn to_raw(self) -> u16;
    fn static_text(self) -> Option<&'static str>;
}

pub trait ParseBoundaryStateTrait: Clone + Eq + Hash + Debug + Send + Sync + 'static {}

impl ParseBoundaryStateTrait for lignin_base::EncodedBoundaryState {}
impl ParseBoundaryStateTrait for lignin_syntax::ParseBoundaryState {}

pub trait AstNode: Clone + Eq + Hash + Send + Sync + 'static {
    type Lang: StaticSyntaxLanguage;
    fn can_cast(kind: <Self::Lang as StaticSyntaxLanguage>::SyntaxKind) -> bool;
    fn cast(node: SyntaxNode) -> Option<Self>;
    fn syntax(&self) -> &SyntaxNode;
    fn is_incomplete(&self) -> bool {
        self.syntax().has_errors()
    }
}

/// Yields one `SyntaxResult<T>` at a time without allocating an intermediate collection.
pub struct AstList<T> {
    list_node: Option<SyntaxNode>,
    index: usize,
    static_text: fn(u16) -> Option<&'static str>,
    _marker: PhantomData<T>,
}

impl<T> AstList<T> {
    pub fn empty(static_text: fn(u16) -> Option<&'static str>) -> Self {
        Self {
            list_node: None,
            index: 0,
            static_text,
            _marker: PhantomData,
        }
    }

    pub fn new(
        list_node: Option<SyntaxNode>,
        static_text: fn(u16) -> Option<&'static str>,
    ) -> Self {
        Self {
            list_node,
            index: 0,
            static_text,
            _marker: PhantomData,
        }
    }

    pub fn len(&self) -> usize {
        self.list_node.as_ref().map_or(0, |node| {
            let green = node.green();
            green.arena.node_slots(green.node)[self.index..]
                .iter()
                .filter(|slot| {
                    matches!(
                        slot.decode(),
                        DecodedSlot::LocalNode(_)
                            | DecodedSlot::External(_)
                            | DecodedSlot::MissingRequired
                    )
                })
                .count()
        })
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl<T: AstNode> Iterator for AstList<T> {
    type Item = SyntaxResult<T>;

    fn next(&mut self) -> Option<Self::Item> {
        let list = self.list_node.as_ref()?;
        while self.index < list.slot_count() {
            let idx = self.index;
            self.index += 1;
            let slot: TaggedSlot = list.slot(idx);
            match slot.decode() {
                DecodedSlot::Empty => continue,
                DecodedSlot::MissingRequired => {
                    return Some(Err(SyntaxError::MissingRequiredChild { slot: idx }));
                }
                DecodedSlot::LocalNode(_) | DecodedSlot::External(_) => {
                    if let Some(child) = list.child_at_slot(idx, self.static_text) {
                        if let Some(typed) = T::cast(child.clone()) {
                            return Some(Ok(typed));
                        }
                        return Some(Err(SyntaxError::UnexpectedKind {
                            slot: idx,
                            found: child.kind(),
                        }));
                    }
                }
                DecodedSlot::LocalToken(_) | DecodedSlot::BoundaryStub(_) => continue,
            }
        }
        None
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TemplateSigil {
    pub open: Box<str>,
    pub close: Box<str>,
}

impl Default for TemplateSigil {
    fn default() -> Self {
        Self {
            open: Box::from("$?"),
            close: Box::from(""),
        }
    }
}

#[derive(Clone, Debug)]
pub struct TemplateHole<'a> {
    pub range: std::ops::Range<usize>,
    pub name: &'a str,
}

impl TemplateSigil {
    /// Byte ranges refer to the unmodified template, so repeated uses of one
    /// variable can have different parent operators.
    pub fn holes<'a>(&self, snippet: &'a str) -> Result<Vec<TemplateHole<'a>>, TemplateError> {
        if self.open.is_empty() {
            return Err(TemplateError {
                message: "empty template sigil".into(),
            });
        }
        let mut holes = Vec::new();
        let mut offset = 0;
        while let Some(idx) = snippet[offset..].find(self.open.as_ref()) {
            let start = offset + idx;
            let name_start = start + self.open.len();
            let rest = &snippet[name_start..];
            let len = if self.close.is_empty() {
                rest.bytes()
                    .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                    .count()
            } else {
                rest.find(self.close.as_ref())
                    .ok_or_else(|| TemplateError {
                        message: format!("unclosed template sigil `{}`", self.close).into(),
                    })?
            };
            offset = name_start + len + self.close.len();
            let name = rest[..len].trim();
            if !name.is_empty() {
                holes.push(TemplateHole {
                    range: start..offset,
                    name,
                });
            }
        }
        Ok(holes)
    }
}

#[derive(Clone, Debug)]
pub struct TemplateGreenArena {
    pub root: GreenSubtree,
    /// Start byte in the template and the node owning the placeholder token.
    pub meta_var_slots: Box<[(usize, NodeId)]>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TemplateError {
    pub message: Box<str>,
}

pub struct BoundaryReuseCtx<L: StaticSyntaxLanguage> {
    pub prev_tree: Arc<lignin_syntax::LigninFileTree>,
    pub edit_old_end: u32,
    pub delta: isize,
    pub _marker: PhantomData<L>,
}

pub struct DynBoundaryReuseCtx {
    pub prev_tree: Arc<lignin_syntax::LigninFileTree>,
    pub edit_old_end: u32,
    pub delta: isize,
}

pub struct BoundaryParseOutput<S> {
    pub subtree: GreenSubtree,
    pub ast_ids: Arc<LocalAstIdMap>,
    pub new_end: TextSize,
    pub exit_state: S,
    pub termination: lignin_syntax::BoundaryTermination,
    pub popped_col: Option<u32>,
    pub has_self_attr_write: bool,
    pub local_imports: Box<[lignin_syntax::RawImportSpec]>,
    pub diagnostics: Box<[Diagnostic]>,
    pub boundary_id: BoundaryId,
    pub rule_id: RuleId,
}

/// Match template placeholders against whole tokens after parsing a rule fragment.
/// Pass no sigil when parsing captured text or a complete expansion.
pub fn parse_template_with<'s>(
    snippet: &str,
    sigil: Option<&TemplateSigil>,
    static_text: impl Fn(u16) -> Option<&'s str> + Copy,
    parse: impl FnOnce(&str) -> Result<GreenSubtree, TemplateError>,
) -> Result<TemplateGreenArena, TemplateError> {
    let holes = sigil
        .map(|s| s.holes(snippet))
        .transpose()?
        .unwrap_or_default();
    if holes.is_empty() {
        return Ok(TemplateGreenArena {
            root: parse(snippet)?,
            meta_var_slots: Box::new([]),
        });
    }
    let mut prefix = "__lignin_meta_".to_owned();
    while snippet.contains(&prefix) {
        prefix.push('_');
    }
    let mut rewritten = String::with_capacity(snippet.len());
    let mut placeholders = std::collections::BTreeMap::new();
    let mut offset = 0;
    for hole in holes {
        rewritten.push_str(&snippet[offset..hole.range.start]);
        let ph = format!("{prefix}{}__", hole.range.start);
        rewritten.push_str(&ph);
        placeholders.insert(ph, hole.range.start);
        offset = hole.range.end;
    }
    rewritten.push_str(&snippet[offset..]);

    let root = parse(&rewritten)?;
    if root.text(static_text).trim() != rewritten.trim() {
        return Err(TemplateError {
            message: "template does not match the entire rule fragment".into(),
        });
    }
    let mut slots = Vec::new();
    let arena = &root.arena;
    for ni in 0..arena.nodes.len() {
        let nid = NodeId(ni as u32);
        for sl in arena.node_slots(nid) {
            if let DecodedSlot::LocalToken(ti) = sl.decode()
                && let Some(&start) = placeholders.get(arena.token_str(ti, static_text))
            {
                slots.push((start, nid));
            }
        }
    }
    Ok(TemplateGreenArena {
        root,
        meta_var_slots: slots.into_boxed_slice(),
    })
}
