# C# syntax and control flow

Choose the source view according to the analysis.

| Rust entry point | Code represented by syntax nodes |
|---|---|
| `parse_csharp`, `CsharpLanguage::parse_file` | Raw generated syntax. Literal `#if false` bodies are disabled text. Split constructs can produce syntax errors. |
| `parse_csharp_view` | Source alternatives with explicit recovery for split constructs |
| `parse_csharp_written` | Written alternatives including `#if false`, with the same recovery |
| `CsharpPreprocessor::new(symbols).parse` | One active configuration, including file-local `#define` and `#undef` |

All views preserve original UTF-8 bytes and line breaks. The syntax driver
uses the generated parser for both fresh and incremental parses.
`parse_csharp_root` exposes its typed root. None of these raw entry points
selects a configuration to repair syntax or validates preprocessor expressions.

When directives split a signature, expression or delimiter pair, a single tree
may require choosing a complete configuration for that group. Use an
explicit symbol set for control flow and run once per project configuration.
An edit to a directive can invalidate a body whose own text is unchanged.
In a source view, alternatives share a continuation. A conditional
`using` declaration is guarded at the end of the enclosing block. An
explicit configuration also resolves correlations between separate
directives that test the same symbol.

`parse_csharp_view` and `parse_csharp_written` return a `CsharpSourceParse`.
Its `view` records the requested `CsharpSourceView` mode. Recovery starts with
an empty project symbol set and honors file-local definitions. The
`used_configuration` flag is true when recovery selected alternatives, even
if the resulting tree has no errors. `configured_ranges` gives the half-open
UTF-8 byte ranges of the selected groups, or the whole file when correlated
groups required a single configuration. Failed recovery retains the original
syntax and diagnostics. For a two-version comparison, if
either side required selection, mark the comparison as partial and parse
both versions with the same `CsharpPreprocessor` settings. Check diagnostics
and completeness on both trees as well.

```rust
use lignin_lang_csharp::{parse_csharp_view, parse_csharp_written};

let source = "#if false\nclass Hidden {}\n#else\nclass Visible {}\n#endif";
let parsed = parse_csharp_written(source);
assert!(!parsed.used_configuration);
assert!(parsed.tree.diagnostics.is_empty());
assert!(!parsed.tree.is_incomplete());

let split = "class C {\n#if A\nvoid M(int x)\n#else\nvoid M(string x)\n#endif\n{}\n}";
let parsed = parse_csharp_view(split);
assert!(parsed.used_configuration);
assert_eq!(parsed.configured_ranges.len(), 1);
assert!(parsed.tree.diagnostics.is_empty());
```

For checks that must see disabled syntax even when delimiters span branches,
call `CsharpPreprocessor::visit_written_branches`. The first tree is the
project configuration. Subsequent trees expose additional arms with the
enclosing groups selected together. Each complete tree covers every arm
it selected. The returned half-open UTF-8 ranges identify arms left
uncovered, including malformed branches. Deduplicate findings by rule and
original source range. These extra trees are syntax views. They do not
enumerate all combinations of project symbols.

```rust
use lignin_lang_csharp::CsharpPreprocessor;

let source = "#if A\nclass A {\n#else\nclass B {\n#endif\n}";
let mut views = 0;
let remaining = CsharpPreprocessor::new(["A"]).visit_written_branches(source, |tree| {
    assert!(tree.diagnostics.is_empty());
    views += 1;
});
assert_eq!(views, 2);
assert!(remaining.is_empty());
```

The two recovery APIs and the project preprocessor report malformed
conditionals at the original directive. Conditional expressions allow up to
128 nested pairs of parentheses. An additional level produces a diagnostic.

A call-depth error reports the original failing call. Recovery can continue
after a delimiter, so an intact sibling declaration can still be analyzed.
Fuel exhaustion and layout overflow apply to the entire parse. All views
retain source bytes, including comments between nested operators.

## Inspect executable bodies

```rust
use lignin_base::FileId;
use lignin_lang_csharp::{CsharpPreprocessor, executable_bodies};
use lignin_sem::Opcode;
use std::collections::BTreeMap;

let source = "class C { int Count() { using var f = Open(); return Read(f); } }";
let (tree, symbols) = CsharpPreprocessor::new(["DEBUG", "TRACE"]).parse_with_symbols(source);
assert!(tree.diagnostics.is_empty());

for body in executable_bodies(FileId(1), &tree) {
    let nodes: BTreeMap<_, _> = body.nodes().collect();
    let cfg = body.cfg_with_context(body.context(&symbols));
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
Each field, field-like event or automatic property initializer has its own
`CsharpDeclaration::MemberInitializer` boundary, including separate declarators
in the same field declaration. Its completed result is delivered to the owner.
Signature-only methods and automatic accessors have no executable body.
Top-level statements share one `CsharpDeclaration::TopLevel` entry at
`BoundaryId::ROOT`. Its locals and `using` declarations span the program.
`body.nodes()` excludes nested bodies. Node ranges include trivia and use
file-relative byte offsets. Use `SyntaxToken::token_text_range` for the
spelling of individual tokens.

The `sem` feature enables `body.cfg()` and `body.ssa()`. These entry points
use the lexical context and keep all calls in the supplied tree. Pass
the effective symbols to `body.context` to evaluate conditional members of
`System.Diagnostics.Debug` and `Trace`, including `Assert` and `WriteLine`.
A host can set `context.conditional_calls` by local invocation ID before
lowering. A disabled call skips the receiver and every argument.

`cfg.closures` maps delegate creation sites to nested body IDs.
`cfg.local_calls` maps direct calls to the local function selected in
the enclosing block, including calls before its declaration. Creating
a delegate records captures without executing the body. Invocation follows
delegates through locals, fields, tuple elements, array elements and
field-like events. The analysis reads captured variables at the call site
and invalidates proofs about the cells reachable callbacks may write.
Multicast subtraction removes the last matching subsequence. After a
merge that loses ordering or a list exceeding 32 entries, the analysis
keeps the set of possible targets.

`FunctionSummary::invokes` records calls through arguments, captured
variables, receiver members and static storage. The workspace analyzes
nested bodies and maps each `Target::Capture` to a live input at dispatch.
For example, `() => box.Raise()` reads the current value of `box` when
invoked. A bound method group such as `Action run = box.Raise` saves
the instance when creating the delegate. Both read event subscriptions
at invocation, so unsubscribing before `run()` affects either form.
Creating a delegate establishes a dependency on the target's invocation
summary. Only direct calls appear in `BodyAnalysis::callees`.

Passing a delegate to an unknown callee permits invocation. A known
method that only reads the argument preserves proofs about its captures.
Use workspace analysis for interprocedural effects. A detached body uses
lexical invocation paths for local copies and compound expressions.

`lock`, `foreach` and `await foreach` evaluate their input once. Acquisition
can throw before cleanup becomes active. After acquisition, jumps and
exceptional exits unwind the protected region. The iteration instructions
distinguish acquisition, advancement, element access and cleanup. Synchronous
iteration over a known array or string uses indexed access. The source index
resolves the enumeration pattern, including generic substitutions in base
types, `Current`, advancement and the async awaiter. A host supplies reference
type signatures through `ExternalSummaryProvider::type_shape`. An unresolved
element type leaves nullness unknown. Explicit and inferred iteration types
are available on the `IterationValue` instruction.

The workspace binds member reads and calls in operand order. It reads a
field or property type in the scope of its declaration, then substitutes
the constructed receiver's arguments along the inheritance chain.
For example, the types of `map.Keys` and `map.Values` follow the two
different type parameters of a dictionary. The same substitutions apply
to formal parameters during overload selection and to the selected return
type. Reference assemblies can supply public field and property types
as well as the results of instance methods callable with no arguments.

Enumeration signatures retain applicable overloads, including optional and
variadic parameters. Synchronous enumeration uses parameterless methods.
Async enumeration resolves the empty argument list, preferring normal
invocation over expanded forms and complete argument lists over omitted
defaults. Ties leave the element unresolved. Each partial declaration's
signature uses the imports visible in its own file.

A value-type receiver has storage even when a nullable value is empty.
`HasValue` tests the payload and `Value` throws on the empty path.
Calling `ToString()` on an empty `Nullable<T>` leaves it empty. Calling
`GetType()` boxes the same value and dereferences a null reference.

Ordinary arguments and tuple values are expressions. Declaration elements
are parsed in deconstruction targets and `out` arguments. User-defined binary
operators are calls to the selected operator. A null pattern such as
`x is not null` always tests the value directly.

## Analyze values and effects

The `sem` feature also provides `body.ssa()`. Copies of a local share a
symbol until the next definition. The analysis records the receiver's
nullness at each access, including refinements along the incoming edge.
Exception variables are assigned before filters run. A successful type
pattern binds the matched value before its guard. An `await` result has
independent identity. Bind the await expression to the awaiter's
`GetResult` to supply a return contract. Without one, nullness is unknown.
Ordinary string interpolation evaluates the holes in order and produces
a separate non-null string. A false result from `string.IsNullOrEmpty` or
`string.IsNullOrWhiteSpace` proves the argument non-null. Explicit call
bindings take precedence over these built-in summaries.

Tuple names and `ItemN` refer to the same element. Deconstruction evaluates
the destination addresses and saves all source elements before writing.
A `ref` local identifies storage. Reassigning it with `= ref` selects new
storage while other references keep their original targets. The SSA graph
exposes reads and writebacks for candidate local targets so a branch or
loop can change the selected target.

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
Register `CsharpPreprocessor` with `Workspace::register_preprocess_hook`
before adding files for a configured view. The workspace uses the calling
file's symbols to evaluate bound `ConditionalAttribute` declarations.
The symbol expression is resolved in the declaring scope. Supported
forms include string literals, concatenation, `nameof`, references
to source constants across files and interpolations made of constant
strings without alignment or formatting. Cycles, unsupported expressions and
excessive expansion leave the call in the graph.
Source calls use named and positional arguments in evaluation order.
`Bindings::argument_orders` records the selected parameter mapping and
the constants for omitted arguments. A compiler can supply the mapping
directly. `ArgumentOrder::parameter_indices()` lists the formal parameter
for each supplied operand in evaluation order.
The C# source index treats the workspace as one compilation. It collects
declarations from all source files, including files with only imports,
constants or fields of a partial type. Lookup observes block and file-scoped
namespaces, aliases, `using static` and `global using`. It selects a unique
method by declaring type, name, actual parameters and available type
information. Explicit compiler bindings take precedence. Supply them for
virtual dispatch, extension methods, generic method inference and project
references. Identity conversions take precedence over conversions through
base classes and interfaces. A null literal excludes non-nullable value
parameters. For two applicable reference targets, a one-way implicit
conversion selects the more specific target. Ambiguous calls have unknown
effects. Static storage on a constructed type includes its type arguments,
so `Slot<string>.Value` and `Slot<object>.Value` denote distinct locations.

`snapshot.analyze_null_diagnostics(file, boundary)` observes independent
receivers even after a potential null dereference. The query still follows
explicit branches, early exits and call effects. It shares the bound SSA
with `analyze_body` and computes separate summaries throughout the call graph.
Use execution results for ownership and other lifetime obligations.
`BodyAnalysis::calls` contains bound call summaries in operand order.
`BodyCfg::roles` labels structured control-flow nodes, and `unevaluated`
identifies omitted syntax such as arguments to disabled conditional calls.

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

The reader recognizes `Conditional`, framework nullable annotations, `NotNull`,
`NotNullWhen`, `DoesNotReturn`, `DoesNotReturnIf` and disposable interface
implementations in the assembly. It also recognizes the bound public
instance `void Close()` on supported framework streams, text readers and
writers, and binary readers and writers in `System.IO`. A method name alone
does not establish release. The reader processes metadata without executing
assembly code. The host resolves references across assemblies and supplies
contracts for custom factories, ownership transfer and other APIs.

A local store preserves ownership. The analysis follows the contents of
arrays, objects and tuples when their root escapes. `FunctionSummary::stores`
describes guaranteed stores relative to actual arguments, the receiver or
a fresh result. Setting `FlowConfig::transfer_on_store` to false requires a
separate release or transfer even for stores to external objects. Explicit
ownership sinks and completed returns still apply. `Bindings::ownership`
can express a bound API's acquisition or release contract independently of
its implementation. `FlowConfig::parameter_nullness` supplies invocation
preconditions without changing the instructions.

A scoped cleanup saves the value at registration. `Return` saves the
result before unwinding and `ReturnCompleted` transfers it to the caller
after successful cleanup. A throwing `finally` can cancel the transfer.
`FunctionSummary::releases` applies on both continuations. Additional
guarantees in `releases_on_return` and `releases_on_throw` apply only
to normal and exceptional completion respectively. If the receiver can be
null, an exception can precede dispatch and leave arguments unreleased.
At a path merge, one cleanup can discharge several alternative allocation
sites. For each site the saved value must select its handle on every
incoming path where that allocation still needs cleanup. Choosing between
two simultaneously owned handles leaves a possible leak for each one.
