# Lignin Agent Rules

## 兼容性（No Compatibility Before 0.2.0）

在 `Cargo.toml` 的 `workspace.package.version` 小于 `0.2.0` 期间，**不得**考虑、保留或设计任何形式的向后兼容性：

- **禁止保留兼容层**：不要添加 `#[deprecated]` 包装器、兼容垫片（shims）、回退适配器（fallback adapters）、旧别名（legacy aliases）或迁移层（migration layers）。
- **允许直接破坏性重构**：可直接修改公共/内部 Rust API、三级 IR（`SurfaceGrammarIr`、`CompiledGrammarIr`、`ParserLir`）、磁盘缓存/序列化格式（`.lignin-cache/`）、CLI 参数以及 `.lig` / `.ligq` 表面语法，以最简洁的方式直接对齐目标规格。
- **立即清理废弃代码**：替换旧实现时直接删除旧路径与无用代码，不要保留兼容分支。

## 规格

以 `docs/specs/`（`00`～`10`）作为架构设计、数据结构与验收标准。