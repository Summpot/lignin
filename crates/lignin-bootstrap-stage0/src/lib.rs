//! Handwritten Stage 0 S-expression reader.
//!
//! Reads lists and six kinds of atoms, including `#rx"..."` and raw regexes with matching hash
//! delimiters. The shared decoder and lowering pass handle grammar forms, DFA construction and
//! template expansion.

use std::path::{Path, PathBuf};

use lignin_base::diag::{format_errors, io_error};
use lignin_base::{TextRange, TextSize};
use lignin_grammar_ir::{SExprView, SurfaceGrammarIr, decode_grammar};
use lignin_grammar_lower::lower_grammar;
use lignin_lir_rust::emit_parser_lir;
use lignin_schema_emit::{emit_ast, emit_sem_tables};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RawSExprKind {
    List(Vec<RawSExpr>),
    Symbol(String),
    Keyword(String),
    Str(String),
    Regex(String),
    Int(i64),
    Bool(bool),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawSExpr {
    pub span: TextRange,
    pub kind: RawSExprKind,
}

impl SExprView for RawSExpr {
    fn span(&self) -> TextRange {
        self.span
    }
    fn as_list(&self) -> Option<&[Self]> {
        match &self.kind {
            RawSExprKind::List(v) => Some(v),
            _ => None,
        }
    }
    fn as_symbol(&self) -> Option<&str> {
        match &self.kind {
            RawSExprKind::Symbol(s) => Some(s),
            _ => None,
        }
    }
    fn as_keyword(&self) -> Option<&str> {
        match &self.kind {
            RawSExprKind::Keyword(k) => Some(k),
            _ => None,
        }
    }
    fn as_string(&self) -> Option<&str> {
        match &self.kind {
            RawSExprKind::Str(s) => Some(s),
            _ => None,
        }
    }
    fn as_regex(&self) -> Option<&str> {
        match &self.kind {
            RawSExprKind::Regex(r) => Some(r),
            _ => None,
        }
    }
    fn as_int(&self) -> Option<i64> {
        match &self.kind {
            RawSExprKind::Int(i) => Some(*i),
            _ => None,
        }
    }
    fn as_bool(&self) -> Option<bool> {
        match &self.kind {
            RawSExprKind::Bool(b) => Some(*b),
            _ => None,
        }
    }
}

pub fn read_sexprs(src: &str) -> Result<Vec<RawSExpr>, String> {
    let mut r = Reader {
        src,
        bytes: src.as_bytes(),
        pos: 0,
    };
    let mut forms = Vec::new();
    loop {
        r.skip_ws_and_comments();
        if r.pos >= r.bytes.len() {
            break;
        }
        forms.push(r.read_expr()?);
    }
    Ok(forms)
}

struct Reader<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn skip_ws_and_comments(&mut self) {
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else if b == b';' {
                while self.pos < self.bytes.len() && self.bytes[self.pos] != b'\n' {
                    self.pos += 1;
                }
            } else {
                break;
            }
        }
    }

    fn read_expr(&mut self) -> Result<RawSExpr, String> {
        self.skip_ws_and_comments();
        let start = self.pos;
        let b = *self
            .bytes
            .get(self.pos)
            .ok_or_else(|| "unexpected EOF".to_string())?;
        if b == b')' {
            return Err(format!("unmatched `)` at byte {start}"));
        }
        if b == b'(' {
            self.pos += 1;
            let mut items = Vec::new();
            loop {
                self.skip_ws_and_comments();
                if self.pos >= self.bytes.len() {
                    return Err(format!("unclosed `(` at byte {start}"));
                }
                if self.bytes[self.pos] == b')' {
                    self.pos += 1;
                    break;
                }
                items.push(self.read_expr()?);
            }
            return Ok(RawSExpr {
                span: TextRange::new(TextSize(start as u32), TextSize(self.pos as u32)),
                kind: RawSExprKind::List(items),
            });
        }
        if b == b'"' {
            let s = self.read_quoted_string()?;
            return Ok(RawSExpr {
                span: TextRange::new(TextSize(start as u32), TextSize(self.pos as u32)),
                kind: RawSExprKind::Str(s),
            });
        }
        if self.bytes[self.pos..].starts_with(b"#rx") {
            let rx = self.read_regex()?;
            return Ok(RawSExpr {
                span: TextRange::new(TextSize(start as u32), TextSize(self.pos as u32)),
                kind: RawSExprKind::Regex(rx),
            });
        }
        // Symbol / Keyword / Int / Bool
        while self.pos < self.bytes.len() {
            let c = self.bytes[self.pos];
            if matches!(c, b' ' | b'\t' | b'\r' | b'\n' | b'(' | b')' | b';' | b'"') {
                break;
            }
            self.pos += 1;
        }
        if self.pos <= start {
            return Err(format!("empty atom at byte {start}"));
        }
        let text = &self.src[start..self.pos];
        let kind = if text == "true" {
            RawSExprKind::Bool(true)
        } else if text == "false" {
            RawSExprKind::Bool(false)
        } else if text.starts_with(':') {
            RawSExprKind::Keyword(text.to_string())
        } else if let Ok(v) = text.parse::<i64>() {
            RawSExprKind::Int(v)
        } else {
            RawSExprKind::Symbol(text.to_string())
        };
        Ok(RawSExpr {
            span: TextRange::new(TextSize(start as u32), TextSize(self.pos as u32)),
            kind,
        })
    }

    fn read_quoted_string(&mut self) -> Result<String, String> {
        let start = self.pos;
        self.pos += 1; // opening '"'
        let mut out = String::new();
        let mut seg_start = self.pos;
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                out.push_str(&self.src[seg_start..self.pos]);
                self.pos += 1;
                return Ok(out);
            }
            if b == b'\\' {
                out.push_str(&self.src[seg_start..self.pos]);
                self.pos += 1;
                let esc = *self
                    .bytes
                    .get(self.pos)
                    .ok_or_else(|| format!("unterminated escape in string at byte {start}"))?;
                self.pos += 1;
                match esc {
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'\\' => out.push('\\'),
                    b'"' => out.push('"'),
                    other if other < 128 => out.push(other as char),
                    _ => {
                        let rest = &self.src[self.pos - 1..];
                        if let Some(ch) = rest.chars().next() {
                            out.push(ch);
                            self.pos += ch.len_utf8() - 1;
                        }
                    }
                }
                seg_start = self.pos;
            } else {
                self.pos += 1;
            }
        }
        Err(format!("unclosed string at byte {start}"))
    }

    fn read_regex(&mut self) -> Result<String, String> {
        let start = self.pos;
        self.pos += 3; // "#rx"
        let mut hashes = 0usize;
        while self.pos < self.bytes.len() && self.bytes[self.pos] == b'#' {
            hashes += 1;
            self.pos += 1;
        }
        if self.bytes.get(self.pos).copied() != Some(b'"') {
            return Err(format!("expected `\"` after #rx at byte {start}"));
        }
        self.pos += 1;
        let body_start = self.pos;
        if hashes == 0 {
            while self.pos < self.bytes.len() {
                let b = self.bytes[self.pos];
                if b == b'\\' {
                    if self.pos + 1 < self.bytes.len() {
                        self.pos += 2;
                        continue;
                    }
                    return Err(format!("unterminated escape in regex at byte {start}"));
                }
                if b == b'"' {
                    let body = self.src[body_start..self.pos].to_string();
                    self.pos += 1;
                    return Ok(body);
                }
                self.pos += 1;
            }
        } else {
            while self.pos < self.bytes.len() {
                if self.bytes[self.pos] == b'"' {
                    let mut h = 0usize;
                    let mut j = self.pos + 1;
                    while j < self.bytes.len() && self.bytes[j] == b'#' && h < hashes {
                        h += 1;
                        j += 1;
                    }
                    if h == hashes {
                        let body = self.src[body_start..self.pos].to_string();
                        self.pos = j;
                        return Ok(body);
                    }
                }
                self.pos += 1;
            }
        }
        Err(format!("unclosed regex at byte {start}"))
    }
}

/// Discover source packages without loading any generated parser, even on a clean bootstrap.
pub fn grammar_packages(root: &Path) -> std::io::Result<Vec<String>> {
    let dir = root.join("grammars");
    let mut names = Vec::new();
    for entry in std::fs::read_dir(&dir)? {
        let entry = entry?;
        if entry.path().join("Cargo.toml").is_file() {
            names.push(
                entry
                    .file_name()
                    .into_string()
                    .map_err(|_| std::io::Error::other("non-UTF-8 grammar package name"))?,
            );
        }
    }
    names.sort();
    Ok(names)
}

pub fn grammar_paths(root: &Path, name: &str) -> (PathBuf, PathBuf) {
    let package = root.join("grammars").join(name);
    (
        package.join(format!("{name}.lig")),
        package.join("src/generated"),
    )
}

pub fn decode_stage0(src: &str) -> Result<SurfaceGrammarIr, String> {
    let forms = read_sexprs(src)?;
    decode_grammar(&forms).map_err(|errors| format_errors(&errors))
}

pub fn compile_stage0(src: &str) -> Result<(String, String, String), String> {
    compile_stage0_from(src, None)
}

fn compile_stage0_from(
    src: &str,
    origin: Option<&Path>,
) -> Result<(String, String, String), String> {
    let (bytes, ir) = lignin_grammar_lower::link_grammar(src, origin, decode_stage0)?;
    let out = lower_grammar(&bytes, &ir).map_err(|e| e.to_string())?;
    let ast_rs = emit_ast(&out.compiled);
    let parser_rs = emit_parser_lir(&out.lir, &out.compiled);
    let sem_rs = emit_sem_tables(&out.compiled);
    Ok((ast_rs, parser_rs, sem_rs))
}

pub fn compile_stage0_to_dir(input_path: &Path, out_dir: &Path) -> Result<(), String> {
    let src = std::fs::read_to_string(input_path).map_err(|e| io_error(input_path.display(), e))?;
    let (ast, parser, tables) = compile_stage0_from(&src, Some(input_path))
        .map_err(|e| format!("{}: {e}", input_path.display()))?;
    std::fs::create_dir_all(out_dir).map_err(|e| io_error(out_dir.display(), e))?;
    for (name, source) in [
        ("ast.rs", ast),
        ("parser_lir.rs", parser),
        ("sem_tables.rs", tables),
    ] {
        let path = out_dir.join(name);
        std::fs::write(&path, source).map_err(|e| io_error(path.display(), e))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unmatched_closing_parens_at_their_byte_offset() {
        for (src, offset) in [
            (")", 0),
            ("())", 2),
            (") (grammar x)", 0),
            ("(名) ; )\n)", 10),
        ] {
            assert_eq!(
                read_sexprs(src).unwrap_err(),
                format!("unmatched `)` at byte {offset}")
            );
        }
    }

    #[test]
    fn rejects_incomplete_forms() {
        for src in [
            "(",
            "(x (",
            "\"abc",
            "\"abc\\",
            "#rx",
            "#rx\"abc",
            "#rx##\"abc\"#",
        ] {
            assert!(read_sexprs(src).is_err(), "{src:?}");
        }
    }

    #[test]
    fn reads_utf8_strings_and_escapes() {
        let forms = read_sexprs(r#"("你好世界\n🎉" "a\"b\\c")"#).unwrap();
        let list = forms[0].as_list().unwrap();
        assert_eq!(list[0].as_string(), Some("你好世界\n🎉"));
        assert_eq!(list[1].as_string(), Some("a\"b\\c"));
    }

    #[test]
    fn reads_counted_delimited_regex() {
        let forms = read_sexprs(r###"(#rx#"r(#*)""# #rx##""$1"## #rx"\"ok\"")"###).unwrap();
        let list = forms[0].as_list().unwrap();
        assert_eq!(list[0].as_regex(), Some(r#"r(#*)""#));
        assert_eq!(list[1].as_regex(), Some(r#""$1"#));
        assert_eq!(list[2].as_regex(), Some(r#"\"ok\""#));
    }

    #[test]
    fn rejects_trailing_backslash_in_regex() {
        assert!(read_sexprs(r#"#rx"abc\"#).is_err());
    }
}
