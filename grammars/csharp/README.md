# C# syntax and control flow

Choose the source view according to the analysis.

| Rust entry point | Code represented by syntax nodes |
|---|---|
| `parse_csharp` | Complete source alternatives, with literal `#if false` bodies preserved as disabled text |
| `parse_csharp_written` | Complete alternatives including `#if false`, useful for source-formatting checks |
| `CsharpPreprocessor::new(symbols).parse` | One active configuration, including file-local `#define` and `#undef` |

All three views preserve original UTF-8 bytes and line breaks. When
directives split a signature, expression or delimiter pair, a single tree
may require choosing a complete configuration for that group. Use an
explicit symbol set for control flow and run once per project configuration.
An edit to a directive can invalidate a body whose own text is unchanged.
In a source view, alternatives share a continuation. A conditional
`using` declaration is guarded at the end of the enclosing block. An
explicit configuration also resolves correlations between separate
directives that test the same symbol.

## Inspect executable bodies

```rust
use lignin_base::FileId;
use lignin_lang_csharp::{CsharpPreprocessor, executable_bodies};
use lignin_sem::Opcode;
use std::collections::BTreeMap;

let source = "class C { int Count() { using var f = Open(); return Read(f); } }";
let tree = CsharpPreprocessor::new(["DEBUG", "TRACE"]).parse(source);
assert!(tree.diagnostics.is_empty());

for body in executable_bodies(FileId(1), &tree) {
    let nodes: BTreeMap<_, _> = body.nodes().collect();
    let cfg = body.cfg();
    for (site, op) in &cfg.instructions {
        if let Opcode::Call { name, .. } = &op.op {
            let syntax = &nodes[&cfg.node_to_local[site]];
            println!("{name} at {:?}", syntax.text_range());
        }
    }
}
```

`body.id` identifies the root of a single boundary in a file snapshot.
`body.parent` connects nested lambdas, anonymous methods and local functions
to their enclosing bodies. The typed `body.declaration` distinguishes methods,
constructors, destructors, accessors, expression getters and operators.
Signature-only methods and automatic accessors have no executable body.
`body.nodes()` excludes nested bodies. Node ranges include trivia and use
file-relative byte offsets. Use `SyntaxToken::token_text_range` for the
spelling of individual tokens.

The `sem` feature enables `body.cfg()`. Access to the enclosing declaration
lets the lowering recognize captured parameters. Detached green subtrees
have only body-local information. A place with no local declaration can be
resolved against enclosing scopes and project symbols by the host.

## Analyze values and effects

The `sem` feature also provides `body.ssa()`. Copies of a local share a
symbol until the next definition. The analysis records the receiver's
nullness at each access, including refinements along the incoming edge.

```rust
use lignin_base::FileId;
use lignin_lang_csharp::{parse_csharp, executable_bodies};
use lignin_sem::{Opcode, flow::{Calls, Nullness}};

let tree = parse_csharp("class C { void M(object x) { bool ok = x != null; if (ok) x.Use(); } }");
let body = executable_bodies(FileId(1), &tree)[0].ssa();
let facts = body.analyze(&Calls::new());
let site = body.instructions.iter()
    .find(|(_, i)| matches!(i.op, Opcode::Call { .. })).unwrap().0;
assert_eq!(facts.dereferences[site], Nullness::NonNull);
```

With the `workspace` feature, register `CsharpLanguage` and call
`snapshot.analyze_body(file, boundary)`. The workspace indexes method
signatures and solves the reachable call graph, including recursive groups.
The built-in lookup covers unique matches by declaring type, name, actual
parameters and available type information. Supply compiler bindings for
virtual dispatch, extension methods, generic substitutions and project
references. Ambiguous calls have unknown effects.

## Supply bound contracts

`ExternalSummaryProvider` supplies stable method identities and
`FunctionSummary` values. Register an immutable provider with
`Workspace::set_external_summary_provider` or pass the resolved calls to
`SsaBody::analyze` directly. The same flow results feed Rust and LigninQL.

```rust
use lignin_ql::{CanonicalPredicateSet, SessionAgnosticFactSink, project_cfg_facts, project_flow_facts};
use lignin_sem::{flow::ExternalSummaryProvider, ssa::SsaBody};

fn facts(
    body: &SsaBody,
    active: &CanonicalPredicateSet,
    provider: &dyn ExternalSummaryProvider,
) -> SessionAgnosticFactSink {
    let calls = body.external_calls(provider);
    let result = body.analyze(&calls);
    let mut sink = SessionAgnosticFactSink::default();
    project_cfg_facts(&body.cfg, active, &mut sink);
    project_flow_facts(body, &result, active, &mut sink);
    sink
}
```

The optional `pe` feature reads managed assemblies from bytes. Use
`PeContracts::from_bytes` and `add_assembly` to build an index. A bound
MethodDef is identified by its module version ID and metadata token.
Use `PeContracts::symbol` with the 16 raw MVID bytes and the full token
or select a `PeMethod::symbol` from `methods()`. Pass the invocation's
`CanonicalAstId` and the selected symbol to `bind_site` for workspace
use. For a detached SSA body, populate `body.bindings.symbols` by local
syntax ID. Refresh the bindings after editing call sites.

The reader recognizes framework nullable annotations, `NotNull`,
`NotNullWhen`, `DoesNotReturn`, `DoesNotReturnIf` and disposable interface
implementations in the assembly. It reads metadata without executing
assembly code. The host resolves references across assemblies and supplies
contracts for custom factories, ownership transfer and other APIs.

A scoped cleanup saves the value at registration. `Return` saves the
result before unwinding and `ReturnCompleted` transfers it to the caller
after successful cleanup. A throwing `finally` can cancel the transfer.
