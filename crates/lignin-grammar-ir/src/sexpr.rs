use lignin_base::TextRange;
use thiserror::Error;

/// Read-only S-expression view shared by the Stage 0 `RawSExpr` reader and the Stage 1 and 2
/// `CstSExpr` adapter.
pub trait SExprView: Sized {
    fn span(&self) -> TextRange;
    fn as_list(&self) -> Option<&[Self]>;
    fn as_symbol(&self) -> Option<&str>;
    fn as_keyword(&self) -> Option<&str>;
    fn as_string(&self) -> Option<&str>;
    /// Returns the body of a `#rx"..."` or hash-delimited regex without the delimiters.
    fn as_regex(&self) -> Option<&str>;
    fn as_int(&self) -> Option<i64>;
    fn as_bool(&self) -> Option<bool>;
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
#[error("decode error at {}..{}: {message}", span.start.0, span.end.0)]
pub struct DecodeError {
    pub span: TextRange,
    pub message: String,
}

impl DecodeError {
    pub fn new(span: TextRange, message: impl Into<String>) -> Self {
        Self {
            span,
            message: message.into(),
        }
    }
}
