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

/// 动态语言包（Cranelift JIT / `.wasm` LGSM 数据段）持有的堆分配语义事实表，零内存泄漏
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OwnedTraitMethod {
    pub name: String,
    pub slot_index: Option<u16>,
    pub expr: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OwnedTraitImpl {
    pub trait_name: String,
    pub node_name: String,
    pub node_kind: u16,
    pub methods: Vec<OwnedTraitMethod>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OwnedScopeAction {
    OpenScope { tag: String },
    Declare {
        name_slot: u16,
        namespace: String,
        entity_kind: String,
        visibility: String,
    },
    Reference { name_slot: u16, namespace: String },
    Import { path_slot: u16, is_star: bool },
    Export { name_slot: u16 },
    MemberAccess { recv_slot: u16, member_slot: u16 },
    NarrowingGuard { cond_slot: u16, body_slot: u16 },
    Raw { desc: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnedScopeRule {
    pub name: String,
    pub node_kind: u16,
    pub action: OwnedScopeAction,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OwnedTypingAction {
    Literal { builtin: String },
    Annotation { type_slot: u16 },
    CallReturn { callee_slot: u16 },
    MemberType { recv_slot: u16, member_slot: u16 },
    AssignFlow { lhs_slot: u16, rhs_slot: u16 },
    SelfAttrWrite { attr_slot: u16, rhs_slot: u16 },
    Raw { desc: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnedTypingRule {
    pub name: String,
    pub node_kind: u16,
    pub action: OwnedTypingAction,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OwnedSemFactTables {
    pub language_name: String,
    pub grammar_hash_hex: String,
    pub trait_impls: Vec<OwnedTraitImpl>,
    pub scope_rules: Vec<OwnedScopeRule>,
    pub typing_rules: Vec<OwnedTypingRule>,
}

impl OwnedSemFactTables {
    pub fn from_static(s: &StaticSemFactTables, grammar_hash_hex: &str) -> Self {
        Self {
            language_name: s.language_name.to_string(),
            grammar_hash_hex: grammar_hash_hex.to_string(),
            trait_impls: s
                .trait_impls
                .iter()
                .map(|ti| OwnedTraitImpl {
                    trait_name: ti.trait_name.to_string(),
                    node_name: ti.node_name.to_string(),
                    node_kind: ti.node_kind,
                    methods: ti
                        .methods
                        .iter()
                        .map(|m| OwnedTraitMethod {
                            name: m.name.to_string(),
                            slot_index: m.slot_index,
                            expr: m.expr.to_string(),
                        })
                        .collect(),
                })
                .collect(),
            scope_rules: s
                .scope_rules
                .iter()
                .map(|r| OwnedScopeRule {
                    name: r.name.to_string(),
                    node_kind: r.node_kind,
                    action: match r.action {
                        StaticScopeAction::OpenScope { tag } => {
                            OwnedScopeAction::OpenScope { tag: tag.to_string() }
                        }
                        StaticScopeAction::Declare {
                            name_slot,
                            namespace,
                            entity_kind,
                            visibility,
                        } => OwnedScopeAction::Declare {
                            name_slot,
                            namespace: namespace.to_string(),
                            entity_kind: entity_kind.to_string(),
                            visibility: visibility.to_string(),
                        },
                        StaticScopeAction::Reference {
                            name_slot,
                            namespace,
                        } => OwnedScopeAction::Reference {
                            name_slot,
                            namespace: namespace.to_string(),
                        },
                        StaticScopeAction::Import { path_slot, is_star } => {
                            OwnedScopeAction::Import { path_slot, is_star }
                        }
                        StaticScopeAction::Export { name_slot } => {
                            OwnedScopeAction::Export { name_slot }
                        }
                        StaticScopeAction::MemberAccess {
                            recv_slot,
                            member_slot,
                        } => OwnedScopeAction::MemberAccess {
                            recv_slot,
                            member_slot,
                        },
                        StaticScopeAction::NarrowingGuard {
                            cond_slot,
                            body_slot,
                        } => OwnedScopeAction::NarrowingGuard {
                            cond_slot,
                            body_slot,
                        },
                        StaticScopeAction::Raw { desc } => OwnedScopeAction::Raw {
                            desc: desc.to_string(),
                        },
                    },
                })
                .collect(),
            typing_rules: s
                .typing_rules
                .iter()
                .map(|r| OwnedTypingRule {
                    name: r.name.to_string(),
                    node_kind: r.node_kind,
                    action: match r.action {
                        StaticTypingAction::Literal { builtin } => OwnedTypingAction::Literal {
                            builtin: builtin.to_string(),
                        },
                        StaticTypingAction::Annotation { type_slot } => {
                            OwnedTypingAction::Annotation { type_slot }
                        }
                        StaticTypingAction::CallReturn { callee_slot } => {
                            OwnedTypingAction::CallReturn { callee_slot }
                        }
                        StaticTypingAction::MemberType {
                            recv_slot,
                            member_slot,
                        } => OwnedTypingAction::MemberType {
                            recv_slot,
                            member_slot,
                        },
                        StaticTypingAction::AssignFlow { lhs_slot, rhs_slot } => {
                            OwnedTypingAction::AssignFlow { lhs_slot, rhs_slot }
                        }
                        StaticTypingAction::SelfAttrWrite {
                            attr_slot,
                            rhs_slot,
                        } => OwnedTypingAction::SelfAttrWrite {
                            attr_slot,
                            rhs_slot,
                        },
                        StaticTypingAction::Raw { desc } => OwnedTypingAction::Raw {
                            desc: desc.to_string(),
                        },
                    },
                })
                .collect(),
        }
    }

    /// 序列化为标准 `LGSM` v2 二进制段（供 `.wasm` 线性内存数据段与宿主零泄漏反序列化）
    pub fn encode_lgsm(&self) -> Vec<u8> {
        fn put_str(out: &mut Vec<u8>, s: &str) {
            let b = s.as_bytes();
            out.extend_from_slice(&(b.len() as u32).to_le_bytes());
            out.extend_from_slice(b);
        }
        let mut out = Vec::new();
        out.extend_from_slice(b"LGSM\x02\x00\x00\x00");
        put_str(&mut out, &self.language_name);
        put_str(&mut out, &self.grammar_hash_hex);

        out.extend_from_slice(&(self.trait_impls.len() as u32).to_le_bytes());
        for ti in &self.trait_impls {
            put_str(&mut out, &ti.trait_name);
            put_str(&mut out, &ti.node_name);
            out.extend_from_slice(&ti.node_kind.to_le_bytes());
            out.extend_from_slice(&(ti.methods.len() as u32).to_le_bytes());
            for m in &ti.methods {
                put_str(&mut out, &m.name);
                match m.slot_index {
                    Some(idx) => {
                        out.push(1);
                        out.extend_from_slice(&idx.to_le_bytes());
                    }
                    None => out.push(0),
                }
                put_str(&mut out, &m.expr);
            }
        }

        out.extend_from_slice(&(self.scope_rules.len() as u32).to_le_bytes());
        for r in &self.scope_rules {
            put_str(&mut out, &r.name);
            out.extend_from_slice(&r.node_kind.to_le_bytes());
            match &r.action {
                OwnedScopeAction::OpenScope { tag } => {
                    out.push(0);
                    put_str(&mut out, tag);
                }
                OwnedScopeAction::Declare {
                    name_slot,
                    namespace,
                    entity_kind,
                    visibility,
                } => {
                    out.push(1);
                    out.extend_from_slice(&name_slot.to_le_bytes());
                    put_str(&mut out, namespace);
                    put_str(&mut out, entity_kind);
                    put_str(&mut out, visibility);
                }
                OwnedScopeAction::Reference {
                    name_slot,
                    namespace,
                } => {
                    out.push(2);
                    out.extend_from_slice(&name_slot.to_le_bytes());
                    put_str(&mut out, namespace);
                }
                OwnedScopeAction::Import { path_slot, is_star } => {
                    out.push(3);
                    out.extend_from_slice(&path_slot.to_le_bytes());
                    out.push(u8::from(*is_star));
                }
                OwnedScopeAction::Export { name_slot } => {
                    out.push(4);
                    out.extend_from_slice(&name_slot.to_le_bytes());
                }
                OwnedScopeAction::MemberAccess {
                    recv_slot,
                    member_slot,
                } => {
                    out.push(5);
                    out.extend_from_slice(&recv_slot.to_le_bytes());
                    out.extend_from_slice(&member_slot.to_le_bytes());
                }
                OwnedScopeAction::NarrowingGuard {
                    cond_slot,
                    body_slot,
                } => {
                    out.push(6);
                    out.extend_from_slice(&cond_slot.to_le_bytes());
                    out.extend_from_slice(&body_slot.to_le_bytes());
                }
                OwnedScopeAction::Raw { desc } => {
                    out.push(7);
                    put_str(&mut out, desc);
                }
            }
        }

        out.extend_from_slice(&(self.typing_rules.len() as u32).to_le_bytes());
        for r in &self.typing_rules {
            put_str(&mut out, &r.name);
            out.extend_from_slice(&r.node_kind.to_le_bytes());
            match &r.action {
                OwnedTypingAction::Literal { builtin } => {
                    out.push(0);
                    put_str(&mut out, builtin);
                }
                OwnedTypingAction::Annotation { type_slot } => {
                    out.push(1);
                    out.extend_from_slice(&type_slot.to_le_bytes());
                }
                OwnedTypingAction::CallReturn { callee_slot } => {
                    out.push(2);
                    out.extend_from_slice(&callee_slot.to_le_bytes());
                }
                OwnedTypingAction::MemberType {
                    recv_slot,
                    member_slot,
                } => {
                    out.push(3);
                    out.extend_from_slice(&recv_slot.to_le_bytes());
                    out.extend_from_slice(&member_slot.to_le_bytes());
                }
                OwnedTypingAction::AssignFlow { lhs_slot, rhs_slot } => {
                    out.push(4);
                    out.extend_from_slice(&lhs_slot.to_le_bytes());
                    out.extend_from_slice(&rhs_slot.to_le_bytes());
                }
                OwnedTypingAction::SelfAttrWrite {
                    attr_slot,
                    rhs_slot,
                } => {
                    out.push(5);
                    out.extend_from_slice(&attr_slot.to_le_bytes());
                    out.extend_from_slice(&rhs_slot.to_le_bytes());
                }
                OwnedTypingAction::Raw { desc } => {
                    out.push(6);
                    put_str(&mut out, desc);
                }
            }
        }
        out
    }

    pub fn decode_lgsm(bytes: &[u8]) -> Result<Self, String> {
        let mut cur = 4usize;
        let get_u8 = |cur: &mut usize| -> Result<u8, String> {
            let v = *bytes.get(*cur).ok_or_else(|| "LGSM truncated u8".to_string())?;
            *cur += 1;
            Ok(v)
        };
        let get_u16 = |cur: &mut usize| -> Result<u16, String> {
            let sl = bytes
                .get(*cur..*cur + 2)
                .ok_or_else(|| "LGSM truncated u16".to_string())?;
            *cur += 2;
            Ok(u16::from_le_bytes([sl[0], sl[1]]))
        };
        let get_u32 = |cur: &mut usize| -> Result<u32, String> {
            let sl = bytes
                .get(*cur..*cur + 4)
                .ok_or_else(|| "LGSM truncated u32".to_string())?;
            *cur += 4;
            Ok(u32::from_le_bytes([sl[0], sl[1], sl[2], sl[3]]))
        };
        let get_str = |cur: &mut usize| -> Result<String, String> {
            let len = get_u32(cur)? as usize;
            let sl = bytes
                .get(*cur..*cur + len)
                .ok_or_else(|| "LGSM truncated str".to_string())?;
            *cur += len;
            std::str::from_utf8(sl)
                .map(str::to_string)
                .map_err(|e| format!("LGSM invalid utf8: {e}"))
        };

        if bytes.get(0..4) != Some(b"LGSM") {
            return Err("invalid LGSM magic".to_string());
        }
        let version = get_u32(&mut cur)?;
        if version != 2 {
            return Err(format!("unsupported LGSM version {version}"));
        }
        let language_name = get_str(&mut cur)?;
        let grammar_hash_hex = get_str(&mut cur)?;

        let ti_len = get_u32(&mut cur)? as usize;
        let mut trait_impls = Vec::with_capacity(ti_len);
        for _ in 0..ti_len {
            let trait_name = get_str(&mut cur)?;
            let node_name = get_str(&mut cur)?;
            let node_kind = get_u16(&mut cur)?;
            let m_len = get_u32(&mut cur)? as usize;
            let mut methods = Vec::with_capacity(m_len);
            for _ in 0..m_len {
                let name = get_str(&mut cur)?;
                let has_slot = get_u8(&mut cur)?;
                let slot_index = if has_slot != 0 {
                    Some(get_u16(&mut cur)?)
                } else {
                    None
                };
                let expr = get_str(&mut cur)?;
                methods.push(OwnedTraitMethod {
                    name,
                    slot_index,
                    expr,
                });
            }
            trait_impls.push(OwnedTraitImpl {
                trait_name,
                node_name,
                node_kind,
                methods,
            });
        }

        let sr_len = get_u32(&mut cur)? as usize;
        let mut scope_rules = Vec::with_capacity(sr_len);
        for _ in 0..sr_len {
            let name = get_str(&mut cur)?;
            let node_kind = get_u16(&mut cur)?;
            let tag = get_u8(&mut cur)?;
            let action = match tag {
                0 => OwnedScopeAction::OpenScope {
                    tag: get_str(&mut cur)?,
                },
                1 => OwnedScopeAction::Declare {
                    name_slot: get_u16(&mut cur)?,
                    namespace: get_str(&mut cur)?,
                    entity_kind: get_str(&mut cur)?,
                    visibility: get_str(&mut cur)?,
                },
                2 => OwnedScopeAction::Reference {
                    name_slot: get_u16(&mut cur)?,
                    namespace: get_str(&mut cur)?,
                },
                3 => OwnedScopeAction::Import {
                    path_slot: get_u16(&mut cur)?,
                    is_star: get_u8(&mut cur)? != 0,
                },
                4 => OwnedScopeAction::Export {
                    name_slot: get_u16(&mut cur)?,
                },
                5 => OwnedScopeAction::MemberAccess {
                    recv_slot: get_u16(&mut cur)?,
                    member_slot: get_u16(&mut cur)?,
                },
                6 => OwnedScopeAction::NarrowingGuard {
                    cond_slot: get_u16(&mut cur)?,
                    body_slot: get_u16(&mut cur)?,
                },
                _ => OwnedScopeAction::Raw {
                    desc: get_str(&mut cur)?,
                },
            };
            scope_rules.push(OwnedScopeRule {
                name,
                node_kind,
                action,
            });
        }

        let tr_len = get_u32(&mut cur)? as usize;
        let mut typing_rules = Vec::with_capacity(tr_len);
        for _ in 0..tr_len {
            let name = get_str(&mut cur)?;
            let node_kind = get_u16(&mut cur)?;
            let tag = get_u8(&mut cur)?;
            let action = match tag {
                0 => OwnedTypingAction::Literal {
                    builtin: get_str(&mut cur)?,
                },
                1 => OwnedTypingAction::Annotation {
                    type_slot: get_u16(&mut cur)?,
                },
                2 => OwnedTypingAction::CallReturn {
                    callee_slot: get_u16(&mut cur)?,
                },
                3 => OwnedTypingAction::MemberType {
                    recv_slot: get_u16(&mut cur)?,
                    member_slot: get_u16(&mut cur)?,
                },
                4 => OwnedTypingAction::AssignFlow {
                    lhs_slot: get_u16(&mut cur)?,
                    rhs_slot: get_u16(&mut cur)?,
                },
                5 => OwnedTypingAction::SelfAttrWrite {
                    attr_slot: get_u16(&mut cur)?,
                    rhs_slot: get_u16(&mut cur)?,
                },
                _ => OwnedTypingAction::Raw {
                    desc: get_str(&mut cur)?,
                },
            };
            typing_rules.push(OwnedTypingRule {
                name,
                node_kind,
                action,
            });
        }

        Ok(Self {
            language_name,
            grammar_hash_hex,
            trait_impls,
            scope_rules,
            typing_rules,
        })
    }
}
