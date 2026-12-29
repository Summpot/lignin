#![cfg(feature = "sem")]

use lignin_base::{BoundaryId, CanonicalAstId, FileId, LocalNodeIndex, SymbolId};
use lignin_lang_go::GoLanguage;
use lignin_sem::{
    DeclMeta, EdgeLabel, EntityKind, Namespace, Resolution, ScopeGraph, StaticSemanticLanguage,
    Visibility,
};

fn ast_id(local: u32) -> CanonicalAstId {
    CanonicalAstId::new(FileId(1), BoundaryId::ROOT, LocalNodeIndex(local))
}

#[test]
fn go_pkg_and_universe_resolution() {
    let mut g = ScopeGraph::new();
    let file_s = g.new_scope();
    let pkg_s = g.new_scope();
    let uni_s = g.new_scope();
    g.add_edge(file_s, EdgeLabel::Pkg, pkg_s);
    g.add_edge(pkg_s, EdgeLabel::Universe, uni_s);

    let sibling = SymbolId(10);
    let builtin = SymbolId(11);
    let d_sib = g.add_decl(
        pkg_s,
        Namespace::Value,
        sibling,
        ast_id(1),
        DeclMeta {
            visibility: Visibility::Public,
            entity_kind: EntityKind::Value,
            assoc_scope: None,
            type_term: None,
        },
    );
    let d_bi = g.add_decl(
        uni_s,
        Namespace::Value,
        builtin,
        ast_id(2),
        DeclMeta {
            visibility: Visibility::Public,
            entity_kind: EntityKind::Type,
            assoc_scope: None,
            type_term: None,
        },
    );
    let cfg = GoLanguage::SCOPE;
    assert_eq!(
        g.resolve_in_scope(file_s, Namespace::Value, sibling, &cfg, None),
        Resolution::Exact(d_sib)
    );
    assert_eq!(
        g.resolve_in_scope(file_s, Namespace::Value, builtin, &cfg, None),
        Resolution::Exact(d_bi)
    );
}

#[test]
fn dfa_rejects_pkg_then_lex() {
    let mut g = ScopeGraph::new();
    let file_s = g.new_scope();
    let pkg_s = g.new_scope();
    let bad_lex = g.new_scope();
    g.add_edge(file_s, EdgeLabel::Pkg, pkg_s);
    g.add_edge(pkg_s, EdgeLabel::Lex, bad_lex); // invalid in Go DFA: PKG -> LEX
    let target_sym = SymbolId(50);
    g.add_decl(
        bad_lex,
        Namespace::Value,
        target_sym,
        ast_id(10),
        DeclMeta {
            visibility: Visibility::Public,
            entity_kind: EntityKind::Value,
            assoc_scope: None,
            type_term: None,
        },
    );
    assert_eq!(
        g.resolve_in_scope(
            file_s,
            Namespace::Value,
            target_sym,
            &GoLanguage::SCOPE,
            None
        ),
        Resolution::Unresolved
    );
}

#[test]
fn control_flow_combines_grammar_traits_and_local_roles() {
    use lignin_lang_go::ast::SyntaxKind;
    let cfg = GoLanguage::cfg_kinds();
    assert!(cfg.branch_kinds.contains(&(SyntaxKind::SelectStmt as u16)));
    assert!(cfg.case_kinds.contains(&(SyntaxKind::CommClause as u16)));
    assert!(
        cfg.unconditional_cleanup_kinds
            .contains(&(SyntaxKind::DeferStmt as u16))
    );
}
