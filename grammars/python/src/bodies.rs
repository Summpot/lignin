//! Source identities for executable Python suites and expression bodies.
use crate::ast::{self, SyntaxKind as K, static_token_text as text};
use lignin_base::{BoundaryId, CanonicalAstId, FileId, LocalNodeIndex};
use lignin_std::{AstNode, RawSyntaxKind};
use lignin_syntax::{LigninFileTree, LocalAstIdMap, SyntaxNode};

#[derive(Clone, Debug)]
pub enum PythonDeclaration {
    Module(ast::Module),
    Function(ast::FuncDef),
    Lambda(ast::LambdaExpr),
}

impl PythonDeclaration {
    /// The declaration in the live file, including its signature.
    pub fn syntax(&self) -> &SyntaxNode {
        match self {
            Self::Module(n) => n.syntax(),
            Self::Function(n) => n.syntax(),
            Self::Lambda(n) => n.syntax(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct PythonBody<'a> {
    pub id: CanonicalAstId,
    pub parent: Option<CanonicalAstId>,
    pub declaration: PythonDeclaration,
    pub syntax: SyntaxNode,
    pub ast_ids: &'a LocalAstIdMap,
    #[cfg(feature = "sem")]
    pub(crate) info: lignin_sem::BodyInfo,
}

impl PythonBody<'_> {
    pub fn nodes(&self) -> impl Iterator<Item = (LocalNodeIndex, SyntaxNode)> + '_ {
        self.ast_ids.nodes(&self.syntax, text)
    }

    #[cfg(feature = "sem")]
    pub fn cfg(&self) -> lignin_sem::BodyCfg {
        let mut builder = lignin_sem::CfgBuilder::new(self.syntax.green(), self.ast_ids);
        builder.context = self.info.context.clone().into();
        crate::cfg::lower(&mut builder, &self.syntax);
        builder.finish(self.id.boundary)
    }

    #[cfg(feature = "sem")]
    pub fn ssa(&self) -> lignin_sem::ssa::SsaBody {
        lignin_sem::ssa::SsaBody::build(
            self.cfg().into(),
            self.info.signature.clone(),
            lignin_sem::ssa::Bindings {
                context: self.info.context.clone(),
                ..Default::default()
            },
        )
    }
}

/// Pure declarations need no module entry. A class suite is an interface
/// container, so its methods have their own boundaries just like plain defs.
fn executable(n: &SyntaxNode) -> bool {
    match K::from_raw(n.kind()) {
        K::Unknown | K::Module | K::AsyncStmt => n.children(text).iter().any(executable),
        K::ClassDef
        | K::FuncDef
        | K::DecoratedDef
        | K::ImportStmt
        | K::FromImportStmt
        | K::TypeAliasStmt => false,
        _ => true,
    }
}

/// Return the module entry (if present), functions, methods, nested functions
/// and lambdas in source order. Each body owns a separate local ID space.
pub fn executable_bodies(file: FileId, tree: &LigninFileTree) -> Vec<PythonBody<'_>> {
    #[cfg(feature = "sem")]
    {
        let mut bodies = raw(file, tree);
        crate::cfg::prepare(file, tree, &mut bodies);
        bodies
    }
    #[cfg(not(feature = "sem"))]
    raw(file, tree)
}

pub(crate) fn raw(file: FileId, tree: &LigninFileTree) -> Vec<PythonBody<'_>> {
    let id = |boundary| CanonicalAstId::new(file, boundary, LocalNodeIndex(0));
    let syntax = SyntaxNode::new_root(tree.live_root.clone());
    let mut bodies = Vec::new();
    if executable(&syntax)
        && let Some(module) = ast::Module::cast(syntax.clone())
    {
        bodies.push(PythonBody {
            id: id(BoundaryId::ROOT),
            parent: None,
            declaration: PythonDeclaration::Module(module),
            syntax,
            ast_ids: &tree.skeleton_ast_ids,
            #[cfg(feature = "sem")]
            info: Default::default(),
        });
    }
    let entry = bodies.first().map(|b| b.id);
    for (boundary, parent, syntax) in tree.boundary_roots(text) {
        let Some(decl) = syntax.parent() else {
            continue;
        };
        let declaration = if let Some(func) = ast::FuncDef::cast(decl.clone()) {
            PythonDeclaration::Function(func)
        } else if let Some(lambda) = ast::LambdaExpr::cast(decl) {
            PythonDeclaration::Lambda(lambda)
        } else {
            continue;
        };
        bodies.push(PythonBody {
            id: id(boundary.id),
            parent: parent.map(id).or(entry),
            declaration,
            syntax,
            ast_ids: &boundary.ast_ids,
            #[cfg(feature = "sem")]
            info: Default::default(),
        });
    }
    bodies
}
