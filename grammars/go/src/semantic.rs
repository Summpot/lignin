//! Name resolution and predefined declarations for Go.
use lignin_sem::{BuiltinScope, EdgeLabel::*, ScopeLanguageConfig, ScopeTag, WrapperKind};
use lignin_sem::{ImportSite, NarrowingGuard, ParsedImport};

use lignin_sem::driver::numeric_hint;
use lignin_sem::{
    Assignment, AssignmentBinding, AssignmentSite, BuiltinTypeKind, UnresolvedTypeHint,
};

pub(super) const SCOPE: ScopeLanguageConfig = ScopeLanguageConfig {
    language_name: crate::sem_tables::SEM_FACT_TABLES.language_name,
    root_tag: ScopeTag::Package,
    parse_import,
    parse_assignment,
    ignored_binding: Some("_"),
    rhs_hint,
    parse_guard,
    auto_deref_wrappers: &[WrapperKind::Ptr],
    // LEX* PKG? UNIVERSE? or LEX* IMP EXP. Never resolve inside the import edge.
    transitions: &[
        (0, Lex, 0),
        (0, Pkg, 1),
        (0, Imp, 2),
        (2, Exp, 3),
        (0, Universe, 3),
        (1, Universe, 3),
    ],
    transit_states: &[2],
    builtins: Some(BuiltinScope {
        edge: Universe,
        language: <crate::GoLanguage as lignin_std::StaticSyntaxLanguage>::ID,
        types: &[
            ("bool", &[]),
            ("byte", &[]),
            ("complex64", &[]),
            ("complex128", &[]),
            ("error", &[]),
            ("float32", &[]),
            ("float64", &[]),
            ("int", &[]),
            ("int8", &[]),
            ("int16", &[]),
            ("int32", &[]),
            ("int64", &[]),
            ("rune", &[]),
            ("string", &[]),
            ("uint", &[]),
            ("uint8", &[]),
            ("uint16", &[]),
            ("uint32", &[]),
            ("uint64", &[]),
            ("uintptr", &[]),
            ("any", &[]),
            ("comparable", &[]),
        ],
        values: &[
            "true", "false", "iota", "nil", "append", "cap", "clear", "close", "complex", "copy",
            "delete", "imag", "len", "make", "max", "min", "new", "panic", "print", "println",
            "real", "recover",
        ],
    }),
    ..ScopeLanguageConfig::DEFAULT
};

fn parse_import(site: ImportSite<'_>) -> Option<ParsedImport> {
    let mut import = site.path_import()?;
    if let Some(alias) = site
        .path_slot
        .checked_sub(1)
        .and_then(|i| site.text(site.node, i))
    {
        import.bindings.clear();
        if !matches!(alias.as_str(), "_" | ".") {
            import.bindings.push((site.node, alias));
        }
    }
    Some(import)
}

fn parse_guard(expr: &str) -> Option<NarrowingGuard<'_>> {
    let subject = expr.rsplit(';').next()?.trim();
    if let Some((binding, value)) = subject.split_once(":=")
        && value
            .split_whitespace()
            .collect::<String>()
            .ends_with(".(type)")
    {
        return Some(NarrowingGuard::Subject(binding.trim()));
    }
    let ty = expr.strip_prefix("case")?;
    (!ty.contains(',')).then_some(NarrowingGuard::Case(ty.trim()))
}

fn parse_assignment(site: AssignmentSite) -> Option<Assignment> {
    let suffix = site.rhs.trim_end_matches(';').trim();
    let (rhs, binding) = if let Some(value) = suffix.strip_prefix(":=") {
        (value, AssignmentBinding::Local)
    } else {
        (suffix.split_once('=')?.1, AssignmentBinding::Existing)
    };
    Some(Assignment {
        lhs: site.lhs,
        rhs: rhs.trim().to_owned(),
        binding,
        ..Default::default()
    })
}

fn rhs_hint(text: &str) -> UnresolvedTypeHint {
    match text {
        "true" | "false" => UnresolvedTypeHint::BuiltinLiteral(BuiltinTypeKind::Bool),
        "nil" => UnresolvedTypeHint::BuiltinLiteral(BuiltinTypeKind::None),
        _ if text.starts_with(['"', '`']) => {
            UnresolvedTypeHint::BuiltinLiteral(BuiltinTypeKind::Str)
        }
        _ if text.starts_with('\'') => UnresolvedTypeHint::BuiltinLiteral(BuiltinTypeKind::Int),
        _ => {
            if let Some((name, _)) = text.split_once(['(', '{']) {
                let name = match name.trim().strip_prefix('&') {
                    Some(inner) => format!("*{inner}").into_boxed_str(),
                    None => name.trim().into(),
                };
                return UnresolvedTypeHint::Constructor(name);
            }
            numeric_hint(text)
        }
    }
}
