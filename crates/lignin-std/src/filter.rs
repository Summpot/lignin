//! 单步惰性声明式 filter 运行时原语与标准库实例（PythonIndent / GoAutoSemi，规格 02 §2.2–2.3）

use lignin_base::EncodedLexState;
use smallvec::SmallVec;

/// CPython 双列宽缩进帧（tabstop=8 与 tabstop=1）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct IndentFrame {
    pub col_8: u32,
    pub col_1: u32,
}

impl IndentFrame {
    #[inline]
    pub const fn pack(self) -> u64 {
        ((self.col_8 as u64) << 32) | (self.col_1 as u64)
    }

    #[inline]
    pub const fn unpack(raw: u64) -> Self {
        Self {
            col_8: (raw >> 32) as u32,
            col_1: raw as u32,
        }
    }
}

/// Stage 2 附着在非 Trivia Token 上的只读布局信号
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct TriviaFlags {
    pub has_preceding_newline: bool,
    pub has_line_indent: bool,
    pub indent_start: u32,
    pub indent_len: u32,
}

/// CPython 双列宽缩进计算（兼容合法混排并检出 TabError）
#[inline]
pub fn visual_cols_dual(slice: &str, tab_width: u32) -> IndentFrame {
    let tw = if tab_width == 0 { 8 } else { tab_width };
    let mut col_8 = 0u32;
    let mut col_1 = 0u32;
    for b in slice.bytes() {
        if b == b'\t' {
            col_8 = (col_8 / tw + 1) * tw;
            col_1 += 1;
        } else {
            col_8 += 1;
            col_1 += 1;
        }
    }
    IndentFrame { col_8, col_1 }
}

/// 单步 filter 输入令牌描述符
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FilterToken {
    pub kind: u16,
    pub flags: TriviaFlags,
}

/// 单步 filter 输出动作（严格遵守每步至多产出 1 个输出 Token、不丢弃真实 Token）
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FilterOutput {
    Emit(u16),
    DemoteTrivia,
    YieldVirtualAtToken(u16),
    YieldVirtualBeforeTrivia { kind: u16, threshold_col_8: u32 },
    DemoteAndYieldVirtual(u16),
    Error(&'static str),
}

/// 标准库实例 A：Python 双列宽缩进过滤器（规格 02 §2.3）
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PythonIndentFilter {
    pub indents: SmallVec<[IndentFrame; 8]>,
    pub paren_depth: SmallVec<[u32; 4]>,
    pub at_line_start: bool,
    pub newline_kind: u16,
    pub indent_kind: u16,
    pub dedent_kind: u16,
    pub lparen_kind: u16,
    pub lbrack_kind: u16,
    pub lbrace_kind: u16,
    pub rparen_kind: u16,
    pub rbrack_kind: u16,
    pub rbrace_kind: u16,
    pub fstring_expr_start: u16,
    pub fstring_expr_end: u16,
}

impl Default for PythonIndentFilter {
    fn default() -> Self {
        Self::new(1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11)
    }
}

impl PythonIndentFilter {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        newline_kind: u16,
        indent_kind: u16,
        dedent_kind: u16,
        lparen_kind: u16,
        lbrack_kind: u16,
        lbrace_kind: u16,
        rparen_kind: u16,
        rbrack_kind: u16,
        rbrace_kind: u16,
        fstring_expr_start: u16,
        fstring_expr_end: u16,
    ) -> Self {
        Self {
            indents: SmallVec::from_slice(&[IndentFrame { col_8: 0, col_1: 0 }]),
            paren_depth: SmallVec::from_slice(&[0]),
            at_line_start: true,
            newline_kind,
            indent_kind,
            dedent_kind,
            lparen_kind,
            lbrack_kind,
            lbrace_kind,
            rparen_kind,
            rbrack_kind,
            rbrace_kind,
            fstring_expr_start,
            fstring_expr_end,
        }
    }

    pub fn encode_state(&self) -> EncodedLexState {
        let mut out = SmallVec::new();
        out.push(self.at_line_start as u32);
        out.push(self.indents.len() as u32);
        for f in &self.indents {
            out.push(f.col_8);
            out.push(f.col_1);
        }
        out.push(self.paren_depth.len() as u32);
        for &d in &self.paren_depth {
            out.push(d);
        }
        EncodedLexState(out)
    }

    pub fn decode_state(&mut self, encoded: &EncodedLexState) {
        let s = &encoded.0;
        if s.len() < 2 {
            return;
        }
        let mut i = 0;
        self.at_line_start = s[i] != 0;
        i += 1;
        let ilen = s[i] as usize;
        i += 1;
        self.indents.clear();
        for _ in 0..ilen {
            if i + 1 >= s.len() {
                break;
            }
            self.indents.push(IndentFrame {
                col_8: s[i],
                col_1: s[i + 1],
            });
            i += 2;
        }
        if self.indents.is_empty() {
            self.indents.push(IndentFrame { col_8: 0, col_1: 0 });
        }
        if i < s.len() {
            let plen = s[i] as usize;
            i += 1;
            self.paren_depth.clear();
            for _ in 0..plen {
                if i >= s.len() {
                    break;
                }
                self.paren_depth.push(s[i]);
                i += 1;
            }
        }
        if self.paren_depth.is_empty() {
            self.paren_depth.push(0);
        }
    }

    /// 单步处理一个真实 Token（可能返回多个诊断/虚拟输出序列中的首步；调用方在 YieldVirtual 时重复传入同一 Token）
    pub fn step_token(&mut self, source: &str, tok: FilterToken) -> (FilterOutput, Option<&'static str>) {
        let top_pd = *self.paren_depth.last().unwrap_or(&0);
        let pd_len = self.paren_depth.len();

        // Stage 2: demote NEWLINE inside parens/f-string or blank/comment lines
        if tok.kind == self.newline_kind && (top_pd > 0 || pd_len > 1 || self.at_line_start) {
            return (FilterOutput::DemoteTrivia, None);
        }

        // Stage 3: before-emit indent settlement for all real line-start tokens (including leading (, [, {)
        if top_pd == 0 && pd_len == 1 && self.at_line_start && tok.kind != self.newline_kind {
            if tok.flags.has_line_indent {
                let start = tok.flags.indent_start as usize;
                let end = start + tok.flags.indent_len as usize;
                let indent_slice = source.get(start..end).unwrap_or("");
                let cols = visual_cols_dual(indent_slice, 8);
                let top = *self.indents.last().unwrap();

                if cols.col_8 > top.col_8 {
                    let err = if cols.col_1 <= top.col_1 {
                        Some("inconsistent use of tabs and spaces in indentation")
                    } else {
                        None
                    };
                    self.indents.push(cols);
                    return (FilterOutput::YieldVirtualAtToken(self.indent_kind), err);
                } else if cols.col_8 < top.col_8 {
                    let prev = self.indents[self.indents.len() - 2];
                    if cols.col_8 <= prev.col_8 {
                        let popped = self.indents.pop().unwrap();
                        let err = if cols.col_8 == prev.col_8 && cols.col_1 != prev.col_1 {
                            Some("inconsistent use of tabs and spaces in indentation")
                        } else {
                            None
                        };
                        return (
                            FilterOutput::YieldVirtualBeforeTrivia {
                                kind: self.dedent_kind,
                                threshold_col_8: popped.col_8,
                            },
                            err,
                        );
                    } else {
                        // Unindent mismatch: converge stack top in-place, emit NO DEDENT
                        if let Some(last) = self.indents.last_mut() {
                            *last = cols;
                        }
                        self.at_line_start = false;
                        self.update_paren_on_emit(tok.kind);
                        return (
                            FilterOutput::Emit(tok.kind),
                            Some("unindent does not match any outer indentation level"),
                        );
                    }
                } else if cols.col_1 != top.col_1 {
                    self.at_line_start = false;
                    self.update_paren_on_emit(tok.kind);
                    return (
                        FilterOutput::Emit(tok.kind),
                        Some("inconsistent use of tabs and spaces in indentation"),
                    );
                }
            } else {
                // Column 0 (no leading whitespace): dedent down to 0 if needed
                let top = *self.indents.last().unwrap();
                if top.col_8 > 0 {
                    let popped = self.indents.pop().unwrap();
                    return (
                        FilterOutput::YieldVirtualBeforeTrivia {
                            kind: self.dedent_kind,
                            threshold_col_8: popped.col_8,
                        },
                        None,
                    );
                }
            }
        }

        // Stage 4: consume and emit real token
        if tok.kind == self.newline_kind {
            self.at_line_start = true;
            return (FilterOutput::Emit(tok.kind), None);
        }
        self.at_line_start = false;
        self.update_paren_on_emit(tok.kind);
        (FilterOutput::Emit(tok.kind), None)
    }

    fn update_paren_on_emit(&mut self, kind: u16) {
        if kind == self.fstring_expr_start {
            self.paren_depth.push(0);
        } else if kind == self.fstring_expr_end {
            if self.paren_depth.len() > 1 {
                self.paren_depth.pop();
            }
        } else if kind == self.lparen_kind || kind == self.lbrack_kind || kind == self.lbrace_kind {
            if let Some(top) = self.paren_depth.last_mut() {
                *top += 1;
            }
        } else if (kind == self.rparen_kind || kind == self.rbrack_kind || kind == self.rbrace_kind)
            && let Some(top) = self.paren_depth.last_mut()
        {
            *top = top.saturating_sub(1);
        }
    }

    /// Tier 1 缩进块原位重解析单步边界结算钩子
    pub fn step_virtual_boundary_end(&mut self, target_col_8: u32) -> Option<FilterOutput> {
        if !self.at_line_start {
            self.at_line_start = true;
            return Some(FilterOutput::YieldVirtualBeforeTrivia {
                kind: self.newline_kind,
                threshold_col_8: u32::MAX,
            });
        }
        if let Some(top) = self.indents.last().copied()
            && top.col_8 > target_col_8
            && self.indents.len() > 1
        {
            let popped = self.indents.pop().unwrap();
            return Some(FilterOutput::YieldVirtualBeforeTrivia {
                kind: self.dedent_kind,
                threshold_col_8: popped.col_8,
            });
        }
        None
    }

    /// EOF 单步闭合
    pub fn step_eof(&mut self, eof_kind: u16) -> FilterOutput {
        if !self.at_line_start {
            self.at_line_start = true;
            return FilterOutput::YieldVirtualBeforeTrivia {
                kind: self.newline_kind,
                threshold_col_8: u32::MAX,
            };
        }
        if self.indents.len() > 1 {
            let popped = self.indents.pop().unwrap();
            return FilterOutput::YieldVirtualBeforeTrivia {
                kind: self.dedent_kind,
                threshold_col_8: popped.col_8,
            };
        }
        FilterOutput::Emit(eof_kind)
    }
}

/// 标准库实例 B：Go 自动分号插入过滤器（规格 02 §2.3）
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct GoAutoSemiFilter {
    pub prev_kind: u16,
    pub newline_kind: u16,
    pub semi_kind: u16,
    pub asi_triggers: SmallVec<[u16; 16]>,
}

impl GoAutoSemiFilter {
    pub fn new(newline_kind: u16, semi_kind: u16, asi_triggers: &[u16]) -> Self {
        Self {
            prev_kind: 0,
            newline_kind,
            semi_kind,
            asi_triggers: SmallVec::from_slice(asi_triggers),
        }
    }

    #[inline]
    fn is_trigger(&self, kind: u16) -> bool {
        self.asi_triggers.contains(&kind)
    }

    pub fn step_token(&mut self, tok: FilterToken) -> FilterOutput {
        // Stage 2: explicit newline
        if tok.kind == self.newline_kind {
            if self.is_trigger(self.prev_kind) {
                self.prev_kind = self.semi_kind;
                return FilterOutput::DemoteAndYieldVirtual(self.semi_kind);
            }
            return FilterOutput::DemoteTrivia;
        }
        // Stage 3: multiline block comment containing newline triggers ASI
        if tok.flags.has_preceding_newline && self.is_trigger(self.prev_kind) {
            self.prev_kind = self.semi_kind;
            return FilterOutput::YieldVirtualBeforeTrivia {
                kind: self.semi_kind,
                threshold_col_8: u32::MAX,
            };
        }
        // Stage 4: default emit
        self.prev_kind = tok.kind;
        FilterOutput::Emit(tok.kind)
    }

    pub fn step_eof(&mut self, eof_kind: u16) -> FilterOutput {
        if self.is_trigger(self.prev_kind) {
            self.prev_kind = self.semi_kind;
            FilterOutput::YieldVirtualBeforeTrivia {
                kind: self.semi_kind,
                threshold_col_8: u32::MAX,
            }
        } else {
            FilterOutput::Emit(eof_kind)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dual_column_width_calculation() {
        assert_eq!(visual_cols_dual("    ", 8), IndentFrame { col_8: 4, col_1: 4 });
        assert_eq!(visual_cols_dual("\t", 8), IndentFrame { col_8: 8, col_1: 1 });
        assert_eq!(visual_cols_dual("  \t", 8), IndentFrame { col_8: 8, col_1: 3 });
        let f = IndentFrame { col_8: 12, col_1: 5 };
        assert_eq!(IndentFrame::unpack(f.pack()), f);
    }

    #[test]
    fn python_indent_leading_paren_and_unindent_converge() {
        let mut f = PythonIndentFilter::default();
        // Leading `(` at 4 spaces MUST settle INDENT before incrementing paren_depth
        let src = "    (x)\n  y";
        let (o1, e1) = f.step_token(
            src,
            FilterToken {
                kind: 4, // LPAREN
                flags: TriviaFlags {
                    has_preceding_newline: true,
                    has_line_indent: true,
                    indent_start: 0,
                    indent_len: 4,
                },
            },
        );
        assert_eq!(o1, FilterOutput::YieldVirtualAtToken(2)); // INDENT
        assert!(e1.is_none());

        // Retry exact same real token after YieldVirtualAtToken(INDENT) (Spec 02 §2.3)
        let (o2, _) = f.step_token(
            src,
            FilterToken {
                kind: 4,
                flags: TriviaFlags {
                    has_preceding_newline: true,
                    has_line_indent: true,
                    indent_start: 0,
                    indent_len: 4,
                },
            },
        );
        assert_eq!(o2, FilterOutput::Emit(4));
        // Close paren
        f.step_token(src, FilterToken { kind: 7, flags: TriviaFlags::default() });
        // NEWLINE
        let (o3, _) = f.step_token(src, FilterToken { kind: 1, flags: TriviaFlags::default() });
        assert_eq!(o3, FilterOutput::Emit(1));

        // Misaligned unindent at 2 spaces converges top (4->2) without emitting DEDENT
        let (o4, e4) = f.step_token(
            src,
            FilterToken {
                kind: 20, // IDENT
                flags: TriviaFlags {
                    has_preceding_newline: true,
                    has_line_indent: true,
                    indent_start: 8,
                    indent_len: 2,
                },
            },
        );
        assert_eq!(o4, FilterOutput::Emit(20));
        assert_eq!(e4, Some("unindent does not match any outer indentation level"));
        assert_eq!(f.indents.last().unwrap().col_8, 2);
        // Virtual boundary end closes NEWLINE then DEDENT(2)
        assert_eq!(
            f.step_virtual_boundary_end(0),
            Some(FilterOutput::YieldVirtualBeforeTrivia {
                kind: 1,
                threshold_col_8: u32::MAX
            })
        );
        assert_eq!(
            f.step_virtual_boundary_end(0),
            Some(FilterOutput::YieldVirtualBeforeTrivia {
                kind: 3,
                threshold_col_8: 2
            })
        );
        assert_eq!(f.step_virtual_boundary_end(0), None);
    }

    #[test]
    fn go_auto_semi_newline_and_block_comment_and_eof() {
        const NL: u16 = 1;
        const SEMI: u16 = 2;
        const IDENT: u16 = 10;
        const PLUS: u16 = 11;
        let mut f = GoAutoSemiFilter::new(NL, SEMI, &[IDENT]);

        assert_eq!(
            f.step_token(FilterToken { kind: IDENT, flags: TriviaFlags::default() }),
            FilterOutput::Emit(IDENT)
        );
        assert_eq!(
            f.step_token(FilterToken { kind: NL, flags: TriviaFlags::default() }),
            FilterOutput::DemoteAndYieldVirtual(SEMI)
        );
        // PLUS followed by NL does NOT insert semi
        assert_eq!(
            f.step_token(FilterToken { kind: PLUS, flags: TriviaFlags::default() }),
            FilterOutput::Emit(PLUS)
        );
        assert_eq!(
            f.step_token(FilterToken { kind: NL, flags: TriviaFlags::default() }),
            FilterOutput::DemoteTrivia
        );
        // IDENT followed by multiline block comment newline before next IDENT
        assert_eq!(
            f.step_token(FilterToken { kind: IDENT, flags: TriviaFlags::default() }),
            FilterOutput::Emit(IDENT)
        );
        assert_eq!(
            f.step_token(FilterToken {
                kind: IDENT,
                flags: TriviaFlags {
                    has_preceding_newline: true,
                    ..TriviaFlags::default()
                },
            }),
            FilterOutput::YieldVirtualBeforeTrivia {
                kind: SEMI,
                threshold_col_8: u32::MAX,
            }
        );
        // Consume next IDENT, then EOF triggers virtual SEMI
        assert_eq!(
            f.step_token(FilterToken { kind: IDENT, flags: TriviaFlags::default() }),
            FilterOutput::Emit(IDENT)
        );
        assert_eq!(
            f.step_eof(0),
            FilterOutput::YieldVirtualBeforeTrivia {
                kind: SEMI,
                threshold_col_8: u32::MAX,
            }
        );
        assert_eq!(f.step_eof(0), FilterOutput::Emit(0));
    }
}
