//! Source-order executable boundaries shared by the two declarator grammars.
use crate::{ast::static_token_text as text, declaration::Declaration};
use lignin_base::{CanonicalAstId, FileId, LocalNodeIndex};
use lignin_syntax::{LigninFileTree, LocalAstIdMap, SyntaxNode};

#[derive(Clone, Debug)]
pub struct Body<'a> {
    pub id: CanonicalAstId,
    pub parent: Option<CanonicalAstId>,
    pub declaration: Declaration,
    pub syntax: SyntaxNode,
    pub ast_ids: &'a LocalAstIdMap,
    #[cfg(feature = "sem")]
    pub(crate) nested: Vec<(LocalNodeIndex, lignin_base::BoundaryId, SyntaxNode)>,
}

impl Body<'_> {
    /// Local identities in this boundary, excluding nested bodies.
    pub fn nodes(&self) -> impl Iterator<Item = (LocalNodeIndex, SyntaxNode)> + '_ {
        self.ast_ids.nodes(&self.syntax, text)
    }

    #[cfg(feature = "sem")]
    pub fn cfg(&self) -> lignin_sem::BodyCfg {
        self.cfg_with_context(crate::cfg::standalone(self).context)
    }

    #[cfg(feature = "sem")]
    pub fn cfg_with_context(&self, context: lignin_sem::CfgContext) -> lignin_sem::BodyCfg {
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

/// Prototypes and defaulted/deleted members do not execute a compound statement.
pub fn executable_bodies(file: FileId, tree: &LigninFileTree) -> Vec<Body<'_>> {
    let id = |b| CanonicalAstId::new(file, b, LocalNodeIndex(0));
    let mut bodies: Vec<Body<'_>> = Vec::new();
    #[cfg(feature = "sem")]
    let mut parents = std::collections::BTreeMap::<_, usize>::new();
    for (boundary, parent, syntax) in tree.boundary_roots(text) {
        let Some(declaration) = Declaration::owner(&syntax) else {
            continue;
        };
        #[cfg(feature = "sem")]
        {
            if let Some(&i) = parent.as_ref().and_then(|b| parents.get(b))
                && let Some(site) = bodies[i]
                    .ast_ids
                    .local_of(declaration.syntax().green().node)
            {
                bodies[i]
                    .nested
                    .push((site, boundary.id, declaration.syntax().clone()));
            }
            parents.insert(boundary.id, bodies.len());
        }
        bodies.push(Body {
            id: id(boundary.id),
            parent: parent.map(id),
            declaration,
            syntax,
            ast_ids: &boundary.ast_ids,
            #[cfg(feature = "sem")]
            nested: Vec::new(),
        });
    }
    bodies
}
