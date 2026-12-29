//! Files in a declared package share a compilation unit, independent of source roots.
use std::collections::BTreeMap;

use crate::{JavaLanguage, ast::SyntaxKind, generated::parser_lir::raw_tokens};
use lignin_db::{
    CanonicalUnitKey, CompilationUnit, Project, ProjectContext, ProjectFiles, ProjectLanguage,
    UnitBuilder, UnresolvedReason,
};
use lignin_std::RawSyntaxKind;

impl ProjectLanguage for JavaLanguage {
    fn prepare(&self, _: &ProjectContext<'_>) -> std::io::Result<Box<dyn Project>> {
        Ok(Box::new(*self))
    }

    fn import_name(
        &self,
        _: &CompilationUnit,
        path: &str,
        level: u8,
    ) -> Result<CanonicalUnitKey, UnresolvedReason> {
        if level != 0 {
            return Err(UnresolvedReason::InvalidRelativeImport);
        }
        // Both pkg.Type and pkg.* resolve to the unit for pkg.
        let (package, _) = path.rsplit_once('.').ok_or(UnresolvedReason::NotFound)?;
        Ok(CanonicalUnitKey(package.into()))
    }
}

impl Project for JavaLanguage {
    fn discover(&self, files: &ProjectFiles<'_>, units: &mut UnitBuilder<'_>) {
        let mut packages = BTreeMap::new();
        for (file, entry) in files.sources() {
            let Some(source) = entry.analysis_text() else {
                continue;
            };
            let name = package_name(source);
            let (_, members) = packages
                .entry(name)
                .or_insert_with(|| (entry.root_kind, Vec::new()));
            members.push(file);
        }
        for (name, (kind, members)) in packages {
            units.add(name, kind, members);
        }
    }
}

fn package_name(source: &str) -> String {
    use SyntaxKind::*;
    let mut name = String::new();
    let mut in_package = false;
    let mut depth = 0;
    for token in raw_tokens(source) {
        match SyntaxKind::from_raw(token.kind) {
            WS | NEWLINE | LineComment | BlockComment => {}
            // Package annotations can contain class literals and nested annotations.
            LPAREN if !in_package => depth += 1,
            RPAREN if depth > 0 => depth -= 1,
            _ if depth > 0 => {}
            AT if !in_package => {}
            KwPackage if !in_package => in_package = true,
            IDENT | DOT if in_package => name.push_str(&source[token.range]),
            IDENT | DOT => {}
            SEMI if in_package => return name,
            _ => break,
        }
    }
    String::new()
}
