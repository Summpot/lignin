//! The built-in frontends shared by the CLI, host bindings and workspace tools.
use std::collections::BTreeMap;

use lignin_base::LanguageId;
use lignin_db::{LanguageBundle, StaticWorkspaceLanguage, Workspace};
use lignin_std::StaticSyntaxLanguage;

pub const LIG: LanguageId = lignin_lang_lig::LigLanguage::ID;
pub const PYTHON: LanguageId = lignin_lang_python::PythonLanguage::ID;
pub const GO: LanguageId = lignin_lang_go::GoLanguage::ID;
pub const JSON: LanguageId = lignin_lang_json::JsonLanguage::ID;
pub const JAVASCRIPT: LanguageId = lignin_lang_javascript::JavascriptLanguage::ID;
pub const JAVA: LanguageId = lignin_lang_java::JavaLanguage::ID;

pub struct Language {
    pub id: LanguageId,
    pub name: &'static str,
    pub extensions: &'static [&'static str],
    project: &'static dyn lignin_db::ProjectLanguage,
    build: fn() -> LanguageBundle,
}

impl Language {
    const fn of<L: StaticWorkspaceLanguage>() -> Self {
        Self {
            id: L::ID,
            name: L::SEM_TABLES.language_name,
            extensions: L::EXTENSIONS,
            project: L::PROJECT,
            build: LanguageBundle::of::<L>,
        }
    }
}

pub static LANGUAGES: &[Language] = &[
    Language::of::<lignin_lang_lig::LigLanguage>(),
    Language::of::<lignin_lang_python::PythonLanguage>(),
    Language::of::<lignin_lang_go::GoLanguage>(),
    Language::of::<lignin_lang_json::JsonLanguage>(),
    Language::of::<lignin_lang_javascript::JavascriptLanguage>(),
    Language::of::<lignin_lang_java::JavaLanguage>(),
];

pub fn embedded_source(language: &str, path: &str) -> Option<&'static str> {
    LANGUAGES
        .iter()
        .find(|l| l.name == language)?
        .project
        .stdlib()
        .iter()
        .find(|file| file.path == path)
        .map(|file| file.source)
}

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

pub fn workspace() -> Workspace {
    let mut ws = Workspace::new();
    for language in LANGUAGES {
        ws.register_language((language.build)());
    }
    ws
}
