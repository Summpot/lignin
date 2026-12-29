//! The built-in frontends shared by the CLI, host bindings and workspace tools.
use std::{collections::BTreeMap, sync::Arc};

use lignin_base::LanguageId;
use lignin_db::{LanguageBundle, Workspace};
use lignin_ql::StaticQueryLanguage;
use lignin_sem::TableDrivenSemanticDriver;
use lignin_std::{StaticSyntaxAdapter, StaticSyntaxLanguage};

pub struct Language {
    pub id: LanguageId,
    pub name: &'static str,
    pub extensions: &'static [&'static str],
    build: fn() -> LanguageBundle,
}

impl Language {
    const fn of<L: StaticQueryLanguage>() -> Self {
        Self {
            id: L::ID,
            name: L::SEM_TABLES.language_name,
            extensions: L::EXTENSIONS,
            build: bundle::<L>,
        }
    }
}

pub static LANGUAGES: &[Language] = &[
    Language::of::<lignin_lang_lig::LigLanguage>(),
    Language::of::<lignin_lang_python::PythonLanguage>(),
    Language::of::<lignin_lang_go::GoLanguage>(),
];

pub fn by_name(name: &str) -> Option<LanguageId> {
    LANGUAGES.iter().find(|l| l.name == name).map(|l| l.id)
}

pub fn by_extension(extension: &str) -> Option<LanguageId> {
    LANGUAGES
        .iter()
        .find(|l| l.extensions.contains(&extension))
        .map(|l| l.id)
}

pub fn extensions() -> BTreeMap<String, LanguageId> {
    LANGUAGES
        .iter()
        .flat_map(|l| l.extensions.iter().map(|&ext| (ext.to_owned(), l.id)))
        .collect()
}

pub fn plugin_id(index: usize) -> Option<LanguageId> {
    let last = LANGUAGES.iter().map(|l| l.id.0).max()?;
    Some(LanguageId(
        last.checked_add(1)?.checked_add(index.try_into().ok()?)?,
    ))
}

/// Register just the parser, e.g. for syntax-only workspace measurements.
pub fn syntax_only<L: StaticSyntaxLanguage>() -> LanguageBundle {
    LanguageBundle {
        language_id: L::ID,
        syntax: Arc::new(StaticSyntaxAdapter::<L>::default()),
        semantic: None,
        facts: None,
        cfg_kinds: Default::default(),
    }
}

pub fn bundle<L: StaticQueryLanguage>() -> LanguageBundle {
    let facts = L::fact_projector();
    LanguageBundle {
        semantic: Some(Arc::new(TableDrivenSemanticDriver::new(
            facts.tables.clone(),
            L::SCOPE,
            lignin_std::TokenText::Static(L::static_token_text),
        ))),
        facts: Some(Arc::new(facts)),
        cfg_kinds: L::cfg_kinds(),
        ..syntax_only::<L>()
    }
}

pub fn workspace() -> Workspace {
    let mut ws = Workspace::new();
    for language in LANGUAGES {
        ws.register_language((language.build)());
    }
    ws.register_typeshed(lignin_lang_python::embedded_typeshed_stubs());
    ws
}
