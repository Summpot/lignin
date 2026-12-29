//! Language-owned syntax interpretation for the shared type solver.
use crate::signature::{Signature, Tree};
use lignin_base::{CanonicalAstId, NodeId};
use lignin_sem::{Ref, ScopeGraph, ScopeLanguageConfig, WrapperKind};
use std::collections::BTreeSet;

/// One level at a time so the solver enforces the same recursion budget for every language.
#[derive(Debug, PartialEq, Eq)]
pub enum TypeSyntax<'a> {
    Named(&'a str, Vec<&'a str>),
    Wrapper(WrapperKind, &'a str),
    Union(Vec<&'a str>),
}

pub trait TypeLanguage: Send + Sync {
    fn signatures(&self, tree: &Tree<'_>, root: NodeId) -> Vec<Signature>;
    fn parse_type<'a>(&self, text: &'a str) -> TypeSyntax<'a>;
    fn expressions(&self) -> &'static ExpressionSyntax;

    /// A value binding can rule out a candidate generic application.
    fn resolves_as_index(
        &self,
        _graph: &ScopeGraph,
        _reference: &Ref,
        _scope: &ScopeLanguageConfig,
        _generic_functions: &BTreeSet<CanonicalAstId>,
    ) -> bool {
        false
    }
}

pub type TypeArguments = fn(&str) -> Option<Vec<&str>>;

/// Named fields are resolved through the active grammar's schema, including dynamic grammars.
#[derive(Default)]
pub struct ExpressionSyntax {
    pub member_separator: &'static str,
    pub context_method: Option<&'static str>,
    pub write_wrappers: &'static [&'static str],
    pub arguments_field: &'static str,
    pub index_kinds: &'static [&'static str],
    pub type_targets: &'static [&'static str],
    pub index_target: &'static str,
    pub index_operand: &'static str,
    pub type_arguments: Option<TypeArguments>,
}

impl ExpressionSyntax {
    pub(crate) fn write_source(
        &self,
        tree: &Tree<'_>,
        node: NodeId,
        reversed: bool,
    ) -> Option<NodeId> {
        let mut source = if reversed {
            tree.children(node).next()?
        } else {
            tree.children(node).next_back()?
        };
        while self.write_wrappers.contains(&tree.kind(source)) {
            let mut children = tree.children(source);
            let child = children.next()?;
            if children.next().is_some() {
                return None;
            }
            source = child;
        }
        Some(source)
    }

    pub(crate) fn arguments(&self, tree: &Tree<'_>, node: NodeId) -> Vec<NodeId> {
        let Some(mut list) = tree.child(node, self.arguments_field) else {
            return Vec::new();
        };
        while !tree.arena.nodes[list.0 as usize].is_list() {
            let Some(child) = tree.children(list).next() else {
                return Vec::new();
            };
            list = child;
        }
        let Some(facts) = tree.lang.facts.as_ref() else {
            return Vec::new();
        };
        let projection = facts.projection_config();
        tree.children(list)
            .map(|mut arg| {
                while let Some(child) =
                    projection.argument_child(tree.kind(arg), tree.children(arg))
                {
                    arg = child;
                }
                arg
            })
            .collect()
    }
}

/// Shared helpers for languages with comma-separated, square-bracketed arguments.
pub fn bracket_arguments(text: &str) -> Option<Vec<&str>> {
    Some(split_outer(text.strip_prefix('[')?.strip_suffix(']')?, ','))
}

pub fn bracket_type(text: &str) -> (&str, Vec<&str>) {
    if let Some((name, args)) = text.split_once('[')
        && let Some(args) = args.strip_suffix(']')
    {
        (name.trim(), split_outer(args, ','))
    } else {
        (text.trim(), Vec::new())
    }
}

pub fn split_outer(s: &str, separator: char) -> Vec<&str> {
    if s.trim().is_empty() {
        return Vec::new();
    }
    let mut args = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    for (i, c) in s.char_indices() {
        match c {
            '[' | '(' | '{' | '<' => depth += 1,
            ']' | ')' | '}' | '>' => depth = depth.saturating_sub(1),
            c if c == separator && depth == 0 => {
                args.push(s[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    if start < s.len() {
        args.push(s[start..].trim());
    }
    args
}
