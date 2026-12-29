# Lignin

Lignin is a Rust frontend for parsing, querying and rewriting source code. It
ships with grammars for Go, Python and Lignin's own grammar language (`.lig`).
The syntax tree retains whitespace and comments, so a rewrite can change an
expression while preserving the surrounding source.

## Try the CLI

Use a Rust toolchain with support for the 2024 edition. From the repository
root, check the bundled grammars and run a query against a Go source file.

```sh
cargo run --locked -p lignin-cli -- check grammars
cargo run --locked -p lignin-cli -- query xtask/benchmarks/light.ligq xtask/benchmarks/valid_go.go
```

The CLI accepts a source file or a directory. For a directory, Lignin reads
`lignin.toml` at its root and respects nested `.gitignore` files. For a single
file, it looks for `lignin.toml` in the file's parent directory. Pass
`--cache-dir .lignin-cache` to `check` or `query` to reuse analysis across runs.

## Find and rewrite a call

Save this example as `sample.py`.

```python
def increment(i):
    return i + 1

def twice(i):
    return increment(i) * 2
```

Save the query below as `calls.ligq`. It matches calls named `increment` with
one argument and reports the location of each call.

```lisp
(query
  (match ?call (CallExpr callee: "increment" args: (?arg)))
  (emit-diagnostic :kind "increment-call" :node ?call))
```

Save the rewrite as `inline.ligq`. The template substitutes the source text
captured by `?arg`.

```lisp
(rewrite inline-increment
  (when (match ?call (CallExpr callee: "increment" args: (?arg))))
  (replace ?call "$?arg + 1"))
```

Run the query and preview the rewrite.

```sh
cargo run --locked -p lignin-cli -- query calls.ligq sample.py
cargo run --locked -p lignin-cli -- rewrite inline.ligq sample.py
```

The query reports `sample.py:5:12: [increment-call]`. The diff shows
`return (i + 1) * 2` because the replacement needs parentheses to preserve
precedence. Review the diff before adding `--apply` to write the changes.

## Choose CLI features

The default CLI uses the bundled Rust parsers. Enable `jit` to load Tier A
grammars from `lignin.toml`, `plugins` for native Tier B Wasmtime components,
or `mimalloc` to select the alternative allocator. Features can be combined.

```sh
cargo build --locked -p lignin-cli --features jit,plugins
```

Tier A stores compiled grammar tables in `.lignin-cache/cache.redb`. The cache
key covers the compiler version and the linked grammar, including imports.
For plugins in a JavaScript host, see the [WebAssembly hook ABI](crates/lignin-wasm/README.md).

## Work on grammars

The [Go](grammars/go/go.lig), [Python](grammars/python/python.lig) and
[bootstrap](grammars/lig/lig.lig) grammars define tokens, parser rules and
semantic mappings. The grammar compiler takes an output directory for Rust
and a file path for WebAssembly.

```sh
cargo run --locked -p lignin-cli -- compile grammars/go/go.lig --out target/go
cargo run --locked -p lignin-cli -- compile grammars/go/go.lig --target wasm --out target/go.wasm
```

Each directory under `grammars/` is a Cargo package. For example, the
[Python frontend](grammars/python/) owns the following files.

| File | Responsibility |
| --- | --- |
| `python.lig` | Lexer, grammar, universal traits and semantic actions |
| `src/lib.rs` | Language ID, extensions, parser entry points and feature registration |
| `src/cfg.rs` | Control-flow roles that supplement the grammar traits |
| `src/semantic.rs` | Scope paths, built-ins, import bindings and type guards |
| `src/query.rs` | Resource acquisition, ownership and close events for queries |
| `src/project.rs` and `src/project/` | Project settings, module names, import search order, exports and file encoding |
| `src/signature.rs` and `src/typing.rs` | Signature extraction, annotation syntax and expression roles |
| `src/typeshed.rs` | Embedded Python stubs |
| `src/generated/` | Checked-in parser, typed AST and semantic tables |
| `tests/` | Parser, incremental and semantic regression tests |

Run `cargo xtask codegen` after editing a bundled grammar. This also generates
the typed Python and Node declarations in `crates/lignin-ffi-python/lignin.pyi`
and `crates/lignin-ffi-node/lignin.d.ts`. If generated sources are missing, run
`cargo run --locked -p lignin-bootstrap-stage0 -- --all` to rebuild them using
the handwritten reader. The grammar digest covers the entire file, including
comments.

The default features are `sem` for semantic analysis and `ql` for query
projection. The optional `workspace` feature adds project discovery and
type analysis. A syntax-only build needs none of these features.

```sh
cargo test --locked -p lignin-lang-python --no-default-features
cargo test --locked -p lignin-lang-python
cargo test --locked -p lignin-lang-python --features workspace
cargo xtask verify-fixpoint
```

### Register a language

To use one frontend, enable its `workspace` feature and register it directly.

```rust
use lignin_db::{LanguageBundle, Workspace};
use lignin_lang_python::PythonLanguage;

let mut ws = Workspace::new();
ws.register_language(LanguageBundle::of::<PythonLanguage>());
```

[`StaticWorkspaceLanguage`](crates/lignin-db/src/project.rs) associates a
frontend with its project rules and optional
[`TypeLanguage`](crates/lignin-db/src/typing.rs) implementation. The database
manages file identity, snapshots, dependencies, caching and the shared type
solver. Only registered languages supply manifests, toolchain probes and
embedded sources. Each project reads its own `lignin.toml` table and groups
the files assigned to its language ID. Module lookup uses that ID and the
canonical module name, so a Python stub cannot shadow a Go package.

[`lignin-bundled`](crates/lignin-bundled/src/lib.rs) registers the frontends
for the CLI, host bindings and workspace tools. To bundle another frontend,
give it a unique `LanguageId`, register its package in the Cargo workspace
and add it to `LANGUAGES`. The bootstrap reader discovers packages by their
manifests. `verify-fixpoint` checks the registry against that list and
checks the Cargo dependency graph. The core builds without bundled
frontends, and each frontend can build independently of the others.

A dynamically loaded grammar can reuse the project and typing rules of a
registered frontend with the same grammar name. Numeric syntax kinds are
shared only when grammar digests match. A new grammar name gets one unit
per file by default.

### Expression and rewrite rules

A Pratt rule can declare a boolean flag for line continuation and disable
individual precedence entries in a context. For example, this rule stops at
a line break unless `multiline` is set, and leaves `IN` for the caller when
`target` is set.

```lisp
(pratt Expr
  (:ctx (multiline bool false) (target bool false))
  (:line-continuation multiline)
  (atom Name)
  (prec (infix 40 :unless target Membership IN)))
```

Pratt rules and the root rule are template parser entry points. Add a
`(rewrite-entry Stmt)` declaration to try a statement rule after expressions
and before the root. Node patterns in `.ligq` use the declared grammar
name, for example `python::ReturnStmt`.

For indentation-sensitive grammars, `@layout-block` supports `dual-tab8`,
`col-1` and `byte-col`. The first declared block supplies the metric for
standalone `at-layout-close` checks.

The grammar can use up to eight distinct context names. The parser and
rewrite guards use the same context masks and binding powers. Rewrites
use the active lexer's token ranges and semicolon insertion triggers to
check token boundaries and preserve indentation inside multiline tokens.

### Incremental summaries

The grammar selects the fields that can affect a function's interface and
dependencies. For example, Python uses the following declarations.

```lisp
(import ImportName name :local true)
(import FromImportStmt module :local true :relative .)
(assign-flow AssignStmt lhs tail :receiver self :separator .)
```

The parser records local imports and direct writes to the selected receiver
in the enclosing body. Nested bodies have their own summaries. Go leaves
these options unset, so an ordinary variable named `self` has no special
effect. `CleanupScope` implementations specify `cleanup-kind` as `DeferLifo`,
`ContextManagerExit` or `FinallyBlock`. Rust, Cranelift and WebAssembly use
the same lowered rules. Recompile Wasm language packs with this compiler
to produce the `LGSM` v3 semantic tables.

## Use the native AST bindings

Each generated view checks the grammar and syntax kind in `cast`. A view keeps
its snapshot's tree alive. `node()` exposes the same subtree and its original
byte range. Optional fields can be absent, and a required field in a damaged
tree reports an error. Repeated fields return typed lists.

```python
import lignin

workspace = lignin.Workspace()
file = workspace.add_file("g.lig", "(value (nested))\n")
root = workspace.snapshot().root(file)
form = lignin.LigSourceFile.cast(root).forms()[0]
items = lignin.LigList.cast(form.node()).items()
assert items[0].node().text().strip() == "value"
```

Build the UniFFI library with `cargo build --locked -p lignin-ffi-uniffi`.
Use the resulting dynamic library as the input to UniFFI 0.31.2 for Kotlin,
Swift or Python. The [Go generator](https://github.com/NordSecurity/uniffi-bindgen-go)
uses release `v0.7.1+v0.31.0`. Keep the library on the host's dynamic
loader search path when running a binding.

* Compile [Bindings.kt](crates/lignin-ffi/tests/Bindings.kt) with the generated
  Kotlin file and JNA on the classpath.
* Place [bindings_test.go](crates/lignin-ffi/tests/bindings_test.go) in the
  generated Go package and run `go test` with cgo enabled and
  `CGO_LDFLAGS` set to link `lignin_ffi_uniffi`.
* Run [bindings.py](crates/lignin-ffi/tests/bindings.py) with `--uniffi` for
  UniFFI or without it for PyO3.

## Verify the workspace

| Command | What it checks |
| --- | --- |
| `cargo test --locked --workspace --all-features` | Rust unit and integration tests, including the native bindings' shared implementation |
| `cargo xtask verify-fixpoint` | Agreement between the bootstrap stages and checked-in generated files |
| `cargo xtask verify-lir` | Parser behavior across Rust, Cranelift and WebAssembly |
| `cargo xtask verify-corpus` | Lossless parsing of Go and Python standard libraries and malformed inputs |

The corpus checks use `go` and `python` on `PATH`. With both installed, run
`cargo test --locked -p lignin-cli --test workspace_cli -- --ignored` to build
and test rewritten sample projects.
