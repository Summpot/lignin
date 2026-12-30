use lignin_base::{TextRange, TextSize};

use crate::{HighlightKind::*, HighlightSpan};

/// Highlight a .ligq program as it is being typed. The delimiters and escape
/// rules match lignin-ql's S-expression reader. Incomplete forms are valid
/// input here so editing a query never requires executing it.
pub fn highlight_query(source: &str) -> Vec<HighlightSpan> {
    let mut spans = Vec::new();
    let mut push = |start: usize, end: usize, kind| {
        if start < end {
            spans.push(HighlightSpan {
                range: TextRange::new(TextSize(start as u32), TextSize(end as u32)),
                kind,
            });
        }
    };
    let bytes = source.as_bytes();
    let mut pos = 0;
    let mut head = false;
    while pos < bytes.len() {
        let start = pos;
        let byte = bytes[pos];
        pos += 1;
        match byte {
            b' ' | b'\t' | b'\n' | b'\r' => continue,
            b';' => {
                while pos < bytes.len() && bytes[pos] != b'\n' {
                    pos += 1;
                }
                push(start, pos, Comment);
                continue;
            }
            b'(' | b')' => {
                push(start, pos, Punctuation);
                head = byte == b'(';
                continue;
            }
            b'"' => {
                while pos < bytes.len() {
                    let ch = bytes[pos];
                    pos += 1;
                    match ch {
                        b'"' => break,
                        b'\\' if pos < bytes.len() => pos += 1,
                        _ => {}
                    }
                }
                push(start, pos, String);
            }
            _ => {
                while pos < bytes.len()
                    && !matches!(
                        bytes[pos],
                        b' ' | b'\t' | b'\n' | b'\r' | b'(' | b')' | b';' | b'"'
                    )
                {
                    pos += 1;
                }
                let atom = &source[start..pos];
                if let Some((lang, _)) = atom.split_once("::") {
                    let sep = start + lang.len();
                    push(start, sep, Namespace);
                    push(sep, sep + 2, Operator);
                    push(sep + 2, pos, Type);
                } else {
                    let kind = match atom {
                        _ if atom.starts_with('?') => Variable,
                        _ if atom.starts_with(':') || atom.ends_with(':') => Property,
                        "query" | "rewrite" | "rule" | "import" | "pipeline" | "match"
                        | "replace" | "insert-after" | "insert-before" | "delete" | "when"
                        | "emit-diagnostic" | "include-incomplete" | "and" | "not"
                            if head =>
                        {
                            Keyword
                        }
                        "=" | "!=" | "<" | ">" | "<=" | ">=" => Operator,
                        "true" | "false" => Boolean,
                        _ if atom.parse::<i64>().is_ok() => Number,
                        _ if head && atom.starts_with(char::is_uppercase) => Type,
                        _ if head => Function,
                        _ => Variable,
                    };
                    push(start, pos, kind);
                }
            }
        }
        head = false;
    }
    spans
}
