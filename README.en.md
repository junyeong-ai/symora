<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/symora_black.png">
  <source media="(prefers-color-scheme: light)" srcset="assets/symora_white.png">
  <img alt="Symora" src="assets/symora_black.png" width="400">
</picture>

# Symora

**Symbol-centric code intelligence for AI coding agents.** Symora combines language-server navigation, indexed search, and syntax analysis in a CLI and MCP server with structured JSON results.

[![CI](https://github.com/junyeong-ai/symora/workflows/CI/badge.svg)](https://github.com/junyeong-ai/symora/actions)
[![Rust](https://img.shields.io/badge/rust-1.98.0%2B-orange?style=flat-square&logo=rust)](https://www.rust-lang.org)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg?style=flat-square)](https://github.com/junyeong-ai/symora)

**English** | [한국어](README.md)

---

## What is Symora?

Symora combines four engines for code exploration and editing:

- **LSP semantics** — real definitions, references, and call hierarchy from the same language servers your editor uses (rust-analyzer, pyright, typescript-language-server, gopls, and more).
- **SQLite symbol/content index** — persistent name/path and content search with ranked results.
- **tree-sitter AST search** — structural pattern matching, no language server required.
- **A reusable daemon** — keeps language-server sessions warm so repeated calls stay fast.

Every command prints JSON by default, so an agent or a shell script can parse the answer instead of re-reading files.

---

## Why Symora?

A coding agent (or a new teammate) needs declarations, references, and source context. Symora complements text search with structured answers:

| Question | Command |
| --- | --- |
| What's the shape of this repo? | `symora map summary` |
| Where is `processOrder` defined? | `symora search symbols processOrder` |
| What does this symbol do, in context? | `symora context <file:line> --all` |
| Who calls it? | `symora callers <file:line>` |
| Which static dependencies may be affected? | `symora impact <file:line>` |
| Preview a symbol edit | `symora edit replace-body … --dry-run` |

---

## Quick start

```bash
# 1. Install (prebuilt binary, SHA-256 verified)
curl -fsSL https://raw.githubusercontent.com/junyeong-ai/symora/main/scripts/install.sh | bash

# 2. Enter the project
cd your-project

# 3. Start with the scope you know
symora map summary                          # repo overview
symora context src/auth/service.ts:42 --body # inspect a known symbol
symora impact src/auth/service.ts:42        # blast radius of a change

# Find a symbol; in a git work tree the first unscoped search builds the index
symora search symbols AuthService
symora search index build                   # refresh incrementally after changes
```

LSP-backed commands also need the matching language server. Check with `symora doctor <lang>` and install with the command it prints.

Check `indexing`, `incomplete`, and `coverage_gaps` before treating results as complete; [the output contract](#the-output-contract) says what each means.

---

## How it works

One command layer serves both CLI and MCP. Daemon and in-process execution share output contracts; language-server state and indexing can affect the observed results.

```mermaid
flowchart TD
    A["symora CLI"] --> C["Shared command layer<br/>(written once)"]
    B["symora mcp serve<br/>(MCP tools for agents)"] --> C
    C --> D{"daemon running?"}
    D -->|"yes (default on Unix)"| E["symora daemon<br/>reuses warm LSP sessions"]
    D -->|"no — SYMORA_NO_DAEMON=1"| F["in-process"]
    E --> G
    F --> G["LSP servers · SQLite index · tree-sitter"]
    G --> H[("Structured JSON")]
```

- **Two backends, different needs.** Index and `search ast`/`map` work with no language server. `symbols` and `map file` answer from the server's tree when one serves and from the compiled-in grammar when not, and say which in `backend` (`document` | `ast`); a `symbols --symbol` path the server's tree holds nothing on is answered from the grammar's reading of the file where that reading holds it. The other LSP-backed commands (`refs`, `callers`, `context`, `impact`, `rename`, …) need the server for the target language, and when a server lacks a capability they degrade *honestly* — a structured `unsupported` response, or a fallback that says it is one (`callers` without call hierarchy marks `callers_status: "references_derived"`, as `diff-impact --callers` marks the callers it reads off the references it counted) — never a silently-wrong answer.
- **The daemon is automatic.** On Unix, Symora keeps language-server sessions warm across invocations so the second call is fast. Set `SYMORA_NO_DAEMON=1` to run in-process; a sandbox that cannot write the daemon directory (`~/.symora`), a home too deep for the daemon's socket path to fit a Unix socket's limit, or a `HOME` or `XDG_CONFIG_HOME` given as a relative path runs in-process on its own. For the same source and language-server state, both modes give the same answer.

---

## The exploration flow

Symora is designed to narrow exploration from repository orientation to specific declarations and their relationships:

```mermaid
flowchart LR
    O["Optional orientation<br/>map summary"] --> D["Discover names or text<br/>search symbols / content / ast"]
    D --> I["Inspect declarations<br/>symbols · map file"]
    K["Known file or symbol"] --> I
    I --> X["Semantic follow-up<br/>refs · callers · callees<br/>context · impact"]
```

The walkthrough below follows exactly this path.

---

## Walkthrough — landing in an unfamiliar codebase

Say you just cloned **`shopflow`**, a TypeScript e-commerce backend you've never seen, and your task is *"add an empty-cart guard to checkout."* Here's the whole loop. (Examples use a fictional project; the JSON shapes are exactly what Symora emits.)

### ① Orient — what is this repo?

```bash
symora map summary
```
```json
{
  "root": "/home/dev/shopflow",
  "total_files": 84,
  "code_files": 67,
  "support_files": 17,
  "test_files": 18,
  "directories": 12,
  "languages": [
    { "language": "typescript", "file_count": 67, "test_files": 18 }
  ],
  "top_directories": {
    "count": 2,
    "showing": 2,
    "items": [
      { "path": "src", "file_count": 49, "test_files": 0 },
      { "path": "tests", "file_count": 18, "test_files": 18 }
    ]
  },
  "entrypoints": {
    "count": 2,
    "showing": 2,
    "items": [
      { "file": "src/main.ts", "kind": "bin", "name": "shopflow" },
      { "file": "src/index.ts", "kind": "lib", "name": "shopflow" }
    ]
  }
}
```
> 49 of the 67 TypeScript code files live under `src`. `entrypoints` lists only the starting points a manifest declares (here `package.json`'s `bin` and `main`), never a file merely named like one (`app.ts`, `server.ts`). In a workspace, the packages its manifests list come in `packages`. `languages` counts code languages only; data files such as JSON are `support_files`.

### ② Discover — where is checkout handled?

```bash
symora search symbols processOrder
```
```json
{
  "count": 1,
  "showing": 1,
  "items": [
    {
      "name": "processOrder",
      "name_path": "CheckoutService/processOrder",
      "kind": "method",
      "file": "src/services/checkout.ts",
      "line": 48,
      "column": 9,
      "container": "CheckoutService",
      "backend": "index",
      "score": 1.0
    }
  ]
}
```
> Found it: `CheckoutService/processOrder` at `src/services/checkout.ts:48`. Every list response shares the same shape — `count` (total), `showing` (emitted), `items`.

### ③ Understand it in context

One call gathers the body, references, callers, callees, related types, and tests:

```bash
symora context src/services/checkout.ts:48 --all
```
```json
{
  "target": {
    "name": "processOrder",
    "kind": "method",
    "file": "src/services/checkout.ts",
    "line": 48,
    "column": 9,
    "signature": "async processOrder(cart: Cart, user: User): Promise<Order>",
    "body": "  async processOrder(cart: Cart, user: User): Promise<Order> {\n    const reserved = await this.inventory.reserve(cart.items);\n    const order = await this.payment.charge(user, cart.total);\n    return this.orders.create(order, reserved);\n  }"
  },
  "refs":    { "count": 5, "test": 3, "prod": 2, "files": 3, "modules": 3, "is_exported": false, "indexing": "unconfirmed" },
  "callers": { "count": 4, "showing": 4, "indexing": "unconfirmed", "items": [ /* handleCheckout, runOrderQueue, two test functions */ ] },
  "callees": { "count": 3, "showing": 3, "indexing": "unconfirmed", "items": [ /* reserve, charge, create */ ] },
  "types":   { "count": 1, "showing": 1, "indexing": "unconfirmed", "items": [ /* Order */ ] },
  "tests":   { "count": 2, "showing": 2, "items": [ /* processesAnOrder, processesTwice */ ] }
}
```
> You now see the implementation, its 5 references across 3 files (3 of them in tests), and the 2 tests that call it — without opening a single file. `is_exported` reads a TypeScript declaration's own `export`, so a class method is `false`. It does not establish accessibility through enclosing types, modules, or re-exports; an undetermined value is omitted. `"indexing": "unconfirmed"` marks each section a language server answered before Symora could confirm its workspace analysis had finished; typescript-language-server reports no such readiness, so its counts are lower bounds.

### ④ Who calls it?

```bash
symora callers src/services/checkout.ts:48
```
```json
{
  "count": 4,
  "showing": 4,
  "indexing": "unconfirmed",
  "items": [
    {
      "name": "handleCheckout",
      "kind": "function",
      "file": "src/routes/checkout.ts", "line": 23, "column": 23,
      "call_site": { "line": 31, "column": 31 }
    },
    {
      "name": "runOrderQueue",
      "kind": "function",
      "file": "src/jobs/orderWorker.ts", "line": 67, "column": 23,
      "call_site": { "line": 72, "column": 19 }
    },
    {
      "name": "processesAnOrder",
      "kind": "function",
      "file": "tests/checkout.test.ts", "line": 8, "column": 23,
      "call_site": { "line": 9, "column": 17 }
    },
    {
      "name": "processesTwice",
      "kind": "function",
      "file": "tests/checkout.test.ts", "line": 13, "column": 23,
      "call_site": { "line": 14, "column": 17 }
    }
  ]
}
```
> Two production entry points — the HTTP route and a background job — and two test functions. Each item's own `file`, `line`, and `column` are where the caller is declared; `call_site` is the exact line and column in that file that calls your symbol.

### ⑤ Which static dependencies may be affected?

```bash
symora impact src/services/checkout.ts:48 --depth 2
```
```json
{
  "target": { "name": "processOrder", "kind": "method", "file": "src/services/checkout.ts", "line": 48, "column": 9 },
  "refs": { "count": 5, "test": 3, "prod": 2, "files": 3, "modules": 3, "is_exported": false, "indexing": "unconfirmed" },
  "coverage": { "count": 3, "files": ["tests/checkout.test.ts"] },
  "blast_radius": {
    "direct_callers": 4,
    "transitive_callers": 7,
    "depth": 2,
    "max_depth_reached": true,
    "indexing": "unconfirmed",
    "incomplete": true,
    "dynamic_dispatch": { "status": "unavailable", "implementations": 0 },
    "callers_by_depth": [
      { "depth": 1, "count": 4, "test": 2, "prod": 2 },
      { "depth": 2, "count": 3, "test": 1, "prod": 2 }
    ],
    "test_caller_ratio": 0.43
  },
  "next_commands": ["symora impact --depth 3 -- 'src/services/checkout.ts:48:9'"],
  "files": [
    { "file": "tests/checkout.test.ts",  "is_test": true,  "refs": 3 },
    { "file": "src/jobs/orderWorker.ts", "is_test": false, "refs": 1 },
    { "file": "src/routes/checkout.ts",  "is_test": false, "refs": 1 }
  ]
}
```
> `test_caller_ratio` describes the discovered callers; it does not measure executed test coverage. With `max_depth_reached: true`, the transitive count is a lower bound, so `incomplete: true` is set as well; a per-node caller cap (`callers_truncated`) or a failed hop (`failed_hops`) sets it too, and each names its cause. `dynamic_dispatch` qualifies a dynamically dispatched method: its `status` is `incomplete` when the implementation lookup found overrides (`implementations` counts them) whose callers the counts leave out, `unavailable` when it could not establish them (`implementations` is absent when the lookup failed). Either way, callers reached through an override may be missing. Static references and call graphs do not prove runtime dispatch, external consumers, or configuration-based connections. Assess this evidence and its limits rather than an arbitrary risk or confidence score. `--depth 3` expands the graph by one level.

### ⑥ Make the change — preview before you write

```bash
symora edit replace-body src/services/checkout.ts --symbol 'CheckoutService/processOrder' \
  --body - --dry-run < new_processOrder.ts
```
```json
{
  "operation": "replace_body",
  "file": "src/services/checkout.ts",
  "target_symbol": "CheckoutService/processOrder",
  "target_kind": "method",
  "lines": { "start": 48, "end": 52 },
  "bytes_changed": 61,
  "dry_run": true,
  "preview": "@@ -48,5 +48,6 @@\n-  async processOrder(cart: Cart, user: User): Promise<Order> {\n-    const reserved = …\n …\n+  async processOrder(cart: Cart, user: User): Promise<Order> {\n+    if (cart.items.length === 0) throw new EmptyCartError();\n+    const reserved = …\n …"
}
```
> `--dry-run` shows the whole span it would replace (every old line `-`, every new line `+`) and the net byte change, and writes nothing. The span is the one `symbols --body` returns, decorator, attribute and doc-comment lines included, so a body read there, changed and passed back keeps them. To apply the reviewed change, replace `--dry-run` with `--expect-preview <preview_id>`, or add `--verify-callers` to pull diagnostics on the files that reference the symbol afterward. Prefer `--symbol` over a line number — it re-resolves against the live file, so sequential edits don't go stale.

Source edits serialize project writers and reject changes to the content they read. For a file the language server has not opened, Symora cannot verify that the server computed its edit against the current text. File replacement is atomic; a multi-file operation is not a transaction across files. Avoid concurrent external editing and review any applied files named in an error.

> **Addressing is forgiving but safe.** `--symbol` matches a bare name, a `Class/method` suffix, a `*/method` wildcard, or the exact `name_path`, and a trailing `[kind]` selects one kind among same-named declarations (`Svc[class]` rather than its constructors). A block that adds members or conformances to a type declared elsewhere — a Rust `impl`, a Swift or Dart `extension` — is kind `impl` and is named for that type (a Dart extension for itself), with its header (`impl Display for Circle`) as its signature, so its members are `Circle/fmt` and `Circle[impl]` selects the blocks rather than the type. A segment written wholly in brackets is a name, as a computed member's is (`Cache/[key]`). When a name is ambiguous, `edit` refuses rather than guess, and lists where each candidate is declared:
> ```json
> { "error": { "code": "invalid_argument",
>   "message": "Symbol path 'reserve' matches 2 symbols in src/services/inventory.ts",
>   "hint": "Candidates: InventoryService/reserve (method) at src/services/inventory.ts:34:3, ReservationPool/reserve (method) at src/services/inventory.ts:88:3. Target one by its location instead." } }
> ```

---

## Command groups

```bash
# Discovery (index, AST, and live workspace lookup)
symora search symbols AuthUser              # ranked name/path search
symora search symbols AuthUser --workspace-symbols   # force live LSP, skip the index
symora search symbols AuthUser --path src/auth      # only symbols declared in these files/directories
symora search symbols 'CheckoutService/processOrder' --body   # a declaration's source without knowing its file
symora search content "async function"      # ranked full-text search
symora search ast '(class_declaration) @c' --lang typescript   # structural AST match

# Project & file overview
symora map summary                          # repo shape
symora map file src/services/checkout.ts    # one file: symbols, siblings, the tests that name it

# Symbols & inspection (LSP or AST declarations; semantic queries require LSP)
symora symbols src/services/checkout.ts --depth 2   # declarations two levels deep
symora symbols src/services/checkout.ts --body      # tree + source bodies
symora symbols src/services/checkout.ts --depth 1 --refs   # reference counts per declaration and member
symora symbols src/services/checkout.ts --symbol 'CheckoutService/processOrder'
symora def src/services/checkout.ts:48:9            # go to definition
symora hover src/services/checkout.ts:48:9          # type / signature

# Navigation (LSP)
symora refs src/services/checkout.ts:48             # references; inspect indexing
symora callers src/services/checkout.ts:48          # incoming calls
symora callers --from-references src/services/checkout.ts:48   # callers read off references, the set diff-impact --callers gives
symora callees src/services/checkout.ts:48          # outgoing calls
symora callees src/services/checkout.ts:48 --depth 3            # reachable set
symora callees src/services/checkout.ts:48 --to src/db/orders.ts:12   # shortest call chain
symora typedef src/services/checkout.ts:48:9       # every type the server names there (Vec<Order> → Vec, Order)
symora implementations …

# Context & impact (LSP)
symora context src/services/checkout.ts:48 --all    # body + refs + callers + callees + types + tests
symora context src/services/checkout.ts:48 --callees --types --with-bodies   # with callee and type bodies
symora impact src/services/checkout.ts:48           # change blast radius
symora diff-impact                                  # impact of tracked changes in the working tree against HEAD, staged or not
symora diff-impact $(git merge-base main HEAD)      # impact of what this branch changed (a range A..B is refused)
symora diff-impact --callers                        # plus each changed function's callers, read off the references counted
symora diff-impact --call-hierarchy                 # callers from the server's call hierarchy instead (a search per symbol)
symora diff-impact main --path packages/api         # only the changes under packages/api; references are still searched project-wide

# Edit & refactor (mutations preview with --dry-run)
symora edit replace-body <file> --symbol 'Class/method' --body - --dry-run < new.ts
symora edit insert-before <file> --symbol 'Class/method' --code "// note"
symora edit insert-after  <file> --symbol 'Class/method' --code "// note"
symora edit delete        <file> --symbol 'Class/method' --expect-no-references
symora edit pattern       <file> --pattern '(function_item) @f' --lang rust --text "…"
symora rename src/services/checkout.ts:48:9 settleOrder --dry-run
symora actions list src/services/checkout.ts:48:9   # available code actions

# Health & diagnostics
symora doctor                # language servers: verified serving / missing + install commands
symora diagnostics src/services/checkout.ts --with-context --with-suggestions
```

Global flags work before or after the subcommand: `symora --format pretty search symbols X` (indented JSON), `symora -q rename …` (errors only), `symora -v doctor` (verbose). `--deterministic` and `--check-version <REQ>` are global too. `--deterministic` never consults a language server: it answers from the index, the compiled-in grammars, and file scans, so the answer does not depend on which servers are installed, and a command that needs a server fails with `unsupported`. `--check-version <REQ>` refuses to run unless this binary satisfies the SemVer requirement (`symora --help` prints an example for the running version), so a caller that parses the output never has to compare `--version` strings itself.

---

## The output contract

Every command is built for machine parsing, and the rules are stable:

- **List responses** share one shape: `count` (total found), `showing` (emitted), `items`, plus — only when relevant — qualifiers such as `truncated`, `stale`, `incomplete`, `indexing`, `coverage_gaps`, `unread_paths`, `hints`, and `next_commands`. Fields that qualify a list come before the lists they qualify, so a reader that keeps only the head of a response still has them.
- **Command failures** are structured JSON and exit non-zero:
  ```json
  { "error": { "code": "server_not_installed", "message": "…", "hint": "…" } }
  ```
  `code` and `message` are always present; `hint` only when there's an actionable next step. Common `code` values: `not_found`, `invalid_argument`, `unsupported`, `conflict`, `precondition_failed`, `server_not_installed`, `lsp_unavailable`, `timeout`, `cancelled`. A bad CLI argument arrives in the same envelope — `invalid_argument`, as JSON rather than clap's prose — so parsing one stream, stdout, covers every failure. One thing sits outside: a clean "nothing found" (e.g. `def` on a position with no definition) is `{ "message": … }` at exit 0 — absence is not an error.
- **Positions are 1-indexed** on both input and output, and an explicit `file:line:column` means one thing on every command. Symbol-level commands (`refs`, `callers`, `callees`, `implementations`, `context`, `impact`) take a column-less `file:line`, which addresses the symbol declared on that line (a body line falls back to the enclosing symbol), or a `file:line:column`, which is precise: on a symbol's name it means that symbol, elsewhere it means the token there — a call site resolves through its definition to the symbol called, exactly what `def`, `hover`, and `rename` read at the same position. `def`, `hover`, `typedef`, and `rename` read an omitted column as column 1. `edit replace-body`, `insert-before`, `insert-after` and `delete` address declarations only, so a column must sit on one. Every item states its own position flat as `file`, `line`, and `column` (the name's start, ready for the next query); a span adds `end_line` (inclusive) and `end_column` (exclusive) only where the source states them, and a second, related position (`call_site`, `definition`) is a nested object of that same shape, without `file` where it lies in the item's own file, as a caller's or a test's `call_site` does. A `map file` test region (`test_region`) gives only `line` and `end_line`. The `target` that `refs`, `context`, and `impact` echo carries `file`, `line`, and `column` the same way.
- **Degradation is disclosed, never hidden.** `incomplete: true` means the count itself is a lower bound — the answer does not hold everything its own sources held; the leading `hints` name the cause, and `next_commands` carries the fix where one exists. A list a command's own cap cut sets `truncated`, and its hint names that cap — `--limit`, or a configuration key such as `lsp.calls_limit` — and how to list the rest. When the cause is a path that could not be read, `map` and `search index status` name those paths directly in `unread_paths` — check their permissions, since no rebuild reaches a path nothing can read. `stale` describes index currency, `indexing` qualifies language-server readiness, and `incomplete` describes enumeration within the consulted sources. `coverage_gaps` lists languages that couldn't be searched, and an `unsupported` error names the missing capability — the server's, or an edit shape Symora does not apply — and points to an alternative.
- **Output format** is indented JSON when stdout is a terminal and single-line JSON when it is a pipe or file; `--format pretty|compact` fixes it. Responses target `output.max_response_chars` (default 20,000; 0 disables). Source bodies are omitted whole before list items, with `body_omitted: "response_size"`, preserving declaration identity. A list cut to fit keeps its `count`, sets `truncated`, and adds a hint naming `output.max_response_chars`; a list inside another list's items, such as a `diff-impact` row's `callers`, is cut before those items, the largest first so the fewest are cut, and the hint ends with the command that lists such a list whole from its row's position (`symora callers --from-references -- <location>` for those callers). Fixed metadata may exceed the target. Compact serialization determines fitting regardless of display format.

`context` shares `--body-tokens` among the bodies it was asked for, target first, then callees, then types. Each body is included whole or left out, and `body_omitted: "token_budget"` marks one left out.

`lsp.timeout_secs` is the shared LSP work budget for one command. Startup, requests, and retries consume it together, and daemon RPCs carry the remaining allowance. It does not interrupt source application midway.

`indexing` qualifies an answer a language server gave. `unconfirmed` means the server did not confirm, throughout the query, that its workspace analysis was complete, so counts are lower bounds and a zero does not prove absence. Of the supported servers only rust-analyzer reports readiness in a form Symora recognizes (its healthy quiescent status), so every other server's answers carry `unconfirmed` however complete they look, and retrying does not clear it. `timed_out` means the readiness wait ended first; a retry once the server is warm can confirm it. `rename` applies only a confirmed edit set: preview either state with `--dry-run`, then apply a reviewed `unconfirmed` set with `--accept-unconfirmed`, which keeps the marker in the response. `timed_out` stays refused.

---

## Search index

Symora keeps a persistent SQLite index at `.symora/store.db` in each project. Only a build (explicit, or a first unscoped symbol search in a git work tree) and an edit create `.symora/`; a read in a tree that has none writes nothing there. The `.gitignore` it writes in `.symora/` keeps the index and its locks out of commits, while a `config.toml` or `ignore` kept there stays committable.

The index is a snapshot of the last build and successful per-file refreshes. Currency checks compare the file-size policy, paths, sizes, and modification times; rebuild after changes preserving that metadata. A list's `stale` flag marks rows from files changed since indexing. Newly added files have no row until indexed. Index results, including empty ones, carry currency hints when the inventory differs from the tree, with `symora search index build` in `next_commands`.

```bash
symora search index build               # incremental: only changed files, prunes deleted
symora search index build --force --lang rust
symora search index status              # languages covered, symbol/file/line counts, size, last_indexed
symora search index clear
```

Without an index, content search scans files. Confined symbol searches read current declarations without building a global index. In a git work tree — a clone, a directory inside one, a linked worktree or a submodule, as `git rev-parse --is-inside-work-tree` reads it — the first unscoped symbol search builds the index (the same incremental build `search index build` runs) and answers from it. A search that finds a build already running waits for it rather than starting another. Building and waiting spend the search's own `lsp.timeout_secs` budget (60 seconds by default), the one its language servers are asked within, in process and through the daemon alike. When the budget runs out before the index is complete, the answer says the index took no part, no language server is asked (each language reads `not_consulted`), and the build goes on: the daemon keeps running it, and a build cut off in process resumes where it stopped. The next search continues it, and `symora search index build`, which no budget bounds, waits out a build already running and finishes it. A one-shot command exits within its budget, rolling back the last step of a build it cut off, so in process a build whose final step alone outlasts the budget is finished only by `search index build`. Outside a work tree — a home directory, a downloads folder, an unpacked tarball, a CI checkout without `.git` — a search builds nothing it was not asked to: it answers from language servers, whose answer can be empty until their workspace analysis is done, and a hint says no index took part, with `symora search index build` as the remedy. Inside one, a symbol search also falls back to language servers where the index cannot be built (a `.symora/` it cannot write), and the hints say so. `--force` is only for a full rebuild.

---

## Configuration

Precedence: `.symora/config.toml` → `~/.config/symora/config.toml` (honors `XDG_CONFIG_HOME`) → built-in defaults.

`[daemon]` settings apply to the entire daemon and are read only from the user config. Keys under `[daemon]` in a project config are ignored and reported in `config_errors`. The daemon reads these settings once at startup, so run `symora daemon restart` to apply changes.
`idle_timeout_mins` sets how long a project and each language server remain alive after their last request finishes. The daemon itself exits once it has gone that long with no project and no request, and the next command starts it again.

```bash
symora config init            # project config listing every default, commented out
symora config init --global   # the same for the user config
```

Common settings: LSP timeouts and limits, daemon behavior, test-file patterns, and per-language server overrides:

```toml
[lsp.servers.typescript]
command = "/Users/me/.nvm/versions/node/v20.11.0/bin/typescript-language-server"
args = ["--stdio"]   # optional; absent = inherit built-in args
tier = "slow"        # optional; fast | standard | slow — how long `symora doctor` waits for the server's handshake
env = { NODE_OPTIONS = "--max-old-space-size=2048" } # optional; server environment variables
```

Entries in `env` are added to the server's inherited environment. For example, you can set the heap limit of a Node-based server such as pyright with `NODE_OPTIONS = "--max-old-space-size=2048"`.

Per-server `initialization_options` supplies LSP initialization options; `settings` supplies runtime configuration. Each object merges recursively into its respective defaults; arrays and scalar values replace defaults. Settings are sent immediately after initialization and returned through `workspace/configuration`. Nested keys follow the language server's own configuration schema.

```toml
[lsp.servers.python.settings.python]
pythonPath = "/path/to/project/.venv/bin/python"

[lsp.servers.python.settings.python.analysis]
extraPaths = ["packages/core/src"]
```

Prepare the project's environment or native server configuration first. These paths are explicit examples. The only paths Symora adds itself are the directories inside the project that the project venv's `.pth` files put on the import path: the source roots of the project's own editable installs. pyright reads a module it first reaches through site-packages as a third-party import and leaves out its errors and warnings even once the file is open, so Symora passes these directories as `extraPaths` for pyright to read them as project code. An `extraPaths` given in `settings` applies instead. A project config's `[lsp.servers.<language>]` table replaces the user config's table for that language entirely.

`symora doctor python` reports the interpreter setting a fresh server will receive in `python_interpreter`: explicit `settings`, a discovered `project_environment`, or `server_default` when selection is left to the server. `serves` only confirms the LSP handshake; neither field verifies imports or reference completeness. A running server keeps the environment it started in, so a newly prepared one takes `symora daemon restart --project`.

The key is the `language` id printed by `symora doctor`. A rejected key is reported in `config_errors` and never silently applied. The daemon and `mcp serve` read a project's config as each request starts, as a direct run does. A request that finds the language-server settings changed is served by servers started with the new ones, and the servers it replaces stop once the requests already running on them are answered; an edit that leaves those settings as they were, such as an output or search setting, keeps the running servers. Other projects keep their sessions. `symora daemon restart --project` unloads a project's sessions without a config change, as a newly prepared environment needs; active requests or pending server startup make it return `conflict`. Neither resets the persistent index or confirms workspace indexing completeness.

File discovery follows the project's `.gitignore` (root and nested, with full per-directory semantics), plus an optional `.symora/ignore` — gitignore syntax — for symora-only exclusions. When a project ships no root `.gitignore`, common dependency and build directories (`node_modules`, `target`, `dist`, …) are skipped by default. Machine-local git state — `.git/info/exclude` and the global `core.excludesFile` — is not read, so the same tree indexes the same way on every machine. Default discovery excludes hidden entries, independently of `.gitignore`. `search content 'text' --path .claude` explicitly searches a named file/directory live, including hidden text and documentation formats; `search ast --path` reads hidden files inside the named paths the same way. Project ignores and size limits still apply: a `--path` the ignore rules exclude is refused, and `.git` and `.symora` remain excluded. Explicit paths do not widen the persistent index.

---

## Installation

One-shot install — no prompts. Downloads the prebuilt binary (SHA-256 verified, source build where no prebuilt exists) and installs the Claude Code skill:

```bash
curl -fsSL https://raw.githubusercontent.com/junyeong-ai/symora/main/scripts/install.sh | bash
```

Useful variants:

```bash
# Binary only, skip the Claude Code skill
curl -fsSL .../install.sh | bash -s -- --no-skill

# Pin a release / verify GitHub build provenance (needs a logged-in gh CLI — it asks the attestations API)
curl -fsSL .../install.sh | bash -s -- --version <version> --verify-attestations

# Source build (builds the release tag from git; no checkout needed)
curl -fsSL .../install.sh | bash -s -- --source

# Guided prompts (method, skill) — works even piped through curl
curl -fsSL .../install.sh | bash -s -- --interactive

# Change install location
curl -fsSL .../install.sh | SYMORA_INSTALL_DIR=/usr/local/bin bash
```

Prebuilt targets: macOS Apple Silicon, Linux x86_64 (gnu), Linux aarch64 (gnu). Platforms without a prebuilt (Intel Macs, etc.) fall back to a source build automatically (requires Rust). Inside a checkout, `cargo install --path .` works too.

The binary owns the rest of its lifecycle:

```bash
symora setup                          # interactive: skill + language servers
symora setup skill                    # skill only
symora setup deps --group core        # dependencies only (core / core-jvm / core-web / core-systems / all)
symora self update                    # in-place upgrade to the latest release
symora self update --version <version>
symora self update --verify-attestations   # refuse to install without gh
symora self uninstall                 # remove binary + skill + config + daemon data (MCP entries stay — run `symora setup mcp --uninstall` first)
```

An update always verifies the SHA-256, and when `gh` is installed it also verifies build provenance against the attestation bundle published with the release. Reading the bundle from a file means `gh` needs no login. With `gh` installed, a release that publishes no bundle is refused — the checksum is produced by whoever produced the archive, so it says nothing about origin. Releases from v0.21.0 onward publish a bundle; use `scripts/install.sh` to install an earlier release.

---

## MCP server

Symora also runs as a Model Context Protocol server. A curated subset of commands — navigation, analysis, and edit tools — is exposed as MCP tools that share the same in-process command layer, so the MCP and CLI results match.

```bash
symora setup mcp                     # auto-detect and wire installed hosts (Claude Code: this project's .mcp.json, Codex: ~/.codex/config.toml)
symora setup mcp --dry-run           # show the plan without writing
symora setup mcp --host claude_code  # a specific host only
symora setup mcp --uninstall         # disconnect (removes only the entry it wrote)

symora mcp serve                                 # stdio (Claude Code, Cursor, etc.)
symora mcp serve --transport http --port 7700    # HTTP
symora mcp serve --profile read-only             # hide the mutating tools and refuse them at tools/call

symora mcp tools                                 # tool catalog as JSON (schemas and mutation annotations)
symora mcp tools --profile read-only             # what a read-only server would expose
```

`setup mcp` wires the full profile; for a read-only server, add `--profile read-only` to the entry's arguments.

`mcp tools` prints the same catalog `tools/list` serves, so a machine-readable capability inventory is available without starting a server — input schemas on every tool, output schemas on the tools that declare one, and a tool's output schema also describes the JSON the matching CLI command emits. Tools that edit source or build the index on request are marked twice — the word `Mutates` in the description and `annotations.readOnlyHint: false` — and every one that edits source supports `dry_run` (`build_index`, which only rebuilds the index, does not). An unscoped full-profile search builds a missing index in a git work tree. A read-only search can scan the same tree without writing an index; a confined search needs no global build. Both the 2026-07-28 per-request metadata flow and earlier initialize flows are supported. HTTP binds to loopback only; put remote access behind an authenticated proxy.

---

## For AI agents

The agent-facing playbook ships *with the tool*, not in this README, so it stays in lockstep with the binary:

- `symora setup skill` installs the skill bundled into the binary into `~/.claude/skills/symora`, without network access. An explicit `--git-ref` uses only that source and never falls back to another version on failure.
- `symora mcp serve` exposes instructions for tool sequencing, result limits and error recovery through the metadata flow supported by the connected client.

For a known file or declaration, go directly to `symbols`, `context`, `refs`, or `impact`. Use `map summary` when repository orientation helps. List responses share one shape; positions are 1-indexed; command failures, including bad CLI arguments, are structured `{code, message, hint}` at non-zero exit.

---

## Platform notes

- **Linux** and **macOS**: supported.
- **Windows**: no prebuilt binary and no CI coverage. The daemon speaks over a Unix domain socket, so every command runs in-process.

On Unix the daemon is on by default (`SYMORA_NO_DAEMON=1` forces in-process). The mode is chosen once at startup — there is no runtime fallback. `daemon start` and `daemon restart` return once the daemon actually answers, so a success response means it is serving. Concurrent commands meeting a cold start bring up exactly one daemon. Each installation (executable path) runs its own daemon, so versions pinned per repository do not replace each other's daemon. A Unix socket's path must be shorter than 104 bytes on macOS and 108 on Linux, so under a home deep enough that the daemon's socket path (`~/.symora/daemon-<id>.sock`) exceeds it, no daemon can run and every command runs in-process. There `daemon status`, `stop` and `restart --project` answer that no daemon is running and why, and `daemon start` and `restart` fail with `precondition_failed`, with a hint saying how many bytes shorter `HOME` must be.

The daemon runs in its installation's directory (`~/.symora`), not in the project whose command started it, so it keeps no project directory in use as its working directory and does not stop a worktree from being removed. A language server it starts for a project runs in that project's root until the project has been idle for `idle_timeout_mins` or is unloaded with `symora daemon restart --project`. Because the daemon resolves paths in its own directory, a relative `HOME` or `XDG_CONFIG_HOME` would name other files for it than for its callers, so under one no daemon runs either, and `daemon start` and `restart` fail with `precondition_failed`, with a hint asking for absolute paths. A relative directory on `PATH` is searched under the project root in both modes.

```bash
symora daemon start | stop | restart | status
```

`daemon status` lists each project the daemon holds with its index counts as `store`. Where a project's index cannot be read, its `store` carries that failure as `error` instead of counts, with the code, message and hint `search index status` gives it, and `store_totals`, the sum of the counts read, is marked `incomplete`.

---

## Command reference

Run `symora <command> --help` for any command's flags. Output fields are described in [the output contract](#the-output-contract) and in the output schemas `symora mcp tools` prints.

---

## Troubleshooting

| Symptom | Fix |
| --- | --- |
| `count: 0` from `search …` | Check the response's hints and `coverage_gaps`, and `symora search index status`. A hint that no index has been built outside a git work tree, that the index could not be built, or that no build completed within the search's budget means the index took no part in the answer; outside a work tree, or to finish a build the budget left unfinished, run `symora search index build`. A path query (`Class/method`, `Name[kind]`), a name the index does not match, and a language the index does not cover consult a language server; content search scans files. `--deterministic` never consults a language server. |
| `server_not_installed` | `symora doctor <lang>` and install per its `install` field, or point `[lsp.servers.<lang>]` at an existing binary; the next request starts it. `installed: true` with `serves: false` means the binary resolves but does not run — usually a version-manager shim; run it directly to see why. Changes to the daemon's inherited environment require a full `symora daemon restart`. |
| `coverage_gaps` on a search | That language is missing from the answer. With `reason: "unavailable"`, `message` carries the failure's first line (for a server that rejected `initialize`, its reason), and the hints and `next_commands` lead with the languages whose lookup failed. |
| `indexing: "timed_out"` / `"unconfirmed"` | Workspace readiness was not confirmed for the query. List counts may be partial; an empty `def` or `hover` result does not prove absence. Retry after pending server work finishes, but a server without a supported readiness signal stays unconfirmed. `rename` refuses application; inspect the edit set with `--dry-run`, then apply an `unconfirmed` one with `--accept-unconfirmed`. |
| `incomplete: true` | The count is a lower bound — the answer does not hold everything its own sources held. The leading `hints` name the cause; `next_commands` carries the fix where one exists. If `unread_paths` came with it, check those paths' permissions — no rebuild reaches a path nothing can read. |
| `conflict` from `edit`/`rename` | The file changed since it was analyzed — re-read it and retry with fresh coordinates. Recoverable. |
| `conflict` from `search index` | Another process is rebuilding the index — retry as-is; nothing is left half-applied. |
| Stale results after edits | Index rows (`backend: "index"`) in a list marked `stale: true` are a snapshot of the last build — `symora search index build` (incremental). LSP-backed answers follow edits: the daemon and `mcp serve` watch the project and pass on-disk changes to the language servers. On Linux a directory the watch cannot cover (unreadable, or past `fs.inotify.max_user_watches`) is skipped, and changes under it show once its watch restarts: `symora daemon restart --project`, or the `mcp serve` process itself under `SYMORA_NO_DAEMON=1`. |
| Debugging | `symora -v <command>` for verbose logs. |

---

## Links

- [Developer guide](CLAUDE.md)
- [GitHub repository](https://github.com/junyeong-ai/symora)

---

<div align="center">

**English** | [한국어](README.md)

Made with Rust 🦀

</div>
