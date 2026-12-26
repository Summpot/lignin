---
description: Lignin 编码智能体规则：0.2.0 前不考虑任何向后兼容性，直接对齐 docs/specs/ 终态规格。
---

# Lignin Agent Rules

## 1. 0.2.0 之前禁止考虑任何兼容性（No Compatibility Before 0.2.0）

在 `Cargo.toml` 的 `workspace.package.version` 小于 `0.2.0` 期间，编码智能体**不得**考虑、保留或设计任何形式的向后兼容性：

- **禁止保留兼容层**：不要添加 `#[deprecated]` 包装器、兼容垫片（shims）、回退适配器（fallback adapters）、旧别名（legacy aliases）或迁移层（migration layers）。
- **允许直接破坏性重构**：可直接修改公共/内部 Rust API、三级 IR（`SurfaceGrammarIr`、`CompiledGrammarIr`、`ParserLir`）、磁盘缓存/序列化格式（`.lignin-cache/`）、CLI 参数以及 `.lig` / `.ligq` 表面语法，以最简洁的方式直接对齐目标规格。
- **立即清理废弃代码**：替换旧实现时直接删除旧路径与无用代码，不要保留兼容分支。

## 2. 规格单一真相源（SSOT）

- 以 `docs/specs/`（`00`～`10`）作为架构设计、数据结构与验收标准的单一真相源。
- 严格遵守 `docs/specs/07-Cargo-Workspace拆分与Stage0自举契约.md` 的六层无环依赖 DAG。

## 3. 核心验证门禁

提交或完成较大改动前应运行：

- `cargo test --workspace`
- `cargo run -p xtask -- verify-fixpoint`（涉及文法、IR、降低器、发射器或 Stage 0 时）
