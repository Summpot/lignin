# WebAssembly hook ABI

Install a member or type plugin with `Workspace.install_member_plugin` or
`Workspace.install_type_plugin` before adding files. Supply the plugin name,
the original module bytes, their hexadecimal SHA-256 digest and a fuel budget
as a JavaScript `bigint`. Each call runs synchronously. A trap or an invalid
response becomes a `plugin_fault` on the affected access.

## Embedded sources

Use `LanguageHost.embedded_source(language, path)` to read a source bundled
with a frontend. The path is relative to that frontend's embedded root.
An unknown language or path returns `undefined`.

```js
const host = new LanguageHost();
const builtins = host.embedded_source("python", "builtins.pyi");
const traits = host.embedded_source("lig", "std/traits.lig");
```

## Exports

The guest exports one unshared 32-bit `memory` with a declared maximum of
256 pages, `alloc(len: i32) -> i32` and the selected hook. Imports and
tables are disabled. The host writes the request into the allocated range
and passes its byte address and length to the hook. The guest owns the
buffers and may reuse them on the next invocation.

| Hook | Request in byte order | Response payload |
| --- | --- | --- |
| `resolve_member(ptr: i32, len: i32) -> i32` | 16-byte receiver digest, UTF-8 byte count, member name, declarations, receiver type, argument count, argument types | Array of local declaration IDs |
| `reduce_type(ptr: i32, len: i32) -> i32` | Input type, module count, declarations for each visible module | One type |

Return `-1` to defer to the host. Otherwise return the address of a byte
count followed by the response payload. All counts, IDs, tags and arities
are little-endian `u32` values. No padding follows the member name. A
declaration list contains its count followed by triples of declaration ID,
scope ID and symbol ID. A member response uses the outer byte count alone.

## Types

A type starts with a node count. Each postorder node has a tag, payload
and arity. Children appear in source order before their parent. The full
stream must produce a single type.

| Tag | Payload | Children |
| --- | --- | --- |
| 0 | 0 | None for a dynamic type |
| 1 | Nominal declaration ID | Type arguments |
| 2 | 0 for pointer, 1 for reference, 2 for optional | One inner type |
| 3 | 0 | Parameters followed by the return type |
| 4 | Type parameter declaration ID | None |
| 5 | 0 | One or more union members |
