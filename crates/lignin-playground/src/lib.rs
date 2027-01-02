//! Single-file browser UI. Each build statically selects its parser(s).
#![cfg(target_arch = "wasm32")]

use std::collections::BTreeMap;

use lignin_highlight::{HighlightSpan, Highlighter, highlight_query};
use lignin_std::RawSyntaxKind;
use lignin_syntax::{LigninFileTree, SyntaxElement, SyntaxNode};
use serde::Serialize;
#[cfg(feature = "workspace")]
use serde_json::json;
use wasm_bindgen::prelude::*;

type Fields = &'static [(&'static str, usize)];
type NodeFields = &'static [(u16, &'static str, Fields)];
type Text = fn(u16) -> Option<&'static str>;

/// Resolve query AST IDs to the same preorder rows as flatten(). The start
/// of a call can be shared by its callee and other enclosing expressions.
#[cfg(feature = "workspace")]
fn match_rows(
    tree: &LigninFileTree,
    file: lignin_base::FileId,
    ids: &[Option<lignin_base::CanonicalAstId>],
) -> Vec<Option<usize>> {
    use lignin_base::{CanonicalAstId, LocalNodeIndex, NodeId};
    use lignin_syntax::{DecodedSlot, GreenSubtree};
    use std::{collections::BTreeMap, sync::Arc};

    let mut wanted = ids
        .iter()
        .flatten()
        .map(|&id| (id, None))
        .collect::<BTreeMap<_, _>>();
    if wanted.is_empty() {
        return vec![None; ids.len()];
    }
    let key = |sub: &GreenSubtree| (Arc::as_ptr(&sub.arena), sub.node);
    let blocks = tree
        .boundaries
        .entries
        .iter()
        .map(|entry| (key(&entry.subtree), entry.ast_ids.as_ref()))
        .collect::<BTreeMap<_, _>>();
    let root = &tree.live_root;
    let mut stack = vec![(
        root,
        Some(tree.skeleton_ast_ids.as_ref()),
        DecodedSlot::LocalNode(root.node.0),
    )];
    let mut row = 0;
    while let Some((sub, map, slot)) = stack.pop() {
        let local = match slot {
            DecodedSlot::LocalNode(raw) => {
                let node = NodeId(raw);
                for child in sub.arena.node_slots(node).iter().rev() {
                    stack.push((sub, map, child.decode()));
                }
                map.and_then(|m| m.local_of(node))
            }
            DecodedSlot::LocalToken(raw) => Some(LocalNodeIndex(raw | 0x4000_0000)),
            DecodedSlot::External(i) => {
                let ext = &sub.arena.externals[i as usize];
                stack.push((
                    ext,
                    blocks.get(&key(ext)).copied(),
                    DecodedSlot::LocalNode(ext.node.0),
                ));
                continue;
            }
            _ => continue,
        };
        if let (Some(m), Some(local)) = (map, local)
            && let Some(dest) = wanted.get_mut(&CanonicalAstId::new(file, m.boundary, local))
        {
            *dest = Some(row);
        }
        row += 1;
    }
    ids.iter().map(|id| id.and_then(|k| wanted[&k])).collect()
}

// Use a table of kind names instead of serializing a string for every row.
// Preorder row indices are also the query result IDs in the browser.
type Row = (i32, u16, u32, u32, bool, bool, Option<&'static str>);
type Mark = (u32, u32, &'static str);

fn mark(span: HighlightSpan) -> Mark {
    (span.range.start.0, span.range.end.0, span.kind.as_str())
}

#[derive(Serialize)]
struct Inspection<'a> {
    kinds: BTreeMap<u16, String>,
    rows: Vec<Row>,
    highlights: Vec<Mark>,
    diagnostics: Vec<(u32, u32, u32, &'a str)>,
}

fn flatten<'a>(tree: &'a LigninFileTree, document: &Document) -> Inspection<'a> {
    let mut pending = vec![(
        SyntaxElement::Node(SyntaxNode::new_root(tree.live_root.clone())),
        -1i32,
    )];
    let mut kinds = BTreeMap::new();
    let mut rows: Vec<Row> = Vec::new();
    let mut highlights = Vec::new();
    let text = document.text;
    while let Some((element, parent)) = pending.pop() {
        let i = rows.len() as i32;
        let (kind, span, token, error, slot) = match element {
            SyntaxElement::Node(n) => {
                for child in n.children_with_tokens(text).into_iter().rev() {
                    pending.push((child, i));
                }
                (
                    n.kind(),
                    n.text_range(),
                    false,
                    n.has_errors(),
                    n.parent_slot_index(),
                )
            }
            SyntaxElement::Token(t) => {
                document
                    .highlighter
                    .highlight_token(&t, |span| highlights.push(mark(span)));
                (
                    t.kind(),
                    t.token_text_range(text),
                    true,
                    t.is_virtual(),
                    Some(t.parent_slot_index()),
                )
            }
        };
        kinds.entry(kind).or_insert_with(|| (document.name)(kind));
        let field = slot.and_then(|index| {
            document
                .fields
                .get(&rows[parent as usize].1)?
                .iter()
                .find_map(|&(label, i)| (i == index).then_some(label))
        });
        rows.push((parent, kind, span.start.0, span.end.0, token, error, field));
    }
    let diagnostics = tree
        .diagnostics
        .iter()
        .map(|d| (d.code.0, d.range.start.0, d.range.end.0, d.message.as_ref()))
        .collect();
    Inspection {
        kinds,
        rows,
        highlights,
        diagnostics,
    }
}

#[cfg(feature = "workspace")]
#[wasm_bindgen(start)]
pub fn initialize() {
    unsafe extern "C" {
        fn __wasm_call_ctors();
    }
    // Register the Salsa ingredients before the first workspace.
    unsafe { __wasm_call_ctors() }
}

#[wasm_bindgen]
pub struct Document {
    text: Text,
    name: fn(u16) -> String,
    highlighter: Highlighter,
    fields: BTreeMap<u16, Fields>,
    #[cfg(not(feature = "workspace"))]
    tree: LigninFileTree,
    #[cfg(feature = "workspace")]
    ws: lignin_db::Workspace,
    #[cfg(feature = "workspace")]
    fid: lignin_base::FileId,
    #[cfg(feature = "workspace")]
    lang_id: lignin_base::LanguageId,
    #[cfg(feature = "workspace")]
    path: String,
}

#[cfg(feature = "workspace")]
use lignin_db::StaticWorkspaceLanguage as Language;
#[cfg(not(feature = "workspace"))]
use lignin_std::StaticSyntaxLanguage as Language;

fn open<L: Language>(source: &str, fields: NodeFields) -> Result<Document, JsValue> {
    #[cfg(feature = "workspace")]
    let (ws, fid, lang_id, path) = {
        let mut ws = lignin_db::Workspace::new();
        let id = ws.register::<L>().map_err(JsValue::from)?;
        let path = format!("example.{}", L::EXTENSIONS[0]);
        let fid = ws.add_file(
            lignin_db::VfsPath::new(&path),
            lignin_db::RootKind::Workspace,
            id,
            source,
        );
        ws.discover_virtual_project();
        (ws, fid, id, path)
    };
    Ok(Document {
        text: L::static_token_text,
        name: |k| format!("{:?}", L::SyntaxKind::from_raw(k)),
        highlighter: Highlighter::new::<L>(),
        fields: fields
            .iter()
            .map(|&(kind, _, labels)| (kind, labels))
            .collect(),
        #[cfg(not(feature = "workspace"))]
        tree: L::parse_file(source, None),
        #[cfg(feature = "workspace")]
        ws,
        #[cfg(feature = "workspace")]
        fid,
        #[cfg(feature = "workspace")]
        lang_id,
        #[cfg(feature = "workspace")]
        path,
    })
}
#[wasm_bindgen]
impl Document {
    #[wasm_bindgen(constructor)]
    pub fn new(language: &str, source: &str) -> Result<Document, JsValue> {
        match language {
            #[cfg(feature = "agda")]
            "agda" => {
                open::<lignin_lang_agda::AgdaLanguage>(source, lignin_lang_agda::ast::NODE_FIELDS)
            }
            #[cfg(feature = "bash")]
            "bash" => {
                open::<lignin_lang_bash::BashLanguage>(source, lignin_lang_bash::ast::NODE_FIELDS)
            }
            #[cfg(feature = "c")]
            "c" => open::<lignin_lang_c::CLanguage>(source, lignin_lang_c::ast::NODE_FIELDS),
            #[cfg(feature = "cpp")]
            "cpp" => {
                open::<lignin_lang_cpp::CppLanguage>(source, lignin_lang_cpp::ast::NODE_FIELDS)
            }
            #[cfg(feature = "csharp")]
            "csharp" => open::<lignin_lang_csharp::CsharpLanguage>(
                source,
                lignin_lang_csharp::ast::NODE_FIELDS,
            ),
            #[cfg(feature = "css")]
            "css" => {
                open::<lignin_lang_css::CssLanguage>(source, lignin_lang_css::ast::NODE_FIELDS)
            }
            #[cfg(feature = "embedded_template")]
            "embedded_template" => open::<lignin_lang_embedded_template::EmbeddedTemplateLanguage>(
                source,
                lignin_lang_embedded_template::ast::NODE_FIELDS,
            ),
            #[cfg(feature = "fluent")]
            "fluent" => open::<lignin_lang_fluent::FluentLanguage>(
                source,
                lignin_lang_fluent::ast::NODE_FIELDS,
            ),
            #[cfg(feature = "go")]
            "go" => open::<lignin_lang_go::GoLanguage>(source, lignin_lang_go::ast::NODE_FIELDS),
            #[cfg(feature = "haskell")]
            "haskell" => open::<lignin_lang_haskell::HaskellLanguage>(
                source,
                lignin_lang_haskell::ast::NODE_FIELDS,
            ),
            #[cfg(feature = "html")]
            "html" => {
                open::<lignin_lang_html::HtmlLanguage>(source, lignin_lang_html::ast::NODE_FIELDS)
            }
            #[cfg(feature = "java")]
            "java" => {
                open::<lignin_lang_java::JavaLanguage>(source, lignin_lang_java::ast::NODE_FIELDS)
            }
            #[cfg(feature = "javascript")]
            "javascript" => open::<lignin_lang_javascript::JavascriptLanguage>(
                source,
                lignin_lang_javascript::ast::NODE_FIELDS,
            ),
            #[cfg(feature = "jsdoc")]
            "jsdoc" => open::<lignin_lang_jsdoc::JsdocLanguage>(
                source,
                lignin_lang_jsdoc::ast::NODE_FIELDS,
            ),
            #[cfg(feature = "json")]
            "json" => {
                open::<lignin_lang_json::JsonLanguage>(source, lignin_lang_json::ast::NODE_FIELDS)
            }
            #[cfg(feature = "julia")]
            "julia" => open::<lignin_lang_julia::JuliaLanguage>(
                source,
                lignin_lang_julia::ast::NODE_FIELDS,
            ),
            #[cfg(feature = "lig")]
            "lig" => {
                open::<lignin_lang_lig::LigLanguage>(source, lignin_lang_lig::ast::NODE_FIELDS)
            }
            #[cfg(feature = "ocaml")]
            "ocaml" => open::<lignin_lang_ocaml::OcamlLanguage>(
                source,
                lignin_lang_ocaml::ast::NODE_FIELDS,
            ),
            #[cfg(feature = "php")]
            "php" => {
                open::<lignin_lang_php::PhpLanguage>(source, lignin_lang_php::ast::NODE_FIELDS)
            }
            #[cfg(feature = "python")]
            "python" => open::<lignin_lang_python::PythonLanguage>(
                source,
                lignin_lang_python::ast::NODE_FIELDS,
            ),
            #[cfg(feature = "ql")]
            "ql" => open::<lignin_lang_ql::QlLanguage>(source, lignin_lang_ql::ast::NODE_FIELDS),
            #[cfg(feature = "ql_dbscheme")]
            "ql_dbscheme" => open::<lignin_lang_ql_dbscheme::QlDbschemeLanguage>(
                source,
                lignin_lang_ql_dbscheme::ast::NODE_FIELDS,
            ),
            #[cfg(feature = "regex")]
            "regex" => open::<lignin_lang_regex::RegexLanguage>(
                source,
                lignin_lang_regex::ast::NODE_FIELDS,
            ),
            #[cfg(feature = "ruby")]
            "ruby" => {
                open::<lignin_lang_ruby::RubyLanguage>(source, lignin_lang_ruby::ast::NODE_FIELDS)
            }
            #[cfg(feature = "rust")]
            "rust" => {
                open::<lignin_lang_rust::RustLanguage>(source, lignin_lang_rust::ast::NODE_FIELDS)
            }
            #[cfg(feature = "scala")]
            "scala" => open::<lignin_lang_scala::ScalaLanguage>(
                source,
                lignin_lang_scala::ast::NODE_FIELDS,
            ),
            #[cfg(feature = "tsx")]
            "tsx" => {
                open::<lignin_lang_tsx::TsxLanguage>(source, lignin_lang_tsx::ast::NODE_FIELDS)
            }
            #[cfg(feature = "typescript")]
            "typescript" => open::<lignin_lang_typescript::TypescriptLanguage>(
                source,
                lignin_lang_typescript::ast::NODE_FIELDS,
            ),
            #[cfg(feature = "verilog")]
            "verilog" => open::<lignin_lang_verilog::VerilogLanguage>(
                source,
                lignin_lang_verilog::ast::NODE_FIELDS,
            ),
            _ => Err(JsValue::from("Language missing from this build")),
        }
    }
    pub fn inspect(&self) -> Result<String, JsValue> {
        #[cfg(feature = "workspace")]
        let snap = self.ws.snapshot();
        #[cfg(feature = "workspace")]
        let tree = snap.tree(self.fid).ok_or("no tree")?;
        #[cfg(not(feature = "workspace"))]
        let tree = &self.tree;
        serde_json::to_string(&flatten(tree, self)).map_err(|e| JsValue::from(e.to_string()))
    }

    /// Available even before the full query engine has been loaded.
    pub fn highlight_query(source: &str) -> Result<String, JsValue> {
        let spans = highlight_query(source)
            .into_iter()
            .map(mark)
            .collect::<Vec<_>>();
        serde_json::to_string(&spans).map_err(|e| JsValue::from(e.to_string()))
    }

    #[cfg(feature = "workspace")]
    pub fn edit(&mut self, start: u32, end: u32, replacement: &str) -> Result<(), JsValue> {
        use lignin_base::{TextRange, TextSize};
        let snap = self.ws.snapshot();
        let source = snap.vfs.text(self.fid).ok_or("missing source")?;
        if source.get(start as usize..end as usize).is_none() {
            return Err(JsValue::from("invalid UTF-8 byte range"));
        }
        drop(snap);
        self.ws.edit_file(
            self.fid,
            TextRange::new(TextSize(start), TextSize(end)),
            replacement,
        );
        self.ws.discover_virtual_project();
        Ok(())
    }

    #[cfg(feature = "workspace")]
    pub fn query(&self, source: &str) -> Result<String, JsValue> {
        use lignin_db::DatalogSession;
        use lignin_ql::FactValue;
        let prog = lignin_ql::parse_ligq(source).map_err(JsValue::from)?;
        let snap = self.ws.snapshot();
        let sess =
            DatalogSession::run_program(&snap, &prog).map_err(|e| JsValue::from(e.to_string()))?;
        let mut ids = Vec::new();
        let mut kinds = Vec::new();
        let mut total = 0;
        for query in &prog.queries {
            for tuple in sess.engine.relation(&query.rule.head.predicate) {
                total += 1;
                if ids.len() >= 1000 {
                    continue;
                }
                let id = tuple.0.iter().find_map(|val| {
                    let FactValue::Ast(id) = val else { return None };
                    sess.bridge.interns.resolve_canonical(*id)
                });
                ids.push(id);
                kinds.push(&query.emit.kind);
            }
        }
        let tree = snap.tree(self.fid).ok_or("no tree")?;
        let matched = match_rows(tree, self.fid, &ids);
        let rows: Vec<_> = kinds
            .into_iter()
            .zip(matched)
            .map(|(kind, node)| json!({"kind":kind,"node":node}))
            .collect();
        let rewritten = if prog.rewrites.is_empty() && prog.pipelines.is_empty() {
            None
        } else {
            let targets = [(self.fid, std::path::PathBuf::from(&self.path), self.lang_id)];
            lignin_db::rewrite::plan_snapshot(&snap, &targets, &prog)
                .map_err(JsValue::from)?
                .into_iter()
                .next()
                .map(|change| change.text)
        };
        Ok(json!({"total":total,"rows":rows,"rewritten":rewritten.as_deref()}).to_string())
    }
}
