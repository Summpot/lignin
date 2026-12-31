//! C# conditional compilation. The lexer sees only active code. The tree sink reads
//! the original UTF-8 bytes at the same offsets, including disabled lines and directives.

use crate::ast::SyntaxKind as K;
use crate::generated::parser_lir::{parse_file, parse_lexed, raw_tokens};
use lignin_base::{Diagnostic, DiagnosticCode, TextRange, TextSize};
use lignin_std::RawSyntaxKind;
use lignin_syntax::LigninFileTree;
use std::collections::BTreeSet;
use std::ops::Range;
use std::sync::Arc;

const NEWLINES: [char; 5] = ['\r', '\n', '\u{85}', '\u{2028}', '\u{2029}'];

/// Project symbols are case-sensitive. File-local defines do not affect subsequent parses.
#[derive(Clone, Debug, Default)]
pub struct CsharpPreprocessor {
    symbols: BTreeSet<String>,
}

struct Branch {
    start: usize,
    outer: bool,
    taken: bool,
    saw_else: bool,
}

struct Selection {
    view: String,
    symbols: BTreeSet<String>,
    errors: Vec<Diagnostic>,
    groups: Vec<(Range<usize>, bool)>,
}

impl CsharpPreprocessor {
    pub fn new(symbols: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            symbols: symbols.into_iter().map(Into::into).collect(),
        }
    }

    /// Parse one project configuration. Disabled text is preserved as trivia.
    pub fn parse(&self, source: &str) -> LigninFileTree {
        if !source.contains('#') {
            return parse_file(source);
        }
        self.parse_with_symbols(source).0
    }

    /// Return the caller's effective symbols for conditional method calls.
    pub fn parse_with_symbols(&self, source: &str) -> (LigninFileTree, BTreeSet<String>) {
        if !source.contains('#') {
            return (parse_file(source), self.symbols.clone());
        }
        let Selection {
            view,
            symbols,
            mut errors,
            ..
        } = self.select(source);
        let mut tree = parse_view(&view, source);
        if !errors.is_empty() {
            errors.extend_from_slice(&tree.diagnostics);
            errors.sort_by_key(|e| e.range.start.0);
            tree.diagnostics = errors.into();
        }
        (tree, symbols)
    }

    fn select(&self, source: &str) -> Selection {
        let mut symbols = self.symbols.clone();
        let mut stack = Vec::<Branch>::new();
        let mut active = true;
        let mut view = source.as_bytes().to_vec();
        let mut errors = Vec::new();
        let mut groups = Vec::new();
        let mut pos = 0;
        while pos < source.len() {
            let tail = &source[pos..];
            let next = if active {
                live_directive(tail)
            } else {
                disabled_directive(tail)
            };
            let at = pos + next.unwrap_or(tail.len());
            if !active {
                mask(source, &mut view, pos, at);
            }
            if at == source.len() {
                break;
            }
            pos = at + source[at..].find(NEWLINES).unwrap_or(source.len() - at);
            let line = &source[at..pos];
            let (keyword, arg) = directive(line);
            let range = TextRange::new(TextSize(at as u32), TextSize(pos as u32));
            let mut error = |message| {
                errors.push(Diagnostic::error(
                    DiagnosticCode::PARSE_ERROR,
                    message,
                    range,
                ))
            };
            let mut test = || {
                Expr::evaluate(arg, &symbols).unwrap_or_else(|| {
                    error("invalid conditional compilation expression");
                    false
                })
            };
            match keyword {
                "if" => {
                    let taken = test();
                    stack.push(Branch {
                        start: at,
                        outer: active,
                        taken,
                        saw_else: false,
                    });
                    active &= taken;
                }
                "elif" | "else" => {
                    if let Some(b) = stack.last_mut().filter(|b| !b.saw_else) {
                        b.saw_else = keyword == "else";
                        let selected = b.saw_else || test();
                        active = b.outer && !b.taken && selected;
                        b.taken |= selected;
                    } else {
                        error("unexpected conditional compilation alternative");
                    }
                }
                "endif" => match stack.pop() {
                    Some(b) => {
                        groups.push((b.start..pos, b.outer));
                        active = b.outer;
                    }
                    None => error("unmatched #endif"),
                },
                "define" | "undef" if active => {
                    if identifier(arg) != Some(arg) || matches!(arg, "true" | "false") {
                        error("expected a conditional compilation symbol");
                    } else if keyword == "define" {
                        symbols.insert(arg.to_owned());
                    } else {
                        symbols.remove(arg);
                    }
                }
                _ if active => continue,
                _ => {}
            }
            mask(source, &mut view, at, pos);
        }
        if !stack.is_empty() {
            errors.push(Diagnostic::error(
                DiagnosticCode::UNEXPECTED_EOF,
                "missing #endif",
                TextRange::empty(TextSize(source.len() as u32)),
            ));
        }
        Selection {
            view: String::from_utf8(view).expect("masking covers complete lines"),
            symbols,
            errors,
            groups,
        }
    }
}

#[cfg(feature = "sem")]
impl lignin_sem::PreprocessSourceHook for CsharpPreprocessor {
    fn preprocess(&self, source: &str) -> Result<lignin_sem::PreprocessedSource, Diagnostic> {
        let Selection {
            view,
            errors,
            symbols,
            ..
        } = self.select(source);
        if let Some(error) = errors.into_iter().next() {
            return Err(error);
        }
        Ok(lignin_sem::PreprocessedSource {
            symbols: Some(symbols),
            allows_rewrite: view == source,
            text: view.into(),
            line_map: Box::new([]),
        })
    }
}

/// A source parse may need to select a configuration to join split syntax.
#[derive(Clone, Debug)]
pub struct CsharpSourceParse {
    pub tree: LigninFileTree,
    /// True if one or more conditional groups were resolved using file-local
    /// symbols. Other alternatives in those groups are only present as trivia.
    pub used_configuration: bool,
}

/// Parse syntactically complete alternatives, including code under `#if false`.
/// Check `used_configuration` even if there are no syntax diagnostics.
pub fn parse_csharp_written(source: &str) -> CsharpSourceParse {
    if !source.contains('#') {
        return CsharpSourceParse {
            tree: parse_file(source),
            used_configuration: false,
        };
    }
    let mut view = source.to_owned();
    let mut pos = 0;
    while let Some(next) = live_directive(&source[pos..]) {
        let at = pos + next;
        pos = at + source[at..].find(NEWLINES).unwrap_or(source.len() - at);
        let line = &source[at..pos];
        if directive(line) == ("if", "false") {
            // The general PP_IF token parses both arms. PP_FALSE enters disabled mode.
            let i = at + line.find("false").unwrap();
            view.replace_range(i..i + 1, "F");
        }
    }
    parse_source_view(source, &view, parse_view(&view, source))
}

fn parse_view(view: &str, source: &str) -> LigninFileTree {
    if view == source {
        return parse_file(source);
    }
    let mut tree = parse_lexed(view, source);
    // A symbol edit can change the token stream in a later, textually untouched body.
    let boundaries = Arc::make_mut(&mut tree.boundaries);
    boundaries.list = None;
    for entry in &mut boundaries.entries {
        entry.entry_state.requires_full_parse = true;
    }
    tree
}

fn directive(line: &str) -> (&str, &str) {
    let line = line[1..].split("//").next().unwrap().trim();
    let end = line
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(line.len());
    (&line[..end], line[end..].trim())
}

/// A conditional can split an expression, signature or unmatched brace. Select a complete
/// configuration for that group only, preserving independent alternatives elsewhere.
pub(super) fn parse_source_view(
    source: &str,
    lexed: &str,
    original: LigninFileTree,
) -> CsharpSourceParse {
    match resolve_split_syntax(source, lexed, &original) {
        Some(tree) => CsharpSourceParse {
            tree,
            used_configuration: true,
        },
        None => CsharpSourceParse {
            tree: original,
            used_configuration: false,
        },
    }
}

fn resolve_split_syntax(
    source: &str,
    lexed: &str,
    original: &LigninFileTree,
) -> Option<LigninFileTree> {
    let split = |tree: &LigninFileTree| {
        let tail = source
            .get(tree.diagnostics.first()?.range.start.0 as usize..)?
            .trim_start();
        let at = source.len() - tail.len();
        let line = tail.lines().next()?;
        (line.starts_with('#') && matches!(directive(line).0, "if" | "elif" | "else" | "endif"))
            .then_some(at)
    };
    let mut at = split(original)?;
    let selection = CsharpPreprocessor::default().select(source);
    if !selection.errors.is_empty() {
        return None;
    }
    let mut view = lexed.to_owned();
    // Bound the number of full reparses even on malformed, directive-heavy inputs.
    for _ in 0..8 {
        let (group, active_parent) = selection.groups.iter().find(|(r, _)| r.contains(&at))?;
        if *active_parent {
            view.replace_range(group.clone(), &selection.view[group.clone()]);
        } else {
            // In the source view an inactive parent is still visible. Resolve the
            // nested group independently so its shared body keeps its delimiters.
            let nested = CsharpPreprocessor::default().select(&lexed[group.clone()]);
            view.replace_range(group.clone(), &nested.view);
        }
        let tree = parse_view(&view, source);
        if tree.diagnostics.is_empty() && !tree.is_incomplete() {
            return Some(tree);
        }
        let Some(next) = split(&tree) else { break };
        if next == at {
            break;
        }
        at = next;
    }
    // Correlated groups may open and close a single block in separate directives.
    let tree = parse_view(&selection.view, source);
    (tree.diagnostics.is_empty() && !tree.is_incomplete()).then_some(tree)
}

fn mask(source: &str, view: &mut [u8], mut start: usize, end: usize) {
    for line in source[start..end].split_inclusive(NEWLINES) {
        let len = line.trim_end_matches(NEWLINES).len();
        let bytes = &mut view[start..start + len];
        bytes.fill(b' ');
        if len >= 2 {
            bytes[..2].copy_from_slice(b"//");
        }
        start += line.len();
    }
}

fn line_start(source: &str, at: usize) -> bool {
    source[..at]
        .rsplit(NEWLINES)
        .next()
        .unwrap()
        .trim_start_matches('\u{feff}')
        .trim()
        .is_empty()
}

fn disabled_directive(source: &str) -> Option<usize> {
    source
        .match_indices('#')
        .find_map(|(i, _)| line_start(source, i).then_some(i))
}

/// Only active C# tokens can hide a directive in a comment or multiline literal.
/// In a disabled section even an unterminated string cannot hide its closing #endif.
fn live_directive(source: &str) -> Option<usize> {
    let mut start = 0;
    'scan: loop {
        for t in raw_tokens(&source[start..]) {
            let at = start + t.range.start;
            let end = start + t.range.end;
            match K::from_raw(t.kind) {
                K::DIRECTIVE | K::PpIf | K::PpFalse | K::PpElif | K::PpElse | K::PpEndif
                    if line_start(source, at) =>
                {
                    return Some(at);
                }
                K::RawStart => {
                    let delimiter = &source[at..end];
                    start = end + source[end..].find(delimiter)? + delimiter.len();
                    continue 'scan;
                }
                K::VerbatimStart => {
                    let mut i = end;
                    loop {
                        i += source[i..].find('"')? + 1;
                        if !source[i..].starts_with('"') {
                            break;
                        }
                        i += 1;
                    }
                    start = i;
                    continue 'scan;
                }
                _ => {}
            }
        }
        return None;
    }
}

fn identifier(input: &str) -> Option<&str> {
    let first = input.chars().next()?;
    if first != '_' && !first.is_alphabetic() {
        return None;
    }
    let token = raw_tokens(input).next()?;
    Some(&input[token.range])
}

struct Expr<'a> {
    rest: &'a str,
    symbols: &'a BTreeSet<String>,
}

impl<'a> Expr<'a> {
    fn evaluate(input: &'a str, symbols: &'a BTreeSet<String>) -> Option<bool> {
        let mut expr = Self {
            rest: input,
            symbols,
        };
        let result = expr.or(0)?;
        expr.rest.trim().is_empty().then_some(result)
    }

    fn eat(&mut self, s: &str) -> bool {
        self.rest = self.rest.trim_start();
        if let Some(tail) = self.rest.strip_prefix(s) {
            self.rest = tail;
            true
        } else {
            false
        }
    }

    fn or(&mut self, depth: usize) -> Option<bool> {
        let mut value = self.and(depth)?;
        while self.eat("||") {
            value |= self.and(depth)?;
        }
        Some(value)
    }

    fn and(&mut self, depth: usize) -> Option<bool> {
        let mut value = self.equality(depth)?;
        while self.eat("&&") {
            value &= self.equality(depth)?;
        }
        Some(value)
    }

    fn equality(&mut self, depth: usize) -> Option<bool> {
        let mut value = self.unary(depth)?;
        loop {
            if self.eat("==") {
                value = value == self.unary(depth)?;
            } else if self.eat("!=") {
                value = value != self.unary(depth)?;
            } else {
                return Some(value);
            }
        }
    }

    fn unary(&mut self, depth: usize) -> Option<bool> {
        let mut negated = false;
        while self.eat("!") {
            negated = !negated;
        }
        let value = if self.eat("(") {
            if depth >= 128 {
                return None;
            }
            let value = self.or(depth + 1)?;
            self.eat(")").then_some(value)?
        } else {
            let name = identifier(self.rest)?;
            self.rest = &self.rest[name.len()..];
            match name {
                "true" => true,
                "false" => false,
                _ => self.symbols.contains(name),
            }
        };
        Some(value ^ negated)
    }
}
