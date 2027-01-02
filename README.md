# Lignin

Lignin is a Rust frontend for parsing, querying and rewriting source code. It
ships with grammars for Go, Python, JavaScript, TypeScript, TSX, Java, C,
C++, C#, JSON, HTML, CSS, Rust, Bash, Ruby, PHP, Julia, regular expressions,
JSDoc, embedded templates, CodeQL, CodeQL database schemas, OCaml, Scala,
Haskell, Verilog, Agda, Fluent and Lignin's own grammar language (`.lig`).
The syntax tree retains whitespace and comments, so a rewrite can change an
expression while preserving the surrounding source.

## Try the browser playground

The [Lignin Playground](packages/playground/README.md) runs all 29 bundled
frontends in a local Web Worker. Click a node to select the corresponding
source, run a `.ligq` query or preview a rewrite. The page never executes or
uploads the source.

With Node 24, pnpm 12.3.4 and Rust installed, run these commands from the
repository root. Skip the CLI installation if the matching wasm-bindgen
version is already available on PATH.

```sh
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli --version 0.2.131 --locked --root target/bindgen
pnpm install --frozen-lockfile
pnpm dev
```

`pnpm build` produces static files in `packages/playground/dist/`.
`pnpm build:offline` also writes a standalone `Lignin-Playground.html` at
the repository root. The [Playground workflow](.github/workflows/playground.yml)
builds and tests both artifacts. See the [deployment guide](packages/playground/README.md#deploy-to-cloudflare-pages)
to enable publishing to Cloudflare Pages.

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

In a mixed project, qualify a node with its grammar directory name to
match a single language. For example, this query finds Bash functions.
Use `(ruby::MethodDecl)` for Ruby methods or `(php::FuncDecl)` for PHP
functions. The [Playground](packages/playground/README.md) includes a
working query and rewrite for each language.

```lisp
(query
  (match ?decl (bash::FuncDecl))
  (emit-diagnostic :kind "bash-function" :node ?decl))
```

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

The bundled grammars define tokens, parser rules and semantic mappings. Each
uses Lignin's parser generator and can be compiled to Rust or WebAssembly.

| Frontend | Extensions | Workspace support |
| --- | --- | --- |
| [Go](grammars/go/) | `.go` | Packages, build constraints, modules and overlays |
| [Python](grammars/python/) | `.py`, `.pyi` | Modules, relative imports, stubs and type annotations |
| [JavaScript](grammars/javascript/) | `.js`, `.mjs`, `.cjs`, `.jsx` | Scripts, ECMAScript modules, JSX, lexical bindings and relative file imports |
| [TypeScript](grammars/typescript/) | `.ts`, `.mts`, `.cts` | Type annotations, generics, conditional and mapped types, ambient declarations |
| [TSX](grammars/tsx/) | `.tsx` | TypeScript with JSX elements, fragments, generic components and tag matching |
| [C](grammars/c/) | `.c`, `.h` | Scoped typedef names, declarators, initializers and preprocessor directives |
| [C++](grammars/cpp/) | `.cpp`, `.cc`, `.cxx`, `.c++`, `.hpp`, `.hh`, `.hxx`, `.h++`, `.ipp`, `.tpp`, `.ixx`, `.cppm` | Templates, namespaces, classes, concepts, lambdas and modules |
| [C#](grammars/csharp/) | `.cs`, `.csx` | Records, generics, pattern matching, query expressions and interpolated strings |
| [Java](grammars/java/) | `.java` | Declared packages, package imports, records, classes, fields and method signatures |
| [JSON](grammars/json/) | `.json`, `.jsonc`, `.jsonl` | One file per unit, typed values, structural queries and rewrites |
| [HTML](grammars/html/) | `.html`, `.htm` | Documents and fragments, attributes, entities, raw text elements and optional end tags |
| [CSS](grammars/css/) | `.css` | Selectors, nested rules, declarations, at-rules and local `@import` dependencies |
| [Rust](grammars/rust/) | `.rs` | Items, generics, patterns, token trees, local modules, signatures and incremental function bodies |
| [Bash](grammars/bash/) | `.sh`, `.bash`, `.bashrc`, `.bash_profile`, `.bash_aliases`, `.ebuild`, `.eclass` | Pipelines, functions, compound commands, redirections, substitutions and heredocs |
| [Ruby](grammars/ruby/) | `.rb`, `.rbw`, `.rake`, `.gemspec`, `.ru`, `Gemfile`, `Rakefile` | Modules, classes, methods, blocks, pattern matching, interpolation and heredocs |
| [PHP](grammars/php/) | `.php`, `.phtml`, `.php3`, `.php4`, `.php5`, `.php7`, `.php8`, `.phps` | Tagged PHP with inline HTML, namespaces, classes, attributes, closures and heredocs |
| [Julia](grammars/julia/) | `.jl` | Modules, types, long and short methods, macros, broadcasting and comprehensions |
| [Regular expressions](grammars/regex/) | `.regex`, `.regexp` | Alternatives, groups, character classes, quantifiers, assertions and backreferences |
| [JSDoc](grammars/jsdoc/) | `.jsdoc` | Standalone documentation comments, typed tags, parameter names, links and examples |
| [Embedded templates](grammars/embedded_template/) | `.erb`, `.ejs`, `.etlua` | ERB, EJS and ETLua content, code, output, comments and trim markers |
| [CodeQL](grammars/ql/) | `.ql`, `.qll` | Imports, modules, classes, predicates, quantifiers, aggregates and select queries |
| [CodeQL database schema](grammars/ql_dbscheme/) | `.dbscheme` | Annotated tables, columns, references, unions and discriminated cases |
| [OCaml](grammars/ocaml/) | `.ml`, `.mli` | Implementations, signatures, functors, patterns and binding operators |
| [Scala](grammars/scala/) | `.scala`, `.sc`, `.sbt` | Classes, objects, enums, givens, extensions and indented blocks |
| [Haskell](grammars/haskell/) | `.hs`, `.hs-boot`, `.hsc` | Modules, algebraic data types, type signatures, guards and layout |
| [Verilog and SystemVerilog](grammars/verilog/) | `.v`, `.vh`, `.sv`, `.svh` | Modules, ports, processes, interfaces, assertions and primitive tables |
| [Agda](grammars/agda/) | `.agda`, `.lagda` | Dependent types, implicit arguments, records and pattern clauses |
| [Fluent](grammars/fluent/) | `.ftl` | Localization messages, terms, attributes, placeables and select expressions |
| [Bootstrap](grammars/lig/) | `.lig` | Grammar modules and embedded standard library sources |

TypeScript, TSX, C, C++ and C# each use a single-file workspace adapter.
They support syntax queries, rewrites and local declarations. Cross-file
module resolution, macro expansion and compiler type checking are outside
these adapters. The extension `.h` selects C. Use `.hpp` for a C++ header.
A `.d.ts` file uses TypeScript. In TSX, write `<T,>(x: T) => x` to
distinguish a generic arrow from an opening tag.

C and C++ track local typedefs and shadowing. If a name comes from an
unavailable header, the parser uses the surrounding syntax to distinguish
declarations from expressions. A standalone uppercase C++ invocation
can be a `MacroInvocation` instead of a `CallExpr`. The parsers preserve
disabled text under `#if 0` in C and C++ and `#if false` in C#.

For source comparisons, use the Rust functions `parse_c_written`,
`parse_cpp_written` or [`parse_csharp_written`](grammars/csharp/README.md)
to include declarations in those branches. The C and C++ functions return
a `LigninFileTree` and parse both sides without expanding macros. Disabled
prose or directives splitting a declaration can cause syntax errors.
The C# result includes a `tree` and a `used_configuration` flag indicating
whether any alternatives were excluded to recover split syntax.

Check diagnostics and `tree.is_incomplete()` before treating a missing
declaration as a deletion. A recovered tree can still contain complete
declarations after an error. For a member's original UTF-8 byte range,
`node.trimmed_range(ast::static_token_text)` on a `SyntaxNode` excludes
outer comments and whitespace, preserving comments inside the body.

The JSON grammar accepts comments and newline-separated top-level values.
It rejects trailing commas, invalid escapes and leading zeroes. It does not
enforce one value per physical line for `.jsonl`. JavaScript resolves local
`./` and `../` paths, adding `.js` to extensionless file names. npm package
resolution and CommonJS `require` analysis are outside this adapter. Java
groups files by package declaration and uses source signatures in the
workspace. It does not read a classpath, Maven metadata or Gradle build files.

HTML compares opening and closing names case-insensitively for ASCII letters.
Script and style contents stay in the document as raw text. CSS follows
local stylesheet imports, including quoted paths and `url(...)`.
Rust recognizes `mod name;`, `name.rs` and `name/mod.rs`, plus simple, aliased,
wildcard and grouped `use` imports from a single module. It reads signatures
from local files without invoking Cargo. Macro expansion, dependency resolution
outside the workspace and browser rendering are outside these frontends.

Bash, Ruby, PHP, Julia, regular expressions, JSDoc, embedded templates,
CodeQL and its database schemas, OCaml, Scala, Haskell, Verilog, Agda
and Fluent use single-file adapters. They support structural queries and
rewrites without resolving external packages.
For PHP, include `<?php` or `<?=` before code. The parser treats text
outside these tags as HTML. Template directives expose the code between
delimiters as text. Use a standalone `.jsdoc` file for a single comment
and a `.regex` file for a pattern without host-language slash delimiters.

The parsers accept editor fragments and provide recovery for incomplete
input. Use a language compiler for full conformance checking.

The grammar compiler takes an output directory for Rust and a file path for
WebAssembly.

```sh
cargo run --locked -p lignin-cli -- compile grammars/go/go.lig --out target/go
cargo run --locked -p lignin-cli -- compile grammars/go/go.lig --target wasm --out target/go.wasm
```

A dialect can extend a grammar by relative path. For example, TypeScript
inherits JavaScript and splits closing angle brackets so nested type
arguments can end without whitespace.

```lisp
(grammar typescript
  (extends "../javascript/javascript.lig" :omit-tokens (GE SHR USHR SHR_EQ USHR_EQ))
  ;; Override or add rules here.
)
```

The first node of the base remains the root. A local rule replaces the
inherited rule of the same kind and name. Local lexer tokens win ties with
inherited tokens. TSX extends TypeScript and C++ extends C. Use the grammar
file path when compiling a dialect so the linker can find its parents.
Changes anywhere in the inheritance chain affect the grammar digest.

Each directory under `grammars/` is a Cargo package. For example, the
[Python frontend](grammars/python/) owns the following files.

| File | Responsibility |
| --- | --- |
| `python.lig` | Lexer, grammar, universal traits and semantic actions |
| `src/lib.rs` | Extensions, parser entry points and feature registration |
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
use lignin_db::Workspace;
use lignin_lang_python::PythonLanguage;

let mut ws = Workspace::new();
let python = ws.register::<PythonLanguage>().unwrap();
assert_eq!(ws.language::<PythonLanguage>(), Some(python));
assert_eq!(ws.languages().by_extension("pyi"), Some(python));
```

The workspace's [`LanguageRegistry`](crates/lignin-base/src/language.rs)
allocates a compact `LanguageId` at registration. Use the returned handle
within that workspace. To identify the same language in another workspace,
use `ws.languages().key(python)` and look it up with `other.languages().id(key)`.
Registration rejects duplicate keys or extensions before publishing any changes.
For parsing alone, use `ws.register_syntax::<PythonLanguage>()`.

A `LanguageKey` identifies a provider across runs. Static frontends use the
grammar name from the generated parser. Tier A plugins use their configured
name, or the grammar name for anonymous sources. Wasm packs use their content
digest. These namespaces let a plugin and a built-in frontend share a grammar
without sharing module or builtin identities. Cache entries use stable keys
and grammar digests. Relocation looks up builtin declarations in the receiving
registry and treats missing providers as cache misses.

[`StaticWorkspaceLanguage`](crates/lignin-db/src/project.rs) associates a
frontend with its project rules and optional
[`TypeLanguage`](crates/lignin-db/src/typing.rs) implementation. The database
manages file identity, snapshots, dependencies, caching and the shared type
solver. Only registered languages supply manifests, toolchain probes and
embedded sources. Each project reads its own `lignin.toml` table and groups
the files assigned to its language ID. Module lookup uses that ID and the
canonical module name, so a Python stub cannot shadow a Go package.

[`lignin-bundled`](crates/lignin-bundled/src/lib.rs) registers the frontends
for the CLI, host bindings and workspace tools. When selecting a language
from a path, use `lignin_bundled::source_extension(path)` to handle names
such as `.bashrc`, `Gemfile` and `Rakefile` as well as regular extensions.

To bundle another frontend, choose a unique grammar name and file
extensions, register its package in
the Cargo workspace and add it to `LANGUAGES`. Register the typed views in
[`lignin-ffi`](crates/lignin-ffi/src/views.rs) and add a backend comparison in
[`verify_lir`](xtask/src/verify_lir.rs). The bootstrap reader discovers
packages by their manifests. `verify-fixpoint` checks the registry against
that list and checks the Cargo dependency graph. The core builds without bundled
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

Use `:when` to restrict one operator to a particular token sequence or
layout. Guards are checked in source order before consuming the operator.
JavaScript permits a line break before binary `+` but ends the expression
before a line-leading `++`. Java lexes `>` separately so nested type
arguments can close independently, then recognizes shifts in expressions.

```lisp
(postfix 165 :when (not (has-preceding-newline)) UpdateExpr "++" "--")
(postfix 120 :when (peek ">" ">") (RightShiftExpr RightShiftTail))
(infix   110 RelationalExpr ">")
```

Use `(after RBRACE)` to test the last consumed token kind across trivia.
Operator predicates can also use a boolean declared by `:ctx`. For example,
Rust distinguishes a call from a new statement after a block with
`:when (not (and statement (after RBRACE)))`.

When the root rule has `:ctx` parameters, the generated Rust frontend can
call `parse_with_context(source, [true])` for one flag, or pass multiple
booleans in declaration order. C and C++ use this for the written view.

For a root ending in `(field items (* Item))`, `(@recover :consume true)`
allows parsing to resume after a stray token between items. A delimited
list can use `(@recover :until (RBRACE) :consume true)` before its closing
brace. The parser reports the unexpected token, keeps it in a
`BogusNode`, and retries the next item. Delimiters in the recovery stack
remain available to the enclosing rule.

In a choice or a Pratt atom list, a `(try Rule)` alternative normally commits
after consuming input without recovery. Otherwise the parser restores the
checkpoint and tries the next alternative. JavaScript uses this to recognize
async arrow parameters with regular expressions in their default values.
CSS uses it to distinguish `a:hover { … }` from a declaration.
A node can place `(cut)` after a distinguishing prefix. Once that prefix
succeeds without recovery, later errors stay in the innermost active trial.
For example, Rust commits to a pattern parameter at its colon.

A node can compare two token fields with
`(@cover matching open.name close.name ascii-insensitive)`. The paths may
cross child nodes. Missing optional fields skip the comparison. Use `exact`
to require byte-for-byte equality.

Lexer regular expressions accept individual Unicode scalars, `\u{2028}`
escapes, escaped ASCII range endpoints such as `[\x00-\x1f]`, and the
`XID_Start` and `XID_Continue` properties. The parser backends share these
transitions, including the behavior of negated character classes.

Parameterless Pratt rules and the root rule are template parser entry points. Add a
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

### Data-dependent lookahead and cover grammars

Use `(peek ...)` for a short token sequence. A `predicate` can follow nested
syntax to a delimiter and inspect data captured by the caller. A guard
such as `(matches CallHead)` runs the predicate without consuming parser
input, producing syntax events or recovering from mismatches.

```lisp
(predicate TypeHead IDENT (? "<" TypeHead (* "," TypeHead) ">"))
(predicate CallHead IDENT "<" TypeHead (* "," TypeHead) ">" "(")
(choice Expr (guard (matches CallHead) GenericCall) Comparison)
```

A `node`, `choice`, `pratt` or `predicate` rule can take one positional
argument of type `scalar`, `text` or `symbols`. The [predicate guide](examples/peg/README.md)
explains the operators, symbol scopes, rollback and cache limits. It includes
executable fragments for [C typedefs](examples/peg/typedef.lig),
[generic calls](examples/peg/generic-call.lig) and [TSX](examples/peg/tsx.lig).

When two forms share a prefix, a cover grammar can parse it once and choose
the node kind at the end. JavaScript uses this rule on parenthesized forms.

```lisp
(@cover followed-by "=>" ArrowParameters ParenExpr same-line
  bindings NameExpr ArrayExpr ObjectExpr AssignmentExpr SpreadExpr)
```

Both variants retain the fields of the cover node. The following token
stays available to the Pratt loop. The optional `bindings` list restricts
the top-level expressions in the first variant. For example, `(x + y)`
is an expression, and `(x + y) => z` reports a binding error. Use
`any-line` if the delimiter can follow a line break.

### Incremental syntax

When a change stays inside a function body, Lignin first tries to reparse
that body alone. Its extent, exit state, termination and interface summary
must still agree with the surrounding tree. Otherwise the generated Rust
parser can reparse a run of items in a list.

Use `(@reparse-list field)` on a node whose named field repeats complete,
independently parseable items. The field must be a direct `(* Rule)` or
`(* (seq "," Rule))` repetition, where the separator can be any token.
For example, the Rust and JSON grammars use these forms.

```lisp
(node SourceFile (@reparse-list items) (field items (* Stmt)))
(node Elements (@reparse-list rest)
  (field first Value) (field rest (* (seq "," Value))))
```

The parser indexes at most one list per file, preferring the longest
eligible repetition with at least eight items. It records item positions,
parser state and the furthest byte inspected by lookahead. On an edit it
runs the same grammar loop over the affected items and their neighbors.
It checks both ends before splicing the trees and updating boundary and
AST IDs. The local parse saves work on unchanged items, though copying and
hashing the flat tree arrays still takes time proportional to their size.

TypeScript and TSX index top-level statements. C# can index a file, a
namespace or a type's members. C and C++ can restart at a declaration
when no bindings survive between items. Inserting a `typedef` that
affects later statements triggers a full parse.

Edits near the ends of the list, ambiguous declaration identities, nested
boundaries and failed checks use the file parser, which can still skip
unchanged bodies. The Cranelift and Wasm backends use this file-level
reuse path. All three backends short-circuit read-only lookahead guards
and preserve layout checks that can report diagnostics. A boundary that
depends on parse-local parameters, symbols, a pending trial or a predicate
that crosses the boundary requires the enclosing parse. Rebuild Wasm
language packs for the `lignin.host.v9` host tables.

### Build control flow

`BodyCfg::build_from_green` builds one graph per boundary. Grammars can
use structural roles from `CfgSyntaxKinds` or implement `lower_body` for
typed evaluation. Both paths use the same graph storage, source mappings,
branch edges, dominators and postdominators.

The [structured builder](crates/lignin-sem/src/cfg/builder.rs) manages
normal and exceptional exits, branch joins, loop targets, writebacks,
ordered handlers and cleanup continuations. A frontend supplies operand order and registers
cleanup code with `protect` or `scoped_cleanup`. A jump runs the cleanups
between the current scope and its target in reverse registration order.
`labeled_block` tracks jump targets as resources are registered. For
conditional compilation, `alternatives` joins the completing arms and
keeps guarded resources alive until the enclosing block exits.
The [C# lowering](grammars/csharp/src/cfg.rs) shows how to use this API.

Use `cfg_normal_exit` and `cfg_exception_exit` to query individual exits.
`cfg_exit` identifies the common postdominator root. `cfg_node_syntax`
maps an execution site to its originating syntax node, including multiple
executions of a single cleanup clause.

### Analyze value flow

The [SSA builder](crates/lignin-sem/src/ssa.rs) versions lexical bindings
and memory over the explicit control graph. Each instruction retains its
execution site. A phi maps incoming predecessors to values. The shared
[flow engine](crates/lignin-sem/src/flow.rs) tracks predicates, abstract
objects, fields, indices, integer intervals, initialization, taint and
finite state machines. `FlowConfig` controls partitioning and widening.

For a registered instruction frontend, call
`WorkspaceSnapshot::analyze_body(file, boundary)` to obtain SSA, caller
edges, flow facts and a function summary. The workspace solves recursive
groups together and caches results by body and incoming summaries.
External contracts use stable symbol identities. See the
[C# examples](grammars/csharp/README.md) for standalone analysis,
bound metadata contracts and LigninQL projection.

A LigninQL rule can report a receiver whose incoming paths include
unknown nullness. Join the execution site with its syntax for diagnostics.

```lisp
(query
  (flow_deref ?site "Maybe")
  (cfg_node_syntax ?site ?syntax)
  (emit-diagnostic :kind "possible-null" :node ?syntax))
```

The [flow relations](crates/lignin-ql/src/flow.rs) use boundary-local
identities for values and execution sites. `ssa_operand` and `flow_null`
use zero-based operand positions. A receiver, when present, occupies
position zero. `ssa_flow` relates definitions to their consumers,
`ssa_phi` identifies incoming values by predecessor, and `ssa_memory`
links a memory access to its input and output versions. `flow_edge`
contains feasible edges. `flow_value` tracks symbols through feasible
copies, merges, stores and loads. `ssa_target` links calls to bound
methods. Join `summary_access` with `summary_segment` and `summary_index`
to inspect each step of a read or write path.
`flow_state` records state transitions and
`flow_obligation` records outstanding obligations at exits. The standard
leak query uses `flow_leak` on instruction frontends and token events on
structural frontends.

### Highlight a parsed tree

The [lignin-highlight crate](crates/lignin-highlight/src/lib.rs) uses a
language's token kinds, comment trivia, parent nodes and grammar fields to
classify source spans. It works with syntax-only language builds.

```rust
use lignin_highlight::{Highlighter, highlight_query};
use lignin_lang_python::{PythonLanguage, ast, parse_python};

let source = "answer = compute (42)";
let tree = parse_python(source);
let highlighter = Highlighter::new::<PythonLanguage>(ast::NODE_FIELDS);
for span in highlighter.highlight(&tree) {
    let text = &source[span.range.start.to_usize()..span.range.end.to_usize()];
    println!("{:?} {text}", span.kind);
}
let rule = highlight_query("(match ?node (python::CallExpr))");
assert!(!rule.is_empty());
```

Spans use half-open UTF-8 byte ranges in source order. The classifier
recognizes syntactic roles such as a function call or an attribute access.
Resolving a reference to its declaration requires separate semantic analysis.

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
| `pnpm check` and `pnpm test` | TypeScript, editor state, parser modules, queries and rewrite previews |
| `pnpm test:browser` | Production site and offline HTML in a real browser, with [Playwright setup](packages/playground/README.md#browser-tests) |
| `cargo xtask verify-fixpoint` | Agreement between the bootstrap stages and checked-in generated files |
| `cargo xtask verify-lir` | Parser behavior across Rust, Cranelift and WebAssembly |
| `cargo xtask verify-corpus` | Go and Python standard libraries, workspace Rust files and malformed inputs for every bundled grammar |
| `cargo xtask verify-tree-sitter <root> [--all-targets] [--language name,...]` | Local Tree-sitter corpora, optionally filtered by language |

Use `cargo xtask verify-corpus --rust` for the workspace source check alone.
The full corpus checks use `go` and `python` on `PATH`. With both installed, run
`cargo test --locked -p lignin-cli --test workspace_cli -- --ignored` to build
and test rewritten sample projects.

### Check the Tree-sitter corpora

The nightly CI job checks the following upstream revisions. To reproduce
the check locally, place the 18 checkouts under a common directory.

| Directory | Upstream revision | Cases | Expected errors |
| --- | --- | ---: | ---: |
| `tree-sitter-json` | [254c42a](https://github.com/tree-sitter/tree-sitter-json/tree/254c42a6476413b776221e03982ac8ae159eeb72/test/corpus) | 7 | 0 |
| `tree-sitter-javascript` | [58404d8](https://github.com/tree-sitter/tree-sitter-javascript/tree/58404d8cf191d69f2674a8fd507bd5776f46cb11/test/corpus) | 116 | 1 |
| `tree-sitter-java` | [e10607b](https://github.com/tree-sitter/tree-sitter-java/tree/e10607b45ff745f5f876bfa3e94fbcc6b44bdc11/test/corpus) | 108 | 0 |
| `tree-sitter-html` | [73a3947](https://github.com/tree-sitter/tree-sitter-html/tree/73a3947324f6efddf9e17c0ea58d454843590cc0/test/corpus) | 20 | 0 |
| `tree-sitter-css` | [dda5cfc](https://github.com/tree-sitter/tree-sitter-css/tree/dda5cfc5722c429eaba1c910ca32c2c0c5bb1a3f/test/corpus) | 40 | 0 |
| `tree-sitter-rust` | [77a3747](https://github.com/tree-sitter/tree-sitter-rust/tree/77a3747266f4d621d0757825e6b11edcbf991ca5/test/corpus) | 151 | 3 |
| `tree-sitter-typescript` | [75b3874](https://github.com/tree-sitter/tree-sitter-typescript/tree/75b3874edb2dc714fb1fd77a32013d0f8699989f/test/corpus) | 111 | 0 |
| `tree-sitter-c` | [d15369a](https://github.com/tree-sitter/tree-sitter-c/tree/d15369af3cb6031badc69eb02c809f5894bd6234/test/corpus) | 85 | 0 |
| `tree-sitter-cpp` | [70095df](https://github.com/tree-sitter/tree-sitter-cpp/tree/70095df84e82f9d022ed884aaf6d002dca0cc11d/test/corpus) | 128 | 0 |
| `tree-sitter-bash` | [a06c2e4](https://github.com/tree-sitter/tree-sitter-bash/tree/a06c2e4415e9bc0346c6b86d401879ffb44058f7/test/corpus) | 100 | 0 |
| `tree-sitter-ruby` | [ad907a6](https://github.com/tree-sitter/tree-sitter-ruby/tree/ad907a69da0c8a4f7a943a7fe012712208da6dee/test/corpus) | 291 | 0 |
| `tree-sitter-php` | [fe440b9](https://github.com/tree-sitter/tree-sitter-php/tree/fe440b9e14feb12e63498e8287f4910d7009e0ae/test/corpus) | 195 | 14 |
| `tree-sitter-julia` | [e0f9dcd](https://github.com/tree-sitter/tree-sitter-julia/tree/e0f9dcd180fdcfcfa8d79a3531e11d99e79321d3/test/corpus) | 63 | 0 |
| `tree-sitter-regex` | [b2ac15e](https://github.com/tree-sitter/tree-sitter-regex/tree/b2ac15e27fce703d2f37a79ccd94a5c0cbe9720b/test/corpus) | 37 | 0 |
| `tree-sitter-jsdoc` | [658d18d](https://github.com/tree-sitter/tree-sitter-jsdoc/tree/658d18dcdddb75c760363faa4963427a7c6b52db/test/corpus) | 17 | 1 |
| `tree-sitter-embedded-template` | [3499d85](https://github.com/tree-sitter/tree-sitter-embedded-template/tree/3499d85f0a0d937c507a4a65368f2f63772786e1/test/corpus) | 7 | 0 |
| `tree-sitter-ql` | [d9d6c85](https://github.com/tree-sitter/tree-sitter-ql/tree/d9d6c853caf0f882e6371e4d4da5817c48c8a8d8/test/corpus) | 60 | 0 |
| `tree-sitter-ql-dbscheme` | [15baf01](https://github.com/tree-sitter/tree-sitter-ql-dbscheme/tree/15baf01feb5f20bb3d668d27abc0a36e944b183f/test/corpus) | 4 | 0 |

```sh
cargo xtask verify-tree-sitter target/corpora --all-targets
```

To run a subset, pass `--language bash,ruby,php`. The identifiers
`embedded_template` and `ql_dbscheme` map to the hyphenated checkout names
in the table. PHP uses the tagged dialect and skips cases marked only
for `php_only`. You can also check local corpora for OCaml, Scala,
Haskell, Verilog, Agda and Fluent with
`--language ocaml,scala,haskell,verilog,agda,fluent`.

For a strict comparison with TSX or C#, pass `--language tsx,csharp` and add
[`tree-sitter-c-sharp`](https://github.com/tree-sitter/tree-sitter-c-sharp/tree/5d0a9d993d8b6d0c531979d3d27158c17a033679/test/corpus).
TSX shares the TypeScript checkout. The reader honors `:language(...)`
markers. At the revisions above, the strict comparisons exit with a
mismatch in 1 of 111 TSX cases and 16 of 328 C# cases. The TSX case
uses a plain `<T>` arrow. C# differences include invalid declarations
and directives inside disabled preprocessor branches. These cases still
participate in the cross-backend checks when `--all-targets` is set.

The check reads `test/corpus/*.txt` offline. Each case must round-trip
losslessly. A `:error` marker or an expected tree containing `ERROR` or
`MISSING` must trigger recovery. Every other case must parse completely
with zero diagnostics.
`--all-targets` also compares parse events, structural digests, boundary
identities and diagnostics across Rust, Cranelift and Wasmtime. Tree-sitter
and Lignin have different node schemas. The corpus test does not compare
their AST shapes. Tests under `grammars/*/tests` and
[`lignin-bundled`](crates/lignin-bundled/tests/extended_frontends.rs)
check node shapes and negative examples independently of these checkouts.

### Benchmark regex compilation and token scanning

```sh
cargo bench --locked -p lignin-cli --bench regex
cargo bench --locked -p lignin-cli --bench quant_bench
```

The `regex_compile` group measures DFA construction, a long Unicode
literal and lowering the JavaScript grammar. The `regex_scan` group
times the generated raw token readers on short inputs, source fragments,
identifiers, numbers, comments and strings. It consumes token kinds and
end offsets without building a syntax tree. The `regex_collect` group
includes allocating the complete token list used by rewrite drivers.
Pass a filter such as `-- regex_scan` to the first command to run one group.

The lexer derives its fast paths from each mode's transitions. It checks
the DFA edges for escapes that leave and reenter a loop. Run
`cargo test --locked -p xtask lexer::` to compare the accelerated scans
with scalar transitions in all bundled modes, including the furthest
offset read during lookahead. Use `quant_bench` to measure complete Go
and Python parses.

The workspace enables SIMD128 for `wasm32-unknown-unknown`, matching the
instructions used in Wasm language packs. When building the Rust crates
outside this workspace, use `-Ctarget-feature=+simd128` on that target
to enable the same vector scans.

### Benchmark against Tree-sitter

`cargo bench-tree-sitter` builds the optimized `xtask` with its optional
`tree-sitter` feature. It compares native Lignin AOT and Tree-sitter parsers
for all 22 non-bootstrap frontends in the table under
[Work on grammars](#work-on-grammars). The CLI and language crates do not
depend on Tree-sitter.

```sh
cargo bench-tree-sitter
cargo bench-tree-sitter --language go,rust,java --kib 4,64,256 --json target/parsers.json
cargo bench-tree-sitter --sources crates --language rust
cargo bench-tree-sitter --corpus target/corpora
```

The default generates one roughly 64 KiB file per language. Each full
parse builds and drops a complete syntax tree without a previous tree.
Throughput is the total input size divided by the median time per pass
in MiB/s. The benchmark warms up both parsers, runs on one thread and
alternates which parser goes first. The default is `--samples 31`.

Each edit scenario measures `--edit-pairs 100` forward changes and their
inverses (200 timings). The output shows median and p95 microseconds.

| Scenario | Edit |
| --- | --- |
| `value` | Change `142` to `132` at eight rotating locations inside the file |
| `tail` | Change `142` to `143` at the same locations. In Python the last digit ends the function body |
| `item` | Insert one complete list item such as a function, element, pattern alternative or documentation tag in the middle of the file |

Inputs and edit coordinates are prepared before timing. Tree-sitter updates
the old tree with [`Tree::edit`](https://docs.rs/tree-sitter/latest/tree_sitter/struct.Tree.html#method.edit)
and passes it to `Parser::parse`. Of the `total` edits, `leaf` counts
single-body patches and `list` counts successful list reparses. The
remainder went through the file parser. Before timing, each edit and undo
is checked against a fresh parse by the same engine. Lignin checks both
structural digests, AST IDs and boundary metadata.
The timings exclude file I/O, source-buffer edits,
workspace publication, semantic analysis and validation. Each parser produces
its own tree representation. Lignin also builds its erased skeleton and AST
ID maps. The Rust benchmark uses mimalloc and the Tree-sitter C library uses
its native allocator.

`--sources DIR` and `--corpus DIR` measure full passes over real inputs.
The first reads UTF-8 files by extension, skipping hidden directories,
`target` and symlinks. The second reads `tree-sitter-<language>/test/corpus`
checkouts. TSX shares the TypeScript checkout and C# uses `tree-sitter-c-sharp`.
The nightly benchmark uses the 18 revisions in the table and C# above plus
[Go](https://github.com/tree-sitter/tree-sitter-go/tree/2346a3ab1bb3857b48b29d779a1ef9799a248cd7/test/corpus)
and [Python](https://github.com/tree-sitter/tree-sitter-python/tree/26855eabccb19c6abf499fbc5b8dc7cc9ab8bc64/test/corpus)
for benchmarking. The checkouts supply test inputs. `Cargo.lock` pins the
parser implementations. The optional Ruby benchmark uses the official Git
revision in the table because the 0.23.1 release aborts on a 256-byte
heredoc label in that corpus. The JSON report includes the Git commit
in the Ruby parser version.

Expected errors are excluded first. Both parsers then time exactly the
same files accepted without errors by both, with
lossless reconstruction checked on the Lignin side.

The ratio is Tree-sitter time divided by Lignin time, so values above 1
favor Lignin. Compare runs on the same machine and check the corpus
fingerprints and coverage first. `--json FILE` records the library versions,
rejected input names, raw nanoseconds and summary metrics. The nightly
`parser-benchmarks` artifact contains both reports without speed thresholds.
