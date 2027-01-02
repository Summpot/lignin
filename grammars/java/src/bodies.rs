//! Executable Java boundaries in source order, including nested declarations.
use crate::ast::{self, SyntaxKind as K, static_token_text as text};
use lignin_base::{CanonicalAstId, FileId, LocalNodeIndex};
use lignin_std::{AstNode, RawSyntaxKind};
use lignin_syntax::{LigninFileTree, LocalAstIdMap, SyntaxNode};

#[derive(Clone, Debug)]
pub enum JavaDeclaration {
    Method(ast::MethodDecl),
    Constructor(ast::ConstructorDecl),
    CompactConstructor(ast::CompactConstructor),
    StaticInitializer(ast::StaticInitializer),
    InstanceInitializer(ast::InstanceInitializer),
    Lambda(ast::LambdaExpr),
}

impl JavaDeclaration {
    pub fn syntax(&self) -> &SyntaxNode {
        match self {
            Self::Method(d) => d.syntax(),
            Self::Constructor(d) => d.syntax(),
            Self::CompactConstructor(d) => d.syntax(),
            Self::StaticInitializer(d) => d.syntax(),
            Self::InstanceInitializer(d) => d.syntax(),
            Self::Lambda(d) => d.syntax(),
        }
    }

    fn owner(body: &SyntaxNode) -> Option<Self> {
        let n = body.parent()?;
        Some(match K::from_raw(n.kind()) {
            K::MethodDecl if body.kind() == K::Block as u16 => {
                Self::Method(ast::MethodDecl::cast(n)?)
            }
            K::ConstructorDecl => Self::Constructor(ast::ConstructorDecl::cast(n)?),
            K::CompactConstructor => Self::CompactConstructor(ast::CompactConstructor::cast(n)?),
            K::StaticInitializer => Self::StaticInitializer(ast::StaticInitializer::cast(n)?),
            K::InstanceInitializer => Self::InstanceInitializer(ast::InstanceInitializer::cast(n)?),
            K::LambdaTail => Self::Lambda(ast::LambdaExpr::cast(n.parent()?)?),
            _ => return None,
        })
    }
}

/// A boundary and its declaration in the live, file-relative syntax tree.
#[derive(Clone, Debug)]
pub struct JavaBody<'a> {
    pub id: CanonicalAstId,
    pub parent: Option<CanonicalAstId>,
    pub declaration: JavaDeclaration,
    pub syntax: SyntaxNode,
    pub ast_ids: &'a LocalAstIdMap,
    #[cfg(feature = "sem")]
    pub(crate) closures: Vec<(LocalNodeIndex, lignin_base::BoundaryId, SyntaxNode)>,
}

impl JavaBody<'_> {
    /// Source nodes addressable by instructions, excluding nested bodies.
    pub fn nodes(&self) -> impl Iterator<Item = (LocalNodeIndex, SyntaxNode)> + '_ {
        self.ast_ids.nodes(&self.syntax, text)
    }

    #[cfg(feature = "sem")]
    pub fn cfg(&self) -> lignin_sem::BodyCfg {
        let (_, bindings) = crate::cfg::standalone(self);
        self.cfg_with_context(bindings.context)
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
        let (sig, bindings) = crate::cfg::standalone(self);
        let cfg = self.cfg_with_context(bindings.context.clone());
        lignin_sem::ssa::SsaBody::build(cfg.into(), sig, bindings)
    }
}

/// Includes methods of anonymous and local classes. Abstract methods have no body.
pub fn executable_bodies(file: FileId, tree: &LigninFileTree) -> Vec<JavaBody<'_>> {
    let id = |boundary| CanonicalAstId::new(file, boundary, LocalNodeIndex(0));
    let mut bodies: Vec<JavaBody<'_>> = Vec::new();
    #[cfg(feature = "sem")]
    let mut parents = std::collections::BTreeMap::<_, usize>::new();
    for (boundary, parent, syntax) in tree.boundary_roots(text) {
        let Some(declaration) = JavaDeclaration::owner(&syntax) else {
            continue;
        };
        #[cfg(feature = "sem")]
        {
            if let JavaDeclaration::Lambda(lambda) = &declaration
                && let Some(&index) = parent.and_then(|p| parents.get(&p))
                && let Some(site) = bodies[index].ast_ids.local_of(lambda.syntax().green().node)
            {
                bodies[index]
                    .closures
                    .push((site, boundary.id, lambda.syntax().clone()));
            }
            parents.insert(boundary.id, bodies.len());
        }
        bodies.push(JavaBody {
            id: id(boundary.id),
            parent: parent.map(id),
            declaration,
            syntax,
            ast_ids: &boundary.ast_ids,
            #[cfg(feature = "sem")]
            closures: Vec::new(),
        });
    }
    bodies
}
