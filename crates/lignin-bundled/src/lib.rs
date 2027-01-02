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
    Language::of::<lignin_lang_bash::BashLanguage>(),
    Language::of::<lignin_lang_ruby::RubyLanguage>(),
    Language::of::<lignin_lang_php::PhpLanguage>(),
    Language::of::<lignin_lang_julia::JuliaLanguage>(),
    Language::of::<lignin_lang_regex::RegexLanguage>(),
    Language::of::<lignin_lang_jsdoc::JsdocLanguage>(),
    Language::of::<lignin_lang_embedded_template::EmbeddedTemplateLanguage>(),
    Language::of::<lignin_lang_ql::QlLanguage>(),
    Language::of::<lignin_lang_ql_dbscheme::QlDbschemeLanguage>(),
    Language::of::<lignin_lang_ocaml::OcamlLanguage>(),
    Language::of::<lignin_lang_scala::ScalaLanguage>(),
    Language::of::<lignin_lang_haskell::HaskellLanguage>(),
    Language::of::<lignin_lang_verilog::VerilogLanguage>(),
    Language::of::<lignin_lang_agda::AgdaLanguage>(),
    Language::of::<lignin_lang_fluent::FluentLanguage>(),
];

/// Return the registry extension for a source path, including conventional
/// names for which `Path::extension` returns `None`.
pub fn source_extension(path: &std::path::Path) -> Option<&str> {
    if let Some(ext) = path.extension() {
        return ext.to_str();
    }
    match path.file_name()?.to_str()? {
        ".bashrc" | ".bash_profile" | ".bash_aliases" => Some("bash"),
        "Gemfile" | "Rakefile" => Some("rb"),
        _ => None,
    }
}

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
