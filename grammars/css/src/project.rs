//! CSS imports are relative to the importing stylesheet, including bare filenames.
use crate::CssLanguage;
use lignin_db::{CanonicalUnitKey, CompilationUnit, ProjectLanguage, UnresolvedReason};

impl ProjectLanguage for CssLanguage {
    fn import_name(
        &self,
        origin: &CompilationUnit,
        name: &str,
        level: u8,
    ) -> Result<CanonicalUnitKey, UnresolvedReason> {
        if level != 0 {
            return Err(UnresolvedReason::InvalidRelativeImport);
        }
        let mut path: Vec<_> = origin.canonical_name.0.split('/').collect();
        path.pop();
        if name.starts_with('/') {
            path.clear();
        }
        for item in name.split('/') {
            match item {
                "" | "." => {}
                ".." => {
                    path.pop().ok_or(UnresolvedReason::InvalidRelativeImport)?;
                }
                part => path.push(part),
            }
        }
        Ok(CanonicalUnitKey(path.join("/").into()))
    }
}
