//! ECMAScript declarations in the live file, paired with detached body identities.
use crate::ast::{self, SyntaxKind as K, static_token_text as text};
use lignin_base::{BoundaryId, CanonicalAstId, FileId, LocalNodeIndex};
use lignin_std::{AstNode, RawSyntaxKind};
use lignin_syntax::{LigninFileTree, LocalAstIdMap, SyntaxElement, SyntaxNode as Node};

#[derive(Clone, Debug)]
pub enum Declaration {
    Module(ast::Program),
    Function(ast::FuncDecl),
    FunctionExpression(ast::FunctionExpr),
    Arrow(ast::ArrowExpr),
    Method(ast::ClassMember),
    Constructor(ast::ClassMember),
    Getter(ast::ClassMember),
    Setter(ast::ClassMember),
    ObjectMethod(ast::Property),
    StaticBlock(ast::MemberDecl),
    FieldInitializer(ast::ClassMember),
}

impl Declaration {
    pub fn syntax(&self) -> &Node {
        match self {
            Self::Module(n) => n.syntax(),
            Self::Function(n) => n.syntax(),
            Self::FunctionExpression(n) => n.syntax(),
            Self::Arrow(n) => n.syntax(),
            Self::Method(n)
            | Self::Constructor(n)
            | Self::Getter(n)
            | Self::Setter(n)
            | Self::FieldInitializer(n) => n.syntax(),
            Self::ObjectMethod(n) => n.syntax(),
            Self::StaticBlock(n) => n.syntax(),
        }
    }

    fn owner(body: &Node) -> Option<Self> {
        let n = body.parent()?;
        Some(match kind(&n) {
            K::FuncDecl if kind(body) == K::Block => Self::Function(ast::FuncDecl::cast(n)?),
            K::FunctionExpr if kind(body) == K::Block => {
                Self::FunctionExpression(ast::FunctionExpr::cast(n)?)
            }
            K::ArrowTail => Self::Arrow(ast::ArrowExpr::cast(n.parent()?)?),
            K::FieldInitializer => Self::FieldInitializer(ast::ClassMember::cast(n.parent()?)?),
            K::MemberBody => {
                let owner = n.parent()?;
                match kind(&owner) {
                    K::MemberDecl => Self::StaticBlock(ast::MemberDecl::cast(owner)?),
                    K::Property => Self::ObjectMethod(ast::Property::cast(owner)?),
                    K::ClassMember => {
                        let m = ast::ClassMember::cast(owner.clone())?;
                        if modifier(&owner, "get") {
                            Self::Getter(m)
                        } else if modifier(&owner, "set") {
                            Self::Setter(m)
                        } else if m.name().ok()?.syntax().text(text).trim() == "constructor"
                            && !modifier(&owner, "static")
                        {
                            Self::Constructor(m)
                        } else {
                            Self::Method(m)
                        }
                    }
                    _ => return None,
                }
            }
            _ => return None,
        })
    }
}

pub(crate) fn kind(n: &Node) -> K {
    K::from_raw(n.kind())
}

/// Ignore anonymous groups, but never descend into parameter lists or a body.
pub(crate) fn has_token(n: &Node, word: &str) -> bool {
    n.children_with_tokens(text).iter().any(|e| match e {
        SyntaxElement::Node(c) => {
            (kind(c) == K::Unknown || c.header().is_list()) && has_token(c, word)
        }
        SyntaxElement::Token(t) => t.text(text) == word,
    })
}

pub(crate) fn modifier(n: &Node, word: &str) -> bool {
    has_token(n, word)
        || n.parent()
            .is_some_and(|p| kind(&p) == K::MemberDecl && has_token(&p, word))
}

#[derive(Clone, Debug)]
pub struct Body<'a> {
    pub id: CanonicalAstId,
    pub parent: Option<CanonicalAstId>,
    pub declaration: Declaration,
    pub syntax: Node,
    pub ast_ids: &'a LocalAstIdMap,
    #[cfg(feature = "sem")]
    pub(crate) info: lignin_sem::BodyInfo,
}

impl Body<'_> {
    /// Source nodes addressable by instructions, excluding nested bodies.
    pub fn nodes(&self) -> impl Iterator<Item = (LocalNodeIndex, Node)> + '_ {
        self.ast_ids.nodes(&self.syntax, text)
    }

    #[cfg(feature = "sem")]
    pub fn cfg_with_context(&self, context: lignin_sem::CfgContext) -> lignin_sem::BodyCfg {
        let mut builder = lignin_sem::CfgBuilder::new(self.syntax.green(), self.ast_ids);
        builder.context = context.into();
        crate::cfg::lower(&mut builder, &self.syntax);
        builder.finish(self.id.boundary)
    }

    #[cfg(feature = "sem")]
    pub fn cfg(&self) -> lignin_sem::BodyCfg {
        self.cfg_with_context(self.info.context.clone())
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

fn executable(n: &Node) -> bool {
    match kind(n) {
        K::Unknown | K::Program | K::ExportDecl | K::DecoratedDecl => {
            n.children(text).iter().any(executable)
        }
        K::VarDecl
        | K::UsingDecl
        | K::Block
        | K::ExprStmt
        | K::IfStmt
        | K::ForStmt
        | K::WhileStmt
        | K::DoStmt
        | K::SwitchStmt
        | K::TryStmt
        | K::ThrowStmt
        | K::ReturnStmt
        | K::LabeledStmt
        | K::WithStmt
        | K::DebuggerStmt
        | K::Decorator => true,
        _ => false,
    }
}

/// Enumerate the script entry, implemented functions and member bodies in source order.
/// TypeScript signatures and modules containing only declarations have no entry code.
pub fn executable_bodies(file: FileId, tree: &LigninFileTree) -> Vec<Body<'_>> {
    #[cfg(feature = "sem")]
    {
        let mut bodies = raw(file, tree);
        crate::cfg::prepare(file, tree, &mut bodies);
        bodies
    }
    #[cfg(not(feature = "sem"))]
    raw(file, tree)
}

pub(crate) fn raw(file: FileId, tree: &LigninFileTree) -> Vec<Body<'_>> {
    let id = |b| CanonicalAstId::new(file, b, LocalNodeIndex(0));
    let mut bodies = Vec::new();
    let syntax = Node::new_root(tree.live_root.clone());
    if executable(&syntax)
        && let Some(program) = ast::Program::cast(syntax.clone())
    {
        bodies.push(Body {
            id: id(BoundaryId::ROOT),
            parent: None,
            declaration: Declaration::Module(program),
            syntax,
            ast_ids: &tree.skeleton_ast_ids,
            #[cfg(feature = "sem")]
            info: Default::default(),
        });
    }
    let entry = bodies.first().map(|b| b.id);
    for (boundary, parent, syntax) in tree.boundary_roots(text) {
        let Some(declaration) = Declaration::owner(&syntax) else {
            continue;
        };
        bodies.push(Body {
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
