# 07 - Cargo Workspace 拆分与 Stage 0 自举契约（End-State Spec）

**核心定位**：将 01～06 与 09 的架构设计落地为严格的 Rust Cargo Workspace 工程拓扑，以**无环依赖 DAG**、**四道分层 Core Trait 边界**、**`ParserLir` 单降低 + 三薄机械发射器**与**基于 `SExprView` 共享解码器的全语法 Stage 0 → Stage 1 → Stage 2 字节级不动点自举契约**固化编译边界与跨平台解耦。

---

## 1. Cargo Workspace 六层无环依赖拓扑（Strict DAG）

1. **禁止循环依赖**：所有官方语言包将全纯 Rust 生成代码签入仓库（`src/generated/`，含 `lignin-lir-rust` 发射的扁平 Rust 解析器 `parser_lir.rs`，以及 `lignin-schema-emit` 发射的纯 Schema 强类型 AST 视图 `ast.rs` 与静态 `sem_tables.rs`），无反向依赖 `lignin-codegen` 的 `build.rs`，亦无私有二进制语言包格式；语言驱动 Trait 按层级拆分（L1 `SyntaxDriver` / L2 `SemanticDriver` / L2 会话无关 `FactProjector` → L5 `LanguageBundle`），L1 `lignin-std` 零反向依赖。
2. **共享解码器、三级 IR 与单降低三薄目标拆分**：
   * 依托 `.lig` 的纯 S 表达式同构性，在 `lignin-grammar-ir` 定义只读 `SExprView` Trait、唯一完整表单解码器（`SExprView` → `SurfaceGrammarIr`）与三级 IR（`SurfaceGrammarIr` → `CompiledGrammarIr` → 27 指令结构化 **`ParserLir`** + `SemFactTables`）。
   * 全部语法校验与解析语义降低（8 项静态校验、字面量反查、无状态 DFA + SIMD 自环识别、`(with-lex-mode ...)`、`(@layout-block ...)`、两类声明式 ASI、RD/Pratt、Cover Grammar 事件重塑、四层错误恢复、块增量）**唯一一次**完成于 `lignin-grammar-lower`，产出 `LirModule`（`ParserLir`）与 `SemFactTables`（L2 语义与事实规则表）。
   * `ParserLir` 向下机械驱动三条约 300–500 行的薄目标发射器：`lignin-lir-rust`（内置语言扁平 Rust AOT）、`lignin-lir-cranelift`（原生第三方 `.lig` 源码加载后零拷贝 JIT）与 `lignin-lir-wasm`（经 `lignin compile --target wasm` 直出标准 `.wasm` 供浏览器端加载），彻底取代旧式高层 Rust 解析器代码生成与独立解释器。
3. **API 渐进解耦与跨平台隔离**：语言包经 `sem` / `ql` Feature 逐层解耦（`--no-default-features` 支持不启动 Salsa/语义层的单文件 L1 无损解析）；多线程（Rayon）与磁盘 I/O 隔离于 `lignin-base` 调度抽象与 `lignin-db`，原生端零外部 C 编译器依赖，核心算法 Crate 原生支持 `wasm32`。

### 1.1 分层 Crate 清单（依赖严格单向由上向下）

| 层级 | Crate 名称 | 核心职责 | 直接内部依赖 |
| ------ | ------ | ------ | ------ |
| **L0 基础原语** | `lignin-base` | `FileId`、`BoundaryId`（BLAKE3-64）、`CanonicalAstId`、`SessionAstId`、`CanonicalPredicateKey`、`StructuralDigest128`、`TextRange`、`LineIndex`（UTF-8/UTF-16/Scalar $O(\log L)$ 互转）、`SymbolId`、`TypeTermId`、`EncodedBoundaryState`、`Diagnostic`、单调驻留器（缓存 `TypeTermDigest128`）与 `ParallelRuntime` | 无（零 `std::fs`） |
| **L1 无损树与语法标准接口** | `lignin-syntax` | Safe Rust 紧凑 `GreenArena`（双独立文本池、`BoundaryStub`、`bytemuck` SIMD `StructuralDigest128`）、`TaggedSlot`、`GreenSubtree`、`SyntaxNode`、`FlatEvent` / `ScanCacheEntry` / `ParseCheckpoint` / `LirRuntimeCtx` 扁平 ABI、`simd` 7 条批量扫描原语、`TreeSink`（单遍组装与多级 `DEDENT` 阈值分层尾注释切分）、`BoundaryTable`、`LocalAstIdMap`、`ParseBoundaryState` 与 Tier 1/2 块增量、Overlay 重写与 `compact_with_origin_map` | `lignin-base` |
|  | `lignin-std` | Universal AST Traits（L1/L2/L3 含 `CleanupScope`/`ExceptionEdge`/`Branch::falls_through()`）、`SyntaxResult<T>`、`AstList<T>`、L1 `StaticSyntaxLanguage` 与 `SyntaxDriver`、布局度量原语（`LayoutFrame` / `visual_cols_dual`）与 `ParseBoundaryState` 编解码 | `lignin-base`, `lignin-syntax` |
| **L2 语义与查询内核** | `lignin-sem` | `SemanticBuildCtx<'a>`、L2 `StaticSemanticLanguage` 与 `SemanticDriver`、数据驱动 `TableDrivenSemanticDriver`（零拷贝遍历宿主 `GreenArena` 执行 `SemFactTables`）、`ModuleInterfaceGraph`（`stub_entry_scopes`）、稀疏 Layer 2a `BoundaryInterfaceSummary`、`BodyScopeGraph`、路径正则 DFA + 遮蔽偏序求解器、`TypeTerm` / `TypeTermDigest128` 归约器、Narrowing Scope、基于 L3 Traits 的块内轻量 CFG 与 $O(N)$ Euler 序支配树构建器 | `lignin-base`, `lignin-syntax`, `lignin-std` |
|  | `lignin-ql` | L2 会话无关 `FactProjector` 与数据驱动 `TableDrivenFactProjector`（消费 `SemFactTables`）、LigninQL（`.ligq`）S 表达式解析器、脱糖编译器、按需规划器、混合增量 Datalog 内核（Z-Set + DRed/30% 与预算熔断全 Delta 重算、May-Leak 可达性规则、跨运行确定性 Functor 排序）、`RewritePlan` 与四重提交安全守卫 | `lignin-base`, `lignin-syntax`, `lignin-std`, `lignin-sem` |
| **L3 语言前端包** | `lignin-lang-lig` | `.lig` 自身纯 Rust 生成前端：纯 Schema 强类型 AST 视图（`ast.rs`）、扁平 Rust L1 执行体（`parser_lir.rs`，无状态 DFA + `delimited` `#rx#*"..."#*` + LL(1)/固定 `peek`）、静态 `SemFactTables`（`sem_tables.rs`）与分层驱动 Trait（签入 `src/generated/`） | `lignin-base`, `lignin-syntax`, `lignin-std`；可选 `lignin-sem`（`sem`）、`lignin-ql`（`ql`） |
|  | `lignin-lang-python` | Python 纯 Rust 生成前端（`ast.rs` + 扁平 Rust `parser_lir.rs` 含 `(@layout-block ...)` 与 `(with-lex-mode ...)` + 静态 `sem_tables.rs` 与压缩 Typeshed 桩） | 同上（支持 `--no-default-features` 单文件纯语法模式） |
|  | `lignin-lang-go` | Go 纯 Rust 生成前端（`ast.rs` + 扁平 Rust `parser_lir.rs` 含词法触发型 ASI / Cover Grammar + 静态 `sem_tables.rs`） | 同上（支持 `--no-default-features` 单文件纯语法模式） |
| **L4 编译器、三薄发射器与自举链** | `lignin-grammar-ir` | 定义 `SExprView` 只读抽象、唯一共享完整表单解码器（`SExprView` → `SurfaceGrammarIr`）、三级 IR（`SurfaceGrammarIr` / `CompiledGrammarIr` / 27 指令结构化 `ParserLir` + `SemFactTables`）与内部 IR 结构健全性断言（`assert_lir_well_formed`） | `lignin-base`, `lignin-std` |
|  | `lignin-grammar-lower` | 唯一共享静态校验与降低器：8 项静态校验、字面量静态 token 反查、模板展开、正则→无状态 DFA/Unicode 等价类 + SIMD 自环识别、FIRST/FOLLOW、前缀 `peek` 两级跳转表合并、全量降低至 `ParserLir` 与 `SemFactTables` | `lignin-base`, `lignin-std`, `lignin-grammar-ir` |
|  | `lignin-schema-emit` | 确定性纯 Schema 视图与静态语义表发射器：消费 `CompiledGrammarIr` 与 `SemFactTables`，输出零控制流的 `ast.rs`（`struct`/`enum`/常量下标访问器与 Universal Trait 外观）及 `sem_tables.rs` 静态 Rust 常量 | `lignin-grammar-ir` |
|  | `lignin-lir-rust` | 确定性扁平 Rust 机械发射器（~300–500 行）：消费 `ParserLir`，输出零泛型/零生命周期/零溢出检查的平直标量函数与静态常量表（`parser_lir.rs`），白嫖 `rustc` 内置 LLVM `-O3` 与 SIMD 内联 | `lignin-grammar-ir` |
|  | `lignin-lir-cranelift` | 原生端第三方 `.lig` JIT 后端（可选 `jit` Feature，~300–500 行）：消费经 `lignin-grammar-lower`（及 `.lignin-cache/` 本地缓存）产出的 `ParserLir`，毫秒级 JIT 为零拷贝原生机器码（支持 `x86_64`/`aarch64`/`riscv64`/`s390x`），实现 `SyntaxDriver` 并组合宿主侧 `SemFactTables` | `lignin-base`, `lignin-syntax`, `lignin-std`, `lignin-grammar-ir`, `cranelift-jit`；可选 `lignin-sem`、`lignin-ql` |
|  | `lignin-lir-wasm` | `wasm32` 目标机械发射器（~300–500 行）：消费 `ParserLir` 与 `SemFactTables`，经 `wasm-encoder` 直出标准 `.wasm` 模块（导出 L1 解析入口、内联 Wasm SIMD128 辅助与只读 `sem_fact_tables` 数据段），由 `lignin compile --target wasm` 离线产出供浏览器宿主同步预实例化 | `lignin-base`, `lignin-syntax`, `lignin-std`, `lignin-grammar-ir`, `wasm-encoder` |
|  | `lignin-codegen` | 正式 `.lig` 编译器前端：经 `lignin-lang-lig` 解析 `.lig` 为无损 CST，通过极薄 `CstSExprAdapter (impl SExprView)` 复用共享表单解码器与降低器，输出官方语言包纯 Rust 代码或标准 `.wasm` 浏览器包 | `lignin-grammar-ir`, `lignin-grammar-lower`, `lignin-schema-emit`, `lignin-lir-rust`, `lignin-lir-wasm`, `lignin-lang-lig`, `lignin-sem` |
|  | `lignin-bootstrap-stage0` | 极简手写 S 表达式引导 Reader（约 150 行，覆盖 02 §1.1 的 6 类基础 Reader Token 及 `#rx#*"..."#*` 原始正则），产出 `RawSExpr (impl SExprView)` 直通共享表单解码器与降低器，原生支持 100% 完整 `.lig` 语法 | `lignin-grammar-ir`, `lignin-grammar-lower`, `lignin-schema-emit`, `lignin-lir-rust` |
| **L5 增量调度与分发** | `lignin-db` | Salsa 全链路数据库（`LanguageBundle`）、`SyntaxIngestionLayer`、`EvictableGreenHandle`/`EvictableBodySemHandle` + `FileHandleRegistry` + `ArenaBudgetLru`、`resolve_spans`、分区 Tarjan SCC 环求解、零拷贝 `DatalogBridge`、分片 KV/Packfile 缓存（`rkyv` + `redb` + `FileFactSlicePack` 块级索引 + `CachedArtifactEnvelope` + 第三方 `.lig` 本地降低缓存）、项目发现（08）、批量事务与协同取消 | `lignin-base`..`lignin-ql`, `salsa`, `redb`；可选 `lignin-grammar-lower` + `lignin-lir-cranelift`（`jit`） |
|  | `lignin-cli` | 统一命令行工具（`lignin check` / `query` / `rewrite` / ``compile --target rust | wasm``） | `lignin-db`, `lignin-codegen` |
|  | `lignin-ffi-*` / `lignin-wasm` | PyO3 / NAPI-RS / UniFFI / wasm-bindgen 薄封装，隔离于 06 §4.3 的 4 个 `'static` 句柄之后 | `lignin-db` |
|  | `xtask` | 工程编排工具（`bootstrap` / `verify-fixpoint` / `codegen` / `verify-lir`） | `lignin-codegen`, `lignin-bootstrap-stage0`, `lignin-lir-cranelift`, `lignin-lir-wasm` |

### 1.2 四项工程策略

1. **生成代码签入仓库（Checked-in `src/generated/`）**：官方语言包生成代码（`ast.rs`、`parser_lir.rs` 与 `sem_tables.rs`，全纯 Rust、无私有二进制包）签入版本控制，由 `cargo xtask codegen` 刷新，CI 以 `git diff --exit-code` 校验同步性，保证零 `build.rs`、零 C 工具链、无循环依赖。
2. **扁平 Rust 编译 Profile 优化**：`lignin-lir-rust` 生成的模块顶部标注 `#![allow(warnings)]`，按规则拆分为短小平直标量函数（严禁单函数巨型 `loop { match pc }` 触发 MIR/LLVM 超线性退化）；Workspace 根 `Cargo.toml` 为生成语言包配置 `[profile.dev.package.lignin-lang-*] debug = 0, opt-level = 2, overflow-checks = false`，消除 Debug 模式编译耗时与性能悬崖。
3. **长期保留极简 `lignin-bootstrap-stage0`**：全部表单解码与降低逻辑均下沉至共享 `lignin-grammar-ir` / `lignin-grammar-lower`，Stage 0 仅保留极简 S-expr Reader（产出 `SExprView`），定期执行冷启动验证且零双份前端漂移风险。
4. **`sem` / `ql` Feature API 分层解耦**：语言包默认开启 `sem + ql`，支持以 `--no-default-features` 仅调用单文件 L1 无损解析（不依赖 Salsa/语义层）；原生端第三方 `.lig` 热加载经 `jit` Feature 按需开启 `lignin-lir-cranelift`，内置静态语言二进制默认零 JIT / 零 WASM 运行时依赖。

---

## 2. 四道核心 Trait 边界契约

### 2.1 分层无环语言驱动契约（`SyntaxDriver` / `SemanticDriver` / `FactProjector` → `LanguageBundle`）

```rust
// =========================================================================
// 位于 L1: crates/lignin-std（零 lignin-sem / lignin-ql 依赖）
// =========================================================================

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct EncodedBoundaryState(pub SmallVec<[u32; 8]>);

pub trait StaticSyntaxLanguage: Copy + Eq + Hash + Send + Sync + 'static {
    type SyntaxKind: RawSyntaxKind;
    type BoundaryState: ParseBoundaryStateTrait;
    type RootNode: AstNode<Lang = Self>;

    fn language_id() -> LanguageId;
    fn grammar_digest() -> Digest32;
    fn encode_boundary_state(state: &Self::BoundaryState) -> EncodedBoundaryState;
    fn decode_boundary_state(raw: &EncodedBoundaryState) -> Self::BoundaryState;

    fn parse_file(source: &str, reuse: Option<&BoundaryReuseCtx<Self>>) -> LigninFileTree;
    fn parse_boundary(
        rule_id: RuleId,
        slice: &str,
        entry_state: &Self::BoundaryState,
        termination: BoundaryTermination,
    ) -> BoundaryParseOutput<Self::BoundaryState>;
    fn parse_template_fragment(
        rule_id: RuleId,
        snippet: &str,
        sigil: TemplateSigil,
    ) -> Result<TemplateGreenArena, TemplateError>;
}

pub trait SyntaxDriver: Send + Sync + 'static {
    fn language_id(&self) -> LanguageId;
    fn digest(&self) -> Digest32;
    fn parse_file(&self, source: &str, reuse: Option<&DynBoundaryReuseCtx>) -> LigninFileTree;
    fn parse_boundary(
        &self,
        rule_id: RuleId,
        slice: &str,
        entry_state: &EncodedBoundaryState,
        termination: BoundaryTermination,
    ) -> BoundaryParseOutput<EncodedBoundaryState>;
    fn parse_template_fragment(
        &self,
        rule_id: RuleId,
        snippet: &str,
        sigil: TemplateSigil,
    ) -> Result<TemplateGreenArena, TemplateError>;
}

pub struct StaticSyntaxAdapter<L: StaticSyntaxLanguage>(pub core::marker::PhantomData<L>);

// =========================================================================
// 位于 L2: crates/lignin-sem（内置静态表与动态加载 .lig 统一由宿主侧数据驱动执行 SemFactTables）
// =========================================================================

pub struct SemanticBuildCtx<'a> {
    pub file_id: FileId,
    pub boundary_id: BoundaryId,
    pub ast_ids: &'a LocalAstIdMap,
    pub interner: &'a ConcurrentInterner,
}

pub trait StaticSemanticLanguage: StaticSyntaxLanguage {
    fn sem_fact_tables() -> &'static SemFactTables;
    fn scope_config() -> &'static ScopeLanguageConfig;
}

pub trait SemanticDriver: Send + Sync + 'static {
    fn extract_module_interface(&self, ctx: &SemanticBuildCtx<'_>, erased_skeleton: &GreenSubtree) -> RawModuleInterface;
    fn extract_boundary_summary(&self, ctx: &SemanticBuildCtx<'_>, boundary: &GreenSubtree) -> Option<BoundaryInterfaceSummary>;
    fn build_body_scope_graph(&self, ctx: &SemanticBuildCtx<'_>, boundary: &GreenSubtree) -> BodyScopeGraph;
    fn scope_config(&self) -> &ScopeLanguageConfig;
}

// 统一数据驱动适配器：消费静态或动态 Arc<SemFactTables>，零 FFI 往返
pub struct TableDrivenSemanticDriver { /* tables: Arc<SemFactTables>, scope_config: ScopeLanguageConfig */ }

// =========================================================================
// 位于 L2: crates/lignin-ql
// =========================================================================

pub trait FactProjector: Send + Sync + 'static {
    fn project_boundary_facts(
        &self,
        ctx: &SemanticBuildCtx<'_>,
        boundary: &GreenSubtree,
        active_preds: &CanonicalPredicateSet,
        out: &mut SessionAgnosticFactSink,
    );
}

pub struct TableDrivenFactProjector { /* tables: Arc<SemFactTables> */ }

// =========================================================================
// 位于 L5: crates/lignin-db
// =========================================================================

#[derive(Clone)]
pub struct LanguageBundle {
    pub language_id: LanguageId,
    pub syntax: Arc<dyn SyntaxDriver>,
    pub semantic: Option<Arc<dyn SemanticDriver>>,
    pub facts: Option<Arc<dyn FactProjector>>,
}
```

### 2.2 `AstNode`（`lignin-syntax` ↔ `lignin-std`）

```rust
pub trait AstNode: Clone + Eq + Hash + Send + Sync + 'static {
    type Lang: StaticSyntaxLanguage;
    fn can_cast(kind: <Self::Lang as StaticSyntaxLanguage>::SyntaxKind) -> bool;
    fn cast(node: SyntaxNode) -> Option<Self>;
    fn syntax(&self) -> &SyntaxNode;
    fn is_incomplete(&self) -> bool {
        self.syntax().has_errors()
    }
}
```

### 2.3 `IncrementalFactSource`（`lignin-ql` ↔ `lignin-db`）

```rust
pub trait IncrementalFactSource {
    fn pull_dirty_slices(
        &self,
        since_rev: RevisionToken,
        active_preds: &CanonicalPredicateSet,
    ) -> DirtySliceBatch;
    fn resolve_canonical_id(&self, id: SessionAstId) -> CanonicalAstId;
    fn materialize_boundary(&self, file: FileId, boundary: BoundaryId) -> Result<GreenSubtree, RematerializeError>;
}
```

### 2.4 `ParallelRuntime`（`lignin-base` 原生/WASM 调度抽象）

经 Cargo Feature `parallel`（原生默认开启，`wasm32` 自动关闭）统一暴露 `par_map`、`par_for_each` 与分片无锁 `ConcurrentInterner`。

---

## 3. Stage 0 → Stage 1 → Stage 2 全语法自举与字节级不动点契约

仓库唯一真相源为 `grammars/lig/*.lig`，由 `cargo xtask bootstrap` / `cargo xtask verify-fixpoint` 驱动：

### 3.1 `SExprView` 共享解码器、`ParserLir` 单降低与四步全语法自举流水线

```text
[Stage 0] .lig 源码 ──► lignin-bootstrap-stage0 (极简 S-expr Reader) ──► RawSExpr (impl SExprView)
                                                                                 │
                                                                                 ▼
                                                            lignin-grammar-ir 共享完整表单解码器
                                                              SExprView ──► SurfaceGrammarIr
                                                                      ──► lignin-grammar-lower
                                                                      ──► CompiledGrammarIr
                                                                      ──► ParserLir + SemFactTables
                                                                      ──► (lignin-lir-rust + lignin-schema-emit)
                                                                                 ▲
[Stage 1/2] .lig 源码 ──► lignin-lang-lig (无损红绿树 CST) ──► CstSExprAdapter (impl SExprView)
```

1. **Stage 0（全语法冷启动引导）**：`lignin-bootstrap-stage0` 仅读取 02 §1.1 约定的 6 类基础 S-expr Reader Token（含 `#rx#*"..."#*` 计数定界原始正则）产出 `RawSExpr (impl SExprView)` → 经 `lignin-grammar-ir` 共享完整表单解码器产出 `SurfaceGrammarIr` → 经 `lignin-grammar-lower` 产出 `CompiledGrammarIr`、`ParserLir` 与 `SemFactTables` → 经 `lignin-lir-rust` + `lignin-schema-emit` 输出 `target/bootstrap/stage0/`（全纯 Rust 产物：`parser_lir.rs`、`ast.rs` 与 `sem_tables.rs`）。
   * **全语法无子集限制**：因表单解码器唯一且共享，Stage 0 原生支持 **100% 完整 `.lig` 语法**（含 `pratt`、`with-lex-mode`、`@layout-block`、`asi`、`delimited`、`typing`、Narrowing Scope 与 `(@contributes-interface)`），彻底取消冻结 Stage-0 子集限制；Stage 0 严禁重复实现任何表单语义解码、正则→DFA、Unicode 等价类、模板展开或 FIRST/FOLLOW 算法。
   * **唯一最小词法自指边界**：只要 `grammars/lig/*.lig` 自身源码保持在 02 §1.1 的 6 类基础 Reader 词法内（含 `#rx#*"..."#*`），Stage 0 Reader 长期免维护；仅在扩展 `.lig` 自身新 Reader 词法形态时需同步更新约十余行 Reader 读取逻辑。
   * **`.lig` 自身特性覆盖边界**：`grammars/lig/*.lig` 自身直接使用 `delimited`（`#rx#*"..."#*`）、`scope`、`typing`（支撑 `(impl ...)` 的 Type-as-Scope 成员访问）及 `impl`；仅 `pratt`、`with-lex-mode`、`@layout-block` 与 `asi` 因纯 S 表达式语法天然无中缀优先级、嵌套词法模式与缩进/ASI，由 Python/Go 目标语言前端验证。
2. **Stage 1（首次自举编译）**：将 Stage 0 产物装入 `lignin-lang-lig`，编译正式 `lignin-codegen`（通过 `CstSExprAdapter` 接入共享解码器）并编译 `grammars/lig/*.lig` → `target/bootstrap/stage1/`。
3. **Stage 2（不动点闭环验证）**：将 Stage 1 产物装入 `lignin-lang-lig`，重新编译正式 `lignin-codegen` 并编译 `grammars/lig/*.lig` → `target/bootstrap/stage2/`。
4. **不动点断言**：`stage1/` 与 `stage2/` 所有生成产物（`parser_lir.rs`、`ast.rs` 与 `sem_tables.rs`）SHA-256 逐字节一致；Stage 2 解析 `grammars/lig/*.lig` 字节无损且零诊断；`stage2/` 与 `crates/lignin-lang-lig/src/generated/` 逐字节一致。

### 3.2 确定性发射与 CI 五条门禁

1. **确定性容器**：`lignin-grammar-lower`、`lignin-schema-emit` 与三条 `lignin-lir-*` 发射器全链路禁止遍历随机哈希盐值的 `HashMap`/`HashSet`，统一使用 `BTreeMap`/`BTreeSet` 或 `IndexMap`。
2. **零环境元数据**：生成文件头仅允许写入 `// @generated by lignin-codegen (grammar_hash: <sha256>) — DO NOT EDIT` 与 `#![allow(warnings)]`。
3. **自包含排版**：发射器内置固定缩进与换行规则，不依赖宿主机 `rustfmt` 版本。
4. **CI 自举与无环编译门禁**：任何涉及文法、IR、降低器、发射器或 Stage 0 的提交均触发 `verify-fixpoint` 以及 `--all-features` / `--no-default-features` 双模式编译检查。
5. **`ParserLir` 三目标指令一致性与运行期安全守卫门禁（`cargo xtask verify-lir`）**：验证全部 27 条 `ParserLir` 指令与 7 条 SIMD 扫描原语在 `lignin-lir-rust`、`lignin-lir-cranelift` 与 `lignin-lir-wasm` 下产出的 `FlatEvent`、`StructuralDigest128`、`CanonicalAstId` 与 `Diagnostic` 逐字节一致，并执行内部 IR 健全性断言及超深嵌套（`> 512`）/ 布局栈溢出（`> 512`）/ 死循环输入的确定性 Trap 回归（彻底取代百万级文法变异的 fuzz-equiv，见 10 §2）。
