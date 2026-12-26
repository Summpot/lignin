### 04 - Universal AST Traits 与 Scope Graphs 语义层（End-State Spec）
**核心定位** ：通过“零拷贝 Universal AST Traits”与“声明式 Scope Graphs + Type-as-Scope 统一归约模型”，解决跨语言规则碎片化与无作用域/成员访问黑盒问题，同时保持 Salsa 签名早停与低语言适配成本。

--------------------------------------------------------------------------------

#### 1. Universal AST Traits：零拷贝语义外观
Lignin 不构造第二棵 Generic AST，内存中始终仅保留一棵无损 GreenArena 树。.lig 中的 `(impl Trait :for Node ...)` 在编译期同步生成：
1. **Rust 静态/动态多态实现** ：强类型 AST 句柄零成本实现 `lignin_std::traits::*`，透传 `SyntaxResult<T>` 与 `Option<T>` 错误语义；
2. **Datalog 关系表投影器** ：自动将实现该 Trait 的节点投影为跨语言关系表（如 `u_func_decl`、`u_call_expr`），支持与语言特有节点（如 `py::Decorator`、`go::DeferStmt`）在同一查询中混用。

##### 1.1 分层标准 Trait 体系（lignin_std::traits）
| 层级 | 核心 Trait | 异构语法兼容设计 |
| ------ | ------ | ------ |
| **L1：声明与绑定** | SymbolDecl、FunctionDecl、TypeDecl、VarDecl、ParamDecl、ImportDecl、ExportDecl | VarDecl::bindings() 返回迭代器，原生兼容 Go 多变量声明（a, b := 1, 2）与 Python 解包赋值（a, b = f()）。 |
| **L2：表达式与引用** | CallExpr、MemberAccess、AssignExpr、IdentifierRef、Literal | 支持同一节点实现多个正交 Trait；必选子节点返回 SyntaxResult。 |
| **L3：控制流与资源清理** | Block、Branch（含 falls_through() -> bool）、Loop、ReturnLike、Jump、CleanupScope（cleanup_kind() -> DeferLifo \| FinallyBlock \| ContextManagerExit + is_unconditional_in_scope() -> bool）、ExceptionEdge（try_body/handlers/raises） | 屏蔽 if/elif/else、switch/match（含 Go 默认隐式 break 与显式 fallthrough）、for/while/range、Go defer LIFO 出口串联及 Python with / try-except-finally 异常展开边的语法差异。is_unconditional_in_scope() 驱动 05/06 的块内轻量 CFG 将清理边精确区分为 UnconditionalCleanup 与 ConditionalCleanup，为数据流、强更新与路径可达性资源泄漏分析提供统一控制流图。 |

--------------------------------------------------------------------------------

#### 2. 声明式 Scope Graphs：模块化语义规则与核心原语
##### 2.1 文件组织、编译期校验与只读构建上下文（SemanticBuildCtx）
* `scope` 与 `typing` 表单是 `.lig` 一等顶层块，可内联于主文法或拆分为独立模块（如 `python.scope.lig`）通过 `(import ...)` 组合，共享编译期节点/字段/基数检查。
* 语义提取与作用域图构建入口（`extract_module_interface`、`extract_boundary_summary`、`build_body_scope_graph`）统一接收只读 **`SemanticBuildCtx<'a>`** （携带 `file_id`、`boundary_id`、`ast_ids` 与 `interner`，见 07 §2.1），确保任意 Decl / Ref 直接产出 128 位 `CanonicalAstId` 与 `SymbolId`。

##### 2.2 四种图原语（全部基于位置无关 CanonicalAstId）
1. **作用域节点（`ScopeId`）** ：表示词法块、函数、类/结构体、文件、包（Package）或 `.lig` 词法 Mode，可附带语义锚点标签（如 `tag: Function | Module`）。
2. **带标签有向边（`EdgeLabel`）** ：`LEX`（外层词法）、`CLASS_LEX`（Python 类体直属词法）、`TARGET_HOST`（推导式海象绑定穿透）、`PKG`（Go 同包共享）、`IMP`/`STAR_IMP`（显式/通配导入）、`EXP`（导出表）、`INHERIT`/`EMBED`（继承与结构体嵌入）、`FIELD`/`METHOD`/`STATIC`（类型成员）。
3. **声明（`Decl`）** ：五元组 `(scope, namespace, name, canonical_ast_id, meta)`，`meta` 包含 `visibility`、`EntityKind`（Module / Type / Value）、`AssocScope` 与 `TypeTerm`；`namespace`（Value、Type、Package、Label）隔离不同类别符号。
4. **引用（`Ref`）** ：四元组 `(scope, namespace, name, canonical_ast_id)`。

##### 2.3 名称解析的两条声明式法则
* **路径合法性正则（Path Well-Formedness RegExp）** ：
  * **Go** ：`LEX* PKG? UNIVERSE?`（同包多文件经 `PKG` 共享，内置标识符经 `UNIVERSE` 兜底）。
  * **Python（LEGB + 类作用域跳过 + 局部导入）** ：`(GLOBAL_JMP | NONLOCAL_JMP | LEX*) (STAR_IMP)? BUILTIN?`
    * **类作用域跳过** ：类体顶层经 `CLASS_LEX` 连接直属初始化语句；类内方法/函数的 `LEX` 边直接跨越类体连向类的封闭外层。
    * **局部 `import` 与模块级通配导入** ：函数体或 `if` 块内的局部 `import` 直接在当前词法作用域生成局部 `Decl`，同时纯语法 `local_imports: Box<[RawImportSpec]>` 在 L1 提取并随 `BoundaryBlockInput` / `L1BoundaryMeta` 暴露，确保 06 §3.4.2 的 `L2BodyFactsKey.body_imported_interfaces_hash` 与 08 §4 按需加载完整覆盖局部导入。仅模块级 `from m import *` 建立 `STAR_IMP` 边。
    * **推导式海象运算符（`:=`）穿透** ：推导式作用域携带 `TARGET_HOST` 锚点边指向最近非推导式封闭函数/模块作用域，`:=` 绑定直接写入该域。
* **遮蔽偏序关系（Shadowing Partial Order）** ：按边标签定义偏序（如 `EMPTY < IMP < STAR_IMP < LEX < BUILTIN`）；多条不可比较的同级合法路径返回 `Resolution::Ambiguous`。

##### 2.4 专用 Rust 路径解析器与会话无关投影
路径正则编译为极小 DFA，由专用 Rust 引擎结合偏序剪枝与环路检测求解，避免在 Datalog 中以分层否定求非单调遮蔽。结果以会话无关格式（`resolves_to`、`entity_kind`、`local_type_of`、预裁剪 `effective_type_member`）投影至 Salsa Layer 4。

--------------------------------------------------------------------------------

#### 3. 完备成员访问方案：Type-as-Scope + 轻量 TypeTerm 归约器
**核心原则** ：类型即关联了成员作用域的一等实体（Type = Associated Scope），按左侧身份精确路由，不依赖全局按名猜测。

##### 3.1 `lhs.member` 左侧身份三路分派
| lhs 实体类别 | 语义定性 | 成员查找路径 | 示例 |
| ------ | ------ | ------ | ------ |
| `EntityKind::Module` | 包/模块限定访问 | 沿 `lhs.assoc_scope` 走 `EXP` 边 | Go `fmt.Println`、Python `os.path.join` |
| `EntityKind::Type` | 类型/类静态访问 | 沿 `lhs.assoc_scope` 走 `STATIC \| METHOD \| EMBED* \| INHERIT*` 边 | Python `User.from_json()`、Go `User.Save` |
| `EntityKind::Value` | 实例成员访问 | 求值 `type_of(lhs)` 跳转至实例成员作用域，沿 `FIELD \| METHOD \| EMBED* \| INHERIT*` 边查找 | Go `u.Save()`、Python `self.repo.find()` |

长链式调用单步递归穿透；Go 1.18+ `IndexOrTypeArgsExpr`（含 `f[T]`、`f[*T]`、`f[pkg.T]`）同样按 `f` 的 `EntityKind` 裁决为泛型实例化或索引表达式。

##### 3.2 结构化类型项代数（TypeTerm）、确定性摘要与终止上界
```rust
/// 局部归约嵌套深度上界
pub const MAX_TYPE_TERM_DEPTH: u8 = 16;
/// 单 TypeTerm 结构总节点数上界
pub const MAX_TYPE_TERM_NODES: usize = 64;
/// Union 成员基数上界（超过拓宽为 Dynamic）
pub const MAX_UNION_ARITY: usize = 16;
/// Datalog 跨函数 Functor 专用深度上界
pub const MAX_FUNCTOR_TYPE_DEPTH: u8 = 8;
/// 单次递归 SCC 不动点求值允许 Functor 新生成 TypeTerm 的硬预算上限（每次 SCC 求值重置）
pub const MAX_FUNCTOR_NEW_TERMS_PER_SCC_EVAL: usize = 50_000;

/// 128 位 TypeTerm 规范结构摘要（BLAKE3-128，独立于进程内并发驻留器分配顺序）
/// 由 Nominal 的 (CanonicalUnitKey, BoundaryId, LocalNodeIndex) 与递归子项摘要确定性计算。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TypeTermDigest128(pub [u8; 16]);

pub enum TypeTerm {
    /// 具名类型及泛型实参（如 `List<User>`、`Map<String, Order>`）
    Nominal { type_decl: DeclId, args: SmallVec<[TypeTerm; 2]> },
    /// 包装类型（Ptr/Ref/Optional 等）；`auto_deref = [Ptr]` 支持成员访问透明解引用
    Wrapper { kind: WrapperKind, inner: Box<TypeTerm> },
    /// 函数/方法签名类型
    Callable { params: Box<[TypeTerm]>, ret: Box<TypeTerm> },
    /// 泛型类型参数
    TypeParam(DeclId),
    /// 多分支或有限局部聚合收敛出的集合（不在 Datalog 递归 SCC 内构造）
    Union(SmallVec<[TypeTerm; 4]>),
    /// 无类型证据或触及安全上界时的动态黑盒
    Dynamic,
}
```
并发驻留表在驻留任意 `TypeTerm` 时同步缓存其 **`TypeTermDigest128`** ，保证跨线程、跨运行对同一类型结构的排序结果 100% 确定性一致。
**防发散不变量** ：
1. 深度超 `MAX_TYPE_TERM_DEPTH`、节点数超 `MAX_TYPE_TERM_NODES` 或 Union 基数超 `MAX_UNION_ARITY` 时确定性截断/拓宽为 `TypeTerm::Dynamic`（保留外层 `Nominal` 以维持单步成员查找），配合 06 §1.1 环恢复协议保证停机。
2. **构造器重入拓宽** ：Functor 实例化 `Nominal { type_decl, args }` 时，若 `type_decl` 已出现在当前祖先路径 `ancestor_decls` 中（如多态递归 `def f(x): return f([x])`），立即将内层泛型实参拓宽为 `Dynamic`（保留外层 `Nominal` 壳）。
3. **单次 SCC 硬预算与确定性排序** ：单次递归 SCC 求值中 Functor 新生成项触及 `MAX_FUNCTOR_NEW_TERMS_PER_SCC_EVAL`（每次 SCC 求值重置）时，配合基于 `TypeTermDigest128` 的跨运行规范序迭代（详见 05 §2.3）确定性回落为 `Dynamic` 并发出 `Diagnostic::TypeFlowBudgetExceeded`。

##### 3.3 开放式成员作用域挂载（Open Member Scopes）
* **Go 跨文件接收者方法** ：同包任意文件中的 `func (u *User) Save()` 向 `type_scope_of(User)` 注入 `METHOD` 声明；struct 嵌入经 `EMBED` 边直接复用遮蔽偏序复刻字段提升与同深度冲突规则。
* **Python 实例属性动态挂载** ：仅对 L1 标记 `has_self_attr_write == true` 的 `@contributes_interface` 方法，Layer 2b 订阅 Layer 2a 抽出的纯局部未决议摘要 `BoundaryInterfaceSummary`，结合宿主类与模块导入表完成跨文件类型解析并注入宿主类成员作用域。

##### 3.4 动态语言无注解代码的双层收敛与 04 ↔ 05 协议
1. **函数内局部流** ：04 专用 Rust 归约器在单 `@boundary` 内从构造、赋值、`self.x`、上下文管理器、Narrowing Scope 与显式注解解出 `Resolution::Exact`。
2. **跨函数 Datalog 流反哺** ：
   * **预裁剪有效成员表** ：04 完成继承（`INHERIT*`）/嵌入（`EMBED*`）偏序裁决与 `auto_deref` 展开后投影扁平表 `effective_type_member(type_decl, member_name, target_decl, resolution_status)`，供 Datalog 单调等值 Join。
   * **递归层多行原子表达联合类型** ：进入跨函数递归 SCC 前经 `type_union_member` 拆包为原子 `TypeTermId`，以多行 `flow_type_of(expr, atomic_tid)` 传播，仅在 SCC 收敛后的上层非递归查询或 Rust 消费端归并为 `TypeTerm::Union`。
   * **对称受控泛型归约 Functor** ：共享上述防发散护栏，开放 `subst_member_type(member_decl, recv_tid)`（穿透泛型字段/`@property`）与 `subst_call_return_type(callable_tid, recv_tid, explicit_type_args_id, call_node)`（优先显式类型实参，其次接收者类型实参，无显式类型实参的自由泛型函数支持单层实参结构匹配推导，失败回落 `Dynamic`）。
3. **诚实未知** ：无注解且无局部或跨函数证据时返回 `Resolution::DynamicUnknown`。

--------------------------------------------------------------------------------

#### 4. 控制流敏感类型收窄（Narrowing Scope）与能力边界
* **词法分支覆写机制** ：当条件含类型守卫（Python `if isinstance(x, User):`、Go `switch v := x.(type) { case *User: ... }`）时，对应分支开启带 `LEX` 边指向外层的子作用域，声明指向原 `DeclId` 的 Shadowing Override 绑定并将局部 `TypeTerm` 覆写为收窄类型；离开分支后原类型自动恢复。
* **块内重赋值失效守卫** ：线性扫描分支体内本地写操作集合；若被收窄变量 `v` 在分支内存在重赋值（如 `if isinstance(x, User): x = other(); x.save()`），自动抑制该分支对 `v` 的覆写绑定。
* **语义层与查询层能力边界** ：04 的 Narrowing Scope 聚焦词法嵌套型无重赋值类型守卫，供纯 `lignin-sem`（未启用 `ql` Feature）及重写卫生校验层直接消费；非词法早返回守卫（如 `if not isinstance(x, User): return`）与含块内重赋值的流敏感强更新分析，由 05 §2.4 的块内轻量 CFG 与 Datalog 查询层承接。

--------------------------------------------------------------------------------

#### 5. 两层增量隔离、稀疏 Layer 2a 摘要与父级存根锚点挂接
1. **模块接口作用域图（`ModuleInterfaceGraph`）** ：
   * 仅读取边界擦除骨架 `FileSkeletonInput`（顶层声明、函数/方法签名、`@boundary(interface_container)` 骨架、跨文件 import/export、Go 接收者方法签名、稀疏 `has_self_attr_write` 位图），不读取普通 `@boundary(erased)` 函数体 CST。
   * **父级存根锚点表（`stub_entry_scopes`）** ：记录每个直属子 `BoundaryStub` 在骨架作用域图中的词法挂接点：
```rust
/// 记录每个直属子 BoundaryStub 在父作用域图中的精确词法挂接点
pub stub_entry_scopes: BTreeMap<BoundaryId, ScopeId>,
```
   * **稀疏过滤的 Layer 2a 纯局部未决议摘要（`BoundaryInterfaceSummary`）** ：仅对 `has_self_attr_write == true` 的极少数 `@contributes_interface` 块执行 Salsa Layer 2a 查询 `boundary_interface_summary(block)`，产出不含外部 `DeclId` 的语法/局部折叠提示 IR，再由 Layer 2b `resolve_scc_interfaces` 结合导入表完成决议。普通未写 `self.*` 的方法零订阅、零 Memo 分配：
```rust
/// Layer 2a 纯局部接口贡献摘要（零跨文件读取、无外部 DeclId）
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct BoundaryInterfaceSummary {
    pub contributions: Box<[UnresolvedAttrContribution]>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct UnresolvedAttrContribution {
    pub attr_name: SymbolId,
    pub rhs_hint: UnresolvedTypeHint,
    pub site: CanonicalAstId,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum UnresolvedTypeHint {
    ParamRef(u16),
    UnresolvedCtorPath(SmallVec<[SymbolId; 4]>),
    ExplicitAnnotation(Box<UnresolvedTypeExpr>),
    BuiltinLiteral(BuiltinTypeKind),
    Dynamic,
}
```
2. **块级局部作用域图与求解（`BodyScopeGraph` & `BodySemanticResolution`）** ：
   * 每个 `@boundary(erased)` 独立生成局部图，其 `EntryPort` 挂接至 `module_interface(file).stub_entry_scopes[&B]`（顶层/类方法）或外层 `body_scope_graph(P).stub_entry_scopes[&B]`（嵌套函数）。
   * 块内交替运行 Scope Graph 路径查找（含 `local_imports` 与跨多跳传递类型宿主 SCC 访问，后者记录供 06 §3.4.2 `FileFactSlicePack` 块级传递依赖索引使用）与局部 `TypeTerm` 归约。

--------------------------------------------------------------------------------

#### 6. 语言级自定义求解器与宏扩展衔接
极端特化静态决议规则与语法/Token-Tree 级宏展开（如 C++ ADL、Rust Trait Coherence / `macro_rules!`、TS 条件类型）统一经 09 定义的受控纯函数扩展槽（`MemberResolutionHook`、`TypeReductionHook`、`MacroExpansionHook`）接入。
