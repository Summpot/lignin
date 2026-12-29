//! Grammar modules and embedded standard library.
use crate::LigLanguage;
use lignin_db::{
    EmbeddedModule, Project, ProjectContext, ProjectFiles, ProjectLanguage, UnitBuilder,
};

impl ProjectLanguage for LigLanguage {
    fn manifests(&self) -> &'static [&'static str] {
        &["lignin-grammar.toml"]
    }

    fn prepare(&self, _: &ProjectContext<'_>) -> std::io::Result<Box<dyn Project>> {
        Ok(Box::new(*self))
    }

    fn stdlib(&self) -> &'static [EmbeddedModule] {
        static MODULES: std::sync::LazyLock<Vec<EmbeddedModule>> = std::sync::LazyLock::new(|| {
            lignin_grammar_ir::LIG_STD_MODULES
                .iter()
                .map(|&(name, source)| EmbeddedModule {
                    name: name.into(),
                    path: format!("{name}.lig"),
                    source,
                })
                .collect()
        });
        &MODULES
    }
}

impl Project for LigLanguage {
    fn discover(&self, files: &ProjectFiles<'_>, units: &mut UnitBuilder<'_>) {
        for (file, entry) in files.sources() {
            let path = entry.path.as_str();
            let name = path
                .strip_prefix("grammars/")
                .unwrap_or(path)
                .trim_end_matches(".lig");
            units.add(name, entry.root_kind, [file]);
        }
    }
}
