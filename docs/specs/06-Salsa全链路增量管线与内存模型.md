### 06 - Salsa 全链路增量管线与内存模型（End-State Spec）
**核心定位** ：将 03 的有状态块级增量解析与边界擦除视图、04 的两层语义求解（含稀疏 Layer 2a 未决议摘要与 `stub_entry_scopes`）与 05 的推送式增量 Datalog / 按需 CFG 引擎编织在 Salsa 增量调度骨架之上，并定义面向百万行级代码库的温冷全栈预算驱逐、分区 Tarjan SCC 规范序环恢复、分片 KV/Packfile 双层可重定位持久化缓存、批量原子事务与 FFI / WASM 隔离模型。

--------------------------------------------------------------------------------

#### 1. 接缝一：前端有状态块增量解析 × 纯函数 Salsa DAG
Salsa Tracked Function 要求无副作用纯函数输入，且 `#[salsa::input]` 不应直接裸持重型 `Arc<GreenArena>`。Lignin 通过“前端有状态 `SyntaxIngestionLayer` + 边界擦除切分提交 + 纯块级摘要可驱逐句柄（`EvictableGreenHandle` / `EvictableBodySemHandle`）+ 后端纯函数分层早停”打通接缝，以域分离 BLAKE3-64 锚定的 `@boundary` 作为共享最小调度单元：
```text
TextEdit / VFS File Change / Batch Transaction / CI Cache Hydration
   │
   ▼  [SyntaxIngestionLayer: 持有 Hot 文件的完整 LigninFileTree（Live Tree）]
   │  执行 03 的 Tier 1（原位块重解析）或 Tier 2（结构化跳块重解析）
   │  仅命中函数 A 内部（未改签名、边界清单与 has_self_attr_write 标记）：
   │    -> 仅更新 `BoundaryBlockInput(file, A)`；`FileSkeletonInput(file)` 及其他块零写入
   │  改动顶层签名、增删边界或翻转 has_self_attr_write：
   │    -> 更新 `FileSkeletonInput(file)`（边界擦除为 BoundaryStub）及受影响块
   │  [CI 热启动命中 L1CoreKey 的未改文件：跳过解析，用 L1FileHeader 构造预驱逐态 Inputs]
   │
   ╠═══════════════════════ Salsa Revision Boundary ═══════════════════════╣
   │
   ▼  [Layer 1: Salsa Inputs（经纯块级摘要 EvictableGreenHandle 透明封装）]
      - FileSkeletonInput  (erased_skeleton + boundary_metas + skeleton_ast_ids)
      - BoundaryBlockInput (per-boundary subtree + per-boundary ast_ids + local_imports)
      - WorkspaceLayout    (目录拓扑、TargetProfile、编译单元分组、外部依赖根目录)
   │
   ├──► [防火墙 1：块级物理隔离（零假脏）]
   │    编辑普通函数 A 内部 -> `FileSkeletonInput` 与其余块零写入且 Revision 不变 ->
   │    `module_interface(file)` 无需触发校验，其余函数块完全免疫
   │
   ▼  [Layer 2a: 稀疏过滤的纯局部未决议块级接口贡献摘要（仅 has_self_attr_write == true 块）]
      - boundary_interface_summary(block) ──► BoundaryInterfaceSummary（零跨文件读取、无外部 DeclId）
   │
   ├──► [防火墙 2a：动态属性早停防火墙]
   │    编辑 `__init__` 内日志/分支/无关局部变量 -> 未决议 `self.*` 摘要不变 -> 拦截向上游传播
   │
   ▼  [Layer 2b: 分区 SCC 凝聚与接口级语义（仅读 FileSkeletonInput + 稀疏 Layer 2a 摘要）]
      - file_import_edges(file)          ──► 静态顶层导入拓扑边
      - external_scc_graph(root_id)      ──► Durability::HIGH 外部依赖源根凝聚 SCC 图
      - workspace_scc_graph()            ──► Durability::LOW 工作区单次 O(V+E) Tarjan 凝聚 SCC 图
      - unit_scc_key(unit_id)            ──► O(1) 投影所属 CanonicalSccKey
      - resolve_scc_interfaces(scc_key)  ──► 规范序 SCC 集中不动点接口图（含 stub_entry_scopes）
      - module_interface(file)           ──► 投影自所属 SCC 的 ModuleInterfaceGraph
      - package_scope_graph(pkg)         ──► 同包跨文件合并（Go）与跨模块 import 拓扑
   │
   ├──► [防火墙 2b：Salsa Early Cutoff 签名防火墙]
   │    函数体改动未变更公开签名 -> `module_interface(file)` 相等 -> 全项目下游零重算
   │
   ▼  [Layer 3: 块级局部语义求解（经 EvictableBodySemHandle 封装，支持 Warm LRU 无锁驱逐）]
      - body_scope_graph(block)         ──► EvictableBodySemHandle<BodyScopeGraph>（导出嵌套 stub_entry_scopes）
      - body_semantic_resolution(block) ──► EvictableBodySemHandle<ResolvedBody>
   │
   ├──► [防火墙 3：语义与控制流事实早停防火墙]
   │    注释或无关局部改动未影响活跃 EDB / CFG 谓词 -> 会话无关事实切片保持不变
   │
   ▼  [Layer 4: 会话无关按需 EDB 与轻量 CFG 投影（命中缓存并按块级 dep_scc_indices 校验后短路）]
      - boundary_cfg(block)                 ──► Arc<BodyCfg>（含 O(N) Euler 序支配区间，按需构建）
      - boundary_edb_facts(block, pred_key) ──► Arc<SessionAgnosticFactSlice>（多会话共享）
```

```rust
/// 内存可驱逐、对 Salsa 观测纯函数透明的绿树句柄
/// - 不携带全文件级 expected_file_hash，保持与防火墙 1 零写入不变量一致
/// - PartialEq / Eq 与重建校验严格锚定 128 位块级 StructuralDigest128
/// - Warm 驱逐仅将内部 ArcSwapOption 置 None，无需 &mut Db、零 Revision 推进
#[derive(Clone)]
pub struct EvictableGreenHandle {
    pub file_id: FileId,
    pub boundary_id: BoundaryId,
    pub digest: StructuralDigest128,
    slot: Arc<ArcSwapOption<GreenSubtree>>,
}

impl PartialEq for EvictableGreenHandle {
    fn eq(&self, other: &Self) -> bool {
        self.file_id == other.file_id
            && self.boundary_id == other.boundary_id
            && self.digest == other.digest
    }
}
impl Eq for EvictableGreenHandle {}

impl EvictableGreenHandle {
    /// 预驱逐构造器：供 CI 热启动命中 `.lignin-cache/` `L1FileHeader` 时零解析初始化 Salsa Input
    pub fn new_evicted(file_id: FileId, boundary_id: BoundaryId, digest: StructuralDigest128) -> Self {
        Self {
            file_id,
            boundary_id,
            digest,
            slot: Arc::new(ArcSwapOption::const_empty()),
        }
    }

    /// 纯函数物化（不可失败签名，瞬态错误与外漂移经 Salsa 原生协同取消 unwind 逃逸）：
    /// - 命中内存 O(1) 返回；已驱逐时触发单次整文件重解析并经 FileHandleRegistry 批量回填同文件句柄（O(N)）；
    /// - 冷盘检测到 ExternalDrift 或瞬态 I/O 失败时经 salsa::Cancelled::throw() 退出，避免错误 Memo 污染；
    /// - VFS ContentHash 一致但块级 StructuralDigest128 失配属确定性不变量破损，直接断言拦截。
    pub fn materialize(&self, db: &dyn LigninDb) -> GreenSubtree {
        if let Some(tree) = self.slot.load_full() {
            return (*tree).clone();
        }
        match db.rematerialize_file_coalesced(self.file_id, self.boundary_id, self.digest) {
            Ok(rebuilt) => {
                assert_eq!(
                    rebuilt.arena.structural_digest, self.digest,
                    "determinism invariant violated on rematerialize: file={:?}, boundary={:?}",
                    self.file_id, self.boundary_id
                );
                self.slot.store(Some(Arc::new(rebuilt.clone())));
                rebuilt
            }
            Err(RematerializeError::ExternalDrift { .. }) => {
                db.trigger_external_drift_cancel(self.file_id);
            }
            Err(RematerializeError::IoError(err)) => {
                db.trigger_io_cancel(self.file_id, err);
            }
        }
    }

    pub(crate) fn evict(&self) {
        self.slot.store(None);
    }
}

/// 顶层骨架中的轻量块元信息（不含块体长度与哈希）
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SkeletonBoundaryMeta {
    pub boundary_id: BoundaryId,
    /// 仅当 `@contributes_interface` 块内实际含 `self.*` 赋值形态时为 true
    pub has_self_attr_write: bool,
}

/// Salsa Layer 1 输入 A：顶层边界擦除骨架
#[salsa::input]
pub struct FileSkeletonInput {
    pub file_id: FileId,
    pub language: LanguageId,
    #[return_ref]
    pub erased_skeleton: EvictableGreenHandle,
    #[return_ref]
    pub boundary_metas: Arc<[SkeletonBoundaryMeta]>,
    #[return_ref]
    pub skeleton_ast_ids: EvictableAstIdMapHandle,
}

/// Salsa Layer 1 输入 B：按 `(FileId, BoundaryId)` 隔离的块级输入
#[salsa::input]
pub struct BoundaryBlockInput {
    pub file_id: FileId,
    pub boundary_id: BoundaryId,
    #[return_ref]
    pub subtree: EvictableGreenHandle,
    #[return_ref]
    pub ast_ids: EvictableAstIdMapHandle,
    /// 纯语法局部导入清单（供 08 按需加载与 L2BodyFactsKey 计算）
    #[return_ref]
    pub local_imports: Arc<[RawImportSpec]>,
}
```

##### 1.1 语义循环依赖恢复协议（分区 Tarjan SCC + 规范序集中求解 + 局部类型环截断）
| 潜在成环层级 | 典型触发场景 | 确定性恢复策略（入口顺序无关且 $O(V+E)$ ） |
| ------ | ------ | ------ |
| **跨文件模块/包接口环**（`module_interface` / `package_scope_graph`） | Python 互相 import、Go 同包多文件互引、`.lig` 循环导入 | **分区 Tarjan SCC + 规范序集中不动点求解** ：<br>1. `file_import_edges(file)` 仅读取 `FileSkeletonInput` 原始顶层导入构建有向边；<br>2. 按 Durability 分区凝聚：`external_scc_graph(root_id)`（HIGH）独立凝聚外部依赖源根；`workspace_scc_graph()`（LOW）单次 $O(V_{ws}+E_{ws})$ 凝聚工作区单元并归一化为升序键 `CanonicalSccKey = Arc<[UnitId]>`；`unit_scc_key(unit_id)` $O(1)$ 投影；<br>3. 单一查询 `resolve_scc_interfaces(scc_key)` 按规范顺序执行有界不动点迭代（上限 `MAX_CYCLE_ITERS = 8`，消费 `has_self_attr_write == true` 块的 Layer 2a 摘要）；超限保留已收敛子集并发非致命诊断；<br>4. 各成员 `module_interface(file)` 直接投影自 `resolve_scc_interfaces(scc_key)`。 |
| **块内/类型别名环**（`resolve_type_term` / `body_semantic_resolution`） | 递归类型别名、自引用泛型约束、无注解互递归推导 | **局部 `cycle_fn` 截断回退** ：检测到环或触及 `MAX_TYPE_TERM_DEPTH`（16）/ `MAX_TYPE_TERM_NODES`（64）时，在环断点返回 `TypeTerm::Dynamic`（外层具名类型保留 `Nominal` 壳）并发 `Diagnostic::CyclicTypeDefinition`。 |

多线程从环上任意文件切入均命中同一 `resolve_scc_interfaces(CanonicalSccKey)` 查询，产出的 `ModuleInterfaceGraph` 与 L2 缓存键哈希字节级一致。

--------------------------------------------------------------------------------

#### 2. 接缝二：Pull（Salsa）↔ Push（增量 Datalog）桥接器
`DatalogBridge` 隔离 Salsa 按需拉取模型与 Datalog 推送模型，保证 Salsa 数据库与磁盘缓存会话无关并支持多会话并发共享：
1. **会话级游标与零拷贝 `AppliedFacts` 索引** ：
   * 每个 `DatalogSession` 维护私有双向表 `BoundaryInternTable`（`(FileId, BoundaryId)` ↔ `BoundaryInternId(u32)`）。
   * `AppliedFacts` 仅存储 `(BoundaryInternId, CanonicalPredicateKey) -> (LastSyncedRevision, Arc<SessionAgnosticFactSlice>)`， **直接复用 Salsa Layer 4 已驻留的会话无关切片引用，绝不在会话层长期保留第二份打包切片副本** 。
2. **变更块按需打包与 $O(k)$ 归并 Diff** ：
   * 仅当某 `(Boundary, PredicateKey)` 的 Salsa 切片指针（`Arc::ptr_eq`）或内容发生变化时，Bridge 才在栈/临时缓冲区内将旧切片与新切片按 `BoundaryInternTable` 线性打包为 64 位 `SessionAstId` 序列，执行 $O(k)$ 双指针有序归并 Diff 挤出 `(+Added, -Removed)` 批量 Delta 推入 Z-Set + DRed 内核，随后立即释放临时打包缓冲并更新 `AppliedFacts` 中的 `Arc` 指针。
3. **多会话零干扰共享** ：多个独立 `DatalogSession`（如常驻安全审计 + 一次性 Codemod）可挂载于同一 Salsa 实例，共享全部语法树、接口图、块级语义、CFG 与 Layer 4 事实切片缓存。

--------------------------------------------------------------------------------

#### 3. 百万行代码库内存模型与持久化磁盘缓存
##### 3.1 三层温冷数据分级、全栈预算驱逐、MVCC 钉住与延迟坐标解析
| 层级 | 适用文件 | 常驻内存内容 | 内存管理策略 |
| ------ | ------ | ------ | ------ |
| **Hot（热文件）** | 当前打开、近期编辑或 Codemod 文件 | 完整 `LigninFileTree` + 驻留的 Layer 3 块级语义 + `Arc<str>` 文本 | 常驻内存，支持亚毫秒级 Tier 1 原位块重解析与 Overlay 重写 |
| **Warm（温文件）** | 被导入依赖或已扫描的其他文件 | 轻量 `ModuleInterfaceGraph` + 活跃查询 `SessionAgnosticFactSlice`；`GreenArena`、`LocalAstIdMap` 与 Layer 3 块级语义按 LRU 无锁驱逐释放 | 驱逐不修改 Salsa Input、不推进 Revision；需要重读时经 `FileHandleRegistry` 以 $O(N)$ 同文件批量回填确定性重建 |
| **Cold（冷文件）** | 尚未引用或触及的文件 | 仅存 VFS 路径、语言标识与 `ContentHash` | 零解析开销、近乎零内存占用 |

* **Warm 态全栈预算驱逐（`GreenArena` + Layer 3 块级语义）** ：
  * 除 `EvictableGreenHandle` 封装的 `GreenArena` 与 `LocalAstIdMap` 外，Layer 3 的 `body_scope_graph(block)` 与 `body_semantic_resolution(block)` 同样采用轻句柄 `EvictableBodySemHandle`（按块摘要判等、支持无锁 `ArcSwapOption` 驱逐）纳入 `ArenaBudgetLru` 统一计费。
  * 当 Warm 文件的块级 Layer 4 事实切片（`SessionAgnosticFactSlice`）已完成投影且块进入非活跃态时，`ArenaBudgetLru` 按 LRU 依次释放其 `GreenArena`、`LocalAstIdMap` 与 Layer 3 `BodyScopeGraph`/`ResolvedBody`，仅保留极轻量的 `ModuleInterfaceGraph` 与活跃查询所需的事实切片，确保百万行代码库在 Warm 态下总常驻 RSS 稳定落在预算内（见 10 §1）。
* **同文件批量回填重物化（Coalesced Rematerialization）** ：`lignin-db` 维护按 `FileId` 64 分片的弱引用表 `FileHandleRegistry`（登记 `(BoundaryId, StructuralDigest128, Weak<...>)`）。单块触发重物化时仅执行 1 次整文件重解析，并一次性回填该文件下全部摘要匹配的存活 `Weak` 句柄，将顺序访问同文件 $K$ 个已驱逐块的开销控制在 $O(N)$ 。
* **并发 MVCC 快照钉住与冷盘外漂移取消** ：
  * **Hot 文件（内存态文本）** ：每次创建只读 `WorkspaceSnapshot` 时绑定对应 `VfsRevision`。写入事务覆写内存态 Hot 文件时，旧版本的 `Arc<str>` 文本与已驻留的 `EvictableGreenHandle` 在所有早于新 Revision 的活跃快照释放前保持引用计数钉住，确保旧快照无阻塞读取。
  * **Warm 已驱逐文件与外部磁盘变更** ：若 Warm 文件的 `GreenArena` 与源码文本均已释放至冷盘，且在旧快照活跃期间底层文件被写入事务或宿主机外部进程修改，旧快照触发 `materialize()` 回盘校验 `ContentHash` 失配（`ExternalDrift`）时，直接经由 Salsa 原生协同取消机制（`salsa::Cancelled::throw()`）安全 unwind（零错误 Memo 污染），交由顶层协调器在新 Revision 上重试。架构不对外部已覆写冷盘尝试回读旧文本。
* **展现层延迟坐标解析（`resolve_spans`）** ：Salsa 与 Datalog 全程只流转位置无关 ID。仅在输出诊断、FFI 导出或构建 Unified Diff 时按 `FileId` 分组调用 `WorkspaceSnapshot::resolve_spans(&[CanonicalAstId])`：Hot 文件 $O(1)$ 查 `BoundaryTable` + `LineIndex`；Warm 驱逐文件仅对命中诊断的少量文件执行一次临时扫描后立即释放 Arena。
* **边界粒度与身份约束** ：衔接 02 §5.1 与 03 §2.1，短小 Lambda/内联闭包不开独立 Salsa 块，`BoundaryId` 锁定域分离 BLAKE3-64 复合路径锚定（零值映射为 1）。

##### 3.2 Salsa 三级 Durability 分级
* **`Durability::HIGH`** ：标准库与只读第三方依赖（GOROOT/pkg/mod、Python stdlib/site-packages/`.pyi` 桩）及 `external_scc_graph`。
* **`Durability::MEDIUM`** ：工作区配置、内置/第三方 `.lig` 文法定义、Tier B `.wasm` 插件摘要、LigninQL 规则包。
* **`Durability::LOW`** ：业务源码与 `workspace_scc_graph`。

##### 3.3 分片无锁单调驻留器
* **单调递增无复用不变量** ：`SymbolId(u32)` 与 `TypeTermId(u32)` 由分片无锁并发驻留表单调递增分配（同时缓存 `TypeTermDigest128`），在数据库实例生命周期内永不回收复用，从根源消除跨 Salsa Memo 与并发快照的悬垂编号风险。
* **长驻 Daemon 软水位换代** ：在持续运行的 Daemon / Watch 模式下，当驻留表累计内存达到可配置软水位（默认 256 MB）且处于无活跃事务的静默窗口时，执行一次原子冷库换代——重建 Salsa 实例与驻留表，并借助 `.lignin-cache/` 双层持久化缓存快速恢复。

##### 3.4 分片 KV/Packfile 双层持久化磁盘缓存（`.lignin-cache/`）
面向 CI / CLI 热启动（基准线见 10 §1：轻量查询集 ≤ 2.0 s / 重型递归查询集 ≤ 4.5 s），仅落盘紧凑语义与事实产物（以及动态加载第三方 `.lig` 源码经 `lignin-grammar-lower` 产出的本地可重建 `ParserLir` / `SemFactTables` 缓存项，按 `lignin_version` 与 `.lig` 源码哈希失效重建，非对外分发格式），不落盘重型 `GreenArena`。

###### 3.4.1 底层存储介质
底层采用 **嵌入式分片 KV / Packfile 引擎** （如纯 Rust `redb` 或分片定长索引 + 只追加 Packfile），避免按源文件散碎落盘引发小文件 I/O 风暴。

###### 3.4.2 跨进程规范谓词键、双层四键与块级传递依赖索引
```rust
/// 跨进程确定性规范谓词键（替代瞬态 PredicateId）
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub struct CanonicalPredicateKey(pub u64);

impl CanonicalPredicateKey {
    pub fn compute(namespace: &str, name: &str, arity: u8, schema_version: u16) -> Self {
        let mut h = blake3::Hasher::new();
        h.update(b"lignin.pred.v1\0");
        h.update(namespace.as_bytes());
        h.update(b"\0");
        h.update(name.as_bytes());
        h.update(&[arity]);
        h.update(&schema_version.to_le_bytes());
        let out = h.finalize();
        Self(u64::from_le_bytes(out.as_bytes()[..8].try_into().unwrap()))
    }
}

/// L1-A 核心键：单文件固定原始语法摘要（L1FileHeader + RawModuleInterface + 稀疏 Layer 2a 摘要）
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct L1CoreKey {
    pub lignin_version: u32,
    pub grammar_digest: Digest32,    // 内置或动态加载的 `.lig` 源码集 SHA-256 哈希，不含 Tier B Hook
    pub syntax_target_hash: u64,     // Go 等仅按构建标签过滤拓扑的语言固定为 0
    pub file_content_hash: Digest32,
}

/// L1-A 落盘头：支撑 CI 热启动零解析构造预驱逐态 Salsa Inputs（parse_file == 0）
#[derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub struct L1FileHeader {
    pub skeleton_digest: StructuralDigest128,
    pub boundaries: Box<[L1BoundaryMeta]>,
}

#[derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub struct L1BoundaryMeta {
    pub boundary_id: BoundaryId,
    pub rule_id: RuleId,
    pub digest: StructuralDigest128,
    pub has_self_attr_write: bool,
    pub local_imports: Box<[RawImportSpec]>,
}

/// L1-B 按需事实切片键（对应 CachedArtifactEnvelope<FileFactSlicePack>）
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct L1FactSliceKey {
    pub l1_core_hash: Digest32,
    pub predicate_key: CanonicalPredicateKey,
}

/// L2-A SCC 级接口缓存键（对应 CanonicalSccKey 下全部成员的 ModuleInterfaceGraph 与 stub_entry_scopes）
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct L2SccInterfaceKey {
    pub lignin_version: u32,
    pub scc_members_l1_merkle: Digest32,
    pub tier_b_plugin_digest: Digest32,
    pub scc_unit_layout_hash: u64,
    pub scc_macro_context_hash: Digest32,
    pub external_upstream_interface_hash: Digest32,
}

/// L2-B 单文件跨文件语义与事实切片缓存键
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct L2BodyFactsKey {
    pub file_l1_core_hash: Digest32,
    pub own_scc_interface_hash: Digest32,
    /// 文件顶层导入 + 全部块内 local_imports 命中的直接上游 SCC ModuleInterfaceGraph Merkle 哈希
    pub body_imported_interfaces_hash: Digest32,
    pub unit_layout_hash: u64,
    pub tier_b_plugin_digest: Digest32,
    pub macro_context_hash: Digest32,
    pub predicate_key: CanonicalPredicateKey,
}

/// 文件级聚合事实切片包（文件级共享 SCC 字典 + 块级精确依赖下标）
#[derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub struct FileFactSlicePack {
    /// 文件内去重后的传递上游 SCC 清单（L1 切片为空；L2 切片记录本文件各块引用的传递 SCC）
    pub transitive_sccs: Box<[(CanonicalUnitKey, Digest32)]>,
    /// 按 BoundaryId 升序排列的块级会话无关事实切片
    pub blocks: Box<[BlockFactSliceEntry]>,
}

#[derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub struct BlockFactSliceEntry {
    pub boundary_id: BoundaryId,
    /// 本块实际依赖的 `transitive_sccs` 下标列表：
    /// 命中缓存后仅对本块引用的 SCC 执行校验并补录 Salsa 依赖边，彻底保持防火墙 1 的块级隔离
    pub dep_scc_indices: Box<[u16]>,
    pub slice: SerializedFactSlice,
}
```
**零解析 CI 热启动水合、`HydratedPackCache` 单次重定位与块级传递依赖校验协议** ：
1. VFS 计算 `file_content_hash` 并查询 `L1CoreKey`；命中文件跳过 `SyntaxDriver::parse_file`，直接由 `L1FileHeader` 经 `EvictableGreenHandle::new_evicted(...)` 构造预驱逐态输入。
2. 文件首个块命中 `L1FactSliceKey` 或 `L2BodyFactsKey` 时，整文件仅执行 1 次 `CachedArtifactEnvelope<FileFactSlicePack>` 的 Single-Pass Relocate 并缓存于 LRU 控容的 `HydratedPackCache`；同文件其余块按 `BoundaryId` 以 $O(\log B)$ 读取。
3. 命中 `L2BodyFactsKey` 的目标块返回前，仅遍历该块 `entry.dep_scc_indices` 指向的 `pack.transitive_sccs[idx]` 条目 `(anchor_unit, expected_hash)`：经 Salsa Tracked Query 调用 `resolve_scc_interfaces(db, unit_scc_key(db, unit_id)).interface_digest` 校验相等；失配则放弃该块缓存并回落重算。该机制既拦截 `A → B → C` 跨多跳传递类型投毒，又仅对实际依赖对应 SCC 的块补录 Salsa 依赖边，保持防火墙 1 的块级隔离（同文件其余无关块零失效）。

###### 3.4.3 全维可重定位落盘信封（`CachedArtifactEnvelope`）
进程内瞬态 ID（`FileId`、`UnitId`、`SymbolId`、`TypeTermId`）均不直接裸写盘，统一经 `rkyv` 归档与局部字典封装：
```rust
#[derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize, Clone, Copy, Debug)]
pub struct SerializedAstId {
    pub local_file: LocalFileIdx,
    pub boundary: BoundaryId,
    pub local: LocalNodeIndex,
}

#[derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub struct CachedArtifactEnvelope<T> {
    pub local_files: Box<[VfsPath]>,
    pub local_units: Box<[CanonicalUnitKey]>,
    pub local_strings: Box<[Box<str>]>,
    pub local_type_terms: Box<[SerializedTypeTerm]>,
    pub payload: T,
}
```
跨进程读取时按 `rkyv` 归档字节视图将 `local_files`/`local_units` 映射至当前 `Vfs`/`WorkspaceLayout`（任一路径缺失即判未命中），批量驻留 `local_strings`/`local_type_terms` 生成线性重映射表，再单遍线性扫描载荷还原进程内 ID。

--------------------------------------------------------------------------------

#### 4. 批量原子事务、并发取消与跨平台隔离墙
##### 4.1 批量原子事务（`Workspace::transaction`）
`workspace.transaction(|tx| { ... })` 批量收集 VFS 增删改、并行执行热文件 Tier 1/2 重解析与冷文件指纹更新（并保留内存中受活跃旧快照引用的 Hot 文件旧 `Arc<str>`）；`commit()` 仅推进单次 Salsa Revision 并在下次查询前触发单次 Datalog 批量 Delta 推送。

##### 4.2 MVCC 快照并行、协同取消与 WASM 透明降级
* **MVCC 单写多读** ：主写入端持有可变 `Workspace`；工作线程克隆只读 `WorkspaceSnapshot` 并行执行解析、语义求解、CFG 与 EDB 投影。
* **协同取消** ：新编辑、新事务或冷盘 `ExternalDrift` 到达时置位 Salsa 取消标记并触发原生 unwind，旧快照在下一检查点安全退出并释放引用计数钉住，无脏状态或 Memo 污染。
* **WASM 单线程透明降级** ：原生默认启用 Rayon 与并发分片驻留器；`wasm32` 目标经 `ParallelRuntime` 透明降级为单线程顺序调度器。

##### 4.3 跨语言 FFI 隔离墙（PyO3 / NAPI-RS / UniFFI / WASM）
不向 FFI 边界泄漏 Salsa `&dyn Db` 或生命周期 `'a`，所有绑定统一收敛于 **4 个 `'static + Send + Sync` 不透明句柄** ：
1. **`Workspace`** ：管理 VFS、热文件树、批量事务与磁盘缓存开关。
2. **`WorkspaceSnapshot`** ：不可变只读并发查询句柄（对外暴露批量 `resolve_spans`）。
3. **`AstNodeHandle` / 生成强类型绑定** ：封装 16 字节 `GreenSubtree` 与偏移。
4. **`QuerySession` / `RewritePlan`** ：批量序列化返回诊断列表、绑定元组与 Unified Diff。
