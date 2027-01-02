//! Executable Go declarations, in source order within a syntax snapshot.
use crate::ast::{self, static_token_text as text};
use lignin_base::{CanonicalAstId, FileId, LocalNodeIndex};
use lignin_std::AstNode;
use lignin_syntax::{LigninFileTree, LocalAstIdMap, SyntaxNode};

#[derive(Clone, Debug)]
pub enum GoDeclaration {
    Function(ast::FuncDecl),
    Method(ast::FuncDecl),
    Init(ast::FuncDecl),
    Literal(ast::FuncLit),
}

impl GoDeclaration {
    pub fn syntax(&self) -> &SyntaxNode {
        match self {
            Self::Function(d) | Self::Method(d) | Self::Init(d) => d.syntax(),
            Self::Literal(d) => d.syntax(),
        }
    }

    fn owner(n: SyntaxNode) -> Option<Self> {
        if let Some(d) = ast::FuncDecl::cast(n.clone()) {
            Some(if d.receiver().is_some() {
                Self::Method(d)
            } else if d.name().is_ok_and(|t| t.text(text) == "init") {
                Self::Init(d)
            } else {
                Self::Function(d)
            })
        } else {
            ast::FuncLit::cast(n).map(Self::Literal)
        }
    }
}

#[derive(Clone, Debug)]
pub struct GoBody<'a> {
    pub id: CanonicalAstId,
    pub parent: Option<CanonicalAstId>,
    pub declaration: GoDeclaration,
    pub syntax: SyntaxNode,
    pub ast_ids: &'a LocalAstIdMap,
    #[cfg(feature = "sem")]
    pub(crate) closures: Vec<(LocalNodeIndex, lignin_base::BoundaryId, SyntaxNode)>,
}

impl GoBody<'_> {
    pub fn nodes(&self) -> impl Iterator<Item = (LocalNodeIndex, SyntaxNode)> + '_ {
        self.ast_ids.nodes(&self.syntax, text)
    }

    #[cfg(feature = "sem")]
    pub fn cfg(&self) -> lignin_sem::BodyCfg {
        self.build(crate::cfg::standalone(self).context)
    }

    #[cfg(feature = "sem")]
    pub fn ssa(&self) -> lignin_sem::ssa::SsaBody {
        let info = crate::cfg::standalone(self);
        lignin_sem::ssa::SsaBody::build(
            self.build(info.context.clone()).into(),
            info.signature,
            lignin_sem::ssa::Bindings {
                context: info.context,
                ..Default::default()
            },
        )
    }

    #[cfg(feature = "sem")]
    pub(crate) fn build(&self, context: lignin_sem::CfgContext) -> lignin_sem::BodyCfg {
        let mut cfg = lignin_sem::CfgBuilder::new(self.syntax.green(), self.ast_ids);
        cfg.context = context.into();
        crate::cfg::lower(&mut cfg, &self.syntax);
        cfg.finish(self.id.boundary)
    }
}

/// Each implemented declaration owns its block boundary. A literal's declaration
/// belongs to the enclosing block, so its creation and invocation stay distinct.
pub fn executable_bodies(file: FileId, tree: &LigninFileTree) -> Vec<GoBody<'_>> {
    let id = |b| CanonicalAstId::new(file, b, LocalNodeIndex(0));
    let mut out: Vec<GoBody<'_>> = Vec::new();
    #[cfg(feature = "sem")]
    let mut parents = std::collections::BTreeMap::<_, usize>::new();
    for (boundary, parent, syntax) in tree.boundary_roots(text) {
        if ast::Block::cast(syntax.clone()).is_none() {
            continue;
        }
        let Some(declaration) = syntax.parent().and_then(GoDeclaration::owner) else {
            continue;
        };
        #[cfg(feature = "sem")]
        {
            if let Some(&i) = parent.as_ref().and_then(|b| parents.get(b))
                && let Some(site) = out[i].ast_ids.local_of(declaration.syntax().green().node)
            {
                out[i]
                    .closures
                    .push((site, boundary.id, declaration.syntax().clone()));
            }
            parents.insert(boundary.id, out.len());
        }
        out.push(GoBody {
            id: id(boundary.id),
            parent: parent.map(id),
            declaration,
            syntax,
            ast_ids: &boundary.ast_ids,
            #[cfg(feature = "sem")]
            closures: Vec::new(),
        });
    }
    out
}
