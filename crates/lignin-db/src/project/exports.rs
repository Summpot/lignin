use std::sync::Arc;

pub(crate) type ExportList = Arc<[Box<str>]>;

/// Read only module-level literal assignments. Ignore comments, docstrings,
/// nested scopes and continuation lines. Never evaluate user expressions.
pub(crate) fn extract_python_all(src: &str) -> Option<ExportList> {
    if !src.contains("__all__") {
        return None;
    }
    let b = src.as_bytes();
    let mut at = 0;
    let mut depth = 0usize;
    let mut line_start = true;
    let mut exports = None;
    while at < b.len() {
        if line_start && depth == 0 && b[at..].starts_with(b"__all__") {
            let mut rhs = src[at + 7..].trim_start_matches([' ', '\t']);
            if rhs.starts_with(':') {
                let eq = rhs.lines().next()?.find('=')?;
                rhs = &rhs[eq + 1..];
                exports = literals(rhs);
            } else if let Some(tail) = rhs.strip_prefix("+=") {
                if let Some(current) = &mut exports {
                    current.extend(literals(tail)?);
                }
            } else if rhs.starts_with('=') && !rhs.starts_with("==") {
                rhs = &rhs[1..];
                exports = literals(rhs);
            } else if rhs.starts_with('.') || rhs.starts_with('[') {
                exports = None;
            }
        }
        line_start = false;
        match b[at] {
            b'#' => {
                at += b[at..]
                    .iter()
                    .position(|&c| c == b'\n')
                    .unwrap_or(b.len() - at)
            }
            quote @ (b'\'' | b'"') => {
                let width = if b[at..].starts_with(&[quote; 3]) {
                    3
                } else {
                    1
                };
                let end = &b[at..at + width];
                at += width;
                while at < b.len() && !b[at..].starts_with(end) {
                    at += if b[at] == b'\\' { 2 } else { 1 };
                }
                at += width;
            }
            b'\\' if b.get(at + 1) == Some(&b'\n') => at += 2,
            c => {
                match c {
                    b'\n' => line_start = true,
                    b'(' | b'[' | b'{' => depth += 1,
                    b')' | b']' | b'}' => depth = depth.saturating_sub(1),
                    _ => {}
                }
                at += 1;
            }
        }
    }
    exports.map(Into::into)
}

fn literals(mut src: &str) -> Option<Vec<Box<str>>> {
    let mut out = Vec::new();
    loop {
        src = src.trim_start();
        let close = match src.as_bytes().first()? {
            b'[' => ']',
            b'(' => ')',
            _ => return None,
        };
        src = &src[1..];
        let mut comma = false;
        loop {
            src = src.trim_start();
            if src.starts_with('#') {
                src = src.split_once('\n')?.1;
                continue;
            }
            if let Some(tail) = src.strip_prefix(close) {
                src = tail.trim_start_matches([' ', '\t', '\r']);
                break;
            }
            if comma {
                src = src.strip_prefix(',')?;
                comma = false;
                continue;
            }
            let quote = src.chars().next()?;
            if !matches!(quote, '\'' | '"') {
                return None;
            }
            let (item, tail) = src[1..].split_once(quote)?;
            if item.contains(['\\', '\n']) {
                return None;
            }
            out.push(item.into());
            src = tail;
            comma = true;
        }
        if src.is_empty() || src.starts_with(['#', '\n', ';']) {
            return Some(out);
        }
        src = src.strip_prefix('+')?;
    }
}

#[test]
fn module_exports_follow_only_static_assignments() {
    let src = r#"
# __all__ = ['comment']
"""
__all__ = ['docstring']
"""
__all__: list[str] = [
    'visible', # __all__ = []
    "_private",
] + ['other']
__all__ += ('later',)
class Nested:
    __all__ = []
"#;
    let exports = extract_python_all(src).unwrap();
    assert_eq!(
        exports.iter().map(|s| s.as_ref()).collect::<Vec<_>>(),
        ["visible", "_private", "other", "later"]
    );
    assert!(extract_python_all("def f():\n    __all__ = ['local']\n").is_none());
    assert!(extract_python_all("__all__ = ['a', dynamic]\n").is_none());
    assert!(extract_python_all("__all__ = ['a'] + names\n").is_none());
    assert!(extract_python_all("__all__ = []\n").unwrap().is_empty());
}
