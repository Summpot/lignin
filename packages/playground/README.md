# Lignin Playground

The pnpm workspace includes `packages/*`. The `@lignin/playground` package lives in `packages/playground/`. Run the following commands at the repository root with Node 24, pnpm 12.3.4 and Rust. The web build uses the same wasm-bindgen version as the repository's binding tests.

```sh
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli --version 0.2.131 --locked --root target/bindgen
pnpm install --frozen-lockfile
pnpm dev
```

The build script checks `WASM_BINDGEN` first, then `target/bindgen/bin`, then PATH. A previously installed matching CLI is sufficient.

| Root command | Result |
| --- | --- |
| `pnpm dev` | Build missing Wasm assets and launch Vite on loopback |
| `pnpm wasm` | Refresh the parser and query modules and copy the corresponding grammar sources |
| `pnpm check` | Compile Paraglide messages and check React components and TypeScript |
| `pnpm test` | Rebuild Wasm, check editor state transitions and test the parser, highlighter, queries and rewrites for every example |
| `pnpm test:browser` | Rebuild both distributions and run browser tests with Playwright |
| `pnpm build` | Rebuild Wasm and generate the static site at `packages/playground/dist/` |
| `pnpm preview` | Serve the last static build locally |
| `pnpm build:offline` | Build the site and generate a standalone `Lignin-Playground.html` at the root |

## Try a query

The Python example matches both calls to `increment`. Click a node to select its source range or move the caret to highlight the innermost node. Press Ctrl+Enter (Cmd+Enter on macOS) to run the selected rule. Click the second hit to select `increment(item)`. The rewrite tab previews a diff and leaves the input untouched. Switch languages to try the other bundled examples. Drafts live in memory until a reset or page reload.

## Read the timings

The short bar on the right of the source toolbar shows the measured stages. Hover over a segment, focus it with Tab or tap it to see its time, share and the total. Press Escape or move away to dismiss the tooltip. Small segments have a minimum width so they remain easy to target. The tooltip uses the measured values.

| Stage | What it measures |
| --- | --- |
| Parse | Create or update the Wasm document |
| Tree & highlights | Walk the tree, collect highlights and diagnostics, and encode and decode the result |
| Query or Rewrite | Run the rule and read the results, only when requested |
| Mapping | Build the node index and convert byte offsets to editor positions |

The total excludes engine loading, worker message transfer and rendering. Striped segments indicate a reused parse or a duration below the browser's clock resolution. The tooltip for a **Reused** parse shows the previous measurement, which is excluded from the total.

Intervals below one millisecond use microseconds. If both timestamps fall on the same clock tick, the display reads **<1 tick**. Pages and Vite serve cross-origin isolation headers to enable finer timers in supporting browsers. The standalone file uses the precision available to local files.

## Read a grammar

Select a syntax node and open **Grammar .lig** next to the programming language selector. Use **Find CallExpr** in the Python example to jump to the postfix operator in `python.lig`. The viewer prefers a declaration and otherwise finds a matching symbol. Inherited grammars appear as additional tabs. For example, TSX extends TypeScript, which extends JavaScript.

Search with Ctrl+F (Cmd+F on macOS) or the search button. Enter and Shift+Enter move between matches. The download button saves the current tab's original `.lig` file. Opening a grammar uses a separate worker and leaves the editor and its workspace intact. The website fetches grammar sources and the Lignin syntax module on demand. The offline HTML includes all 23 sources.

The read-only viewer lays out the active file as highlighted, wrapping lines. Native scrolling keeps the line elements in place. CodeMirror's search cursor supplies literal, whole-word and regular expression matches.

## Interface languages

Use the language icon in the header to switch between English and Simplified Chinese. The selection takes effect without reloading the page and is stored in `lignin.locale` when local storage is available. The first visit follows the browser's preferred languages and defaults to English. Grammar identifiers, examples and diagnostic details from the engine keep their original text.

Edit the [message catalogs](messages/) and run `pnpm check` from the repository root. Paraglide JS compiles the catalogs into the ignored `src/paraglide/` directory during checks, development and builds. Both the CLI and the Vite plugin read [the same configuration](project.inlang/paraglide.config.js). The message format plugin comes from the pnpm lockfile.

## Architecture

Vite builds a React 19 and TypeScript application. `src/Editor.tsx` maintains each CodeMirror 6 instance across renders to preserve selection and undo history. `src/model.ts` defines a reducer for document drafts, pending requests and selection. `src/useAnalysis.ts` manages the worker lifetime, cancellation and timeouts. `src/TreeView.tsx` renders only the visible rows and a small margin on either side.

The Rust bridge exposes a preorder sequence of nodes and tokens, field names, syntax diagnostics and highlights. The UI converts UTF-8 byte positions to UTF-16 offsets for CodeMirror. Query hits reference rows of the same snapshot, including nested calls that share a starting offset.

[`lignin-highlight`](../../crates/lignin-highlight/src/lib.rs) classifies tokens and comment trivia as the bridge walks the tree. The classifier uses grammar fields and ancestor nodes to distinguish roles such as a function, parameter or property. It also scans incomplete `.ligq` programs without loading the query engine. `src/highlight.ts` maps these roles to CodeMirror tags and styles. The editor keeps syntax and the selected node in separate decoration sets. It uses no additional language parsers. `@codemirror/merge` compares the original source with the rewritten text from Lignin in a read-only view.

`crates/lignin-playground` compiles the checked-in Rust frontends to `wasm32-unknown-unknown`. Each syntax-only build selects a single language feature. The shared workspace build selects all languages and the `workspace` feature. The browser worker imports the selected syntax module, parses the document and, on the first query or rewrite, opens the current source in a separate workspace module. Subsequent changes use workspace edits. No Rust pointers cross module boundaries. Source code is processed locally and never executed.

The playground handles one source file without a byte limit. Available browser memory and processing time determine how large a file you can work with. Rules are limited to 32 KiB and the results panel shows at most 1,000 query hits. A 12-second watchdog covers loading and execution. The standalone file embeds compressed modules and uses a Blob worker and `DecompressionStream`. Deploy the static directory for network-based lazy loading.

## Browser tests

Run the following from the root to install Playwright's Chromium once and test the static site and offline HTML.

```sh
pnpm --filter @lignin/playground exec playwright install chromium
pnpm test:browser
```

For an existing Edge installation, set `PLAYWRIGHT_CHANNEL=msedge` in the environment and skip the Chromium installation. The tests start a preview server on `127.0.0.1:4173` and check module loading, cancellation, retry, Unicode selection on mobile, query navigation, read-only rewrites, locale changes, grammar navigation and downloads.

## Deploy to Cloudflare Pages

The [Playground workflow](../../.github/workflows/playground.yml) builds and tests the static site and the standalone HTML on pull requests, pushes to `master` and manual runs. Each successful build provides two downloads under **Artifacts**. The `lignin-pages` archive contains the site with `index.html` at its root. `Lignin-Playground.html` works offline.

Publishing stays off until you configure the repository. Pull requests and branches other than `master` only build and test.

1. Create a [Cloudflare API token](https://dash.cloudflare.com/profile/api-tokens) with **Account → Cloudflare Pages → Edit** for the target account. In GitHub, go to **Settings → Secrets and variables → Actions** and add `CLOUDFLARE_API_TOKEN` as a **repository secret**.
2. If Wrangler cannot determine a single account, set the repository variable `CLOUDFLARE_ACCOUNT_ID` to the target account ID. To use a different project name, set `CLOUDFLARE_PAGES_PROJECT`. The default is `lignin-playground`.
3. Go to **Actions → Playground → Run workflow**, select `master` and run it. Adding the secret does not start a build. Future pushes to `master` publish automatically after the checks pass.

The publish job downloads the tested `lignin-pages` artifact on a fresh runner. Only its final step receives the token. Wrangler creates a [Direct Upload project](https://developers.cloudflare.com/pages/get-started/direct-upload/) on the first run if the project does not exist. For an existing project, check that its production branch is `master`. The workflow verifies a production deployment and adds its URL to the run summary.

### Local preview and manual upload

```sh
pnpm build
pnpm check
pnpm test
pnpm dlx wrangler@4.177.0 pages dev packages/playground/dist --ip 127.0.0.1
```

Building, testing and previewing locally require no Cloudflare credentials. Publish only the contents of `packages/playground/dist/`. Keep the top-level `404.html` and `_headers`. The app uses no Pages Functions or Cloudflare resource bindings. The same directory can be served by another static host with equivalent security headers and the correct `application/wasm` MIME type.

To publish manually, upload the `lignin-pages` ZIP to a Direct Upload project in the Cloudflare dashboard. You can also use `pnpm dlx wrangler@4.177.0 login`, then `pnpm dlx wrangler@4.177.0 pages deploy packages/playground/dist --project-name <project-name> --branch master` with the actual project name.
