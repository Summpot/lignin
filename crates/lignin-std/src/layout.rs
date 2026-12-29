//! Indentation metrics, layout facts and rules for entering and leaving scoped layout blocks.

use lignin_base::TextRange;
use lignin_syntax::LayoutFrame;

/// Layout information computed while skipping trivia and returned with each scanned token.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct LayoutFacts {
    pub has_preceding_newline: bool,
    pub line_indent_range: TextRange,
    pub is_joint_with_prev: bool,
}

/// How `(@layout-block :metric ...)` measures indentation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LayoutMetric {
    DualTab8,
    Col1,
    ByteCol,
}

/// Alignment rule selected by `(@layout-block :rule ...)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LayoutRule {
    StrictGreater,
    AlignFirstToken,
}

/// How `(@layout-block :on-misalign ...)` handles a dedent between active levels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MisalignPolicy {
    ConvergeTop,
    ErrorOnly,
}

/// Compare columns at the selected tab width and at width one to detect
/// ambiguous mixtures of tabs and spaces.
#[inline]
pub fn visual_cols_dual(slice: &str, tab_width: u32) -> LayoutFrame {
    let tw = if tab_width == 0 { 8 } else { tab_width };
    let mut col_primary = 0u32;
    let mut col_secondary = 0u32;
    for b in slice.bytes() {
        if b == b'\t' {
            col_primary = (col_primary / tw + 1) * tw;
            col_secondary += 1;
        } else {
            col_primary += 1;
            col_secondary += 1;
        }
    }
    LayoutFrame {
        col_primary,
        col_secondary,
    }
}

/// Measures leading whitespace using the selected indentation metric.
#[inline]
pub fn measure_layout_col(slice: &str, metric: LayoutMetric) -> LayoutFrame {
    match metric {
        LayoutMetric::DualTab8 => visual_cols_dual(slice, 8),
        LayoutMetric::Col1 => {
            let c = slice.chars().count() as u32;
            LayoutFrame {
                col_primary: c,
                col_secondary: c,
            }
        }
        LayoutMetric::ByteCol => {
            let c = slice.len() as u32;
            LayoutFrame {
                col_primary: c,
                col_secondary: c,
            }
        }
    }
}

/// Returns the frame to push, if any, and a separate diagnostic for invalid indentation or
/// inconsistent use of tabs and spaces.
#[inline]
pub fn check_layout_enter(
    metric: LayoutMetric,
    rule: LayoutRule,
    parent: LayoutFrame,
    indent_slice: &str,
) -> (Option<LayoutFrame>, Option<&'static str>) {
    let frame = measure_layout_col(indent_slice, metric);
    check_layout_enter_frame(metric, rule, parent, frame)
}

/// For `AlignFirstToken`, count the entire line prefix before the first token, including any code
/// on the same line.
#[inline]
pub fn check_layout_enter_col(
    metric: LayoutMetric,
    rule: LayoutRule,
    parent: LayoutFrame,
    indent_slice: &str,
    first_token_line_prefix: Option<&str>,
) -> (Option<LayoutFrame>, Option<&'static str>) {
    let slice = match (rule, first_token_line_prefix) {
        (LayoutRule::AlignFirstToken, Some(prefix)) => prefix,
        _ => indent_slice,
    };
    let frame = measure_layout_col(slice, metric);
    check_layout_enter_frame(metric, rule, parent, frame)
}

#[inline]
fn check_layout_enter_frame(
    metric: LayoutMetric,
    rule: LayoutRule,
    parent: LayoutFrame,
    frame: LayoutFrame,
) -> (Option<LayoutFrame>, Option<&'static str>) {
    match rule {
        LayoutRule::StrictGreater => {
            if frame.col_primary > parent.col_primary {
                let err = if matches!(metric, LayoutMetric::DualTab8)
                    && frame.col_secondary <= parent.col_secondary
                {
                    Some("inconsistent use of tabs and spaces in indentation")
                } else {
                    None
                };
                (Some(frame), err)
            } else {
                (None, Some("expected an indented block"))
            }
        }
        LayoutRule::AlignFirstToken => {
            if frame.col_primary >= parent.col_primary {
                (Some(frame), None)
            } else {
                (None, Some("expected aligned layout block"))
            }
        }
    }
}

/// Action to take after `LayoutCheck`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayoutCheckOutcome {
    /// Stay in the current block.
    Continue,
    /// Run `LayoutExit` on a dedent, a `:close-on` token or the end of the input slice.
    Close,
    /// Replace the top frame after a misaligned dedent without emitting `DEDENT`.
    ConvergeTop(LayoutFrame),
}

/// Compares the first token's indentation with the layout stack to choose the next action.
#[inline]
pub fn check_layout_next(
    metric: LayoutMetric,
    policy: MisalignPolicy,
    stack: &[LayoutFrame],
    indent_slice: &str,
) -> (LayoutCheckOutcome, Option<&'static str>) {
    let top = stack.last().copied().unwrap_or_default();
    let prev = if stack.len() >= 2 {
        stack[stack.len() - 2]
    } else {
        LayoutFrame::default()
    };
    let cols = measure_layout_col(indent_slice, metric);
    if cols.col_primary > top.col_primary {
        let err = if matches!(metric, LayoutMetric::DualTab8)
            && cols.col_secondary <= top.col_secondary
        {
            Some("inconsistent use of tabs and spaces in indentation")
        } else {
            None
        };
        (LayoutCheckOutcome::Continue, err)
    } else if cols.col_primary == top.col_primary {
        let err = if matches!(metric, LayoutMetric::DualTab8)
            && cols.col_secondary != top.col_secondary
        {
            Some("inconsistent use of tabs and spaces in indentation")
        } else {
            None
        };
        (LayoutCheckOutcome::Continue, err)
    } else if cols.col_primary <= prev.col_primary {
        let err = if matches!(metric, LayoutMetric::DualTab8)
            && cols.col_primary == prev.col_primary
            && cols.col_secondary != prev.col_secondary
        {
            Some("inconsistent use of tabs and spaces in indentation")
        } else {
            None
        };
        (LayoutCheckOutcome::Close, err)
    } else {
        // The dedent falls strictly between the two innermost indentation levels.
        let err = Some("unindent does not match any outer indentation level");
        match policy {
            MisalignPolicy::ConvergeTop => (LayoutCheckOutcome::ConvergeTop(cols), err),
            MisalignPolicy::ErrorOnly => (LayoutCheckOutcome::Continue, err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dual_column_width_and_layout_checks() {
        assert_eq!(
            visual_cols_dual("    ", 8),
            LayoutFrame {
                col_primary: 4,
                col_secondary: 4
            }
        );
        assert_eq!(
            visual_cols_dual("\t", 8),
            LayoutFrame {
                col_primary: 8,
                col_secondary: 1
            }
        );
        assert_eq!(
            visual_cols_dual("  \t", 8),
            LayoutFrame {
                col_primary: 8,
                col_secondary: 3
            }
        );
        let f = LayoutFrame {
            col_primary: 12,
            col_secondary: 5,
        };
        assert_eq!(LayoutFrame::unpack(f.pack()), f);

        let (entered, err) = check_layout_enter(
            LayoutMetric::DualTab8,
            LayoutRule::StrictGreater,
            LayoutFrame::default(),
            "    ",
        );
        assert_eq!(
            entered,
            Some(LayoutFrame {
                col_primary: 4,
                col_secondary: 4
            })
        );
        assert!(err.is_none());

        let stack = [
            LayoutFrame {
                col_primary: 0,
                col_secondary: 0,
            },
            LayoutFrame {
                col_primary: 4,
                col_secondary: 4,
            },
        ];
        let (act, err) = check_layout_next(
            LayoutMetric::DualTab8,
            MisalignPolicy::ConvergeTop,
            &stack,
            "  ",
        );
        assert_eq!(
            act,
            LayoutCheckOutcome::ConvergeTop(LayoutFrame {
                col_primary: 2,
                col_secondary: 2
            })
        );
        assert_eq!(
            err,
            Some("unindent does not match any outer indentation level")
        );

        let (act2, err2) = check_layout_next(
            LayoutMetric::DualTab8,
            MisalignPolicy::ConvergeTop,
            &stack,
            "",
        );
        assert_eq!(act2, LayoutCheckOutcome::Close);
        assert!(err2.is_none());
    }
}
