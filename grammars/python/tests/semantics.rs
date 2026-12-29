#![cfg(feature = "sem")]

use lignin_base::{BoundaryId, CanonicalAstId, FileId, LocalNodeIndex, SymbolId};
use lignin_lang_python::PythonLanguage;
use lignin_sem::ScopeTag;
use lignin_sem::{
    DeclMeta, EdgeLabel, EntityKind, Namespace, Resolution, ScopeGraph, StaticSemanticLanguage,
    Visibility,
};

fn ast_id(local: u32) -> CanonicalAstId {
    CanonicalAstId::new(FileId(1), BoundaryId::ROOT, LocalNodeIndex(local))
}

#[test]
fn equally_ranked_star_imports_are_ambiguous() {
    let mut pg = ScopeGraph::new();
    let mod_s = pg.new_tagged_scope(ScopeTag::Module);
    let s1 = pg.new_tagged_scope(ScopeTag::Module);
    let s2 = pg.new_tagged_scope(ScopeTag::Module);
    pg.add_edge(mod_s, EdgeLabel::StarImp, s1);
    pg.add_edge(mod_s, EdgeLabel::StarImp, s2);
    let sym = SymbolId(77);
    let d1 = pg.add_decl(
        s1,
        Namespace::Value,
        sym,
        ast_id(1),
        DeclMeta {
            visibility: Visibility::Public,
            entity_kind: EntityKind::Value,
            assoc_scope: None,
            type_term: None,
        },
    );
    let d2 = pg.add_decl(
        s2,
        Namespace::Value,
        sym,
        ast_id(2),
        DeclMeta {
            visibility: Visibility::Public,
            entity_kind: EntityKind::Value,
            assoc_scope: None,
            type_term: None,
        },
    );
    assert_eq!(
        pg.resolve_in_scope(mod_s, Namespace::Value, sym, &PythonLanguage::SCOPE, None),
        Resolution::Ambiguous(vec![d1, d2])
    );
}

#[test]
fn control_flow_combines_grammar_traits_and_local_roles() {
    use lignin_lang_python::ast::SyntaxKind;
    let cfg = PythonLanguage::cfg_kinds();
    assert!(cfg.branch_kinds.contains(&(SyntaxKind::ElifClause as u16)));
    assert!(cfg.else_kinds.contains(&(SyntaxKind::ElifClause as u16)));
    assert!(
        cfg.block_kinds
            .contains(&(SyntaxKind::SingleLineSuite as u16))
    );
    assert!(
        cfg.scoped_cleanup_kinds
            .contains(&(SyntaxKind::WithStmt as u16))
    );
}
