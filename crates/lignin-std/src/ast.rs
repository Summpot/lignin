use std::fmt::Debug;
use std::hash::Hash;
use std::marker::PhantomData;
use std::sync::Arc;

use lignin_base::{BoundaryId, Diagnostic, LocalNodeIndex, RuleId, TextSize};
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
pub struct TemplateGreenArena {
    pub root: GreenSubtree,
    pub meta_var_slots: Box<[(LocalNodeIndex, Box<str>)]>,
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
pub fn parse_template_with<'s>(
    snippet: &str,
    sigil: TemplateSigil,
    static_text: impl Fn(u16) -> Option<&'s str> + Copy,
    parse: impl FnOnce(&str) -> Result<GreenSubtree, TemplateError>,
) -> Result<TemplateGreenArena, TemplateError> {
    let open = sigil.open.as_ref();
    let close = sigil.close.as_ref();
    if open.is_empty() {
        return Err(TemplateError {
            message: "empty template sigil".into(),
        });
    }
    let mut rewritten = String::with_capacity(snippet.len() + 32);
    let mut placeholders: Vec<(String, String)> = Vec::new();
    let mut rest = snippet;
    while let Some(idx) = rest.find(open) {
        rewritten.push_str(&rest[..idx]);
        let after_open = &rest[idx + open.len()..];
        let (var_name, consumed) = if close.is_empty() {
            let end = after_open
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                .count();
            (&after_open[..end], end)
        } else if let Some(cend) = after_open.find(close) {
            (&after_open[..cend], cend + close.len())
        } else {
            return Err(TemplateError {
                message: format!("unclosed template sigil `{close}`").into(),
            });
        };
        if var_name.is_empty() {
            rewritten.push_str(open);
            rest = after_open;
            continue;
        }
        let ph = format!("__lignin_meta_{}__", placeholders.len());
        placeholders.push((ph.clone(), var_name.to_string()));
        rewritten.push_str(&ph);
        rest = &after_open[consumed..];
    }
    rewritten.push_str(rest);

    let root = parse(&rewritten)?;
    let ids = LocalAstIdMap::build(BoundaryId::ROOT, &root);
    let mut slots: Vec<(LocalNodeIndex, Box<str>)> = Vec::new();
    let arena = &root.arena;
    for ni in 0..arena.nodes.len() {
        let nid = lignin_base::NodeId(ni as u32);
        let Some(local) = ids.local_of(nid) else {
            continue;
        };
        for sl in arena.node_slots(nid) {
            if let lignin_syntax::DecodedSlot::LocalToken(ti) = sl.decode() {
                let txt = arena.token_str(ti, static_text);
                if let Some((_, vname)) = placeholders.iter().find(|(ph, _)| ph == txt) {
                    slots.push((local, vname.clone().into_boxed_str()));
                }
            }
        }
    }
    Ok(TemplateGreenArena {
        root,
        meta_var_slots: slots.into_boxed_slice(),
    })
}
