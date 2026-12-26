### 08 - Workspace 项目发现与外部依赖解析协议（End-State Spec）
**核心定位** ：定义虚拟文件系统（VFS）、不可变内容快照、文本编码契约、跨语言统一的逻辑编译单元与导入解析协议（`ProjectDiscoverer` / `ModuleResolver`），以及 Go、Python、`.lig` 的确定性清单解析、类型桩覆盖与按需传递加载策略，将真实代码库拓扑接入 04 Scope Graphs 与 06 Salsa `WorkspaceLayout` 及持久化缓存键。

--------------------------------------------------------------------------------

#### 1. 虚拟文件系统（VFS）、不可变快照、编码契约与源根分区
为统一服务原生 CLI/Daemon、内存测试与无盘 `wasm32` 浏览器沙箱，`lignin-db` 及核心 Crate 不直接调用 `std::fs`，所有文件访问均经由 **`Vfs`** 抽象层：

##### 1.1 规范路径、软链接去重、MVCC 不可变快照与编码策略
* **`VfsPath`** ：统一采用 POSIX 风格规范路径，显式记录文件系统大小写敏感策略（兼容 macOS/Windows）。
* **符号链接去重（Symlink Canonicalization）** ：原生磁盘扫描对源根与外部依赖执行规范路径去重，防止同一份 Go 包或 Python 模块经由软链接分配多个 `FileId` 并引发虚假重定义冲突。
* **MVCC 不可变内容快照与冷盘外漂移守卫** ：
  * VFS 每次经 `Workspace::transaction` 提交变更均产出单调递增的不可变 `VfsSnapshot(VfsRevision)`，与 Salsa `WorkspaceSnapshot` 绑定并维护活跃快照引用计数。
  * 处于内存态的 Hot 文件通过 `Arc<str>` 保留旧版本文本，直至所有早于新 Revision 的活跃旧快照释放，保证内存态编辑期间旧快照无阻塞读取。
  * 已释放内存文本的 Warm/Cold 文件回盘重载时严格校验 `ContentHash`。若检测到磁盘文件已被写入事务或宿主机外部进程覆写（`ExternalDrift`），立即向受影响旧快照置位外漂移标记并触发 Salsa 原生协同取消 unwind（不向 Salsa Memo 写入瞬态错误），交由顶层协调器在新 Revision 上重试。架构不对已被覆写的冷盘尝试回读旧文本。
* **文本编码入口策略（UTF-8 优先 + 遗留文件只读降级）** ：
  * VFS 内部文本统一以 UTF-8（`Arc<str>`）存储，配合 `lignin-base::LineIndex` 提供 UTF-8 / UTF-16 / Unicode Scalar 坐标换算。
  * **`EncodingStatus::ValidUtf8`（快速路径）** ：合法 UTF-8 文件零拷贝加载，完整支持分析与无损 `(rewrite ...)` 重写。
  * **`EncodingStatus::LossyTranscoded`（遗留兼容路径）** ：含 `# -*- coding: latin-1 -*-` 等历史编码声明或非法 UTF-8 字节序列的文件执行显式转码或替换解码并发出非致命诊断，允许参与只读分析；但禁止提交 `(rewrite ...)` 写回，避免破坏原始字节编码。

##### 1.2 源根分区（`SourceRoot`）与 Salsa Durability 映射
| `RootKind` | Salsa Durability | 读写与重构边界 | 典型路径 |
| ------ | ------ | ------ | ------ |
| `Workspace` | `Durability::LOW` | 可读写、可参与分析与无损 Codemod 重写（仅限 `ValidUtf8`） | 用户仓库业务源码目录 |
| `Generated` | `Durability::LOW` | 只读参与分析，默认禁止 Codemod 重写 | 项目内生成代码（如 Protobuf 产物） |
| `Library` | `Durability::HIGH` | 只读、按需接口级加载、落盘 `.lignin-cache/` | Go vendor / GOMODCACHE、Python site-packages |
| `Stdlib` | `Durability::HIGH` | 只读、内置或宿主机虚拟源根、落盘 `.lignin-cache/` | Go GOROOT/src、内置 Python Typeshed 桩、`.lig` 标准库 |

##### 1.3 显式覆盖配置（`lignin.toml`）
自动发现默认覆盖标准项目布局并尊重 `.gitignore`。仓库根目录支持可选 `lignin.toml`，用于在复杂多语言 Monorepo 中显式声明子项目根、额外模块搜索路径、Go `TargetProfile`（`goos`/`goarch`/`tags`）、Python 虚拟环境路径、第三方 `.lig` 声明式文法与 Tier B `.wasm` 扩展插件锁定及忽略规则。

--------------------------------------------------------------------------------

#### 2. 跨语言统一项目模型与核心协议
##### 2.1 三大核心数据结构
```rust
/// 1. 逻辑编译单元（最小跨文件作用域分组单位）
pub struct CompilationUnit {
    pub id: UnitId,
    pub language: LanguageId,
    pub root: SourceRootId,
    /// 逻辑全限定名（如 "acme/app/pkg/auth" 或 "myapp.services.auth"）
    pub canonical_name: ModulePath,
    /// 构成该单元的文件集合（按规范路径排序，确保 06 §1.1 SCC 环恢复启动顺序无关）
    pub files: Arc<[FileId]>,
    /// 可见性限制边界（如 Go `internal/` 祖先目录限制）
    pub visibility_boundary: Option<VfsPath>,
    /// 本单元模块映射与目标拓扑指纹（涵盖依赖重定向、搜索根与目标配置，
    /// 传入 06 §3.4.2 `L2SccInterfaceKey.scc_unit_layout_hash` 与 `L2BodyFactsKey.unit_layout_hash`）
    pub unit_layout_hash: u64,
}

/// 2. 统一导入解析请求（由 04 Scope Graph 在顶层或块内局部 ImportDecl 处发起）
pub struct ImportRequest {
    pub origin_file: FileId,
    pub origin_unit: UnitId,
    pub specifier: SymbolId,     // 原始导入路径字符串
    pub relative_level: u8,      // 0 = 绝对导入；1+ = 相对导入层级（Python `from ..utils`）
    pub kind: ImportKind,        // Value / Type / Module / Grammar
}

/// 3. 导入解析结果
pub enum ImportResolution {
    /// 命中明确的目标编译单元（指向目标 Unit 的导出作用域 EXP）
    Unit(UnitId),
    /// 命中类型桩覆盖实现（Python PEP 561：接口提取走 .pyi，跳转与重构保留 .py CanonicalAstId 锚点）
    StubShadowed { stub_unit: UnitId, impl_unit: Option<UnitId> },
    /// 缺失依赖的外部不透明模块（类型退化为 Dynamic，发非致命诊断，不阻塞仓内分析）
    ExternalOpaque { canonical_name: ModulePath },
    /// 非法或无权访问（如越权导入 Go `internal/`、越界相对导入或路径不存在）
    Unresolved(UnresolvedReason),
}
```

##### 2.2 统一发现与解析协议（`ProjectDiscoverer` & `ModuleResolver`）
* **`discover_workspace(vfs, root_path, config)`** ：纯 Rust 解析各语言清单文件与环境变量，构建不可变 `WorkspaceLayout`（含 `SourceRoot`、规范排序的 `CompilationUnit` 索引、确定性 `unit_layout_hash` 与模块解析表），作为 Salsa `Durability::MEDIUM` 输入；同时为 06 §1.1 分区 SCC 环恢复提供 `(UnitId, FileId)` 规范序。
* **`resolve_import(layout, request)`** ：无副作用纯函数，确定性将 `ImportRequest` 映射为 `ImportResolution`，供 04 `package_scope_graph` 与块级 `local_imports` 解析建立跨文件 `IMP` / `STAR_IMP` 边及计算 `L2BodyFactsKey.body_imported_interfaces_hash`。

##### 2.3 安全与零默认子进程策略
* **默认纯 Rust 清单解析 + 环境变量** ：默认在纯 Rust 中解析 `go.work`、`go.mod`、`vendor/modules.txt`、`pyproject.toml`、`setup.cfg`、`.pth` 文件，并读取标准环境变量（`GOROOT`、`GOMODCACHE`、`GOPATH`、`VIRTUAL_ENV`、`PYTHONPATH`）；不默认拉起外部子进程，不执行仓库内的 `setup.py`，确保启动可控并原生兼容 `wasm32`。
* **可选显式探测开关** ：仅在原生 CLI 显式传入 `--probe-toolchain` 时，才按需调用外部 `go env` 或 `python` 查询非标准动态工具链路径（如 Conda/Poetry 自定义环境）。

--------------------------------------------------------------------------------

#### 3. 铁三角语言参考实现协议
##### 3.1 Go（`GoProjectDiscoverer`）
1. **多级清单与依赖拓扑** ：
   * 优先识别 `go.work`（多模块工作区），将 `use (...)` 下本地模块划入 `RootKind::Workspace`；
   * 解析 `go.mod` 的 `module` 路径、`require` 版本与 `replace` 重定向（重定向映射混入 `unit_layout_hash`）；
   * 外部依赖查找顺序：`vendor/modules.txt`（若存在且启用）→ `GOMODCACHE`（`$GOPATH/pkg/mod`）→ `GOROOT/src`（`Durability::HIGH`）。
2. **同包多文件分组、SCC 缓存映射与测试文件隔离** ：
   * 同目录下所有 `package foo` 源码归入同一 `CompilationUnit`，共享 04 的 `PKG` 作用域，并按 06 §3.4.2 的无环 `L2SccInterfaceKey` 整组落盘与命中；
   * 同目录外部黑盒测试文件（`package foo_test`）隔离为独立兄弟 `CompilationUnit`，仅可通过显式 `import` 访问 `foo` 导出符号；
   * 同包白盒测试文件（`*_test.go` 且同为 `package foo`）标记为 `TestOverlay`：内部可见包私有符号，但不污染 `foo` 的对外导出表。
3. **单视图 `TargetProfile` 与多快照矩阵切换** ：
   * 纯 Rust 解析 `//go:build` 布尔表达式（及遗留 `// +build`）与平台文件名后缀（`_linux.go`、`_amd64.go`、`_unix.go`）。
   * 每个 `WorkspaceLayout` 锁定单一 `TargetProfile { goos, goarch, cgo, tags }`（默认跟随宿主机或 `lignin.toml`），过滤非激活平台文件以避免同名冲突。
   * Go 的 `L1CoreKey.syntax_target_hash` 固定为 0，`TargetProfile` 哈希仅混入 `L2SccInterfaceKey.scc_unit_layout_hash` 与 `L2BodyFactsKey.unit_layout_hash`，多平台审计快照矩阵无缝共享内存 `GreenArena` 与 L1 磁盘缓存，同时保持 L2 严格隔离。
4. **`internal/` 可见性守卫** ：严格按 Go 规范校验含 `/internal/` 的导入路径，非父目录子树下的导入返回 `Unresolved(InternalPackageDenied)`。

##### 3.2 Python（`PythonProjectDiscoverer`）
1. **搜索根与虚拟环境发现** ：纯 Rust 解析 `pyproject.toml`（兼容 PEP 621、uv、Poetry、Hatch）、`setup.cfg` 与 `lignin.toml`，识别 `src/` 与扁平根布局，生成有序 `sys.path` 搜索根列表（混入 `unit_layout_hash`）；自动识别 `$VIRTUAL_ENV`、`.venv`/`venv` 下的 `site-packages`，静态解析 `.pth` 与 PEP 660 editable 安装重定向。
2. **常规包与 PEP 420 命名空间包** ：含 `__init__.py`（或 `__init__.pyi`）的目录映射为常规包 `CompilationUnit`（导出表受 `__init__` 与静态可解析的 `__all__` 控制）；不含 `__init__.py` 的目录按 PEP 420 命名空间包规则跨搜索根聚合子模块。
3. **相对导入精确锚定** ：按 `relative_level` 从 `origin_file` 所属包路径逐级回溯定位目标模块；越出顶级包边界返回 `Unresolved(RelativeImportBeyondTopLevel)`。
4. **内置 Typeshed 核心标准库桩 + PEP 561 类型桩优先** ：
   * 精简压缩后的 Python 核心标准库 `.pyi` 桩内置打包于 `lignin-lang-python`（挂载为虚拟 `RootKind::Stdlib`，`Durability::HIGH`），原生环境同时叠加宿主机标准库与第三方包，确保无本地 Python 环境的 CI 容器与 WASM 浏览器沙箱均具备精确标准库类型与成员解析。
   * 覆盖优先级：同级 `.pyi` → 第三方 `*-stubs` 包 → 内置/宿主机 Typeshed `.pyi` → 普通 `.py` 实现。同时存在桩与实现时返回 `ImportResolution::StubShadowed { stub_unit, impl_unit }`：接口提取走 `.pyi`，跳转与重构保留 `.py` 的 `CanonicalAstId` 锚点。

##### 3.3 `.lig`（`LigProjectDiscoverer`）
* 解析 `lignin-grammar.toml` 或默认 `grammars/` 目录，将 `(import std/traits *)`、`(import std/filters *)` 路由至编译期嵌入二进制的只读虚拟标准源根（`RootKind::Stdlib`，`Durability::HIGH`）。

--------------------------------------------------------------------------------

#### 4. 按需传递加载、缺失降级与清单原子刷新
1. **严格按需传递索引（Lazy Transitive Loading）** ：项目发现阶段仅建立 `Durability::HIGH` 外部源根的轻量文件路径表（零源码读取与解析）。仅当工作区代码（含文件顶层导入与 `BoundaryBlockInput.local_imports` 中的块内局部导入）实际引用某外部模块（及其签名传递引用的类型所在模块）时，Salsa 才按需提取对应 `.go` / `.pyi` / `.py` 的骨架与接口图并按 06 §3.4.3 可重定位格式落盘，不解析外部库函数体内部 CST。
2. **缺失依赖降级** ：针对未安装依赖（无 `GOMODCACHE` / `.venv`）的裸仓库，未命中外部包自动降级为 `ImportResolution::ExternalOpaque` 并发出非致命工作区提示，保障仓库内部跨文件分析与 Codemod 正常运行。
3. **清单变更原子拓扑刷新** ：当 `go.mod`、`go.work`、`pyproject.toml` 或 `lignin.toml` 变更时，经 `Workspace::transaction` 在单次 Salsa Revision 内重算 `WorkspaceLayout` 与受影响单元的 `unit_layout_hash`，精准失效受影响的 `L2SccInterfaceKey` 与 `L2BodyFactsKey`，最大程度保留未改动源码的 `L1CoreKey` 语法缓存与未受影响的 `BodyScopeGraph`。
