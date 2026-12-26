//! L3 语言包可零依赖持有的静态 SemFactTables 描述符（由 lignin-schema-emit 生成）

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StaticTraitImpl {
    pub trait_name: &'static str,
    pub node_name: &'static str,
    pub node_kind: u16,
    pub methods: &'static [(&'static str, &'static str)],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StaticScopeRule {
    pub name: &'static str,
    pub kind: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StaticTypingRule {
    pub name: &'static str,
    pub kind: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StaticSemFactTables {
    pub language_name: &'static str,
    pub trait_impls: &'static [StaticTraitImpl],
    pub scope_rules: &'static [StaticScopeRule],
    pub typing_rules: &'static [StaticTypingRule],
}
