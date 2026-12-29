//! The built-in frontends shared by the CLI, host bindings and workspace tools.
use lignin_base::LanguageId;
use lignin_db::{StaticWorkspaceLanguage, Workspace};

pub struct Language {
    pub name: &'static str,
    pub extensions: &'static [&'static str],
    project: &'static dyn lignin_db::ProjectLanguage,
    pub register: fn(&mut Workspace) -> Result<LanguageId, String>,
}

impl Language {
    const fn of<L: StaticWorkspaceLanguage>() -> Self {
        Self {
            name: L::PARSER.name,
            extensions: L::EXTENSIONS,
            project: L::PROJECT,
            register: Workspace::register::<L>,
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
    Language::of::<lignin_lang_html::HtmlLanguage>(),
    Language::of::<lignin_lang_css::CssLanguage>(),
    Language::of::<lignin_lang_rust::RustLanguage>(),
    Language::of::<lignin_lang_typescript::TypescriptLanguage>(),
    Language::of::<lignin_lang_tsx::TsxLanguage>(),
    Language::of::<lignin_lang_c::CLanguage>(),
    Language::of::<lignin_lang_cpp::CppLanguage>(),
    Language::of::<lignin_lang_csharp::CsharpLanguage>(),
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

pub fn workspace() -> Workspace {
    let mut ws = Workspace::new();
    for language in LANGUAGES {
        (language.register)(&mut ws)
            .expect("bundled languages must have unique identities and extensions");
    }
    ws
}
