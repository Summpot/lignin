# Lignin Agent Rules

## No backward compatibility before 0.2.0

While `workspace.package.version` in `Cargo.toml` is below `0.2.0`, **do not plan for, preserve or implement backward compatibility**.

- Do not add `#[deprecated]` wrappers, compatibility shims, fallback adapters, legacy aliases or migration layers.
- Make breaking changes directly when they are the simplest way to meet the specifications. This applies to public and internal Rust APIs, all three IRs (`SurfaceGrammarIr`, `CompiledGrammarIr` and `ParserLir`), disk cache and serialization formats (`.lignin-cache/`), CLI arguments and the surface syntax of `.lig` and `.ligq`.
- Remove obsolete code paths and unused code when replacing an implementation. Do not retain compatibility branches.

## Specifications

Use specifications `00` through `10` in `docs/specs/` as the authority for architecture, data structures and acceptance criteria.
