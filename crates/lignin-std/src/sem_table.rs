//! L3 语言包可零依赖持有的结构化静态 SemFactTables 描述符（由 lignin-schema-emit 生成，规格 07 §2.1）

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StaticTraitMethod {
    pub name: &'static str,
    pub slot_index: Option<u16>,
    pub expr: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StaticTraitImpl {
    pub trait_name: &'static str,
    pub node_name: &'static str,
    pub node_kind: u16,
    pub methods: &'static [StaticTraitMethod],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StaticScopeAction {
    OpenScope {
        tag: &'static str,
    },
    Declare {
        name_slot: u16,
        namespace: &'static str,
        entity_kind: &'static str,
        visibility: &'static str,
    },
    Reference {
        name_slot: u16,
        namespace: &'static str,
    },
    Import {
        path_slot: u16,
        is_star: bool,
    },
    Export {
        name_slot: u16,
    },
    MemberAccess {
        recv_slot: u16,
        member_slot: u16,
    },
    NarrowingGuard {
        cond_slot: u16,
        body_slot: u16,
    },
    Raw {
        desc: &'static str,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StaticScopeRule {
    pub name: &'static str,
    pub node_kind: u16,
    pub action: StaticScopeAction,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StaticTypingAction {
    Literal { builtin: &'static str },
    Annotation { type_slot: u16 },
    CallReturn { callee_slot: u16 },
    MemberType { recv_slot: u16, member_slot: u16 },
    AssignFlow { lhs_slot: u16, rhs_slot: u16 },
    SelfAttrWrite { attr_slot: u16, rhs_slot: u16 },
    Raw { desc: &'static str },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StaticTypingRule {
    pub name: &'static str,
    pub node_kind: u16,
    pub action: StaticTypingAction,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StaticSemFactTables {
    pub language_name: &'static str,
    pub trait_impls: &'static [StaticTraitImpl],
    pub scope_rules: &'static [StaticScopeRule],
    pub typing_rules: &'static [StaticTypingRule],
}
