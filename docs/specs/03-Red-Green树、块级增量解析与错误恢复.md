# 03 - Red-Green 树、块级增量解析与错误恢复（End-State Spec）

**核心定位**：`lignin-syntax` 是 Lignin 的 Safe Rust 底层语法树与增量解析引擎，融合**定长槽位 Red-Green 树**与**紧凑扁平 Arena 连续存储**，通过 32 位 `TaggedSlot`、双独立文本池 Prefix-End 编码、`External` 桥接表、SIMD `StructuralDigest128` 摘要、边界擦除存根（`BoundaryStub`）、`ParserLir` 扁平事件缓冲区 ABI 与 7 条 SIMD 批量扫描原语，支撑嵌套边界、增量复用、Salsa 隔离与零拷贝重写。

---

## 1. 底层内存模型：Tagged-Slot Arena Red-Green 树

### 1.1 不可变绿树分块（`GreenArena`）、紧凑布局、SIMD 摘要与边界擦除视图

每个 `@boundary` 块、文件顶层骨架或一次重写的轻量 Overlay 均编译为一块不可变、连续存储且跨线程安全（`Send + Sync`）的 `GreenArena`，由标准 `Box<[T]>` 与整型下标构成，配合双独立文本池（`token_text` / `trivia_text`）与 Prefix-End 隐式连续区间编码实现 $O(1)$ 可逆寻址：

```rust
/// 128 位确定性结构摘要（BLAKE3-128，16 字节）
/// 支撑 Salsa O(1) 判等与可驱逐句柄一致性断言，避免千万级块下的 64 位碰撞风险
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StructuralDigest128(pub [u8; 16]);

/// 12 字节定长节点头（Prefix-End 隐式槽位区间：起始下标为 prev.slots_end，首节点为 0）
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, bytemuck::NoUninit)]
pub struct NodeHeader {
    pub kind: u16,            // SyntaxKind
    /// 低 8 位：结构标志位（HAS_ERROR | IS_INCOMPLETE | IS_LIST | IS_BOGUS | ...）
    /// 高 8 位：`ctx_hazard_mask`（与 02 §4.4 的 `u8 ctx` 掩码逐位对齐）
    ///   - 自底向上按位 OR 汇总子树中是否存在受对应 ctx 禁令约束的节点（如 Go `StructLitExpr`）；
    ///   - 经过括号 `(...)`、方括号 `[...]` 或显式块 `{...}` 等 ctx 重置节点时自动清零对应位；
    ///   - 供 05 §4.3 守卫一在 O(1) 时间内识别 `x == T{}`、`T{}.Ok()` 等复合表达式的加括号需求。
    pub flags: u16,
    pub text_len: u32,        // 子树覆盖的字节长度（BoundaryStub 归一化为 0）
    pub slots_end: u32,       // 本节点在 GreenArena::slots 中的结束下标
}

impl NodeHeader {
    #[inline]
    pub const fn ctx_hazard_mask(self) -> u8 {
        (self.flags >> 8) as u8
    }
}

/// 8 字节定长 Token 元数据（双独立 Prefix-End 位打包，O(1) 可逆寻址）
/// 位布局 (u64)：
///   - [0..12)  : SyntaxKind (u16，最多 4096 种 Token)
///   - [12..16) : flags (IS_VIRTUAL | HAS_DYNAMIC_TEXT | ...)
///   - [16..40) : token_text_end (24-bit，指向 GreenArena::token_text 结束偏移；静态关键字/标点复用前值占 0B)
///   - [40..64) : trivia_end     (24-bit，指向 GreenArena::trivia 结束下标；涵盖本 Token 全部 Leading + Trailing Trivia)
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, bytemuck::NoUninit)]
pub struct TokenData(pub u64);

impl TokenData {
    pub const MAX_ARENA_TOKEN_TEXT: usize = (1 << 24) - 1; // 16 MiB 单块上限
    pub const MAX_ARENA_TRIVIA_COUNT: usize = (1 << 24) - 1; // 16M 条单块上限

    #[inline] pub const fn kind(self) -> u16 { (self.0 & 0x0FFF) as u16 }
    #[inline] pub const fn flags(self) -> u8 { ((self.0 >> 12) & 0x0F) as u8 }
    #[inline] pub const fn token_text_end(self) -> u32 { ((self.0 >> 16) & 0x00FF_FFFF) as u32 }
    #[inline] pub const fn trivia_end(self) -> u32 { (self.0 >> 40) as u32 }
}

/// 4 字节定长 Trivia 元数据（独立 Prefix-End 编码 + 显式前导/尾随归属位）
/// 位布局 (u32)：
///   - [29..32) : TriviaKind (3-bit：Space/Newline/LineComment/BlockComment/BackslashCont/Shebang/Reserved0/Reserved1)
///   - [28]     : IS_TRAILING (0 = Leading Trivia；1 = Trailing Trivia)
///   - [0..28)  : trivia_text_end (28-bit，指向 GreenArena::trivia_text 结束偏移，单块最高 256 MiB)
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, bytemuck::NoUninit)]
pub struct TriviaData(pub u32);

impl TriviaData {
    #[inline] pub const fn kind(self) -> u8 { (self.0 >> 29) as u8 }
    #[inline] pub const fn is_trailing(self) -> bool { ((self.0 >> 28) & 1) != 0 }
    #[inline] pub const fn trivia_text_end(self) -> u32 { self.0 & 0x0FFF_FFFF }
}

#[derive(Debug)]
pub struct GreenArena {
    /// 单 Arena 平面切片 SIMD BLAKE3-128 结构摘要（跨 External / BoundaryStub 边界做 Merkle 组合）
    pub structural_digest: StructuralDigest128,
    /// 连续存储的所有节点头（12 B/项）
    pub nodes: Box<[NodeHeader]>,
    /// 所有节点的槽位池（4 B/项；普通 node 为定长切片；List 节点为变长切片）
    pub slots: Box<[TaggedSlot]>,
    /// 扁平存储的 Token 元数据（8 B/项）
    pub tokens: Box<[TokenData]>,
    /// 扁平存储的 Trivia 元数据（4 B/项）
    pub trivia: Box<[TriviaData]>,
    /// 独立动态 Token 连续字节池（关键字与标点按 SyntaxKind 静态查表，零字节占用）
    pub token_text: Box<str>,
    /// 独立 Trivia 连续字节池（空白、换行、注释与续行符）
    pub trivia_text: Box<str>,
    /// 跨块桥接表：用于热树挂载嵌套 `@boundary` 子树或 Overlay 零拷贝复用
    pub externals: Box<[GreenSubtree]>,
    /// 边界擦除存根表：用于提交至 Salsa Layer 1 的骨架/外层块视图（零子体 Arc 强引用）
    pub boundary_stubs: Box<[BoundaryStubData]>,
}

/// 边界擦除存根（不含子体字节长度或内容哈希，阻断子块编辑向父骨架泄漏）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BoundaryStubData {
    pub boundary_id: BoundaryId,
    pub rule_id: RuleId,
}

/// 任意绿树子树的统一句柄（16 字节，`'static + Send + Sync`）
#[derive(Clone, Debug)]
pub struct GreenSubtree {
    pub arena: Arc<GreenArena>,
    pub node: NodeId, // u32，指向 arena.nodes[node]
}
```

**边界擦除双视图不变量**：
* **热树视图（Live Tree）**：驻留于前端 `SyntaxIngestionLayer`，父级通过 `TaggedSlot::External` 挂载真实子块 `GreenSubtree`，保留完整字节长度与无损源码还原能力。
* **Salsa 擦除视图（Boundary-Erased View）**：向 Salsa Layer 1 提交 `FileSkeletonInput`（或含嵌套 `@boundary(erased)` 的外层 `BoundaryBlockInput`）时，指向子 `@boundary(erased)` 的 `External` 槽位投影为 `TaggedSlot::BoundaryStub(idx)`（`@boundary(interface_container)` 类骨架保留在骨架视图中，仅擦除内部方法体），存根节点 `text_len` 记为 `0`，`structural_digest` 仅哈希 `(StubTag, boundary_id, rule_id)`。

**单 Token Trivia 可逆切分与 16 MiB 单块溢出切分守卫**：
* **Leading / Trailing Trivia 还原**：`tokens[i]` 的关联 Trivia 切片为 `&arena.trivia[prev_trivia_end .. cur_trivia_end]`（`i == 0` 时起点为 `0`）；`IS_TRAILING == 0` 排在 `IS_TRAILING == 1` 之前，分界点由 `slice.partition_point(|t| !t.is_trailing())` 确定；单条文本由 `&arena.trivia_text[prev_end .. cur_end]` 以 $O(1)$ 取出。还原顺序严格为 `Leading Trivia → Token Text → Trailing Trivia`。
* **超大单块防溢出切分**：面对极端无边界巨型生成文件（单个未切分块 `token_text` 超过 8 MiB 或 `trivia` 超过 8M 条），`TreeSink` 在语句/列表元素边界触发合成子块切分（经 `TaggedSlot::External` 挂载子 `GreenArena`），确保 24 位下标不溢出。

**内存膨胀系数核算与 SIMD 摘要策略**：
* **内存膨胀基线**：按典型 Go/Python 源码每 1,024 字节均值（约 75 个 Node、220 个 Slot、160 个 Token、130 个 Trivia、约 750–800 B 动态文本与 Trivia 文本，叠加独立分块 Arena 结构体头与分配器对齐开销），单 `GreenArena` 实际膨胀系数约 4.5x～5.2x（硬性验收线 **≤ 5.5x**；计入配套 `LocalAstIdMap` 后总树体积 **≤ 6.5x**）。
* **整块平面切片 SIMD BLAKE3-128**：`NodeHeader`、`TaggedSlot`、`TokenData`、`TriviaData` 均满足 `#[repr(C)]` / `#[repr(transparent)]` 与 `bytemuck::NoUninit` 约束。`TreeSink` 收口时通过 `bytemuck::cast_slice` 以安全零拷贝方式将 6 个平面数组按固定域分隔符整块喂入单一 `blake3::Hasher`（激活 AVX2/NEON SIMD），再混入 `externals` 子摘要与 `boundary_stubs` 元数据，输出 128 位 `StructuralDigest128`。

### 1.2 32 位编码槽位（`TaggedSlot`）

高 3 位为 Tag（保留 6～7 供后续扩展），低 29 位为索引（满足 `#[repr(transparent)]` 与 `bytemuck::NoUninit`）：

| Tag | 变体 | 语义与生成 API 映射 |
| ------ | ------ | ------ |
| 0 | `Empty` | 合法的可选字段缺失（如 `(field ty (? Expr))` 未写）→ Rust 访问器返回 `Option::None` |
| 1 | `MissingRequired` | 语法错误导致的必选字段缺失（如 `def ():` 缺 `name`）→ Rust 访问器返回 `Err(SyntaxError::MissingRequiredChild)` |
| 2 | `LocalNode(u32)` | 指向本 `GreenArena::nodes` 内子节点（零 `Arc` 开销） |
| 3 | `LocalToken(u32)` | 指向本 `GreenArena::tokens` 内 Token |
| 4 | `External(u32)` | 指向 `GreenArena::externals[idx]`，桥接另一个 `GreenArena` 子树 |
| 5 | `BoundaryStub(u32)` | 指向 `GreenArena::boundary_stubs[idx]`，仅出现于 Salsa 擦除视图 |

### 1.3 定长槽位、重复列表、零宽虚拟 Token 与多级 `DEDENT` 尾注释归属

* **普通 `node` 节点**：按 `.lig` Schema 编译期固化槽位数 $K$，字段访问编译为常量下标 $O(1)$ 读取，残缺代码下不发生字段错位。
* **变长重复列表（`(* Stmt)` / `(sep Expr ",")`）**：编译为独立 `ListNode`（占用父节点 1 个固定槽位），内部 `slots` 动态存储，支持元素级 `Bogus` 隔离。
* **内联可选组（如 `(? (seq ":" (field ty Expr)))`）**：含多字段或引导 Token 时规范化为独立可选子 `node` 槽位，精确区分“未写注解”与“写了 `:` 漏写类型”。
* **零宽虚拟 Token 与双锚点 Trivia 剥离**：
  * `INDENT`、`DEDENT`、虚拟 `NEWLINE`、`VIRTUAL_SEMI` 均以 `token_text` 零增幅且带 `IS_VIRTUAL` 标志的 `TokenData` 存入，保持字节无损。
  * `FlatEvent` 显式区分双锚点：`VirtualAtToken`（由 `LayoutEnter` 发射）锚定于触发 Token 起始位置，行首空白与块首注释保留在块内首条语句的 Leading Trivia 中；`VirtualBeforeTrivia(kind, threshold_col)`（由 `LayoutExit`、`EmitVirtual` 及 Go 词法 ASI 发射）锚定在前一有效非 Trivia Token 的行尾结束处（非缩进类如 `NEWLINE` / `SEMI` 的 `threshold_col` 固定为 `u32::MAX`，缩进类 `DEDENT` 传入刚弹出 `LayoutFrame` 的 `col_primary`）。
* **多级 `DEDENT` 的块尾注释分层归属规则**：当 `TreeSink` 在相邻两个真实 Token 的 Trivia 间隙内连续收到多个 `VirtualBeforeTrivia(kind_i, t_i)` 时（例如末条语句先发射 `NEWLINE(u32::MAX)`，随后外层递归栈逐层 `LayoutExit` 发射 `DEDENT(t_1), ..., DEDENT(t_k)`，因 `layout_stack` 严格递增必满足 $\text{u32::MAX} \ge t_1 > t_2 > \dots > t_k$），对前导 Trivia 序列按行切分并执行单调单遍分配：
  1. `t_0 = u32::MAX` 对应语句行尾，不吞并下行内层注释；紧跟前一条有效语句行尾、缩进列宽 $\ge t_1$ 的连续注释段（允许段内空行，只要后续仍有 $\ge t_1$ 的注释）归入 `DEDENT(t_1)` 之前；
  2. 对 $i = 2 \dots k$，将紧随其后、缩进列宽满足 $t_i \le \text{col} < t_{i-1}$ 的连续注释段归入 `DEDENT(t_{i-1})` 与 `DEDENT(t_i)` 之间；
  3. 剩余缩进列宽 $< t_k$ 的外层注释行与块间空行留在全部 `DEDENT` 之后，归属外层父级或后继兄弟节点。该规则同时保证单级与多级缩进退出下，全量解析与 Tier 1 原位重解析产出的 `GreenArena` 100% 字节级一致。
* **紧凑边界 Trivia 规则（Tight Span）**：除文件根节点外，普通 CST 节点 `tight_range` 锚定在首尾有效非 Trivia Token（缩进块含按上述规则保留的尾部内层缩进注释）；节点间空白与外层注释归属父级，文档注释按文法收入声明节点。缩进块增量热启动前置起点由 `BoundaryEntry::lex_range` 独立记录（详见 §4）。

### 1.4 Copy-on-Write Overlay 重写与线性压实（`compact_with_origin_map`）

* **零拷贝树重写**：`(rewrite ...)` 或 Rust 重写 API 替换子树时，仅分配轻量 **Overlay `GreenArena`**（新建节点与修改点至块根的路径拷贝祖先），未修改兄弟与跨函数搬运子树均通过 `External(idx)` 指回原 `GreenArena`。
* **线性压实与血缘映射**：当 Overlay 链深度超过阈值（默认 4 层）或进入 05 §4.3 守卫四前，执行线性 `compact_with_origin_map()`：压平为单一紧凑只读 `GreenArena`、以 `bytemuck::cast_slice` + SIMD 重算 `structural_digest`、刷新块级 `LocalAstIdMap` 并产出 `RewriteOriginMap`：

```rust
/// 压实后新 LocalNodeIndex 到重写前节点的血缘映射（供 05 §4.3 守卫四语义卫生校验使用）
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NodeOrigin {
    /// 经 External 零拷贝搬运或原位保留的既有节点
    Preserved(CanonicalAstId),
    /// 由 (replace ?old ...) 动作替换产出的模板根节点，继承旧节点血缘
    ReplacedFrom {
        old_id: CanonicalAstId,
        allow_rebind: bool,
    },
    /// 模板内部新合成节点（受新增重定义冲突检测约束）
    Synthesized,
}

#[derive(Clone, Debug)]
pub struct RewriteOriginMap {
    pub boundary_id: BoundaryId,
    /// 与压实后 `GreenArena::nodes` 一一对应（按新 `LocalNodeIndex` O(1) 索引）
    pub origins: Box<[NodeOrigin]>,
    /// 锚定字段重命名导致的 `BoundaryId` 迁移表 (old_id -> new_id)
    pub renamed_boundaries: Box<[(BoundaryId, BoundaryId)]>,
}
```

卫生校验通过后，该已压实 `GreenArena` 直接写回 `LigninFileTree` 并释放历史 Overlay 内存；失败则丢弃影子 Arena，主状态零污染。

---

## 2. 旁表包装与位置无关身份（`LigninFileTree` & `CanonicalAstId`）

前端 `SyntaxIngestionLayer` 持有热文件 `LigninFileTree`，向 Salsa 提交时按「顶层擦除骨架」与「各 `@boundary(erased)` 独立块」切分（以 `EvictableGreenHandle` 封装）：

```rust
/// 位置无关的规范 128 位节点身份（进程内跨层通信、语义图与 RewritePlan 权威 ID；
/// 落盘经 06 §3.4.3 `CachedArtifactEnvelope` 转为含 `LocalFileIdx` 的 `SerializedAstId`）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CanonicalAstId {
    pub file: FileId,           // u32
    pub boundary: BoundaryId,   // u64（顶层骨架使用保留常量 BoundaryId::ROOT = 0）
    pub local: LocalNodeIndex,  // u32（块内确定性前序结构下标）
}

/// 严格按单块隔离的局部身份映射
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalAstIdMap {
    pub boundary: BoundaryId,
    pub node_to_local: Box<[LocalNodeIndex]>,
    pub local_to_node: Box<[NodeId]>,
}

/// 前端热文件聚合视图（由 SyntaxIngestionLayer 持有）
#[derive(Clone)]
pub struct LigninFileTree {
    pub live_root: GreenSubtree,
    pub erased_skeleton: GreenSubtree,
    pub skeleton_ast_ids: Arc<LocalAstIdMap>,
    pub boundaries: Arc<BoundaryTable>,
    pub diagnostics: Arc<[Diagnostic]>,
}
```

### 2.1 `CanonicalAstId`、`LocalNodeIndex`、域分离 BLAKE3-64 `BoundaryId` 与延迟偏移解析

* Red 节点（`SyntaxNode`）由 `(GreenSubtree, TextSize, Option<Arc<RedParent>>)` 按需构造，对外为 `'static + Send + Sync` 强类型封装。
* 跨子系统通信统一使用 128 位无损 `CanonicalAstId`；Datalog 会话内压缩为 64 位 `SessionAstId(u64)`（见 05 §2.1）。
* **块内相对偏移与展现层延迟解析**：`GreenArena` 仅维护块内相对长度；输出诊断行列号或 Unified Diff 时由 `WorkspaceSnapshot::resolve_spans` 对命中文件批量换算（详见 06 §3.1）。
* **`LocalNodeIndex(u32)` 确定性分配**：对单块（不含内部 `BoundaryStub` 子树，含 `MissingRequired` / `Bogus`，忽略 Trivia）按前序结构 DFS 从 `0` 连续分配。
* **域分离 BLAKE3-64 复合路径锚定 `BoundaryId`**：
  * 顶层骨架固定为 `BoundaryId::ROOT`（`0`）。
  * 具名/复合锚定边界公式：`raw = BLAKE3-64("lignin.boundary.v1", parent_boundary_id_le, node_kind_le, anchor_key_tuple_bytes, occurrence_index_le)`；`raw == 0` 时确定性映射为 `1`（不使用跨版本不稳定哈希器）。
  * 典型锚定：普通声明 `:anchor name`；Go 接收者方法 `:anchor (receiver-type name)`；Python 属性与重载 `:anchor (decorator-role name)`；同父域同键不可区分时按出现次序后缀 `#0, #1` 消歧。
  * 匿名边界同样采用域分离 BLAKE3-64 编码 `(ParentBoundaryId, NodeKind, ANON_TAG, 出现次序)`。
* **双不变量**：编辑文件顶部时下方未改动块的 `BoundaryId`、`LocalAstIdMap` 与 `structural_digest` 保持不变；Warm 驱逐重建或跨进程缓存重载产出的身份与驱逐前字节级一致。

---

## 3. 强类型 AST 错误语义契约（`SyntaxResult` vs `Option`）

| `.lig` 字段声明 | 生成的 Rust 访问器签名 | 运行时行为 |
| ------ | ------ | ------ |
| `(field name IDENT)`（必选） | `fn name(&self) -> SyntaxResult<SyntaxToken>` | `Tag::LocalToken` → `Ok(tok)`；`Tag::MissingRequired` → `Err(SyntaxError::MissingRequiredChild)` |
| `(field ret (? RetClause))`（可选） | `fn ret(&self) -> Option<RetClause>` | `Tag::Empty` → `None`；存在引导符则产出 `Some(RetClause)`，内部必选字段继续返回 `SyntaxResult` |
| `(field stmts (* Stmt))`（列表） | `fn stmts(&self) -> AstList<Stmt>` | 遍历元素产出 `SyntaxResult<Stmt>`（异常片段收归 `Bogus` 节点）；`(? <ListRule>)` 自动展平为 `AstList<T>` |

---

## 4. 两级块级增量解析算法（Tier 1 + Tier 2）

```rust
/// 8 字节定长布局栈帧（直接复用为 LirRuntimeCtx::layout_stack 元素与 Checkpoint 载荷）
/// - Python (`cpython-dual-tab8`): col_primary = col_8, col_secondary = col_1
/// - Haskell / YAML (`col-1`):     col_primary = col_1, col_secondary = col_1
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct LayoutFrame {
    pub col_primary: u32,
    pub col_secondary: u32,
}

/// 解析边界入口/出口的最小完备状态快照（替代原 LexStateSnapshot）
/// 非缩进语言 layout_stack 为空，固定开销仅 4–6 字节
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ParseBoundaryState {
    pub lex_mode: LexModeId,                      // u16
    pub ctx_mask: u8,                             // 02 §4.4 静态上下文标志位掩码
    pub prev_kind: u16,                           // 仅启用词法触发型 ASI（Go）时有效，其余语言恒为 0
    pub layout_stack: SmallVec<[LayoutFrame; 4]>, // 作用域绑定布局栈（非缩进语言为空）
}

/// 块边界的闭合终结策略
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BoundaryTermination {
    /// 显式定界符闭合（如 Go/Rust/JS 的 `}`）
    ExplicitDelimiter,
    /// 多行缩进布局闭合（如 Python 多行 Suite）
    LayoutDedent {
        /// 本块内部主体的基准缩进主列宽（严格大于入口栈顶 col_primary）
        body_min_col: u32,
    },
    /// Python 单行函数体（如 `def foo(): pass`）：由物理换行或 EOF 终结
    SingleLineSuite,
}

pub struct BoundaryEntry {
    pub id: BoundaryId,
    pub rule_id: RuleId,
    /// 语义紧凑区间：首尾有效非 Trivia Token（缩进块含按 §1.3 分层规则保留的尾内层缩进注释）
    pub tight_range: TextRange,
    /// 词法热启动区间（LayoutDedent 起点锚定头部 `:` 之后的字节起点，终点截止保留的尾注释行尾）
    pub lex_range: TextRange,
    pub termination: BoundaryTermination,
    pub entry_state: ParseBoundaryState,
    pub exit_state: ParseBoundaryState,
    pub subtree: GreenSubtree,
    pub ast_ids: Arc<LocalAstIdMap>,
    /// L1 轻量块元数据：含 `self.*` 赋值稀疏标记与块内局部导入清单
    pub has_self_attr_write: bool,
    pub local_imports: Box<[RawImportSpec]>,
}
```

### 4.1 Tier 1（极速路径）：原位块级重解析

1. **边界定位**：二分查找严格包裹编辑区间（位于 `B.lex_range` 内）的最内层边界 `B`。
2. **快照热启动**：截取 `&source[B.lex_range.start() .. B.lex_range.end() + delta]`，以 `B.entry_state` 初始化 `LirRuntimeCtx`。
3. **局部解析**：调用 `parse_boundary(B.rule_id, slice, &B.entry_state, B.termination)`（`LayoutDedent` 遵循 §4.1.1），产出新块 `GreenArena`、`LocalAstIdMap`、`new_end`、`new_exit_state`、`new_termination`、`popped_col` 及 `has_self_attr_write` / `local_imports`。
4. **三不变量校验**：
   * **跨度不变量**：`new_end == B.lex_range.end() + delta`；
   * **状态不变量**：`new_exit_state == B.exit_state`；
   * **终结形态与缩进列不变量**：`new_termination == B.termination`；若为 `LayoutDedent`，还要求退出最外层块帧时 `popped_col == body_min_col`（若块内错位退缩进改变了块顶列宽，则自动升级至外层边界或 Tier 2 重划分，确保与全量解析零分叉）。
5. **提交或升级**：通过则更新前端 `live_root` 对应 `External` 槽位并平移后续偏移；向 Salsa 仅更新 `BoundaryBlockInput`，若 `has_self_attr_write` 未翻转则 `FileSkeletonInput` 零写入。任一不变量失败则向上升级至外层边界或 Tier 2。

#### 4.1.1 缩进语言作用域栈自然回卷与 `lex_range` 协议

1. **`lex_range` 边界界定**：起点锚定于头部 `:` 之后的物理字节偏移，供首次 `scan_next` 计算 `has_preceding_newline` 与 `line_indent_range` 并由 `LayoutEnter` 发射开头 `INDENT`；终点截止于末条有效语句及其后按 `§1.3` 阈值规则归属该块的尾内层缩进纯注释行尾，不包含外层注释、块间空行及后继声明行首缩进。
2. **调用栈自然回卷（无需虚拟边界终结钩子）**：当 Tier 1 局部解析抵达切片末尾（`src_pos == slice.len()`）时，当前未闭合语句匹配 `at-eof` 发射零宽 `VirtualBeforeTrivia(NEWLINE, u32::MAX)`，随后递归调用栈中的各层 `(@layout-block)` 按 LIFO 顺序由 `LayoutCheck` 判定闭合、依次执行 `LayoutExit` 弹出自身压入的栈帧并发射严格递减阈值的 `VirtualBeforeTrivia(DEDENT, popped.col_primary)`。由于调用栈仅拥有本次 `parse_boundary` 压入的帧，回卷天然停在 `entry_state.layout_stack` 深度，绝不越界弹出父块栈帧。
3. **破界自动拦截**：若编辑在块内新增了缩进 $\le$ 父块列宽的语句或外层注释行，`LayoutCheck` 提前结束块或 `TreeSink` 将外层注释留在 `DEDENT` 之后，导致 `new_end < B.lex_range.end() + delta`，由跨度不变量拦截并升级至外层边界或 Tier 2 重划分。

### 4.2 Tier 2（破界/顶层修改兜底）：结构化跳块重解析

从顶层（或外层边界）正常扫描；抵达编辑点之后未改动后缀区间的 `@boundary` 入口时，若同时满足 `rule_id == old_boundary.rule_id` 且 `current_boundary_state == old_boundary.entry_state`（直接从 `LirRuntimeCtx` 当前平坦字段比对，无预读缓冲错位），则 $O(1)$ 直接复用 `old_boundary.subtree` 与 `old_boundary.ast_ids`，游标前跳 `old_boundary.lex_range.len()`、清空 4 槽 `scan_cache` 并将状态快进至 `old_boundary.exit_state`。状态失配时安全退回正常扫描直至重新收敛。

---

## 5. 扁平事件流 ABI、SIMD 扫描原语与四层错误恢复

### 5.1 跨三目标统一的扁平缓冲区 ABI（`FlatEvent` / `LirRuntimeCtx`）与 `TreeSink` 解耦

所有由 `ParserLir` 机械发射的 L1 执行体（扁平 Rust AOT、Cranelift 原生 JIT、Wasm）均不直接分配树节点，也不持有 Rust 引用/泛型，而是通过粗粒度扁平缓冲区 ABI（整文件 1 次调用 / Tier 1 单 `@boundary` 1 次调用）向定宽事件流写入 16 字节 `FlatEvent`，返回宿主后交由 100% Safe Rust 的 `TreeSink` 单遍组装 `GreenArena`：

```rust
/// 16 字节定宽扁平事件（跨扁平 Rust AOT / Cranelift JIT / Wasm 统一布局）
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct FlatEvent {
    /// 高 4 位 EventTag:
    ///   Start | Finish | Token | VirtualAtToken | VirtualBeforeTrivia | Missing | Bogus | Tombstone
    /// 低 28 位: SyntaxKind / Flags
    pub tag_and_kind: u32,
    pub payload_a: u32,    // Token 起始偏移 / forward_parent 相对跳转 / 槽位下标 / 边界 RuleId
    pub payload_b: u32,    // Token 长度 / VirtualBeforeTrivia 的 threshold_col / 诊断码
    pub extra: u32,        // LayoutFlags / ctx_hazard 标志 / 保留
}

/// 单槽纯函数扫描缓存项（32 字节，键为 (key_pos, key_mode, key_prev_kind)）
/// 仅加速相邻 peek(k) 与同一位置多次查询；切换 lex_mode 自动 miss 重扫，零脏状态风险
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ScanCacheEntry {
    pub key_pos: u32,        // u32::MAX 表示空槽
    pub key_mode: u16,
    pub key_prev_kind: u16,
    pub token_kind: u16,
    pub layout_flags: u16,   // bit 0: has_preceding_newline | bit 1: is_joint_with_prev | bit 2: is_virtual_asi | bit 3: is_eof
    pub token_start: u32,    // 真实 Token 起始偏移（虚拟 ASI 时等于 key_pos）
    pub token_end: u32,      // 真实 Token 结束偏移（即下一扫描起点）
    pub indent_start: u32,   // line_indent_range.start
    pub indent_len: u32,     // line_indent_range.len
    pub next_prev_kind: u16, // 消费本 Token 后的 prev_kind
    pub _pad: u16,
}

/// 24 字节全标量精确回滚检查点（用于 `(try ...)` 零堆分配回滚）
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ParseCheckpoint {
    pub src_pos: u32,
    pub events_len: u32,
    pub diags_len: u32,
    pub lex_mode: u16,
    pub prev_kind: u16,
    pub layout_stack_len: u16,
    pub _pad: u16,
    /// 保存检查点时刻 layout_stack 栈顶帧，防止 try 分支内错位退缩进原地收敛污染外层帧
    pub saved_layout_top: LayoutFrame,
}

/// 跨目标扁平运行时上下文（仅在缓冲扩容、Tier 2 复用查表等极低频点回调宿主）
#[repr(C)]
pub struct LirRuntimeCtx {
    pub src_ptr: *const u8,
    pub src_len: u32,
    pub src_pos: u32,
    pub events_ptr: *mut FlatEvent,
    pub events_len: u32,
    pub events_cap: u32,
    pub diags_ptr: *mut FlatDiag,
    pub diags_len: u32,
    pub diags_cap: u32,
    pub layout_stack_ptr: *mut LayoutFrame,
    pub layout_stack_len: u32,
    pub layout_stack_cap: u32,           // 上限 MAX_LAYOUT_DEPTH = 512
    pub lex_mode: u16,
    pub prev_kind: u16,
    pub ctx_mask: u8,
    pub _pad: [u8; 3],
    pub scan_cache: [ScanCacheEntry; 4], // 纯函数按需扫描结果缓存（非可变状态）
    pub call_depth: u32,                 // MAX_PARSE_DEPTH = 512 防深嵌套栈溢出
    pub fuel_rem: u64,                   // 动态加载 .lig / 浏览器 .wasm 循环回边预算（内置 AOT 可省略）
    pub trap_code: u32,                  // 0 = OK；非 0 表示确定性熔断退出
}
```

* **`(try ...)` 零堆分配精确回滚**：`Checkpoint` 仅拷贝 24 字节 `ParseCheckpoint`；`Rollback` 恢复 `src_pos`、`lex_mode`、`prev_kind`，截断 `events_len`/`diags_len` 与 `layout_stack_len`，并在 `layout_stack_len > 0` 时写回 `saved_layout_top`。因 `scan_cache` 为键控纯函数缓存，回滚时无需清空亦不会返回陈旧词法结果。
* **Pratt 左递归包裹**：通过 `Precede` 回填 `events[marker]` 的 `forward_parent` 相对偏移，先产出 `lhs`，遇中缀/后缀符再回填父指针。
* **Cover Grammar 有界事件重塑（Bounded Event Reshaping）**：针对需收口才能定型的线性 Cover Grammar（如 Go `ParamOrTypeList`、`if` 头部 `SimpleStmt` 重包装），解析器先发射占位 `StartNode(PendingKind)`；收口判定完成后，由 `ReshapeEvents(start_marker, op_id)` 对局部切片 `&mut events[start_marker..]` 执行一次线性 $O(P)$ 原地重分类（修改节点 `SyntaxKind` 及槽位归类），再统一交由单遍 `TreeSink` 组装定长槽位。`TreeSink` 始终保持严格单遍、零回溯。
* **单遍 `TreeSink` 组装**：同步消费定型 `FlatEvent` 流与原始源码切片，一次性分配紧凑槽位、填充 `MissingRequired`、自底向上汇总 `NodeHeader::ctx_hazard_mask`、按双锚点与多级 `DEDENT` 阈值序列归属 Trivia，并生成 `GreenArena`、`LocalAstIdMap` 与 SIMD `StructuralDigest128`。

### 5.2 `lignin-syntax::simd` 7 条批量扫描原语

`lignin-grammar-lower` 在构建 Stage 1 DFA 后自动识别字符集自环转移，在进入逐字节 DFA 之前插入对应的 `ParserLir::Scan` 指令，消除词法热路径 50%–65% 的逐字节循环开销：

| 原语名 | 语义与停机条件 | 典型命中场景 |
| ------ | ------ | ------ |
| `scan_ascii_ws(pos)` | 连续跳过水平空白 `[ \t]`（不越过 `\r`/`\n`） | Python/Go 行首缩进与 Token 间空白 |
| `scan_ascii_ws_nl(pos)` | 连续跳过 `[ \t\r\n]` | JSON、Rust 等换行无关空白块 |
| `scan_ascii_ident(pos)` | 连续跳过 `[a-zA-Z0-9_]`；遇非 ASCII（$\ge \text{0x80}$）停并回落 UCD-Trie DFA | 标识符与关键字 |
| `scan_ascii_digits(pos)` | 连续跳过 `[0-9_]` | 整数/浮点数字面量主体 |
| `scan_until_byte(pos, b1)` | 扫描直至命中 `b1` 或 EOF（`memchr`） | 单行注释、`#rx#"..."#` 等原始字面量 |
| `scan_until_any2(pos, b1, b2)` | 扫描直至命中 `b1` 或 `b2`（`memchr2`） | 常规字符串正文（`"`、`\`）、多行块注释（`*`、`\n`） |
| `scan_until_any3(pos, b1, b2, b3)` | 扫描直至命中 `b1`/`b2`/`b3`（`memchr3`） | f-string / 模板字符串（`"`、`\`、`{`）、`TemplateMode` 元变量 |

三目标共享完全一致的单调推进与停机语义：扁平 Rust AOT 经 `#[inline(always)]` 直接 LTO 内联 AVX2/NEON/SWAR 实现；Cranelift JIT 链接宿主同一套 `extern "C"` 原语；Wasm 目标在模块内直出 Wasm SIMD128 辅助函数（无 SIMD128 自动退化为 SWAR）。

### 5.3 四层错误恢复体系

1. **局部缺失补全**：期望固定结构标点（`:`、`;`、`)`）但当前 Token 已命中后续规则 FIRST 集时，写入 `Tag::MissingRequired` 并记录诊断，不吞掉当前 Token。
2. **动态 `RecoverySet` 位图 + 定界符与外层布局双重防穿透守卫**：`(@recover :until (...))` 编译为定宽位图沿调用栈合并；包裹 `ERROR`/`Bogus` 节点时不吞掉外层闭合定界符（`}`、`)`、`]`、`DEDENT`），途中遇成对开定界符则平衡吞入 `ERROR` 内部。对于启用 `(@layout-block)` 的缩进语言，即使当前处于 `allow-nl == true` 的未闭合括号表达式内部，当扫描到行首缩进列 $\le$ 外层父布局帧且命中外层 `RecoverySet` 强同步词（如 `KW_DEF`、`KW_CLASS`）时，恢复循环立即停止并补全 `MissingRequired` 退出未闭合括号规则，使外层作用域自动恢复 `allow-nl == false` 并保障后续函数块的 Tier 2 复用命中。
3. **循环单调推进不变量（$O(n)$ 停机保证）**：重复循环强制每轮游标严格前进；零消费失败且不在外层 `RecoverySet` 内时强制消费 1 个 Token 收入 `Bogus`。
4. **Pratt 表达式残缺恢复**：面对 `a + `、`a + * b`、`obj.` 等半成品代码，右操作数槽位填入 `Tag::MissingRequired` 或零宽错误节点，保留已有左操作数结构供下游 Scope Graph 解析。
