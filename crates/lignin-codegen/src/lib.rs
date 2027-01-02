//! Compiler frontend for `.lig` grammars.
//!
//! `lignin-lang-lig` builds a lossless concrete syntax tree. `CstSExpr` implements `SExprView` so
//! the compiler and Stage 0 can share the same decoder and lowering pass.

use std::path::Path;

use lignin_base::TextRange;
use lignin_base::diag::{format_errors, io_error};
use lignin_grammar_ir::{SExprView, SurfaceGrammarIr, decode_grammar};
use lignin_grammar_lower::lower_grammar;
use lignin_lang_lig::ast::{SyntaxKind, static_token_text};
use lignin_lir_rust::emit_parser_lir;
use lignin_schema_emit::{emit_ast, emit_sem_tables};
use lignin_syntax::{SyntaxElement, SyntaxNode};

#[derive(Clone, Debug)]
pub struct CstSExpr {
    pub span: TextRange,
    pub kind: CstSExprKind,
}

#[derive(Clone, Debug)]
pub enum CstSExprKind {
    List(Vec<CstSExpr>),
    Symbol(String),
    Keyword(String),
    Str(String),
    Regex(String),
    Int(i64),
    Bool(bool),
}

impl SExprView for CstSExpr {
    fn span(&self) -> TextRange {
        self.span
    }
    fn as_list(&self) -> Option<&[Self]> {
        match &self.kind {
            CstSExprKind::List(v) => Some(v),
            _ => None,
        }
    }
    fn as_symbol(&self) -> Option<&str> {
        match &self.kind {
            CstSExprKind::Symbol(s) => Some(s),
            _ => None,
        }
    }
    fn as_keyword(&self) -> Option<&str> {
        match &self.kind {
            CstSExprKind::Keyword(k) => Some(k),
            _ => None,
        }
    }
    fn as_string(&self) -> Option<&str> {
        match &self.kind {
            CstSExprKind::Str(s) => Some(s),
            _ => None,
        }
    }
    fn as_regex(&self) -> Option<&str> {
        match &self.kind {
            CstSExprKind::Regex(r) => Some(r),
            _ => None,
        }
    }
    fn as_int(&self) -> Option<i64> {
        match &self.kind {
            CstSExprKind::Int(i) => Some(*i),
            _ => None,
        }
    }
    fn as_bool(&self) -> Option<bool> {
        match &self.kind {
            CstSExprKind::Bool(b) => Some(*b),
            _ => None,
        }
    }
}

pub fn adapt_cst_to_sexprs(source: &str) -> Result<Vec<CstSExpr>, String> {
    let tree = lignin_lang_lig::parse_lig(source);
    if !tree.diagnostics.is_empty() {
        return Err(format_errors(&tree.diagnostics));
    }
    let root = SyntaxNode::new_root(tree.live_root);
    let mut forms = Vec::new();
    collect_sexprs(&root, &mut forms)?;
    Ok(forms)
}

fn collect_sexprs(node: &SyntaxNode, out: &mut Vec<CstSExpr>) -> Result<(), String> {
    for elem in node.children_with_tokens(static_token_text) {
        match elem {
            SyntaxElement::Node(child) => {
                // Both generic lists and typed grammar forms own their parentheses.
                // All other CST wrappers are transparent to the shared decoder.
                if child
                    .token_at_slot(0, static_token_text)
                    .is_some_and(|t| t.kind() == SyntaxKind::LPAREN as u16)
                {
                    let mut items = Vec::new();
                    collect_sexprs(&child, &mut items)?;
                    out.push(CstSExpr {
                        span: child.text_range(),
                        kind: CstSExprKind::List(items),
                    });
                } else {
                    collect_sexprs(&child, out)?;
                }
            }
            SyntaxElement::Token(tok) => {
                let kind = tok.kind();
                if kind == SyntaxKind::LPAREN as u16 || kind == SyntaxKind::RPAREN as u16 {
                    continue;
                }
                let text = tok.text(static_token_text);
                let span = tok.token_text_range(static_token_text);
                let k = if kind == SyntaxKind::KEYWORD as u16 {
                    CstSExprKind::Keyword(text.to_string())
                } else if kind == SyntaxKind::RawRegex as u16 {
                    CstSExprKind::Regex(unescape_raw_regex(text)?)
                } else if kind == SyntaxKind::REGEX as u16 {
                    CstSExprKind::Regex(unescape_std_regex(text)?)
                } else if kind == SyntaxKind::STRING as u16 {
                    CstSExprKind::Str(unescape_string(text)?)
                } else if kind == SyntaxKind::BoolTrue as u16 {
                    CstSExprKind::Bool(true)
                } else if kind == SyntaxKind::BoolFalse as u16 {
                    CstSExprKind::Bool(false)
                } else if kind == SyntaxKind::INT as u16 {
                    CstSExprKind::Int(text.parse::<i64>().map_err(|e| e.to_string())?)
                } else if kind == SyntaxKind::SYMBOL as u16 {
                    CstSExprKind::Symbol(text.to_string())
                } else {
                    continue;
                };
                out.push(CstSExpr { span, kind: k });
            }
        }
    }
    Ok(())
}

fn unescape_string(s: &str) -> Result<String, String> {
    let inner = s
        .strip_prefix('"')
        .and_then(|x| x.strip_suffix('"'))
        .ok_or_else(|| format!("invalid string token: {s}"))?;
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('\\') => out.push('\\'),
                Some('"') => out.push('"'),
                Some(other) => out.push(other),
                None => return Err("trailing escape in string".into()),
            }
        } else {
            out.push(c);
        }
    }
    Ok(out)
}

fn unescape_std_regex(s: &str) -> Result<String, String> {
    let inner = s
        .strip_prefix("#rx\"")
        .and_then(|x| x.strip_suffix('"'))
        .ok_or_else(|| format!("invalid regex token: {s}"))?;
    Ok(inner.to_string())
}

fn unescape_raw_regex(s: &str) -> Result<String, String> {
    let rest = s
        .strip_prefix("#rx")
        .ok_or_else(|| format!("invalid raw regex token: {s}"))?;
    let hashes = rest.bytes().take_while(|&b| b == b'#').count();
    let after_open = rest
        .get(hashes..)
        .and_then(|x| x.strip_prefix('"'))
        .ok_or_else(|| format!("invalid raw regex open: {s}"))?;
    let close_suffix = format!("\"{}", "#".repeat(hashes));
    let body = after_open
        .strip_suffix(&close_suffix)
        .ok_or_else(|| format!("invalid raw regex close: {s}"))?;
    Ok(body.to_string())
}

pub fn decode_codegen(src: &str) -> Result<SurfaceGrammarIr, String> {
    let forms = adapt_cst_to_sexprs(src)?;
    decode_grammar(&forms).map_err(|errors| format_errors(&errors))
}

pub fn lower_source(
    src: &str,
    origin: Option<&Path>,
) -> Result<lignin_grammar_lower::LowerOutput, String> {
    let (bytes, ir) = lignin_grammar_lower::link_grammar(src, origin, decode_codegen)?;
    lower_grammar(&bytes, &ir).map_err(|e| e.to_string())
}

pub fn compile_codegen(src: &str) -> Result<(String, String, String), String> {
    compile_codegen_from(src, None)
}

fn compile_codegen_from(
    src: &str,
    origin: Option<&Path>,
) -> Result<(String, String, String), String> {
    let out = lower_source(src, origin)?;
    let ast_rs = emit_ast(&out.compiled);
    let parser_rs = emit_parser_lir(&out.lir, &out.compiled);
    let sem_rs = emit_sem_tables(&out.compiled);
    Ok((ast_rs, parser_rs, sem_rs))
}

pub fn compile_codegen_to_dir(input_path: &Path, out_dir: &Path) -> Result<(), String> {
    let src = std::fs::read_to_string(input_path).map_err(|e| io_error(input_path.display(), e))?;
    let (ast, parser, tables) = compile_codegen_from(&src, Some(input_path))
        .map_err(|e| format!("{}: {e}", input_path.display()))?;
    std::fs::create_dir_all(out_dir).map_err(|e| io_error(out_dir.display(), e))?;
    for (name, source) in [
        ("ast.rs", ast),
        ("parser_lir.rs", parser),
        ("sem_tables.rs", tables),
    ] {
        let path = out_dir.join(name);
        // Keep unchanged generated files usable by concurrent readers and avoid
        // invalidating downstream builds for other languages.
        if std::fs::read(&path).is_ok_and(|bytes| bytes == source.as_bytes()) {
            continue;
        }
        // A compiler or editor may still have the previous file mapped.
        // Publish complete files without trying to truncate a live mapping.
        let temp = out_dir.join(format!(".{name}.{}.tmp", std::process::id()));
        if let Err(e) = std::fs::write(&temp, source).and_then(|_| std::fs::rename(&temp, &path)) {
            let _ = std::fs::remove_file(&temp);
            return Err(io_error(path.display(), e));
        }
    }
    Ok(())
}

pub fn compile_codegen_wasm(src: &str) -> Result<Vec<u8>, String> {
    compile_wasm_from(src, None)
}

fn compile_wasm_from(src: &str, origin: Option<&Path>) -> Result<Vec<u8>, String> {
    let out = lower_source(src, origin)?;
    lignin_lir_wasm::emit_wasm_module(&out.lir, Some(&out.compiled)).map_err(|e| e.to_string())
}

pub fn compile_codegen_wasm_to_file(input_path: &Path, out_path: &Path) -> Result<(), String> {
    let src = std::fs::read_to_string(input_path).map_err(|e| io_error(input_path.display(), e))?;
    let wasm = compile_wasm_from(&src, Some(input_path))
        .map_err(|e| format!("{}: {e}", input_path.display()))?;
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| io_error(parent.display(), e))?;
    }
    std::fs::write(out_path, wasm).map_err(|e| io_error(out_path.display(), e))
}
