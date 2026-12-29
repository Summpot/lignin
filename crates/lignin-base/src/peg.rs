//! Flat, relocatable recognizer instructions shared by the compiler and parser hosts.
//! Operands referring to other instructions are absolute indices in one grammar.

#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(
    feature = "rkyv",
    derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)
)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arg {
    Empty,
    Scalar(u32),
    Kind,
    Length,
    Text,
    Symbols,
    Param,
}

impl Arg {
    pub fn reads_token(self) -> bool {
        matches!(self, Self::Kind | Self::Length | Self::Text)
    }
}

#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(
    feature = "rkyv",
    derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)
)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Rule { body: u32, memo: bool },
    Call(u32, Arg),
    Token(u16),
    TokText(u16, u32),
    Any,
    Eof,
    Newline,
    Joint,
    Seq(u32, u32),
    Choice(u32, u32),
    Optional(u32),
    Repeat(u32),
    Look { body: u32, negative: bool },
    Cut,
    Equal(u32),
    ShorterThan(u32),
    SameText,
    AtTop,
    Has(u32),
    Bind { kind: u16, class: u32 },
    Scope(u32),
    Fail,
}

impl Op {
    pub fn valid(self, code: &[Self], string_count: usize) -> bool {
        let exists = |i: u32| (i as usize) < code.len();
        match self {
            Self::ShorterThan(scale) => scale > 0,
            Self::TokText(_, id) => (id as usize) < string_count,
            Self::Call(rule, _) => matches!(code.get(rule as usize), Some(Self::Rule { .. })),
            Self::Rule { body, .. }
            | Self::Look { body, .. }
            | Self::Optional(body)
            | Self::Repeat(body)
            | Self::Scope(body) => exists(body),
            Self::Seq(a, b) | Self::Choice(a, b) => exists(a) && exists(b),
            _ => true,
        }
    }
}

/// Effects of a tree-building rule. These are never evaluated as boolean guards.
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Cut,
    Bind { kind: u16, class: u32 },
    OpenScope,
    CloseScope,
    Release,
    Push(Arg),
    Pop,
}

impl Action {
    pub fn reads_token(self) -> bool {
        matches!(self, Self::Bind { .. }) || matches!(self, Self::Push(arg) if arg.reads_token())
    }

    /// Host ABI for Cranelift and Wasm.
    pub fn encode(self) -> (u32, u32) {
        match self {
            Self::Cut => (0, 0),
            Self::OpenScope => (1, 0),
            Self::CloseScope => (2, 0),
            Self::Release => (3, 0),
            Self::Pop => (4, 0),
            Self::Push(Arg::Scalar(n)) => (5, n),
            Self::Push(Arg::Kind) => (6, 0),
            Self::Push(Arg::Text) => (7, 0),
            Self::Push(Arg::Symbols) => (8, 0),
            Self::Push(Arg::Param) => (9, 0),
            Self::Push(Arg::Empty) => (10, 0),
            Self::Push(Arg::Length) => (11, 0),
            Self::Bind { kind, class } => (16 + u32::from(kind), class),
        }
    }

    pub fn decode(op: u32, class: u32) -> Option<Self> {
        Some(match op {
            0 => Self::Cut,
            1 => Self::OpenScope,
            2 => Self::CloseScope,
            3 => Self::Release,
            4 => Self::Pop,
            5 => Self::Push(Arg::Scalar(class)),
            6 => Self::Push(Arg::Kind),
            7 => Self::Push(Arg::Text),
            8 => Self::Push(Arg::Symbols),
            9 => Self::Push(Arg::Param),
            10 => Self::Push(Arg::Empty),
            11 => Self::Push(Arg::Length),
            _ => Self::Bind {
                kind: op.checked_sub(16)?.try_into().ok()?,
                class,
            },
        })
    }
}

#[test]
fn parser_actions_round_trip_through_the_host_abi() {
    use Action::*;
    for action in [
        Cut,
        OpenScope,
        CloseScope,
        Release,
        Pop,
        Push(Arg::Empty),
        Push(Arg::Scalar(u32::MAX)),
        Push(Arg::Kind),
        Push(Arg::Length),
        Push(Arg::Symbols),
        Push(Arg::Text),
        Push(Arg::Param),
        Bind {
            kind: u16::MAX,
            class: u32::MAX,
        },
    ] {
        let (op, payload) = action.encode();
        assert_eq!(Action::decode(op, payload), Some(action));
    }
    assert_eq!(Action::decode(15, 0), None);
    assert_eq!(Action::decode(u32::MAX, 0), None);
}
