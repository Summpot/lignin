//! Shared vocabulary and static representation of grammar-owned highlighting.

macro_rules! roles {
    ($($kind:ident => $name:literal),+ $(,)?) => {
        /// Syntactic role at a single occurrence.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum HighlightKind { $($kind),+ }

        impl HighlightKind {
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$kind => $name),+ }
            }

            pub fn from_name(name: &str) -> Option<Self> {
                match name { $($name => Some(Self::$kind),)+ _ => None }
            }
        }
    };
}

roles! {
    Comment => "comment",
    Keyword => "keyword",
    String => "string",
    Regexp => "regexp",
    Number => "number",
    Boolean => "boolean",
    Null => "null",
    Variable => "variable",
    Parameter => "parameter",
    Function => "function",
    Method => "method",
    Property => "property",
    Type => "type",
    Namespace => "namespace",
    Tag => "tag",
    Attribute => "attribute",
    Operator => "operator",
    Punctuation => "punctuation",
    Invalid => "invalid",
}

/// Each step consumes one named ancestor, starting at the token's parent.
/// A field identifies the edge to the previous step, including an optional
/// sequence's inner slot. First checks the immediate position within a list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HighlightStep {
    Any,
    Node(u16),
    Field(u16, u16, Option<u16>),
    First(u16),
    Has(u16, u16),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HighlightRule<P = &'static [HighlightStep]> {
    /// None matches any token.
    pub token: Option<u16>,
    pub path: P,
    /// None explicitly suppresses highlighting.
    pub role: Option<HighlightKind>,
}

#[derive(Debug)]
pub struct HighlightTable {
    /// Indexed by token kind, with the grammar default already applied.
    pub tokens: &'static [Option<HighlightKind>],
    /// In precedence order, before token roles.
    pub rules: &'static [HighlightRule],
    /// Sorted schema kinds. Anonymous sequence and list nodes are transparent.
    pub nodes: &'static [u16],
}
