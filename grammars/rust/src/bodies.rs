//! Executable boundaries in source order. A declaration belongs to its
//! enclosing scope and its body has a separate local syntax ID space.
use crate::ast::{self, static_token_text as text};
use lignin_base::{CanonicalAstId, FileId, LocalNodeIndex};
use lignin_std::AstNode;
use lignin_syntax::{LigninFileTree, LocalAstIdMap, SyntaxNode};

#[derive(Clone, Debug)]
pub enum RustDeclaration {
    Function(ast::FunctionItem),
    Closure(ast::ClosureExpr),
}

impl RustDeclaration {
    pub fn syntax(&self) -> &SyntaxNode {
        match self {
            Self::Function(f) => f.syntax(),
            Self::Closure(c) => c.syntax(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct RustBody<'a> {
    pub id: CanonicalAstId,
    pub parent: Option<CanonicalAstId>,
    pub declaration: RustDeclaration,
    pub syntax: SyntaxNode,
    pub ast_ids: &'a LocalAstIdMap,
    #[cfg(feature = "sem")]
    pub(crate) nested: Vec<(LocalNodeIndex, lignin_base::BoundaryId, RustDeclaration)>,
    #[cfg(feature = "sem")]
    pub(crate) functions: std::collections::BTreeMap<String, lignin_base::BoundaryId>,
}

impl RustBody<'_> {
    pub fn nodes(&self) -> impl Iterator<Item = (LocalNodeIndex, SyntaxNode)> + '_ {
        self.ast_ids.nodes(&self.syntax, text)
    }

    #[cfg(feature = "sem")]
    pub fn cfg(&self) -> lignin_sem::BodyCfg {
        self.build(crate::cfg::context(self))
    }

    #[cfg(feature = "sem")]
    pub(crate) fn build(&self, context: lignin_sem::CfgContext) -> lignin_sem::BodyCfg {
        let mut builder = lignin_sem::CfgBuilder::new(self.syntax.green(), self.ast_ids);
        builder.context = context.into();
        crate::cfg::lower(&mut builder, &self.syntax);
        builder.finish(self.id.boundary)
    }

    #[cfg(feature = "sem")]
    pub fn ssa(&self) -> lignin_sem::ssa::SsaBody {
        crate::cfg::ssa(self)
    }
}

/// Includes methods and nested items, omitting signatures without an implementation.
pub fn executable_bodies(file: FileId, tree: &LigninFileTree) -> Vec<RustBody<'_>> {
    let id = |b| CanonicalAstId::new(file, b, LocalNodeIndex(0));
    let bodies = tree
        .boundary_roots(text)
        .filter_map(|(boundary, parent, syntax)| {
            let owner = syntax.parent()?;
            let declaration = if let Some(f) = ast::FunctionItem::cast(owner.clone()) {
                ast::Block::cast(syntax.clone())?;
                RustDeclaration::Function(f)
            } else {
                RustDeclaration::Closure(ast::ClosureExpr::cast(owner)?)
            };
            Some(RustBody {
                id: id(boundary.id),
                parent: parent.map(id),
                syntax,
                declaration,
                ast_ids: &boundary.ast_ids,
                #[cfg(feature = "sem")]
                nested: Vec::new(),
                #[cfg(feature = "sem")]
                functions: Default::default(),
            })
        })
        .collect::<Vec<_>>();
    #[cfg(feature = "sem")]
    let bodies = {
        let mut bodies = bodies;
        let mut indices = std::collections::BTreeMap::new();
        for i in 0..bodies.len() {
            let (before, tail) = bodies.split_at_mut(i);
            let b = &tail[0];
            if let Some(&j) = b.parent.as_ref().and_then(|p| indices.get(p)) {
                let outer: &mut RustBody<'_> = &mut before[j];
                if let Some(site) = outer.ast_ids.local_of(b.declaration.syntax().green().node) {
                    outer
                        .nested
                        .push((site, b.id.boundary, b.declaration.clone()));
                }
            }
            indices.insert(b.id, i);
        }
        // Block-local items are visible even before their declaration.
        for i in 0..bodies.len() {
            let (before, tail) = bodies.split_at_mut(i);
            let b = &mut tail[0];
            if let Some(&j) = b.parent.as_ref().and_then(|p| indices.get(p)) {
                b.functions.clone_from(&before[j].functions);
                for (_, id, decl) in &before[j].nested {
                    if let RustDeclaration::Function(f) = decl
                        && let Ok(name) = f.name()
                        && let Some(scope) =
                            std::iter::successors(f.syntax().parent(), SyntaxNode::parent)
                                .find(|p| ast::Block::cast(p.clone()).is_some())
                        && scope.text_range().contains(b.syntax.text_range().start())
                    {
                        b.functions.insert(name.text(text).into(), *id);
                    }
                }
            }
        }
        bodies
    };
    bodies
}
