//! Evaluation steps before SSA construction. All inputs are in evaluation order.
//! A destination is a lexical binding, never a spelling of a field path.

use super::CfgNodeId;
use lignin_base::LocalNodeIndex;

#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CfgPlace {
    pub name: String,
    pub declaration: Option<LocalNodeIndex>,
    /// Private merge slots and saved operands have no source-level identity.
    pub temporary: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Operand {
    Local(CfgPlace),
    Receiver,
    Global,
    Result(CfgNodeId),
    Unknown,
    Uninitialized,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ArgumentMode {
    #[default]
    Value,
    In,
    Ref,
    Out,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CfgArgument {
    pub syntax: LocalNodeIndex,
    pub name: Option<String>,
    pub mode: ArgumentMode,
}

/// One live lexical input of a closure or the saved receiver of a method group.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CallbackInput {
    pub site: CfgNodeId,
    pub slot: usize,
    /// Direct invocation paths available without a bound body summary.
    pub paths: std::collections::BTreeSet<Vec<crate::flow::Member>>,
}

/// Actual argument and optional ref/out destination, evaluated before invocation.
pub struct CallArgument {
    pub info: CfgArgument,
    pub value: Operand,
    pub write: Option<Destination>,
}

#[derive(Clone, Debug)]
pub enum Destination {
    Local(CfgPlace),
    Address(Operand),
    Reference(Operand),
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Constant {
    Null,
    Bool(bool),
    Int(i64),
    Text(String),
    Other(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Unary {
    Not,
    Neg,
    Complement,
    IsNull,
    Present,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Binary {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    And,
    Or,
    Xor,
    Shl,
    Shr,
    UnsignedShr,
    Other,
}

/// Call inputs are the optional receiver followed by the actual arguments.
/// Addresses take the base object first. Stores take an address and a value.
/// A call's normal successor materializes its result and any writebacks.
/// Return saves the value across cleanup, ReturnCompleted delivers it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Opcode {
    Const(Constant),
    Receiver,
    /// A static member qualifier with no run-time receiver.
    TypeReference(String),
    /// The non-null exception object of a selected handler.
    CaughtException,
    /// Format the evaluated holes into a new string value.
    Interpolate,
    Copy,
    Unary(Unary),
    Binary(Binary),
    Cast {
        ty: String,
        safe: bool,
    },
    TypeTest(String),
    /// Ordered storage names and optional source-level aliases.
    Tuple(Vec<(String, Option<String>)>),
    TupleElement(String),
    FieldAddr(String),
    IndexAddr,
    /// Take a lexical address, or freeze the field/index address in input zero.
    Reference(Option<CfgPlace>),
    /// Read the selected cell. Local candidates follow the reference operand.
    RefRead(Vec<CfgPlace>),
    RefStore,
    /// Update one SSA slot when the reference selects its storage.
    RefWriteBack,
    Load,
    Store,
    Call {
        name: String,
        receiver: bool,
        /// The receiver itself is invoked as a callable value.
        is_delegate: bool,
        arguments: Vec<CfgArgument>,
    },
    Alloc {
        ty: String,
        arguments: Vec<CfgArgument>,
    },
    CallResult,
    WriteBack(usize),
    Capture,
    /// Construct a delegate using the already evaluated instance, if any.
    MethodGroup,
    /// Resolve indirect calls before any captured cell is modified. Each
    /// trailing input supplies the corresponding callback's lexical slot.
    CallbackTargets {
        call: CfgNodeId,
        indirect: std::sync::Arc<[CallbackInput]>,
    },
    /// The inputs are the old binding and the invocation's resolved target set.
    CallbackWrite {
        sites: Vec<CfgNodeId>,
        members: Vec<crate::flow::Member>,
    },
    /// Snapshot a possible delegate field before evaluating the arguments.
    CallbackTarget(String),
    MonitorEnter,
    MonitorExit,
    IterationStart {
        asynchronous: bool,
        /// Only a null source can fail. Advancing, reading and ending cannot throw.
        indexed: bool,
    },
    IterationNext {
        asynchronous: bool,
    },
    IterationValue,
    IterationEnd {
        asynchronous: bool,
    },
    ScopeEnter,
    Cleanup {
        asynchronous: bool,
    },
    Await,
    Branch,
    Switch,
    Return,
    ReturnCompleted,
    Throw,
    Unknown,
}

impl Opcode {
    pub fn writes_memory(&self) -> bool {
        matches!(
            self,
            Self::Store
                | Self::RefStore
                | Self::MonitorEnter
                | Self::MonitorExit
                | Self::IterationStart { .. }
                | Self::IterationNext { .. }
                | Self::IterationValue
                | Self::IterationEnd { .. }
                | Self::Call { .. }
                | Self::Alloc { .. }
                | Self::Cleanup { .. }
                | Self::Await
        ) || matches!(self, Self::CallbackWrite { members, .. } if !members.is_empty())
            || matches!(self, Self::Tuple(_))
    }
    pub fn reads_memory(&self) -> bool {
        matches!(
            self,
            Self::Load
                | Self::RefRead(_)
                | Self::TupleElement(_)
                | Self::CallbackTarget(_)
                | Self::CallbackTargets { .. }
        ) || self.writes_memory()
    }
    pub fn arguments(&self) -> Option<&[CfgArgument]> {
        match self {
            Self::Call { arguments, .. } | Self::Alloc { arguments, .. } => Some(arguments),
            // A bound awaiter GetResult has no explicit arguments. The
            // awaited operand is distinct from the awaiter returned by GetAwaiter.
            Self::Await => Some(&[]),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Instruction<V> {
    pub op: Opcode,
    pub inputs: Vec<V>,
    pub target: Option<CfgPlace>,
    pub ty: Option<String>,
}

impl<V> Instruction<V> {
    pub fn new(op: Opcode, inputs: impl Into<Vec<V>>) -> Self {
        Self {
            op,
            inputs: inputs.into(),
            target: None,
            ty: None,
        }
    }

    pub fn bind(mut self, place: CfgPlace) -> Self {
        self.target = Some(place);
        self
    }
}

pub type CfgInstruction = Instruction<Operand>;
