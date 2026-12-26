use thiserror::Error;

#[derive(Clone, Debug, PartialEq, Eq, Hash, Error)]
pub enum SyntaxError {
    #[error("missing required child at slot {slot}")]
    MissingRequiredChild { slot: usize },
    #[error("unexpected node kind {found} at slot {slot}")]
    UnexpectedKind { slot: usize, found: u16 },
    #[error("missing required token at slot {slot}")]
    MissingToken { slot: usize },
}

pub type SyntaxResult<T> = Result<T, SyntaxError>;
