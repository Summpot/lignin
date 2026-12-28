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

The language crates build from checked-in Rust sources under
`crates/lignin-lang-*/src/generated/`. Run `cargo xtask codegen` after editing
a bundled grammar. This also generates the typed Python and Node declarations
in `crates/lignin-ffi-python/lignin.pyi` and `crates/lignin-ffi-node/lignin.d.ts`.
The grammar digest covers the entire file, including comments.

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
