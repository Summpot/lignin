use super::*;

fn go_cfg_kinds() -> CfgSyntaxKinds {
    CfgSyntaxKinds {
        case_kinds: vec![
            go_ast::SyntaxKind::CaseClause as u16,
            go_ast::SyntaxKind::CommClause as u16,
        ],
        else_token_kinds: vec![go_ast::SyntaxKind::KwElse as u16],
        default_token_kinds: vec![go_ast::SyntaxKind::KwDefault as u16],
        fallthrough_token_kinds: vec![go_ast::SyntaxKind::KwFallthrough as u16],
        break_token_kinds: vec![go_ast::SyntaxKind::KwBreak as u16],
        continue_token_kinds: vec![go_ast::SyntaxKind::KwContinue as u16],
        stmt_kinds: vec![
            go_ast::SyntaxKind::SimpleStmt as u16,
            go_ast::SyntaxKind::VarDecl as u16,
            go_ast::SyntaxKind::CallExpr as u16,
        ],
        ..CfgSyntaxKinds::from_sem_tables(GoLanguage::sem_fact_tables())
    }
}

fn py_cfg_kinds() -> CfgSyntaxKinds {
    CfgSyntaxKinds {
        block_kinds: vec![
            py_ast::SyntaxKind::BlockSuite as u16,
            py_ast::SyntaxKind::SingleLineSuite as u16,
        ],
        else_kinds: vec![
            py_ast::SyntaxKind::ElifClause as u16,
            py_ast::SyntaxKind::ElseClause as u16,
        ],
        except_kinds: vec![py_ast::SyntaxKind::ExceptClause as u16],
        finally_kinds: vec![py_ast::SyntaxKind::FinallyClause as u16],
        case_kinds: vec![py_ast::SyntaxKind::CaseBlock as u16],
        break_kinds: vec![py_ast::SyntaxKind::BreakStmt as u16],
        continue_kinds: vec![py_ast::SyntaxKind::ContinueStmt as u16],
        stmt_kinds: vec![
            py_ast::SyntaxKind::AssignStmt as u16,
            py_ast::SyntaxKind::ExprStmt as u16,
            py_ast::SyntaxKind::CallExpr as u16,
        ],
        ..CfgSyntaxKinds::from_sem_tables(PythonLanguage::sem_fact_tables())
    }
}

pub fn builtin_workspace() -> Workspace {
    let mut ws = Workspace::new();
    ws.register_typeshed(lignin_lang_python::embedded_typeshed_stubs());
    ws.register_language(LanguageBundle {
        language_id: LanguageId(0),
        syntax: Arc::new(StaticSyntaxAdapter::<LigLanguage>::default()),
        semantic: Some(Arc::new(
            TableDrivenSemanticDriver::new(
                *LigLanguage::sem_fact_tables(),
                LigLanguage::scope_config().clone(),
            )
            .with_static_token_text(lig_ast::static_token_text),
        )),
        facts: Some(Arc::new(lignin_lang_lig::fact_projector())),
        cfg_kinds: CfgSyntaxKinds::default(),
    });
    ws.register_language(LanguageBundle {
        language_id: LanguageId(1),
        syntax: Arc::new(StaticSyntaxAdapter::<PythonLanguage>::default()),
        semantic: Some(Arc::new(
            TableDrivenSemanticDriver::new(
                *PythonLanguage::sem_fact_tables(),
                PythonLanguage::scope_config().clone(),
            )
            .with_static_token_text(py_ast::static_token_text),
        )),
        facts: Some(Arc::new(lignin_lang_python::fact_projector())),
        cfg_kinds: py_cfg_kinds(),
    });
    ws.register_language(LanguageBundle {
        language_id: LanguageId(2),
        syntax: Arc::new(StaticSyntaxAdapter::<GoLanguage>::default()),
        semantic: Some(Arc::new(
            TableDrivenSemanticDriver::new(
                *GoLanguage::sem_fact_tables(),
                GoLanguage::scope_config().clone(),
            )
            .with_static_token_text(go_ast::static_token_text),
        )),
        facts: Some(Arc::new(lignin_lang_go::fact_projector())),
        cfg_kinds: go_cfg_kinds(),
    });
    ws
}
