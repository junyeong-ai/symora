<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/symora_black.png">
  <source media="(prefers-color-scheme: light)" srcset="assets/symora_white.png">
  <img alt="Symora" src="assets/symora_black.png" width="400">
</picture>

# Symora

**Symbol-centric code intelligence for AI coding agents**

Text search finds matching lines. Symora answers where a declaration is, who uses it, and what a change to it reaches, as JSON.

[![CI](https://github.com/junyeong-ai/symora/workflows/CI/badge.svg)](https://github.com/junyeong-ai/symora/actions)
[![Rust](https://img.shields.io/badge/rust-1.98.0%2B-orange?style=flat-square&logo=rust)](https://www.rust-lang.org)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg?style=flat-square)](https://github.com/junyeong-ai/symora)

**English** | [한국어](README.md)

[Quick start](#quick-start) · [Commands](#what-can-you-ask) · [Example](#example) · [How it works](#how-it-works) · [Reading results](#reading-results) · [Safe edits](#safe-edits) · [Connecting an agent](#connecting-an-agent) · [Configuration](#configuration) · [Troubleshooting](#troubleshooting)

---

## Quick start

```bash
# 1. Install the binary and the Claude Code skill
curl -fsSL https://raw.githubusercontent.com/junyeong-ai/symora/main/scripts/install.sh | bash

# 2. Check the language server (a missing one comes with its install command)
cd your-project
symora doctor typescript

# 3. Ask
symora search symbols AuthService
```

## What can you ask?

| Question | CLI | MCP tool |
| --- | --- | --- |
| Where is this name declared? | `symora search symbols <name>` | `search_symbols` |
| What is in this file? | `symora symbols <file>` | `list_file_symbols` |
| What does this symbol do, and what does it touch? | `symora context <loc> --all` | `get_context` |
| Who references it? | `symora refs <loc>` | `find_references` |
| Who calls it? | `symora callers <loc>` | `find_callers` |
| What does a change to it reach? | `symora impact <loc>` | `get_impact` |
| What does my current diff reach? | `symora diff-impact` | `get_diff_impact` |
| How do I replace one declaration? | `symora edit replace-body <file> --symbol <path>` | `replace_symbol_body` |
| How do I rename it everywhere? | `symora rename <loc> <new-name>` | `rename_symbol` |

`<loc>` is `file:line[:column]`, with lines and columns counted from 1.

<details>
<summary><b>All commands</b></summary>

| Group | Commands |
| --- | --- |
| Find | `search symbols` `search content` `search ast` `search index` |
| Overview | `map summary` `map file` `symbols` |
| Navigate | `def` `typedef` `implementations` `hover` `refs` `callers` `callees` |
| Analyse | `context` `impact` `diff-impact` `diagnostics` |
| Edit | `edit` (`replace-body` `insert-before` `insert-after` `delete` `pattern`) `rename` `actions` |
| Manage | `doctor` `daemon` `config` `setup` `mcp` `self` |

`symora <command> --help` lists a command's options. Every command takes these:

| Option | Effect |
| --- | --- |
| `--format pretty\|compact` | Indented or single-line JSON. Defaults to `pretty` on a terminal, `compact` in a pipe |
| `--deterministic` | Answer from the index, built-in grammars and file scans, without asking a language server |
| `--check-version <req>` | Refuse to run unless the binary satisfies the SemVer requirement |
| `-q` · `-v` | Print errors only · log debug detail to stderr |

</details>

---

## Example

Say you are adding an empty-cart check to the checkout of a small TypeScript shop.

```mermaid
flowchart LR
    A["<b>Find</b><br/>search symbols"] --> B["<b>Check reach</b><br/>context · impact"]
    B --> C["<b>Preview</b><br/>edit --dry-run"]
    C --> D["<b>Apply</b><br/>--expect-preview"]
    D --> E["<b>Verify</b><br/>diagnostics<br/>diff-impact"]
    D -. "conflict: the file changed meanwhile" .-> C
```

**1. Find it.** The name is enough.

```bash
symora search symbols processOrder
```
```json
{
  "count": 1,
  "showing": 1,
  "items": [
    { "name": "processOrder", "name_path": "CheckoutService/processOrder", "kind": "method",
      "file": "src/services/checkout.ts", "line": 12, "column": 9,
      "container": "CheckoutService", "backend": "index", "score": 1.0 }
  ]
}
```

**2. Check its reach.** Pass the position straight back.

```bash
symora callers src/services/checkout.ts:12
```
```jsonc
{
  // "target" left out
  "count": 3,
  "showing": 3,
  "indexing": "unconfirmed",   // the count is a lower bound: see "Reading results"
  "items": [
    { "name": "handleCheckout", "kind": "function", "file": "src/routes/checkout.ts",
      "line": 4, "column": 23, "call_site": { "line": 5, "column": 19 } },
    { "name": "runOrderQueue", "kind": "function", "file": "src/jobs/orderWorker.ts",
      "line": 4, "column": 23, "call_site": { "line": 6, "column": 20 } },
    { "name": "processesAnOrder", "kind": "function", "file": "tests/checkout.test.ts",
      "line": 5, "column": 23, "call_site": { "line": 7, "column": 19 } }
  ]
}
```

`line` is where the caller is declared; `call_site` is where it makes the call.

**3. Preview, then apply.** Only the change you reviewed is written.

```bash
symora edit replace-body src/services/checkout.ts --symbol CheckoutService/processOrder \
  --body - --dry-run < new.ts
```
```jsonc
{
  "operation": "replace_body",
  "file": "src/services/checkout.ts",
  "target_symbol": "CheckoutService/processOrder",
  "lines": { "start": 12, "end": 15 },
  "dry_run": true,
  "preview": "@@ -12,4 +12,5 @@\n-  async processOrder(…) …",   // the diff of the whole span
  "preview_id": "36cd56716e2f4a1e"
  // some fields left out
}
```
```bash
symora edit replace-body src/services/checkout.ts --symbol CheckoutService/processOrder \
  --body - --expect-preview 36cd56716e2f4a1e < new.ts
```

---

## How it works

```mermaid
flowchart LR
    A["CLI"] --> C
    B["MCP server"] --> C["Shared command layer"]
    C --> D["daemon<br/>keeps servers warm"]
    C -. "SYMORA_NO_DAEMON=1" .-> E
    D --> E{{"Engines"}}
    E --> L["<b>language server</b><br/>definitions · references<br/>calls · renames"]
    E --> I["<b>SQLite index</b><br/>name · content search"]
    E --> T["<b>tree-sitter</b><br/>declarations · syntax patterns"]
```

| Engine | Main commands | Language server |
| --- | --- | --- |
| language server | `refs` `callers` `callees` `context` `impact` `diff-impact` `rename` `def` `hover` `diagnostics` | Required |
| SQLite index | `search symbols` `search content` | Not required |
| tree-sitter | `search ast` `map` `edit` | Not required |

- **The CLI and MCP give the same answer.** Both run one command layer.
- **The daemon starts by itself.** It keeps language servers running, so the second call is fast. Where no daemon can run, commands do the work themselves.
- **Declarations need no server.** When a server does not answer, `symbols` and `map file` read the file with a built-in grammar, and `backend` says which one answered (`document` or `ast`).
- **Nothing is made up.** A capability the server lacks is reported as `unsupported`, and a result built from other evidence is marked as one.

### Languages

| Support | Languages |
| --- | --- |
| **Built-in grammar**: symbol search, `symbols` and `edit` work without a server | C/C++ · C# · Dart · Go · Java · JavaScript · Kotlin · Lua · PHP · Python · Ruby · Rust · Scala · Shell · Swift · Terraform · TypeScript |
| **Through a language server** | Clojure · CSS/SCSS · Elixir · Elm · Erlang · F# · Fortran · Haskell · HTML · JSON · Julia · Markdown/MDX · Nix · OCaml · Perl · PowerShell · R · Rego · SQL · TOML · Vue · YAML · Zig |

`symora doctor` shows which servers are installed and how to install the rest.

---

## Reading results

Every list has `count` (found), `showing` (printed) and `items`. A limit on the answer adds one of these markers; no marker means no such limit.

| Marker | Meaning | What to do |
| --- | --- | --- |
| `truncated` | Only some items are printed; `count` is exact | Use the option `hints` names to see the rest |
| `incomplete` · `coverage_gaps` | Something could not be read, so `count` is a lower bound | Fix the cause `hints` names first |
| `indexing: "unconfirmed"` | The server cannot say it has read the whole project, so `count` is a lower bound. Every server but rust-analyzer carries this | Retrying does not clear it. Do not read a zero as "none" |
| `indexing: "timed_out"` | The wait ended before the server was ready | Retry shortly |
| `stale` | Some results come from files changed since the index was built | `symora search index build` |
| `callers_status: "references_derived"` | Callers were read off references | A function used as a value also counts as called |

> [!IMPORTANT]
> **Zero references does not mean unused.** Reflection, registration, serialization and outside users are not references. Uses through an interface or base class can be missing too; for Python, Rust and C++, a hint names where else to look.

A failure exits non-zero and prints this to stdout. `hint` is there only when you can act on it.

```json
{ "error": { "code": "not_found", "message": "File not found: nope.ts", "hint": "…" } }
```

The tool descriptions and output schemas in `symora mcp tools` explain the other fields, and hold for the CLI too.

<details>
<summary><b>Naming a position or a symbol</b></summary>

| Form | Names |
| --- | --- |
| `file:line` | The declaration on that line or, inside a body, the one around it |
| `file:line:column` | Exactly the name there; at a call, the symbol called |
| `--symbol name` | The declaration of that name |
| `--symbol 'Class/method'` · `'*/method'` | Declarations matching the path |
| `--symbol 'Svc[class]'` | Only that kind among declarations sharing a name |

- `def`, `hover`, `typedef` and `rename` read a missing column as column 1, so give them one.
- When a name matches several declarations, `edit` refuses and lists where each one is.
- A Rust `impl` and a Swift or Dart `extension` have kind `impl`: `Circle[impl]` names those blocks, not the type.

</details>

<details>
<summary><b>Output size</b></summary>

Responses aim for `output.max_response_chars` (20,000 characters by default). Source bodies are dropped first (`body_omitted`), then lists are cut (`truncated`). `count` stays as it was, and `hints` gives the command that lists what was cut.

</details>

---

## Safe edits

| When | What Symora does |
| --- | --- |
| You want to look before writing | `--dry-run` returns the diff and a `preview_id`, and writes nothing |
| You want only the reviewed change applied | `--expect-preview <preview_id>` refuses with `conflict` if the change differs from its preview |
| The file changed after it was read | Nothing is written; the answer is `conflict` |
| You delete a declaration | `edit delete --expect-no-references` deletes only once it has verified there are none |
| A rename may be missing places | `rename` refuses to apply. If the answer is `unconfirmed`, review the preview and pass `--accept-unconfirmed` |
| You want to check the result | `--with-diagnostics` checks the file; `--verify-callers` on `edit replace-body` and `insert-*` also checks the files that reference the symbol |

One file is replaced atomically. `rename` and `actions apply` can touch several, and those are not one transaction: if a write fails partway, the error names the files already changed.

---

## Connecting an agent

| Through | Set up | Suits |
| --- | --- | --- |
| **Skill** | `symora setup skill` | Claude Code with a shell. The install script sets it up by default |
| **MCP** | `symora setup mcp` | Detects and connects Claude Code (the project's `.mcp.json`) and Codex (`~/.codex/config.toml`) |

Instructions for the agent ship inside the binary either way, so they always match its version.

```bash
symora setup mcp --dry-run               # show the changes only
symora setup mcp --uninstall             # disconnect
symora mcp serve                         # run over stdio yourself
symora mcp serve --profile read-only     # hide the writing tools and refuse calls to them
symora mcp serve --transport http        # 127.0.0.1:7700
symora mcp tools                         # tools and their schemas
```

> [!WARNING]
> The HTTP transport has no authentication, so it listens on loopback only. Put an authenticated proxy in front for remote use.

---

## Search index

The symbol and content index lives in the project's `.symora/store.db`. The `.symora/.gitignore` Symora writes keeps it out of commits.

| When | What happens |
| --- | --- |
| The first `search symbols` in a git work tree | Builds the index, then answers |
| A search with `--path` | Reads current declarations without building the whole index |
| Outside a git work tree | Nothing is built unasked. Run `symora search index build` |
| A file changes | A hint says so. `symora search index build` updates only what changed |
| A project too large to finish in time | The next search continues the build; `symora search index build` runs it to the end |

Searches follow `.gitignore`, and `.symora/ignore` leaves out more. Hidden files are skipped unless you name the path, as in `search content 'text' --path .claude`. Content search reads code only, so name the format for documents and configuration files, as in `--lang markdown`.

---

## Configuration

The project's `.symora/config.toml` comes first, then your `~/.config/symora/config.toml`, then the defaults. `symora config init` (`--global` for your own) writes a file listing every key and its default.

| Key | Default | Meaning |
| --- | --- | --- |
| `lsp.timeout_secs` | 60 | Total seconds one command may spend on language servers |
| `lsp.refs_limit` · `lsp.calls_limit` | 500 · 100 | Longest reference · call list |
| `output.max_response_chars` | 20000 | Target response size; 0 removes it |
| `test.file_patterns` · `test.dir_patterns` | none | More files · directories to treat as test code |
| `daemon.idle_timeout_mins` | 30 | Minutes before an unused project or server is unloaded. Read from your own config only |

<details>
<summary><b>Using another language server</b></summary>

```toml
[lsp.servers.typescript]
command = "/path/to/typescript-language-server"
args = ["--stdio"]                                     # the default if left out
env = { NODE_OPTIONS = "--max-old-space-size=2048" }   # added to the server's environment

[lsp.servers.python.settings.python]
pythonPath = "/path/to/project/.venv/bin/python"
```

- The section name is the `language` value `symora doctor` prints.
- `settings` and `initialization_options` are merged into the defaults; an array replaces the whole array.
- A project section for a language replaces your own section for it.
- A changed server setting applies from the next request. After creating a virtual environment, run `symora daemon restart --project`.
- A rejected setting is not applied, and the response reports it in `config_errors`.

</details>

---

## Install and manage

| Platform | Support |
| --- | --- |
| macOS Apple Silicon · Linux x86_64/aarch64 (gnu) | Prebuilt binary |
| Other macOS and Linux | Built from source (needs Rust); the install script switches by itself |
| Windows | No binary and no CI coverage. Runs without the daemon |

```bash
symora setup                        # install the skill and language servers, asking as it goes
symora setup deps --group core      # Rust · TypeScript · Python · Go servers
symora self update                  # replace the binary with the latest release

# Remove it: disconnect MCP first
symora setup mcp --uninstall
symora self uninstall
```

<details>
<summary><b>Install options and verification</b></summary>

```bash
# Passing options to the script
curl -fsSL https://raw.githubusercontent.com/junyeong-ai/symora/main/scripts/install.sh | bash -s -- --no-skill
```

| Option | Effect |
| --- | --- |
| `--no-skill` | Skip the Claude Code skill |
| `--version <version>` | Install a specific release |
| `--install-dir <path>` | Where to install (default `~/.local/bin`) |
| `--source` | Build from source |
| `--interactive` | Ask at each step |
| `--verify-attestations` | Also verify GitHub build provenance (needs a logged-in `gh`) |

Every download is checked against its SHA-256. With `gh` installed, `symora self update` also verifies build provenance (releases from v0.21.0).

</details>

---

## Troubleshooting

| Symptom | Fix |
| --- | --- |
| A search finds 0 | Read the response's `hints` and `coverage_gaps` first. If no index was built, run `symora search index build` |
| `server_not_installed` | Install it with the command `symora doctor <language>` prints |
| `doctor` says `installed: true`, `serves: false` | The executable is there but does not work, often a version manager's shim. Run it directly to see why |
| `conflict` | The file changed or another operation is running. Read it again and retry |
| `precondition_failed` | A condition you asked for does not hold. Follow the `hint`; retrying alone does not help |
| `unsupported` | The server has no such feature. Use `search symbols`, `search ast` or `search content` |
| `timeout` | Narrow the request or raise `lsp.timeout_secs` |
| The daemon does not start | `symora daemon status` says why. Commands work without it |
| Anything else | `symora -v <command>` prints logs |

---

[Developer guide](CLAUDE.md) · [Releases](https://github.com/junyeong-ai/symora/releases) · [Issues](https://github.com/junyeong-ai/symora/issues) · MIT License
