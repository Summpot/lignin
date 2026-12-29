//! Name resolution and predefined declarations for Python.
use lignin_base::NodeId;
use lignin_sem::{BuiltinScope, EdgeLabel::*, ScopeLanguageConfig};
use lignin_sem::{ImportSite, NarrowingGuard, ParsedImport};
use lignin_syntax::DecodedSlot;

use lignin_sem::driver::numeric_hint;
use lignin_sem::{
    Assignment, AssignmentBinding, AssignmentSite, BuiltinTypeKind, UnresolvedTypeHint,
};

pub(super) const SCOPE: ScopeLanguageConfig = ScopeLanguageConfig {
    language_name: crate::sem_tables::SEM_FACT_TABLES.language_name,
    skip_class_lex_for_nested_fn: true,
    module_assignments: true,
    parse_import,
    parse_assignment,
    rhs_hint,
    parse_guard,
    // Functions skip enclosing classes. Comprehensions use the host of the target.
    transitions: &[
        (0, Lex, 0),
        (0, TargetHost, 0),
        (0, ClassLex, 0),
        (0, GlobalJmp, 1),
        (0, NonlocalJmp, 1),
        (0, Imp, 4),
        (4, Exp, 1),
        (1, Lex, 1),
        (1, TargetHost, 1),
        (0, StarImp, 2),
        (1, StarImp, 2),
        (2, Exp, 2),
        (0, Builtin, 3),
        (1, Builtin, 3),
        (2, Builtin, 3),
    ],
    builtins: Some(BuiltinScope {
        edge: Builtin,
        language: <crate::PythonLanguage as lignin_std::StaticSyntaxLanguage>::ID,
        types: &[
            (
                "object",
                &["__init__", "__str__", "__repr__", "__eq__", "__hash__"],
            ),
            ("int", &["bit_length", "to_bytes", "from_bytes"]),
            ("float", &["is_integer", "hex"]),
            ("bool", &[]),
            (
                "str",
                &[
                    "strip",
                    "split",
                    "join",
                    "replace",
                    "startswith",
                    "endswith",
                    "lower",
                    "upper",
                    "format",
                    "encode",
                ],
            ),
            (
                "bytes",
                &["decode", "split", "strip", "startswith", "endswith"],
            ),
            (
                "list",
                &[
                    "append", "extend", "pop", "insert", "remove", "clear", "sort", "copy",
                ],
            ),
            (
                "dict",
                &[
                    "get",
                    "keys",
                    "values",
                    "items",
                    "pop",
                    "update",
                    "setdefault",
                    "clear",
                ],
            ),
            (
                "set",
                &["add", "remove", "discard", "union", "intersection", "clear"],
            ),
            ("tuple", &["count", "index"]),
            ("BaseException", &["args", "add_note"]),
            ("Exception", &["args", "add_note"]),
            ("ValueError", &[]),
            ("TypeError", &[]),
            ("KeyError", &[]),
            ("RuntimeError", &[]),
            ("OSError", &[]),
            ("FileNotFoundError", &[]),
        ],
        values: &[
            "None",
            "True",
            "False",
            "len",
            "print",
            "open",
            "range",
            "enumerate",
            "zip",
            "isinstance",
            "issubclass",
            "getattr",
            "setattr",
            "hasattr",
            "delattr",
            "super",
            "type",
            "id",
            "repr",
            "sorted",
            "reversed",
            "min",
            "max",
            "sum",
            "any",
            "all",
            "iter",
            "next",
            "map",
            "filter",
            "abs",
            "round",
            "chr",
            "ord",
            "hex",
            "bin",
            "oct",
            "hash",
            "callable",
            "dir",
            "vars",
            "locals",
            "globals",
            "input",
        ],
    }),
    ..ScopeLanguageConfig::DEFAULT
};

fn parse_import(site: ImportSite<'_>) -> Option<ParsedImport> {
    let arena = site.arena;
    let node = site.node;
    let index = site.path_slot;
    let at = |node, slot| site.text(node, slot);
    let from = at(node, 0).as_deref() == Some("from");
    let path = at(node, index).unwrap_or_default();
    let relative_level = if from {
        (1..index)
            .filter_map(|i| at(node, i))
            .map(|dots| dots.len())
            .sum::<usize>()
            .min(u8::MAX as usize) as u8
    } else {
        0
    };
    if path.is_empty() && relative_level == 0 {
        return None;
    }
    let star = from && at(node, index + 2).as_deref() == Some("*");
    let alias = |node: NodeId| {
        let DecodedSlot::LocalNode(child) = arena.node_slots(node).get(1)?.decode() else {
            return None;
        };
        let child = NodeId(child);
        (at(child, 0).as_deref() == Some("as"))
            .then(|| at(child, 1))
            .flatten()
    };
    if from {
        let mut names = Vec::new();
        let mut stack = vec![node];
        while let Some(current) = stack.pop() {
            let slots = arena.node_slots(current);
            if current != node
                && slots.len() == 2
                && matches!(slots[0].decode(), DecodedSlot::LocalToken(_))
                && let Some(name) = alias(current).or_else(|| at(current, 0))
                && name
                    .chars()
                    .next()
                    .is_some_and(|c| c == '_' || c.is_alphabetic())
            {
                names.push((current, name));
                continue;
            }
            let skip = if current == node { index + 2 } else { 0 };
            for slot in slots.iter().skip(skip).rev() {
                if let DecodedSlot::LocalNode(child) = slot.decode() {
                    stack.push(NodeId(child));
                }
            }
        }
        return Some(ParsedImport {
            path,
            relative_level,
            star,
            bindings: names,
        });
    }
    let name = alias(node).unwrap_or_else(|| path.split('.').next().unwrap_or_default().to_owned());
    Some(ParsedImport {
        path,
        relative_level,
        star,
        bindings: vec![(node, name)],
    })
}

fn parse_guard(expr: &str) -> Option<NarrowingGuard<'_>> {
    let args = expr
        .strip_prefix("isinstance")?
        .trim()
        .strip_prefix('(')?
        .strip_suffix(')')?;
    let (binding, ty) = args.split_once(',')?;
    (!ty.contains(')')).then_some(NarrowingGuard::Binding {
        name: binding.trim(),
        ty: ty.trim(),
    })
}

fn parse_assignment(site: AssignmentSite) -> Option<Assignment> {
    if site.source_first {
        let target = site.lhs.strip_prefix("as")?.trim();
        if !lignin_sem::driver::identifier(target) {
            return None;
        }
        return Some(Assignment {
            lhs: target.to_owned(),
            rhs: site.rhs,
            binding: AssignmentBinding::Local,
            context_manager: true,
            ..Default::default()
        });
    }
    let suffix = site.rhs.trim_end_matches(';').trim();
    let (annotation, rhs, binding) = if let Some(rhs) = suffix.strip_prefix(":=") {
        (None, rhs, AssignmentBinding::TargetHost)
    } else if let Some(rhs) = suffix.strip_prefix('=') {
        (None, rhs, AssignmentBinding::Local)
    } else if let Some(typed) = suffix.strip_prefix(':') {
        let (annotation, rhs) = typed.split_once('=').unwrap_or((typed, ""));
        (
            Some(annotation.trim().to_owned()),
            rhs,
            AssignmentBinding::Local,
        )
    } else {
        (None, suffix.split_once('=')?.1, AssignmentBinding::Existing)
    };
    Some(Assignment {
        lhs: site.lhs,
        rhs: rhs.trim().to_owned(),
        annotation,
        binding,
        context_manager: false,
    })
}

fn rhs_hint(text: &str) -> UnresolvedTypeHint {
    match text {
        "True" | "False" => UnresolvedTypeHint::BuiltinLiteral(BuiltinTypeKind::Bool),
        "None" => UnresolvedTypeHint::BuiltinLiteral(BuiltinTypeKind::None),
        _ if text
            .strip_prefix(['b', 'B'])
            .is_some_and(|s| s.starts_with(['"', '\''])) =>
        {
            UnresolvedTypeHint::BuiltinLiteral(BuiltinTypeKind::Bytes)
        }
        _ if text.starts_with(['"', '\'']) => {
            UnresolvedTypeHint::BuiltinLiteral(BuiltinTypeKind::Str)
        }
        _ => {
            if let Some((callee, _)) = text.split_once('(')
                && !callee.trim().is_empty()
            {
                return UnresolvedTypeHint::Constructor(callee.trim().into());
            }
            numeric_hint(text)
        }
    }
}
