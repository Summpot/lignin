# 05 - S 表达式 Datalog 查询引擎与无损重写原语（End-State Spec）

**核心定位**：Lignin 的查询与重构层（LigninQL / `.ligq`）采用**内核与表面语法解耦**设计——底层是运行时可动态加载的混合增量 Semi-Naive Datalog 引擎，表面采用统一的**全 S 表达式语言**，将局部树模式、跨文件流敏感数据流分析与基于 Overlay `GreenArena` 的无损代码重写融为一体。

---

## 1. 表面语法与脱糖编译（S-Expression → Core Datalog IR）

LigninQL 支持五类顶层表单：
* `(import ...)`：导入标准分析规则库或自定义规则包。
* `(rule (<head>) <body...>)`：声明式逻辑推导规则，支持递归与分层否定。
* `(query <body...> (emit-diagnostic ...))`：只读分析查询与诊断输出。
* `(rewrite <name> (when <body...>) (<action...>))`：无损代码重构变换规则。
* `(pipeline <step...>)`：显式多阶段重写编排（支持可选有界 `(fixpoint :max N ...)`）。

### 1.1 `(match ...)` 到 Core Datalog IR 的确定性脱糖规则

| S 表达式模式语法 | 脱糖后的 Core Datalog 关系原子 |
| ------ | ------ |
| `(CallExpr callee: ?c args: ?a)` | `u_call_expr(?n) ∧ u_slot(?n, "callee", ?c) ∧ u_slot(?n, "args", ?a)`（Universal Trait 跨语言匹配） |
| `(py::Decorator ...)`（语言特有节点） | `node_kind(?n, PY_DECORATOR) ∧ slot(?n, SLOT_IDX, ...)`（编译期映射 03 定长槽位常量下标） |
| `args: (?a ?b)`（精确长度列表） | `list_len(?list, 2) ∧ list_elem(?list, 0, ?a) ∧ list_elem(?list, 1, ?b)` |
| `args: (... ?x ...)`（任意位置包含） | `list_elem(?list, _idx, ?x)` |
| `args: (?x @index ?i)`（下标绑定） | `list_elem(?list, ?i, ?x)`（用于跨函数实参/形参按位对齐） |
| `(MemberAccess member: "query")` | `u_slot(?m, "member", ?tok) ∧ token_text(?tok, "query")` |

### 1.2 残缺语法节点默认安全守卫

* **默认安全过滤**：常规 `(match ...)` 与 `(rewrite ...)` 在脱糖时默认附加 `not is_incomplete(?n)`，过滤含 `MissingRequired` 槽位或 `Bogus` 包裹的残缺节点，防止脏 AST 污染递归推导或损坏半成品源码。
* **显式开启开关**：编写语法/Linter 诊断规则时，可通过 `(include-incomplete)` 关闭默认过滤，或直接查询 `(incomplete ?node)` / `(syntax-error ?node ?code)`。

---

## 2. 按需事实表投影（Demand-Driven EDB）与 03/04 对接

### 2.1 紧凑定宽值编码与会话无关/会话内双层 AST 身份分离

* **Salsa Layer 4 与磁盘缓存层（会话无关）**：`boundary_edb_facts(block, pred_key)` 不含会话私有的 `BoundaryInternId`——块内节点存 32 位 `LocalNodeIndex(u32)`，跨块/跨文件引用存 128 位 `CanonicalAstId`（落盘转为 `SerializedAstId`）。
* **Datalog 会话内（64 位定宽列存）**：`DatalogBridge` 在推送变更切片时按会话私有 `BoundaryInternTable` 将块内与跨块节点引用打包为 64 位 `SessionAstId(u64)`：

```rust
/// Datalog 会话内压缩的 64 位节点键（零哈希碰撞、O(1) 双向反查）
/// 位布局：[ 高 32 位: BoundaryInternId(u32) | 低 32 位: LocalNodeIndex(u32) ]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SessionAstId(pub u64);

impl SessionAstId {
    #[inline]
    pub const fn pack(boundary: BoundaryInternId, local: LocalNodeIndex) -> Self {
        Self(((boundary.0 as u64) << 32) | (local.0 as u64))
    }

    #[inline]
    pub const fn boundary_intern(self) -> BoundaryInternId {
        BoundaryInternId((self.0 >> 32) as u32)
    }

    #[inline]
    pub const fn local_index(self) -> LocalNodeIndex {
        LocalNodeIndex(self.0 as u32)
    }
}
```

Datalog 内核元组成员均为定宽无符号整数：
* **`SessionAstId(u64)`**：高 32 位为会话私有 `BoundaryInternId(u32)`，低 32 位为 `LocalNodeIndex(u32)`。因 `(FileId, BoundaryId)` 由路径锚定哈希确定，编辑文件头部或 Warm 驱逐重载后未变函数的 `BoundaryInternId` 在会话期内保持不变；输出诊断与 `RewritePlan` 时由 Bridge 还原为 128 位 `CanonicalAstId`。
* **`SymbolId(u32)`**：全局单调驻留字符串 ID。
* **`TypeTermId(u32)`**：04 结构化 `TypeTerm` 的驻留句柄（附缓存的 `TypeTermDigest128`），配套解构谓词：`type_nominal(tid, decl_id)`、`type_arg(tid, idx, arg_tid)`、`type_wrapper(tid, kind, inner_tid)`、`type_union_member(tid, elem_tid)`。

### 2.2 按需懒投影机制

1. 查询编译时，规划器静态提取活跃规则集实际引用的 EDB 谓词集合（以跨进程稳定的 `CanonicalPredicateKey` 标识）。
2. 按 `@boundary` 粒度经 Salsa 惰性遍历 `GreenArena::nodes/slots` 连续数组，仅产出命中谓词的会话无关事实切片（落盘为 `FileFactSlicePack` 块级索引，多会话共享）。

### 2.3 双向打通 04 语义层（预裁剪成员表 + 原子化流 + 确定性 Functor）

* 04 专用 Rust 求解器投影 `resolves_to`、`entity_kind`、`local_type_of`、`unresolved_member_access(node, recv_expr, member_name)` 及经继承/嵌入遮蔽偏序预裁决的扁平表 **`effective_type_member(type_decl, member_name, decl_id, status)`**。
* 标准规则库沿调用边将已通过 `type_union_member` 拆包的原子 `TypeTermId` 传播至形参，以多行原子事实 **`flow_type_of(expr, atomic_tid)`** 表达联合类型集合（不在递归 SCC 内部聚合构造 `TypeTerm::Union`）；对 `unresolved_member_access` 单调 Join `effective_type_member` 产出 `flow_resolves_to(node, target_method_decl)`，并通过两个对称纯函数 External Functor 穿透泛型字段与调用：
  * **`subst_member_type(member_decl, recv_tid)`**：穿透泛型结构体/类字段与 `@property` 读取（如 Go `node.Val`、Python `box.value`）；
  * **`subst_call_return_type(callable_tid, recv_tid, explicit_type_args_id, call_node)`**：穿透链式方法调用与自由泛型函数调用（支持显式类型实参与无显式类型实参的单层结构匹配推导）。
* **防组合爆炸护栏与跨运行确定性协议**：
  * 两类 Functor 共享 `MAX_FUNCTOR_TYPE_DEPTH = 8`、`MAX_TYPE_TERM_NODES = 64`、**构造器重入拓宽**（`ancestor_decls` 遇重复 `type_decl` 时将内层泛型实参拓宽为 `Dynamic`）与单次 SCC 求值新生成预算 **`MAX_FUNCTOR_NEW_TERMS_PER_SCC_EVAL = 50_000`**（每次 SCC 求值重置）。
  * **跨运行确定性规范序求值**：Semi-Naive 每轮迭代中，调用 `subst_member_type` / `subst_call_return_type` 的 Delta 元组在执行前，**不得直接按进程内瞬态 `SessionAstId` 或并发分配的 `TypeTermId` 排序**，必须按跨运行确定性键 `((CanonicalUnitKey, BoundaryId, LocalNodeIndex), TypeTermDigest128, ...)` 严格升序排序。由此保证即便触及 `MAX_FUNCTOR_NEW_TERMS_PER_SCC_EVAL = 50_000` 熔断上限，跨线程与跨进程产出的截断集合仍 100% 字节级一致，并记发 `Diagnostic::TypeFlowBudgetExceeded`。
  * **熔断状态完整重算协议**：每个递归 SCC 维护状态位 `was_budget_exceeded: bool`。只要该 SCC 上次求值曾触发预算熔断，后续收到**任意增量 Delta（无论是 `+Added` 还是 `-Removed`）**均直接跳过增量局部修补，基于当前存活 EDB 执行一次干净的局部 Semi-Naive 重算（预算归零），确保多态递归坏边删除或新边加入后的结果与冷启动 100% 等价。

### 2.4 按需块内轻量 CFG 与 May-Leak 可达性资源分析

基于 04 §1.1 的 **L3 控制流与资源清理 Traits**（`Block`、`Branch(falls_through)`、`Loop`、`ReturnLike`、`Jump`、`CleanupScope(is_unconditional_in_scope)`、`ExceptionEdge`），按 `@boundary` 粒度惰性构建轻量块内控制流图（仅当活跃规则引用 `cfg_*` 谓词时触发 Salsa `boundary_cfg(boundary)`）：

* **`cfg_entry(boundary_id, node_id)` / `cfg_exit(boundary_id, node_id)`**：块级控制流入口与虚拟汇聚出口 `VIRTUAL_EXIT`（覆盖正常与异常出口）。
* **`cfg_succ(from_node, to_node, edge_kind)`**：控制流后继边，`edge_kind` 取值 `Normal | Exceptional | UnconditionalCleanup | ConditionalCleanup`。仅 `CleanupScope::is_unconditional_in_scope() == true` 的清理节点建立 `UnconditionalCleanup` 边；分支/循环内的 Go 条件 `defer` 标注为 `ConditionalCleanup`。
* **`cfg_branch(branch_node, edge_kind, target_node)`**：带真/假/默认/循环回边/fallthrough 标签的分支边。
* **`cfg_dom_interval(node, tin, tout)` / `cfg_pdom_interval(node, ptin, ptout)` / `cfg_normal_pdom_interval(node, nptin, nptout)`**：
  * 由 Rust 构建支配树与后向支配树后执行单次 $O(N)$ DFS，每节点仅投影 1 条 Euler 序进出时间戳元组（避免 $O(N^2)$ 支配闭包物化）；表面谓词 `(cfg-dominates ?a ?b)` 与 `(cfg-post-dominates ?a ?b)` 脱糖为同块 $O(1)$ 区间判定。
  * **`cfg_pdom_interval` 适用于通用的单点必经性校验与控制流强更新优化**（基于 `Normal | Exceptional | UnconditionalCleanup` 计算，排除 `ConditionalCleanup`；`cfg_normal_pdom_interval` 仅含 `Normal | UnconditionalCleanup`；无法到达 `VIRTUAL_EXIT` 的死循环 `for {}` 或必 panic 分支节点不生成后向支配行）。
* **资源泄漏分析采用基于 `cfg_succ` 的可达性模型（May-Leak Reachability）**，而非单点 `(cfg-post-dominates ?cleanup ?acquire)`——从而天然兼容 Go `f, err := os.Open(...); if err != nil { return err }; defer f.Close()`、多分支分别调用 `f.Close()` 以及 `return f` 资源所有权转移等真实惯用法：

```lisp
;; 沿正常/异常/必经清理边（显式排除 ConditionalCleanup）传播活跃未释放资源
(rule (live_res ?res ?next)
  (acquire_ok ?res ?acquire_node)            ;; 排除 err != nil 等获取失败分支
  (cfg_succ ?acquire_node ?next ?edge_kind)
  (not (= ?edge_kind "ConditionalCleanup")))

(rule (live_res ?res ?next)
  (live_res ?res ?curr)
  (not (closes_res ?curr ?res))              ;; 未在当前节点或 UnconditionalCleanup 释放
  (not (escapes_res ?curr ?res))             ;; 未经 return/字段赋值转交所有权
  (cfg_succ ?curr ?next ?edge_kind)
  (not (= ?edge_kind "ConditionalCleanup")))

;; 到达块出口 VIRTUAL_EXIT 时仍存活即判定存在泄漏路径（含死循环/条件 defer 路径）
(query
  (live_res ?res ?exit)
  (cfg_exit ?boundary ?exit)
  (emit-diagnostic :kind "resource-leak" :node ?res))
```

---

## 3. 运行时混合增量 Semi-Naive Datalog 内核

1. **规则分层器（Stratifier）**：构建谓词依赖图切分 SCC，校验分层否定与分层聚合（`count`/`min`/`max` 不跨越递归环路），按拓扑序逐层求值。
2. **惰性多索引列式存储**：每张 EDB/IDB 关系表按实际 Join Key 惰性构建紧凑排序切片索引（`SortedVec` / 压缩 B-Tree）。
3. **半朴素求值器（Semi-Naive Evaluator）**：维护 Total、Delta、New 三视图，每轮至少一个子目标匹配 Delta 表，保证收敛至不动点。
4. **混合增量维护（Z-Set + DRed + 稠密环图/预算熔断重算）**：
   * **非递归层**：采用 **Z-Set 引用计数差分**（重数归零才撤回），以 $O(|\Delta|)$ 增量更新并支持增量聚合。
   * **递归 SCC 层**：默认采用 **DRed（Delete and Rederive）**。实时统计过度删除比例 `over_deleted_ratio = |OverDeleted| / |SCC_Total|`：**一旦单次超过阈值（默认 30%），或该 SCC 上次求值曾置位 `was_budget_exceeded == true` 且本次收到任意增量 Delta（`+Added` 或 `-Removed`）**，立即中止局部修补/重推，基于当前存活 EDB 与上游已完成层执行干净的局部 Semi-Naive 重算（预算归零），并与旧视图做有序归并 Diff 向下游 SCC 传播增量。

---

## 4. 基于 Overlay `GreenArena` 的无损代码重写原语

### 4.1 三类声明式重写动作与上下文感知收口

* **`(replace ?target <template>)`**：替换 `?target` 并在 `RewriteOriginMap` 记录 `NodeOrigin::ReplacedFrom`。
* **`(delete ?target)`**：删除列表元素或可选节点，依据所属 `ListNode` 分隔符元数据自动收口相邻分隔符与多余空白（保留尾逗号风格）。
* **`(insert-before / insert-after ?anchor <template>)`**：按相邻兄弟节点补齐分隔符、缩进深度与换行/分号。

### 4.2 模板构造、零拷贝搬运与原生片段元变量词法注入

1. **捕获子树默认零拷贝搬运**：默认经 `TaggedSlot::External(idx)` 指向原 `GreenArena` 子树保留排版；仅在触发 §4.3 的加括号、换行保护或缩进重排时执行最小化修补。
2. **外层 Trivia 自动继承**：新根节点接管 `?target` 的外层 Leading / Trailing Trivia。
3. **双形态模板语法**：支持受 `.lig` 静态校验的 S 表达式模板，以及经 Stage 1 `TemplateMode` 词法注入 `META_VAR` 的原生代码片段模板：

```lisp
(go-expr "$?client.Execute($?opts, $?sql)")
;; 目标语言源码自身恰含默认前缀时可显式指定自定义定界 Sigil：
(go-expr :sigil ("@{" "}") "@{client}.Execute(`raw string`, @{sql})")
```

### 4.3 重写提交四重安全守卫

所有 `(rewrite ...)` 提交阶段强制经过四道确定性安全守卫：

1. **守卫一：运算符优先级 + 子树级 `ctx` 禁令双重自动加括号守卫**
   * `.lig` 编译器为每个表达式模板槽位固化 `(min_bp, ctx_mask)` 元数据；`NodeHeader::ctx_hazard_mask()` 自底向上汇总子树中未被定界符重置的 `ctx` 敏感表达式掩码。
   * 插入捕获子树时执行 $O(1)$ 双重判定：
     ```rust
     let needs_parens = child_bp < slot_meta.min_bp
         || (child_header.ctx_hazard_mask() & slot_meta.ctx_mask) != 0;
     ```
   * 既覆盖优先级与结合性保护（如 `(x + 1) * 2`），也覆盖深层复合表达式 `x == T{}`、`T{}.Ok()` 插入 Go `IfStmt.cond` 时自动加括号输出 `if (T{}) {}`、`if (x == T{}) {}`、`if (T{}.Ok()) {}`。
2. **守卫二：Token 粘连与换行语义守卫**
   * 扫描修改边界处无空白分隔的相邻非 Trivia Token `(left_tok, right_tok)`，经无状态 Raw Lexer 轻量边界探针检测字节拼接融合风险（如 `return` + `x` → `returnx`、`-` + `-a` → `--a`、`>` + `>` → `>>`），命中则插入单空格 Trivia。
   * 对启用换行敏感布局或 ASI 策略的语言（`(@layout-block ...)` / 词法触发型 `(asi ...)` / 语法驱动型 `(virtual ...)`），若修改边界引入新物理换行或改变 `:ctx (allow-nl)` 续行上下文导致非法虚拟分号或语法断裂，自动以括号包裹受影响子表达式或拦截输出冲突诊断。
3. **守卫三：缩进语言目标块风格对齐与相对缩进重排**
   * 当捕获子树被搬运至不同缩进深度或不同缩进风格（Spaces/Tabs 与单级宽度）的目标上下文时，在 Overlay 阶段线性扫描子树内每条行首空白 Trivia 并对齐至目标宿主块的 `LayoutFrame`；负向平移对低缩进注释行执行 `saturating_sub`，并跳过多行字符串字面量内部物理换行。
4. **守卫四：基于 `RewriteOriginMap` 与只读 `ShadowSemanticOverlay` 的事务后态语义卫生守卫**
   * 单轮 `RewritePlan` 的 Overlay 组装完成后，先执行 03 §1.4 的 `compact_with_origin_map()`，生成临时单 `GreenArena`、`LocalAstIdMap` 与包含 `NodeOrigin::{Preserved, ReplacedFrom, Synthesized}` 及 `renamed_boundaries` 的 `RewriteOriginMap`。
   * 在当前只读 `WorkspaceSnapshot` 上挂载只读 **`ShadowSemanticOverlay`**（不污染主 Salsa DB；仅覆写受影响块的 `BodyScopeGraph`，若改动 `FileSkeletonInput`、`@boundary(interface_container)` 或存在 `renamed_boundaries`，则在影子层重算受影响 `CanonicalSccKey` 的影子 `resolve_scc_interfaces` 并映射迁移后 `BoundaryId`）。
   * 遍历压实后所有 `Preserved(old_ref)` 与 `ReplacedFrom { old_id: old_ref, allow_rebind: false }` 引用节点，设重写前目标为 `old_decl`：若 `old_decl` 在本轮 `RewriteOriginMap` 对应新声明 `new_decl` 则期望 `new_decl`，否则期望 `old_decl`；断言后态决议严格等于期望值（阻断意外变量捕获与意外遮蔽），且任意作用域内无新增同命名空间重定义冲突。天然放行同轮变量互换 `a ↔ b` 与跨文件协调重命名；校验失败则丢弃影子 Arena 并返回精确冲突位置。
   * **能力边界与辅助清理**：守卫四聚焦**词法与 Scope Graph 名称绑定卫生**（阻断意外变量捕获、意外遮蔽与同域重定义冲突），不在提交热路径上重跑全量跨文件 Datalog 流分析。针对 Go 等将未使用 `import` / 局部变量视为编译错误的语言，标准规则库提供可组合的后置清理阶段 `(pipeline main-codemod cleanup-unused-imports)`，由 Codemod 编排显式调用。

### 4.4 单轮自底向上组合、显式 `(pipeline ...)` 与零冗余提交

* 单条 `(rewrite ...)` 匹配结果经 `DatalogBridge` 还原为 128 位 `CanonicalAstId` 后按 `(FileId, BoundaryId)` 收集为 `RewritePlan`；同节点双规则冲突直接报错（除非显式声明优先级）；父子节点同轮命中时按后序自底向上构建 Overlay。
* 经 `compact_with_origin_map()` 压实并通过守卫四后，该已压实 `GreenArena` 直接写回 `LigninFileTree`、产出 Unified Diff 并触发增量刷新，无需二次压实。
* 复杂重构通过 `(pipeline step1 step2 (fixpoint :max 16 step3))` 显式编排阶段与有界不动点上限。
