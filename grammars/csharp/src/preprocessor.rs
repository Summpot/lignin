//! C# conditional compilation. The lexer sees only active code. The tree sink reads
//! the original UTF-8 bytes at the same offsets, including disabled lines and directives.

use crate::ast::SyntaxKind as K;
use crate::generated::parser_lir::{parse_file, parse_lexed, parse_with_context, raw_tokens};
use lignin_base::{Diagnostic, DiagnosticCode, TextRange, TextSize};
use lignin_std::RawSyntaxKind;
use lignin_syntax::LigninFileTree;
use std::collections::{BTreeMap, BTreeSet};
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
    arm: usize,
}

struct Arm {
    group: usize,
    range: Range<usize>,
    selected: bool,
}

struct Selection {
    view: String,
    symbols: BTreeSet<String>,
    errors: Vec<Diagnostic>,
    groups: Vec<(Range<usize>, bool)>,
    arms: Vec<Arm>,
}

impl Selection {
    fn selected(&self) -> impl Iterator<Item = usize> + '_ {
        self.arms
            .iter()
            .filter(|a| a.selected)
            .map(|a| a.range.start)
    }

    fn parse(&mut self, source: &str) -> LigninFileTree {
        self.with_diagnostics(parse_view(&self.view, source, false))
    }

    fn with_diagnostics(&mut self, mut tree: LigninFileTree) -> LigninFileTree {
        if !self.errors.is_empty() {
            self.errors.extend_from_slice(&tree.diagnostics);
            self.errors.sort_by_key(|e| e.range.start.0);
            tree.diagnostics = std::mem::take(&mut self.errors).into();
        }
        tree
    }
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
        let mut selection = self.select(source);
        (selection.parse(source), selection.symbols)
    }

    /// Visit the project view first and then one syntax view per uncovered
    /// conditional arm, including disabled arms. Ancestors are selected with
    /// the arm, so this does not enumerate products of independent groups.
    /// Only the first view has semantic meaning. Return the original ranges
    /// of arms for which no complete syntax view could be constructed.
    pub fn visit_written_branches(
        &self,
        source: &str,
        mut visit: impl FnMut(LigninFileTree),
    ) -> Vec<Range<usize>> {
        let mut project = self.select(source);
        let mut covered = BTreeSet::new();
        let tree = project.parse(source);
        if tree.diagnostics.is_empty() && !tree.is_incomplete() {
            covered.extend(project.selected());
        }
        visit(tree);
        // A selected nested arm also covers the enclosing arms.
        for target in project.arms.iter().rev() {
            if covered.contains(&target.range.start) {
                continue;
            }
            let mut choices = BTreeMap::new();
            for arm in &project.arms {
                if arm.range.contains(&target.range.start) {
                    choices.insert(arm.group, arm.range.start);
                }
            }
            // Separate groups may supply the opening and closing tokens of
            // the same construct. Evaluate all groups with a shared valuation.
            let mut tests = Vec::new();
            for arm in &project.arms {
                if let Some(&choice) = choices.get(&arm.group)
                    && arm.range.start <= choice
                {
                    let line = source[arm.range.clone()].split(NEWLINES).next().unwrap();
                    let (keyword, arg) = directive(line);
                    if keyword != "else" {
                        tests.push((arg, arm.range.start == choice));
                    }
                }
            }
            let values = written_symbols(&project.symbols, &tests);
            let variant = self.select_with(source, &choices, &values);
            if !variant.errors.is_empty() {
                continue;
            }
            let tree = parse_view(&variant.view, source, true);
            if tree.diagnostics.is_empty() && !tree.is_incomplete() {
                covered.extend(variant.selected());
                visit(tree);
            }
        }
        project
            .arms
            .into_iter()
            .map(|arm| arm.range)
            .filter(|r| !covered.contains(&r.start))
            .collect()
    }

    fn select(&self, source: &str) -> Selection {
        self.select_with(source, &BTreeMap::new(), &BTreeMap::new())
    }

    fn select_with(
        &self,
        source: &str,
        choices: &BTreeMap<usize, usize>,
        values: &BTreeMap<&str, bool>,
    ) -> Selection {
        let mut symbols = self.symbols.clone();
        let mut stack = Vec::<Branch>::new();
        let mut active = true;
        let mut view = source.as_bytes().to_vec();
        let mut errors = Vec::new();
        let mut groups = Vec::new();
        let mut arms = Vec::new();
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
            if matches!(keyword, "else" | "endif") && !arg.is_empty() {
                error("unexpected text after conditional compilation directive");
            }
            let mut test = |group| {
                let value = Expr::evaluate(arg, |name| {
                    Truth::constant(
                        values
                            .get(name)
                            .copied()
                            .unwrap_or_else(|| symbols.contains(name)),
                    )
                });
                let value = match value {
                    Ok(Truth::Known(value, _)) => value,
                    Ok(Truth::Unknown(_)) => unreachable!("all project symbols have a value"),
                    Err(message) => {
                        error(message);
                        return false;
                    }
                };
                // A written alternative can be unreachable under *all*
                // configurations, for example the body of #if false.
                choices.get(&group).map_or(value, |&chosen| chosen == at)
            };
            match keyword {
                "if" => {
                    let taken = test(at);
                    stack.push(Branch {
                        start: at,
                        outer: active,
                        taken,
                        saw_else: false,
                        arm: arms.len(),
                    });
                    active &= taken;
                    arms.push(Arm {
                        group: at,
                        range: at..source.len(),
                        selected: active,
                    });
                }
                "elif" | "else" => {
                    if let Some(b) = stack.last_mut().filter(|b| !b.saw_else) {
                        b.saw_else = keyword == "else";
                        arms[b.arm].range.end = at;
                        b.arm = arms.len();
                        let selected = b.saw_else || test(b.start);
                        active = b.outer && !b.taken && selected;
                        b.taken |= selected;
                        arms.push(Arm {
                            group: b.start,
                            range: at..source.len(),
                            selected: active,
                        });
                    } else {
                        error("unexpected conditional compilation alternative");
                    }
                }
                "endif" => match stack.pop() {
                    Some(b) => {
                        arms[b.arm].range.end = at;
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
            arms,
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

/// The grammar mode requested before any configuration selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CsharpSourceView {
    /// Literal `#if false` bodies are disabled.
    Source,
    /// Include syntactically complete alternatives even under `#if false`.
    Written,
}

/// A source parse may need to select a configuration to join split syntax.
#[derive(Clone, Debug)]
pub struct CsharpSourceParse {
    pub tree: LigninFileTree,
    pub view: CsharpSourceView,
    /// True if one or more conditional groups were resolved using file-local
    /// symbols. Other alternatives in those groups are only present as trivia.
    pub used_configuration: bool,
    /// Original half-open UTF-8 byte ranges replaced by the file-local
    /// configuration. Correlated groups may require selecting the entire file.
    pub configured_ranges: Vec<Range<usize>>,
}

/// Recover split constructs while keeping independent source alternatives.
pub fn parse_csharp_view(source: &str) -> CsharpSourceParse {
    parse_source_view(source, CsharpSourceView::Source)
}

/// Parse syntactically complete alternatives, including code under `#if false`.
/// Check `used_configuration` even if there are no syntax diagnostics.
pub fn parse_csharp_written(source: &str) -> CsharpSourceParse {
    parse_source_view(source, CsharpSourceView::Written)
}

fn parse_view(view: &str, source: &str, written: bool) -> LigninFileTree {
    if !written && view == source {
        return parse_file(source);
    }
    let mut tree = if written {
        parse_with_context(view, source, [true])
    } else {
        parse_lexed(view, source)
    };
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
fn parse_source_view(source: &str, view: CsharpSourceView) -> CsharpSourceParse {
    let written = view == CsharpSourceView::Written;
    let mut tree = parse_view(source, source, written && source.contains('#'));
    let mut configured_ranges = Vec::new();
    if source.contains('#') {
        let mut selection = CsharpPreprocessor::default().select(source);
        if !selection.errors.is_empty() {
            tree = selection.with_diagnostics(tree);
        } else if let Some(recovered) = resolve_split_syntax(source, written, &tree, &selection) {
            (tree, configured_ranges) = recovered;
        }
    }
    CsharpSourceParse {
        tree,
        view,
        used_configuration: !configured_ranges.is_empty(),
        configured_ranges,
    }
}

fn resolve_split_syntax(
    source: &str,
    written: bool,
    original: &LigninFileTree,
    selection: &Selection,
) -> Option<(LigninFileTree, Vec<Range<usize>>)> {
    let split = |tree: &LigninFileTree| {
        let tail = source
            .get(tree.diagnostics.first()?.range.start.0 as usize..)?
            .trim_start();
        let at = source.len() - tail.len();
        let line = tail.split(NEWLINES).next()?;
        (line.starts_with('#') && matches!(directive(line).0, "if" | "elif" | "else" | "endif"))
            .then_some(at)
    };
    let mut at = split(original)?;
    let mut view = source.to_owned();
    // Each pass must resolve a previously unselected group.
    let mut resolved = BTreeMap::new();
    loop {
        let (group, active_parent) = selection.groups.iter().find(|(r, _)| r.contains(&at))?;
        if resolved.insert(group.start, group.clone()).is_some() {
            break;
        }
        if *active_parent {
            view.replace_range(group.clone(), &selection.view[group.clone()]);
        } else {
            // In the source view an inactive parent is still visible. Resolve the
            // nested group independently so its shared body keeps its delimiters.
            let nested = CsharpPreprocessor::default().select(&source[group.clone()]);
            if !nested.errors.is_empty() {
                break;
            }
            view.replace_range(group.clone(), &nested.view);
        }
        let tree = parse_view(&view, source, written);
        if tree.diagnostics.is_empty() && !tree.is_incomplete() {
            return Some((tree, resolved.into_values().collect()));
        }
        let Some(next) = split(&tree) else { break };
        if next == at {
            break;
        }
        at = next;
    }
    // Correlated groups may open and close a single block in separate directives.
    let tree = parse_view(&selection.view, source, written);
    (tree.diagnostics.is_empty() && !tree.is_incomplete())
        .then(|| (tree, std::iter::once(0..source.len()).collect()))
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

/// Partial evaluation returns either a symbol still needed or a result and
/// a sufficient set of bindings for that result. An absorbing operand makes
/// the other side irrelevant. Ordinary compilation only uses constants.
enum Truth<'a> {
    Known(bool, BTreeSet<&'a str>),
    Unknown(&'a str),
}

impl<'a> Truth<'a> {
    fn constant(value: bool) -> Self {
        Self::Known(value, BTreeSet::new())
    }

    fn negate(self, negated: bool) -> Self {
        match self {
            Self::Known(v, support) => Self::Known(v ^ negated, support),
            other => other,
        }
    }

    fn logical(self, other: Self, absorbing: bool) -> Self {
        match (self, other) {
            (v @ Self::Known(x, _), _) if x == absorbing => v,
            (_, v @ Self::Known(x, _)) if x == absorbing => v,
            (Self::Known(x, mut a), Self::Known(_, b)) => {
                a.extend(b);
                Self::Known(x, a)
            }
            (v @ Self::Unknown(_), _) | (_, v @ Self::Unknown(_)) => v,
        }
    }

    fn equal(self, other: Self) -> Self {
        match (self, other) {
            (Self::Known(x, mut a), Self::Known(y, b)) => {
                a.extend(b);
                Self::Known(x == y, a)
            }
            (v @ Self::Unknown(_), _) | (_, v @ Self::Unknown(_)) => v,
        }
    }
}

/// A written arm can be impossible in every compilation. Its explicit
/// selection still exposes its syntax. Keep all compatible constraints,
/// starting with the target, so an impossible enclosing condition cannot
/// discard a nested arm's valuation for matching delimiters.
fn written_symbols<'a>(
    project: &BTreeSet<String>,
    tests: &[(&'a str, bool)],
) -> BTreeMap<&'a str, bool> {
    let mut compatible = Vec::new();
    let mut values = BTreeMap::new();
    for &test in tests.iter().rev() {
        compatible.push(test);
        if let Some(solution) = satisfy(project, &compatible) {
            values = solution;
        } else {
            compatible.pop();
        }
    }
    values
}

/// Prefer the project setting. If the two choices for a symbol both fail,
/// the union of their remaining reasons rules out that prefix.
fn satisfy<'a>(
    project: &BTreeSet<String>,
    tests: &[(&'a str, bool)],
) -> Option<BTreeMap<&'a str, bool>> {
    let mut values = BTreeMap::new();
    let mut decisions = Vec::new();
    loop {
        let mut result = Truth::constant(true);
        for &(expr, expected) in tests {
            let value = Expr::evaluate(expr, |name| match values.get(name) {
                Some(&value) => Truth::Known(value, BTreeSet::from([name])),
                None => Truth::Unknown(name),
            })
            .ok()?;
            result = result.logical(value.negate(!expected), false);
        }
        match result {
            Truth::Known(true, _) => return Some(values),
            Truth::Unknown(name) => {
                values.insert(name, project.contains(name));
                decisions.push((name, None));
            }
            Truth::Known(false, mut conflict) => loop {
                let (name, previous) = decisions.pop()?;
                let value = values.remove(name).unwrap();
                if !conflict.remove(name) {
                    continue;
                }
                if let Some(first) = previous {
                    conflict.extend(first);
                } else {
                    decisions.push((name, Some(conflict)));
                    values.insert(name, !value);
                    break;
                }
            },
        }
    }
}

struct Expr<'a, F> {
    rest: &'a str,
    symbol: F,
    error: &'static str,
}

impl<'a, F: Fn(&'a str) -> Truth<'a>> Expr<'a, F> {
    fn evaluate(input: &'a str, symbol: F) -> Result<Truth<'a>, &'static str> {
        let mut expr = Self {
            rest: input,
            symbol,
            error: "invalid conditional compilation expression",
        };
        expr.or(0)
            .filter(|_| expr.rest.trim().is_empty())
            .ok_or(expr.error)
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

    fn or(&mut self, depth: usize) -> Option<Truth<'a>> {
        let mut value = self.and(depth)?;
        while self.eat("||") {
            value = value.logical(self.and(depth)?, true);
        }
        Some(value)
    }

    fn and(&mut self, depth: usize) -> Option<Truth<'a>> {
        let mut value = self.equality(depth)?;
        while self.eat("&&") {
            value = value.logical(self.equality(depth)?, false);
        }
        Some(value)
    }

    fn equality(&mut self, depth: usize) -> Option<Truth<'a>> {
        let mut value = self.unary(depth)?;
        loop {
            if self.eat("==") {
                value = value.equal(self.unary(depth)?);
            } else if self.eat("!=") {
                value = value.equal(self.unary(depth)?).negate(true);
            } else {
                return Some(value);
            }
        }
    }

    fn unary(&mut self, depth: usize) -> Option<Truth<'a>> {
        let mut negated = false;
        while self.eat("!") {
            negated = !negated;
        }
        let value = if self.eat("(") {
            if depth >= 128 {
                self.error = "conditional compilation expression exceeds 128 nested parentheses";
                return None;
            }
            let value = self.or(depth + 1)?;
            self.eat(")").then_some(value)?
        } else {
            let name = identifier(self.rest)?;
            self.rest = &self.rest[name.len()..];
            match name {
                "true" => Truth::constant(true),
                "false" => Truth::constant(false),
                _ => (self.symbol)(name),
            }
        };
        Some(value.negate(negated))
    }
}
