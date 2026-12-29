//! Resolve workspace-local ECMAScript modules relative to the importing file.
use crate::JavascriptLanguage;
use lignin_db::{CanonicalUnitKey, CompilationUnit, ProjectLanguage, UnresolvedReason};

impl ProjectLanguage for JavascriptLanguage {
    fn ignores(&self) -> &'static [&'static str] {
        &["node_modules"]
    }

    fn import_name(
        &self,
        origin: &CompilationUnit,
        name: &str,
        level: u8,
    ) -> Result<CanonicalUnitKey, UnresolvedReason> {
        if level != 0 {
            return Err(UnresolvedReason::InvalidRelativeImport);
        }
        if !name.starts_with("./") && !name.starts_with("../") {
            return Err(UnresolvedReason::NotFound);
        }
        let mut path: Vec<_> = origin.canonical_name.0.split('/').collect();
        path.pop();
        for part in name.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    path.pop().ok_or(UnresolvedReason::InvalidRelativeImport)?;
                }
                part => path.push(part),
            }
        }
        let mut module = path.join("/");
        if path.last().is_some_and(|s| !s.contains('.')) {
            module.push_str(".js");
        }
        Ok(CanonicalUnitKey(module.into()))
    }
}
