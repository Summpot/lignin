//! 按需块内轻量 CFG 与严格 O(N) 内存 Cooper-Harvey-Kennedy 支配树 + Euler 序区间（规格 04 §1.1, 05 §2.4 & 10 #5）

use std::collections::BTreeMap;

use lignin_base::{BoundaryId, LocalNodeIndex, NodeId};
use lignin_std::StaticSemFactTables;
use lignin_syntax::{DecodedSlot, GreenArena, GreenSubtree, LocalAstIdMap};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
#[repr(transparent)]
pub struct CfgNodeId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CfgEdgeKind {
    Normal,
    Exceptional,
    UnconditionalCleanup,
    ConditionalCleanup,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CfgEdge {
    pub from: CfgNodeId,
    pub to: CfgNodeId,
    pub kind: CfgEdgeKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CfgBranchKind {
    True,
    False,
    Default,
    LoopBack,
    Fallthrough,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CfgBranchEdge {
    pub from: CfgNodeId,
    pub kind: CfgBranchKind,
    pub to: CfgNodeId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct EulerInterval {
    pub tin: u32,
    pub tout: u32,
}

impl EulerInterval {
    #[inline]
    pub const fn contains(self, other: EulerInterval) -> bool {
        self.tin <= other.tin && other.tout <= self.tout
    }
}

/// 语言 L3 控制流与资源清理节点的 `SyntaxKind` 映射表
#[derive(Clone, Debug, Default)]
pub struct CfgSyntaxKinds {
    pub block_kinds: Vec<u16>,
    pub branch_kinds: Vec<u16>,
    pub loop_kinds: Vec<u16>,
    pub return_kinds: Vec<u16>,
    pub jump_kinds: Vec<u16>,
    pub unconditional_cleanup_kinds: Vec<u16>,
    pub conditional_cleanup_kinds: Vec<u16>,
    pub exception_kinds: Vec<u16>,
    /// Python `with` 等作用域包裹式清理节点（正常退出与异常展开均走 `UnconditionalCleanup`）
    pub scoped_cleanup_kinds: Vec<u16>,
    /// 普通语句/调用节点（在 CFG 中独立成节点并绑定 `LocalNodeIndex`）
    pub stmt_kinds: Vec<u16>,
    /// Go `fallthrough` 语句节点
    pub fallthrough_kinds: Vec<u16>,
    /// `else` / `elif` 子句节点
    pub else_kinds: Vec<u16>,
    pub else_token_kinds: Vec<u16>,
    pub default_token_kinds: Vec<u16>,
    /// `except` / `catch` 异常处理子句节点
    pub except_kinds: Vec<u16>,
    /// `finally` 无条件清理子句节点
    pub finally_kinds: Vec<u16>,
    /// `switch` / `match` 的 `case` 分支子句节点
    pub case_kinds: Vec<u16>,
    /// `break` 语句节点
    pub break_kinds: Vec<u16>,
    /// `continue` 语句节点
    pub continue_kinds: Vec<u16>,
    /// 统一分支跳转节点（如 Go `BranchStmt`）内部首 Token 的细分匹配
    pub fallthrough_token_kinds: Vec<u16>,
    pub break_token_kinds: Vec<u16>,
    pub continue_token_kinds: Vec<u16>,
}

impl CfgSyntaxKinds {
    /// 从语言静态 `StaticSemFactTables` 的 L3 Universal Trait 实现表自动推导 `CfgSyntaxKinds`
    pub fn from_sem_tables(tables: &StaticSemFactTables) -> Self {
        Self::from_owned(&lignin_std::OwnedSemFactTables::from_static(tables, ""))
    }
    pub fn from_owned(tables: &lignin_std::OwnedSemFactTables) -> Self {
        let mut kinds = Self::default();
        for ti in &tables.trait_impls {
            match ti.trait_name.as_str() {
                "Block" => kinds.block_kinds.push(ti.node_kind),
                "Branch" => kinds.branch_kinds.push(ti.node_kind),
                "Loop" => kinds.loop_kinds.push(ti.node_kind),
                "ReturnLike" => kinds.return_kinds.push(ti.node_kind),
                "Jump" => kinds.jump_kinds.push(ti.node_kind),
                "CleanupScope" => {
                    if ti.node_name.contains("With") {
                        kinds.scoped_cleanup_kinds.push(ti.node_kind);
                    } else {
                        kinds.unconditional_cleanup_kinds.push(ti.node_kind);
                    }
                }
                "ExceptionEdge" => kinds.exception_kinds.push(ti.node_kind),
                "CallExpr" | "VarDecl" | "AssignExpr" => kinds.stmt_kinds.push(ti.node_kind),
                _ => {}
            }
        }
        kinds
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BodyCfg {
    pub boundary_id: BoundaryId,
    pub entry: CfgNodeId,
    pub virtual_exit: CfgNodeId,
    pub node_count: usize,
    pub edges: Vec<CfgEdge>,
    pub branch_edges: Vec<CfgBranchEdge>,
    pub node_to_local: BTreeMap<CfgNodeId, LocalNodeIndex>,
    pub dom_intervals: BTreeMap<CfgNodeId, EulerInterval>,
    /// 基于 Normal | Exceptional | UnconditionalCleanup（显式排除 ConditionalCleanup 与死循环）
    pub pdom_intervals: BTreeMap<CfgNodeId, EulerInterval>,
    /// 仅基于 Normal | UnconditionalCleanup
    pub normal_pdom_intervals: BTreeMap<CfgNodeId, EulerInterval>,
}

struct LoopCtx {
    header: CfgNodeId,
    exit: CfgNodeId,
    saw_exit_jump: bool,
}

struct CfgBuilder<'a> {
    arena: &'a GreenArena,
    ast_ids: &'a LocalAstIdMap,
    kinds: &'a CfgSyntaxKinds,
    virtual_exit: CfgNodeId,
    next_id: u32,
    edges: Vec<CfgEdge>,
    branch_edges: Vec<CfgBranchEdge>,
    node_to_local: BTreeMap<CfgNodeId, LocalNodeIndex>,
    /// 当前函数作用域内已注册的无条件 LIFO 清理节点（如顶层 `defer`）
    uncond_cleanups: Vec<CfgNodeId>,
    /// 当前活跃的 `finally` / `with` 块出口清理节点栈（供 `return` 路径串联）
    enclosing_cleanups: Vec<CfgNodeId>,
    /// 当前嵌套循环栈（供 `break`/`continue` 跳转）
    loop_stack: Vec<LoopCtx>,
}

impl<'a> CfgBuilder<'a> {
    fn alloc_node(&mut self, nid: Option<NodeId>) -> CfgNodeId {
        let cid = CfgNodeId(self.next_id);
        self.next_id += 1;
        if let Some(n) = nid
            && let Some(local) = self.ast_ids.local_of(n)
        {
            self.node_to_local.insert(cid, local);
        }
        cid
    }

    fn add_edge(&mut self, from: CfgNodeId, to: CfgNodeId, kind: CfgEdgeKind) {
        self.edges.push(CfgEdge { from, to, kind });
    }

    fn add_branch(&mut self, from: CfgNodeId, kind: CfgBranchKind, to: CfgNodeId) {
        self.branch_edges.push(CfgBranchEdge { from, kind, to });
    }

    fn child_nodes(&self, nid: NodeId) -> Vec<NodeId> {
        self.arena
            .node_slots(nid)
            .iter()
            .filter_map(|s| match s.decode() {
                DecodedSlot::LocalNode(c) => Some(NodeId(c)),
                _ => None,
            })
            .collect()
    }

    /// 将当前节点串联经过全部活跃的无条件清理（`enclosing_cleanups` + `uncond_cleanups` LIFO）到达 `virtual_exit`
    fn wire_to_exit(&mut self, from: CfgNodeId) {
        let mut cur = from;
        for i in (0..self.enclosing_cleanups.len()).rev() {
            let cl = self.enclosing_cleanups[i];
            self.edges.push(CfgEdge {
                from: cur,
                to: cl,
                kind: CfgEdgeKind::UnconditionalCleanup,
            });
            cur = cl;
        }
        for i in (0..self.uncond_cleanups.len()).rev() {
            let cl = self.uncond_cleanups[i];
            self.edges.push(CfgEdge {
                from: cur,
                to: cl,
                kind: CfgEdgeKind::UnconditionalCleanup,
            });
            cur = cl;
        }
        self.edges.push(CfgEdge {
            from: cur,
            to: self.virtual_exit,
            kind: CfgEdgeKind::Normal,
        });
    }

    /// 检查节点或其直接 Token 子槽是否包含目标 Token Kind
    fn first_token_kind(&self, nid: NodeId) -> Option<u16> {
        for s in self.arena.node_slots(nid) {
            if let DecodedSlot::LocalToken(tidx) = s.decode() {
                return Some(self.arena.tokens[tidx as usize].kind());
            }
        }
        None
    }

    /// 检测子树是否包含 `fallthrough` 语句（节点或 `BranchStmt` + `fallthrough` Token）
    fn subtree_has_kind(&self, root: NodeId, targets: &[u16]) -> bool {
        let mut stack = vec![root];
        while let Some(n) = stack.pop() {
            let nk = self.arena.nodes[n.0 as usize].kind;
            if targets.contains(&nk) {
                return true;
            }
            if !self.kinds.fallthrough_token_kinds.is_empty()
                && self.kinds.jump_kinds.contains(&nk)
                && self
                    .first_token_kind(n)
                    .is_some_and(|tk| self.kinds.fallthrough_token_kinds.contains(&tk))
            {
                return true;
            }
            for c in self.child_nodes(n) {
                stack.push(c);
            }
        }
        false
    }

    /// 展平语法生成的列表容器节点（`is_list()`），供 `switch`/`if`/`try` 直接发现 `case`/`elif`/`except`/`finally` 子句
    fn flat_clause_children(&self, nid: NodeId) -> Vec<NodeId> {
        let mut out = Vec::new();
        for ch in self.child_nodes(nid) {
            let hdr = self.arena.nodes[ch.0 as usize];
            if hdr.is_list() {
                for grand in self.child_nodes(ch) {
                    out.push(grand);
                }
            } else {
                out.push(ch);
            }
        }
        out
    }

    /// 递归构建结构化控制流；返回 `None` 表示该路径已终止（`return` / `break` / `continue` / 死循环）
    fn build_node(
        &mut self,
        nid: NodeId,
        cur: CfgNodeId,
        in_conditional: bool,
    ) -> Option<CfgNodeId> {
        let k = self.arena.nodes[nid.0 as usize].kind;

        // 1. Return 语句：经所有无条件清理直连 virtual_exit，终止后续直线流
        if self.kinds.return_kinds.contains(&k) {
            let cid = self.alloc_node(Some(nid));
            self.add_edge(cur, cid, CfgEdgeKind::Normal);
            if let Some(lp) = self.loop_stack.last_mut() {
                lp.saw_exit_jump = true;
            }
            self.wire_to_exit(cid);
            return None;
        }

        // 2. Break / Continue / Fallthrough 跳转（支持独立节点与 Go 统一 `BranchStmt`）
        let is_break = self.kinds.break_kinds.contains(&k)
            || (self.kinds.jump_kinds.contains(&k)
                && self
                    .first_token_kind(nid)
                    .is_some_and(|tk| self.kinds.break_token_kinds.contains(&tk)));
        let is_continue = self.kinds.continue_kinds.contains(&k)
            || (self.kinds.jump_kinds.contains(&k)
                && self
                    .first_token_kind(nid)
                    .is_some_and(|tk| self.kinds.continue_token_kinds.contains(&tk)));
        let is_fallthrough = self.kinds.fallthrough_kinds.contains(&k)
            || (self.kinds.jump_kinds.contains(&k)
                && self
                    .first_token_kind(nid)
                    .is_some_and(|tk| self.kinds.fallthrough_token_kinds.contains(&tk)));
        if is_break {
            let cid = self.alloc_node(Some(nid));
            self.add_edge(cur, cid, CfgEdgeKind::Normal);
            if let Some(lp) = self.loop_stack.last_mut() {
                lp.saw_exit_jump = true;
                let exit = lp.exit;
                self.add_edge(cid, exit, CfgEdgeKind::Normal);
            }
            return None;
        }
        if is_continue {
            let cid = self.alloc_node(Some(nid));
            self.add_edge(cur, cid, CfgEdgeKind::Normal);
            if let Some(lp) = self.loop_stack.last() {
                let hdr = lp.header;
                self.add_edge(cid, hdr, CfgEdgeKind::Normal);
                self.add_branch(cid, CfgBranchKind::LoopBack, hdr);
            }
            return None;
        }
        if is_fallthrough {
            let cid = self.alloc_node(Some(nid));
            self.add_edge(cur, cid, CfgEdgeKind::Normal);
            return Some(cid);
        }

        // 3. Defer 等声明式清理（区分顶层无条件 UnconditionalCleanup 与条件分支内 ConditionalCleanup）
        if self.kinds.unconditional_cleanup_kinds.contains(&k)
            || self.kinds.conditional_cleanup_kinds.contains(&k)
        {
            let cid = self.alloc_node(Some(nid));
            let is_cond = self.kinds.conditional_cleanup_kinds.contains(&k) || in_conditional;
            if is_cond {
                self.add_edge(cur, cid, CfgEdgeKind::ConditionalCleanup);
                // 条件清理节点不进入 uncond_cleanups，也不连向必达出口；仅保留继续流出的路径
                return Some(cur);
            } else {
                // 顶层无条件 defer：记录注册点并挂入 LIFO 清理栈（正常返回与隐式落出均经过它）
                let registration = self.alloc_node(None);
                self.add_edge(cur, registration, CfgEdgeKind::Normal);
                self.uncond_cleanups.push(cid);
                return Some(registration);
            }
        }

        // 4. Python `with` 等词法作用域清理（正常退出与异常展开均必经 `__exit__`）
        if self.kinds.scoped_cleanup_kinds.contains(&k) {
            let enter_id = self.alloc_node(None);
            let exit_cleanup = self.alloc_node(Some(nid));
            self.add_edge(cur, enter_id, CfgEdgeKind::Normal);
            self.enclosing_cleanups.push(exit_cleanup);
            let mut body_cur = Some(enter_id);
            for child in self.child_nodes(nid) {
                if let Some(c) = body_cur {
                    body_cur = self.build_node(child, c, in_conditional);
                }
            }
            self.enclosing_cleanups.pop();
            // 异常展开边直接指向 `__exit__` 清理节点
            self.add_edge(enter_id, exit_cleanup, CfgEdgeKind::Exceptional);
            if let Some(end) = body_cur {
                self.add_edge(end, exit_cleanup, CfgEdgeKind::UnconditionalCleanup);
                return Some(exit_cleanup);
            }
            // 即便体部全部 return，exit_cleanup 已由 wire_to_exit 接入 virtual_exit
            return None;
        }

        // 5. Python `try / except / else / finally` 异常处理结构
        if self.kinds.exception_kinds.contains(&k) {
            let try_entry = self.alloc_node(Some(nid));
            self.add_edge(cur, try_entry, CfgEdgeKind::Normal);

            let children = self.flat_clause_children(nid);
            let mut try_children = Vec::new();
            let mut except_children = Vec::new();
            let mut else_children = Vec::new();
            let mut finally_children = Vec::new();
            for ch in children {
                let ck = self.arena.nodes[ch.0 as usize].kind;
                if self.kinds.finally_kinds.contains(&ck) {
                    finally_children.push(ch);
                } else if self.kinds.except_kinds.contains(&ck) {
                    except_children.push(ch);
                } else if self.kinds.else_kinds.contains(&ck) {
                    else_children.push(ch);
                } else {
                    try_children.push(ch);
                }
            }

            let finally_node = if !finally_children.is_empty() {
                let fn_id = self.alloc_node(Some(finally_children[0]));
                self.enclosing_cleanups.push(fn_id);
                Some(fn_id)
            } else {
                None
            };

            let mut try_end = Some(try_entry);
            for tc in try_children {
                if let Some(c) = try_end {
                    try_end = self.build_node(tc, c, true);
                }
            }

            // `else` 仅在 try 正常无异常完成时执行
            let mut normal_end = try_end;
            for ec in else_children {
                if let Some(c) = normal_end {
                    normal_end = self.build_node(ec, c, true);
                }
            }

            // `except` 处理器由 try_entry 经 Exceptional 边进入
            let mut handler_ends = Vec::new();
            for hc in except_children {
                let h_entry = self.alloc_node(Some(hc));
                self.add_edge(try_entry, h_entry, CfgEdgeKind::Exceptional);
                if let Some(he) = self.build_children(hc, h_entry, true) {
                    handler_ends.push(he);
                }
            }

            if let Some(fn_id) = finally_node {
                self.enclosing_cleanups.pop();
                if let Some(ne) = normal_end {
                    self.add_edge(ne, fn_id, CfgEdgeKind::UnconditionalCleanup);
                }
                for he in handler_ends {
                    self.add_edge(he, fn_id, CfgEdgeKind::UnconditionalCleanup);
                }
                // 未被捕获的异常也会经 Exceptional 边进入 finally
                self.add_edge(try_entry, fn_id, CfgEdgeKind::Exceptional);
                let mut f_cur = Some(fn_id);
                for fc in finally_children {
                    if let Some(c) = f_cur {
                        f_cur = self.build_children(fc, c, in_conditional);
                    }
                }
                return f_cur;
            }

            let merge = self.alloc_node(None);
            let mut any_reach = false;
            if let Some(ne) = normal_end {
                self.add_edge(ne, merge, CfgEdgeKind::Normal);
                any_reach = true;
            }
            for he in handler_ends {
                self.add_edge(he, merge, CfgEdgeKind::Normal);
                any_reach = true;
            }
            return if any_reach { Some(merge) } else { None };
        }

        // 6. 分支结构（`if`/`elif`/`else` 与 `switch`/`match` 含 Go `fallthrough`）
        if self.kinds.branch_kinds.contains(&k) {
            let cond_id = self.alloc_node(Some(nid));
            self.add_edge(cur, cond_id, CfgEdgeKind::Normal);
            let children = self.flat_clause_children(nid);

            // 检查是否为 `switch`/`match` 多 case 结构
            let case_nodes: Vec<NodeId> = children
                .iter()
                .copied()
                .filter(|&ch| {
                    self.kinds
                        .case_kinds
                        .contains(&self.arena.nodes[ch.0 as usize].kind)
                })
                .collect();
            if !case_nodes.is_empty() {
                let merge = self.alloc_node(None);
                let mut any_reach = false;
                let mut case_entries = Vec::with_capacity(case_nodes.len());
                for &cn in &case_nodes {
                    let ce = self.alloc_node(Some(cn));
                    self.add_edge(cond_id, ce, CfgEdgeKind::Normal);
                    self.add_branch(cond_id, CfgBranchKind::True, ce);
                    case_entries.push(ce);
                }
                for (idx, &cn) in case_nodes.iter().enumerate() {
                    let ce = case_entries[idx];
                    let has_ft = self.subtree_has_kind(cn, &self.kinds.fallthrough_kinds);
                    if let Some(end) = self.build_children(cn, ce, true) {
                        if has_ft && idx + 1 < case_entries.len() {
                            let next_case = case_entries[idx + 1];
                            self.add_edge(end, next_case, CfgEdgeKind::Normal);
                            self.add_branch(end, CfgBranchKind::Fallthrough, next_case);
                        } else {
                            self.add_edge(end, merge, CfgEdgeKind::Normal);
                            any_reach = true;
                        }
                    }
                }
                if !case_nodes.iter().any(|&n| {
                    self.first_token_kind(n)
                        .is_some_and(|t| self.kinds.default_token_kinds.contains(&t))
                }) {
                    self.add_edge(cond_id, merge, CfgEdgeKind::Normal);
                    self.add_branch(cond_id, CfgBranchKind::Default, merge);
                    any_reach = true;
                }
                return any_reach.then_some(merge);
            }

            // `if` / `elif` / `else` 结构
            let mut then_nodes = Vec::new();
            let mut else_nodes = Vec::new();
            for ch in children {
                let ck = self.arena.nodes[ch.0 as usize].kind;
                if self.kinds.else_kinds.contains(&ck)
                    || self
                        .first_token_kind(ch)
                        .is_some_and(|t| self.kinds.else_token_kinds.contains(&t))
                {
                    else_nodes.push(ch);
                } else {
                    then_nodes.push(ch);
                }
            }

            let merge = self.alloc_node(None);
            let mut any_reach = false;

            // True 分支
            let true_entry = self.alloc_node(None);
            self.add_edge(cond_id, true_entry, CfgEdgeKind::Normal);
            self.add_branch(cond_id, CfgBranchKind::True, true_entry);
            let mut t_cur = Some(true_entry);
            for tn in then_nodes {
                if let Some(c) = t_cur {
                    t_cur = self.build_node(tn, c, true);
                }
            }
            if let Some(te) = t_cur {
                self.add_edge(te, merge, CfgEdgeKind::Normal);
                any_reach = true;
            }

            // False 分支（有 else/elif 则遍历，无 else 则直接短路至 merge）
            if else_nodes.is_empty() {
                self.add_edge(cond_id, merge, CfgEdgeKind::Normal);
                self.add_branch(cond_id, CfgBranchKind::False, merge);
                any_reach = true;
            } else {
                let false_entry = self.alloc_node(None);
                self.add_edge(cond_id, false_entry, CfgEdgeKind::Normal);
                self.add_branch(cond_id, CfgBranchKind::False, false_entry);
                let mut f_cur = Some(false_entry);
                for en in else_nodes {
                    if let Some(c) = f_cur {
                        f_cur = self.build_node(en, c, true);
                    }
                }
                if let Some(fe) = f_cur {
                    self.add_edge(fe, merge, CfgEdgeKind::Normal);
                    any_reach = true;
                }
            }

            return if any_reach { Some(merge) } else { None };
        }

        // 7. 循环结构（`for` / `while`，支持死循环排除出 post-dom）
        if self.kinds.loop_kinds.contains(&k) {
            let header = self.alloc_node(Some(nid));
            let loop_exit = self.alloc_node(None);
            self.add_edge(cur, header, CfgEdgeKind::Normal);

            let children = self.child_nodes(nid);
            // 仅含单个 Block 子节点（无条件表达式，如 Go `for { ... }`）视为潜在无限循环
            let is_unconditional_loop = children.len() == 1
                && self
                    .kinds
                    .block_kinds
                    .contains(&self.arena.nodes[children[0].0 as usize].kind);

            self.loop_stack.push(LoopCtx {
                header,
                exit: loop_exit,
                saw_exit_jump: false,
            });

            let mut body_cur = Some(header);
            for ch in children {
                if let Some(c) = body_cur {
                    body_cur = self.build_node(ch, c, true);
                }
            }
            if let Some(be) = body_cur {
                self.add_edge(be, header, CfgEdgeKind::Normal);
                self.add_branch(be, CfgBranchKind::LoopBack, header);
            }

            let lp = self.loop_stack.pop().unwrap();
            if !is_unconditional_loop {
                self.add_edge(header, loop_exit, CfgEdgeKind::Normal);
                self.add_branch(header, CfgBranchKind::False, loop_exit);
                return Some(loop_exit);
            }
            // 无条件死循环：仅当体内存在 `break` 跳出时 `loop_exit` 才可达；否则不连向 `virtual_exit`
            return if lp.saw_exit_jump && self.edges.iter().any(|e| e.to == loop_exit) {
                Some(loop_exit)
            } else {
                None
            };
        }

        // 8. 普通语句/调用节点：独立成 CFG 节点并继续遍历子节点
        if self.kinds.stmt_kinds.contains(&k) {
            let cid = self.alloc_node(Some(nid));
            self.add_edge(cur, cid, CfgEdgeKind::Normal);
            return self.build_children(nid, cid, in_conditional);
        }

        // 9. Block 或容器节点（如 List/Suite）：顺序遍历子节点并在 return/break 后早停
        self.build_children(nid, cur, in_conditional)
    }

    fn build_children(
        &mut self,
        nid: NodeId,
        mut cur: CfgNodeId,
        in_conditional: bool,
    ) -> Option<CfgNodeId> {
        for ch in self.child_nodes(nid) {
            match self.build_node(ch, cur, in_conditional) {
                Some(next) => cur = next,
                None => return None,
            }
        }
        Some(cur)
    }
}

impl BodyCfg {
    pub fn build(
        boundary_id: BoundaryId,
        node_count: usize,
        entry: CfgNodeId,
        virtual_exit: CfgNodeId,
        edges: Vec<CfgEdge>,
    ) -> Self {
        Self::build_with_meta(
            boundary_id,
            node_count,
            entry,
            virtual_exit,
            edges,
            Vec::new(),
            BTreeMap::new(),
        )
    }

    pub fn build_with_meta(
        boundary_id: BoundaryId,
        node_count: usize,
        entry: CfgNodeId,
        virtual_exit: CfgNodeId,
        edges: Vec<CfgEdge>,
        branch_edges: Vec<CfgBranchEdge>,
        node_to_local: BTreeMap<CfgNodeId, LocalNodeIndex>,
    ) -> Self {
        let mut fwd_all: Vec<Vec<usize>> = vec![Vec::new(); node_count];
        let mut rev_pdom: Vec<Vec<usize>> = vec![Vec::new(); node_count];
        let mut rev_normal_pdom: Vec<Vec<usize>> = vec![Vec::new(); node_count];

        for e in &edges {
            let f = e.from.0 as usize;
            let t = e.to.0 as usize;
            if f >= node_count || t >= node_count {
                continue;
            }
            fwd_all[f].push(t);
            if e.kind != CfgEdgeKind::ConditionalCleanup {
                rev_pdom[t].push(f);
            }
            if matches!(
                e.kind,
                CfgEdgeKind::Normal | CfgEdgeKind::UnconditionalCleanup
            ) {
                rev_normal_pdom[t].push(f);
            }
        }

        let dom_intervals = compute_dom_euler_chk(entry.0 as usize, &fwd_all);
        let pdom_intervals = compute_dom_euler_chk(virtual_exit.0 as usize, &rev_pdom);
        let normal_pdom_intervals =
            compute_dom_euler_chk(virtual_exit.0 as usize, &rev_normal_pdom);

        Self {
            boundary_id,
            entry,
            virtual_exit,
            node_count,
            edges,
            branch_edges,
            node_to_local,
            dom_intervals,
            pdom_intervals,
            normal_pdom_intervals,
        }
    }

    /// 从无损绿树按 L3 控制流与清理语义递归构建结构化块内轻量 CFG（规格 04 §1.1 & 05 §2.4）
    pub fn build_from_green(
        boundary_id: BoundaryId,
        subtree: &GreenSubtree,
        ast_ids: &LocalAstIdMap,
        kinds: &CfgSyntaxKinds,
    ) -> Self {
        let entry = CfgNodeId(0);
        let virtual_exit = CfgNodeId(1);
        let mut builder = CfgBuilder {
            arena: &subtree.arena,
            ast_ids,
            kinds,
            virtual_exit,
            next_id: 2,
            edges: Vec::new(),
            branch_edges: Vec::new(),
            node_to_local: BTreeMap::new(),
            uncond_cleanups: Vec::new(),
            enclosing_cleanups: Vec::new(),
            loop_stack: Vec::new(),
        };

        if let Some(fallthrough_end) = builder.build_node(subtree.node, entry, false) {
            // 隐式函数落出出口同样必须穿过全部顶层无条件清理（LIFO defer）到达 virtual_exit
            builder.wire_to_exit(fallthrough_end);
        }

        Self::build_with_meta(
            boundary_id,
            builder.next_id as usize,
            entry,
            virtual_exit,
            builder.edges,
            builder.branch_edges,
            builder.node_to_local,
        )
    }

    #[inline]
    pub fn dominates(&self, a: CfgNodeId, b: CfgNodeId) -> bool {
        match (self.dom_intervals.get(&a), self.dom_intervals.get(&b)) {
            (Some(&ia), Some(&ib)) => ia.contains(ib),
            _ => false,
        }
    }

    #[inline]
    pub fn post_dominates(&self, a: CfgNodeId, b: CfgNodeId) -> bool {
        match (self.pdom_intervals.get(&a), self.pdom_intervals.get(&b)) {
            (Some(&ia), Some(&ib)) => ia.contains(ib),
            _ => false,
        }
    }

    #[inline]
    pub fn normal_post_dominates(&self, a: CfgNodeId, b: CfgNodeId) -> bool {
        match (
            self.normal_pdom_intervals.get(&a),
            self.normal_pdom_intervals.get(&b),
        ) {
            (Some(&ia), Some(&ib)) => ia.contains(ib),
            _ => false,
        }
    }
}

/// 严格 O(N) 内存 Cooper-Harvey-Kennedy 直接支配树与单次 DFS Euler 序区间投影
fn compute_dom_euler_chk(root: usize, adj: &[Vec<usize>]) -> BTreeMap<CfgNodeId, EulerInterval> {
    let n = adj.len();
    if root >= n {
        return BTreeMap::new();
    }

    // 1. 迭代 DFS 计算后序并反转得到 RPO（自然排除从 root 不可达的死循环节点）
    let mut visited = vec![false; n];
    let mut postorder = Vec::with_capacity(n);
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut stack: Vec<(usize, usize)> = vec![(root, 0)];
    visited[root] = true;

    while let Some((u, next_i)) = stack.pop() {
        if next_i < adj[u].len() {
            stack.push((u, next_i + 1));
            let v = adj[u][next_i];
            if v < n {
                preds[v].push(u);
                if !visited[v] {
                    visited[v] = true;
                    stack.push((v, 0));
                }
            }
        } else {
            postorder.push(u);
        }
    }

    let mut rpo = postorder;
    rpo.reverse();
    let mut rpo_idx = vec![usize::MAX; n];
    for (pos, &u) in rpo.iter().enumerate() {
        rpo_idx[u] = pos;
    }

    // 2. Cooper-Harvey-Kennedy 迭代直接支配者数组 idom[0..n]（严格 O(N) 内存）
    let mut idom = vec![usize::MAX; n];
    idom[root] = root;

    let intersect = |mut b1: usize, mut b2: usize, idom: &[usize], rpo_idx: &[usize]| -> usize {
        while b1 != b2 {
            while rpo_idx[b1] > rpo_idx[b2] {
                b1 = idom[b1];
            }
            while rpo_idx[b2] > rpo_idx[b1] {
                b2 = idom[b2];
            }
        }
        b1
    };

    let mut changed = true;
    while changed {
        changed = false;
        for &b in rpo.iter().skip(1) {
            let mut new_idom = usize::MAX;
            for &p in &preds[b] {
                if idom[p] != usize::MAX {
                    if new_idom == usize::MAX {
                        new_idom = p;
                    } else {
                        new_idom = intersect(p, new_idom, &idom, &rpo_idx);
                    }
                }
            }
            if new_idom != usize::MAX && idom[b] != new_idom {
                idom[b] = new_idom;
                changed = true;
            }
        }
    }

    // 3. 构建支配树并执行单次 O(N) DFS 投影 Euler 序进出区间
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); n];
    for &u in rpo.iter().skip(1) {
        let p = idom[u];
        if p != usize::MAX && p != u {
            children[p].push(u);
        }
    }

    let mut intervals = BTreeMap::new();
    let mut timer = 0u32;
    let mut tins = vec![0u32; n];
    let mut dfs: Vec<(usize, bool)> = vec![(root, false)];
    while let Some((u, exiting)) = dfs.pop() {
        if exiting {
            intervals.insert(
                CfgNodeId(u as u32),
                EulerInterval {
                    tin: tins[u],
                    tout: timer,
                },
            );
        } else {
            tins[u] = timer;
            timer += 1;
            dfs.push((u, true));
            for &c in children[u].iter().rev() {
                dfs.push((c, false));
            }
        }
    }
    intervals
}

#[cfg(test)]
mod tests {
    use super::*;
    use lignin_syntax::{HostRuntime, TreeSink, TreeSinkConfig};

    #[test]
    fn cfg_dominance_and_infinite_loop_excluded_from_pdom() {
        let cfg = BodyCfg::build(
            BoundaryId::ROOT,
            5,
            CfgNodeId(0),
            CfgNodeId(4),
            vec![
                CfgEdge {
                    from: CfgNodeId(0),
                    to: CfgNodeId(1),
                    kind: CfgEdgeKind::Normal,
                },
                CfgEdge {
                    from: CfgNodeId(1),
                    to: CfgNodeId(2),
                    kind: CfgEdgeKind::Normal,
                },
                CfgEdge {
                    from: CfgNodeId(2),
                    to: CfgNodeId(2),
                    kind: CfgEdgeKind::Normal,
                },
                CfgEdge {
                    from: CfgNodeId(1),
                    to: CfgNodeId(3),
                    kind: CfgEdgeKind::UnconditionalCleanup,
                },
                CfgEdge {
                    from: CfgNodeId(3),
                    to: CfgNodeId(4),
                    kind: CfgEdgeKind::Normal,
                },
            ],
        );
        assert!(cfg.dominates(CfgNodeId(0), CfgNodeId(3)));
        assert!(cfg.dominates(CfgNodeId(1), CfgNodeId(2)));
        assert!(cfg.post_dominates(CfgNodeId(3), CfgNodeId(1)));
        // 死循环节点 2 无法到达 virtual_exit，不出现在 pdom_intervals
        assert!(!cfg.pdom_intervals.contains_key(&CfgNodeId(2)));
    }

    #[test]
    fn chk_dominator_handles_600_stmt_function_linearly() {
        let n = 602usize;
        let mut edges = Vec::with_capacity(n + 20);
        for i in 0..600u32 {
            edges.push(CfgEdge {
                from: CfgNodeId(i),
                to: CfgNodeId(i + 1),
                kind: CfgEdgeKind::Normal,
            });
            if i % 30 == 0 && i + 2 < 600 {
                edges.push(CfgEdge {
                    from: CfgNodeId(i),
                    to: CfgNodeId(i + 2),
                    kind: CfgEdgeKind::Normal,
                });
            }
        }
        edges.push(CfgEdge {
            from: CfgNodeId(600),
            to: CfgNodeId(601),
            kind: CfgEdgeKind::Normal,
        });
        let cfg = BodyCfg::build(BoundaryId::ROOT, n, CfgNodeId(0), CfgNodeId(601), edges);
        assert!(cfg.dominates(CfgNodeId(0), CfgNodeId(599)));
        assert!(cfg.post_dominates(CfgNodeId(601), CfgNodeId(0)));
        assert_eq!(cfg.dom_intervals.len(), n);
    }

    #[test]
    fn build_from_green_structural_defer_branch_fallthrough_and_infinite_loop() {
        // Block { alloc(30); if(10) { defer(20); return(15); } defer(20); }
        // 1) if 内 defer 是 ConditionalCleanup，不后支配 alloc(30)
        // 2) if 后面的顶层 defer 也不后支配 alloc(30)，因为 if 分支内存在早期 return！
        let mut rt = HostRuntime::new();
        rt.start_node(1, false, 0); // Block
        rt.start_node(30, false, 0); // alloc stmt
        rt.finish_node();
        rt.start_node(10, false, 0); // Branch (if)
        rt.start_node(20, false, 0); // Conditional defer inside if
        rt.finish_node();
        rt.start_node(15, false, 0); // Early return inside if
        rt.finish_node();
        rt.finish_node();
        rt.start_node(20, false, 0); // Top-level unconditional defer after early return
        rt.finish_node();
        rt.finish_node();

        let out = TreeSink::build("", &rt.events, TreeSinkConfig::simple(|_| None));
        let kinds = CfgSyntaxKinds {
            block_kinds: vec![1],
            branch_kinds: vec![10],
            return_kinds: vec![15],
            unconditional_cleanup_kinds: vec![20],
            stmt_kinds: vec![30],
            ..Default::default()
        };
        let cfg = BodyCfg::build_from_green(BoundaryId::ROOT, &out.subtree, &out.ast_ids, &kinds);
        assert!(
            cfg.edges
                .iter()
                .any(|e| e.kind == CfgEdgeKind::UnconditionalCleanup)
        );
        assert!(
            cfg.edges
                .iter()
                .any(|e| e.kind == CfgEdgeKind::ConditionalCleanup)
        );
        // 找出 alloc 节点与顶层 defer 节点，验证顶层 defer 不后支配 alloc（因早期 return 绕过它）
        let alloc_cid = CfgNodeId(2);
        let top_defer_cid = cfg
            .edges
            .iter()
            .find(|e| e.kind == CfgEdgeKind::UnconditionalCleanup)
            .unwrap()
            .to;
        assert!(
            !cfg.post_dominates(top_defer_cid, alloc_cid),
            "defer after early-return branch must NOT post-dominate alloc"
        );
    }

    #[test]
    fn build_from_green_switch_fallthrough_and_infinite_loop() {
        // Block { switch(10) { case(40) { fallthrough(41); } case(40) { stmt(30); } }; for(12) { Block(1) { stmt(30); } } }
        let mut rt = HostRuntime::new();
        rt.start_node(1, false, 0); // Block
        rt.start_node(10, false, 0); // switch
        rt.start_node(40, false, 0); // case 1
        rt.start_node(41, false, 0); // fallthrough
        rt.finish_node();
        rt.finish_node();
        rt.start_node(40, false, 0); // case 2
        rt.start_node(30, false, 0); // stmt
        rt.finish_node();
        rt.finish_node();
        rt.finish_node();
        rt.start_node(12, false, 0); // infinite loop: for { stmt }
        rt.start_node(1, false, 0); // Block
        rt.start_node(30, false, 0); // stmt
        rt.finish_node();
        rt.finish_node();
        rt.finish_node();
        rt.finish_node();

        let out = TreeSink::build("", &rt.events, TreeSinkConfig::simple(|_| None));
        let kinds = CfgSyntaxKinds {
            block_kinds: vec![1],
            branch_kinds: vec![10],
            loop_kinds: vec![12],
            stmt_kinds: vec![30],
            case_kinds: vec![40],
            fallthrough_kinds: vec![41],
            ..Default::default()
        };
        let cfg = BodyCfg::build_from_green(BoundaryId::ROOT, &out.subtree, &out.ast_ids, &kinds);
        assert!(
            cfg.branch_edges
                .iter()
                .any(|b| b.kind == CfgBranchKind::Fallthrough),
            "switch case with fallthrough must emit Fallthrough branch edge"
        );
        // 无限循环头节点不可达 virtual_exit，不应出现在 pdom_intervals
        let loop_hdr = cfg
            .branch_edges
            .iter()
            .find(|b| b.kind == CfgBranchKind::LoopBack)
            .unwrap()
            .to;
        assert!(
            !cfg.pdom_intervals.contains_key(&loop_hdr),
            "infinite loop without break must be excluded from post-dominator tree"
        );
    }
}
