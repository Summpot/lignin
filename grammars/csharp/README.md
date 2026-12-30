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
use lignin_sem::CfgInstruction;
use std::collections::BTreeMap;

let source = "class C { int Count() { using var f = Open(); return Read(f); } }";
let tree = CsharpPreprocessor::new(["DEBUG", "TRACE"]).parse(source);
assert!(tree.diagnostics.is_empty());

for body in executable_bodies(FileId(1), &tree) {
    let nodes: BTreeMap<_, _> = body.nodes().collect();
    let cfg = body.cfg();
    for (site, op) in &cfg.instructions {
        if let CfgInstruction::Invoke { name, .. } = op {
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

## Supply resource contracts

The CFG records successful scoped acquisitions, presence tests and
synchronous or asynchronous disposal. Ordinary calls and constructors
need a binding to establish ownership. Under the `ql` feature, provide the
effects of resolved calls by their body-local syntax IDs.

```rust
use lignin_base::LocalNodeIndex;
use lignin_ql::{CanonicalPredicateSet, SessionAgnosticFactSink, project_cfg_facts};
use lignin_ql::resource::{ResourceEffect, project_instruction_resources};
use lignin_sem::BodyCfg;
use std::collections::BTreeMap;

fn facts(
    cfg: &BodyCfg,
    active: &CanonicalPredicateSet,
    contracts: &BTreeMap<LocalNodeIndex, ResourceEffect>,
) -> SessionAgnosticFactSink {
    let mut sink = SessionAgnosticFactSink::default();
    project_cfg_facts(cfg, active, &mut sink);
    project_instruction_resources(cfg, active, &mut sink, |site, _| {
        contracts.get(&site).copied().unwrap_or_default()
    });
    sink
}
```

Use `OwnedResult` for an owned return value assigned to a local,
`ReleaseReceiver` for an explicit release attempt and `TakeArgument(i)`
for a call that accepts ownership of the zero-based source argument on
successful return. Unresolved calls have the `Unknown` effect. The default
single-file adapter supplies syntax-based scoped cleanup only. Project
references, overload resolution and external assembly metadata belong to
the host's binding layer.

For a returned handle, `Return` saves the value before unwinding.
`ReturnCompleted` transfers that value to the caller after cleanup.
A throwing `finally` can cancel the transfer. Reassigning the local in
`finally` leaves the saved value intact.
