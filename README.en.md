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

| Question | Command |
| --- | --- |
| Where is this name declared? | `symora search symbols <name>` |
| What is in this file? | `symora symbols <file>` |
| What is this declaration's source? | `symora symbols <file> --symbol <path> --body` |
| What does this symbol do, and what does it touch? | `symora context <loc> --all` |
| Who references it? | `symora refs <loc>` |
| Who calls it? | `symora callers <loc>` |
| Which calls lead from this function to that one? | `symora callees <loc> --to <loc>` |
| What does a change to it reach? | `symora impact <loc>` |
| What does my current diff reach, and which tests reference it? | `symora diff-impact` |
| How do I replace one declaration? | `symora edit replace-body <file> --symbol <path>` |
| How do I rename it everywhere? | `symora rename <loc> <new-name>` |

`<loc>` is `file:line[:column]`, with lines and columns counted from 1. Without the position, write `<file> --symbol <path>`.

<details>
<summary><b>All commands</b></summary>

| Group | Commands |
| --- | --- |
| Find | `search symbols` `symbols` |
| Navigate | `def` `typedef` `implementations` `hover` `refs` `callers` `callees` |
| Analyse | `context` `impact` `diff-impact` `diagnostics` |
| Edit | `edit` (`replace-body` `insert-before` `insert-after` `delete` `pattern`) `rename` |
| Manage | `doctor` `daemon` `config` `setup` `self` |

`symora <command> --help` lists a command's options. Every command takes these:

| Option | Effect |
| --- | --- |
| `--format pretty\|compact` | Indented JSON, or JSON with a field or list item to a line. Defaults to `pretty` on a terminal and `compact` in a pipe, while `--body` of `symbols` and `search symbols` prints the source as text |
| `--deterministic` | Answer from the files and the built-in grammars, without asking a language server |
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
      "container": "CheckoutService", "backend": "ast", "score": 1.0 }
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
    { "name": "runOrderQueue", "kind": "function", "file": "src/jobs/orderWorker.ts",
      "line": 4, "column": 23, "call_site": { "line": 6, "column": 20 } },
    { "name": "handleCheckout", "kind": "function", "file": "src/routes/checkout.ts",
      "line": 4, "column": 23, "call_site": { "line": 5, "column": 19 } },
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
    A["symora command"] --> T["<b>tree-sitter</b><br/>name search · declarations<br/>syntax patterns"]
    A --> D["daemon<br/>keeps servers warm"]
    A -. "SYMORA_NO_DAEMON=1" .-> L
    D --> L["<b>language server</b><br/>definitions · references<br/>calls · renames"]
    T --> F[("the files,<br/>as they are now")]
    L --> F
```

| Engine | Main commands | Language server |
| --- | --- | --- |
| language server | `refs` `callers` `callees` `context` `impact` `diff-impact` `rename` `def` `hover` `diagnostics` | Required |
| tree-sitter | `search symbols` `symbols` `edit` | Not required |

- **There is no index to build.** A name search reads the files as they are now, so it finds what was written a moment ago.
- **The daemon starts by itself.** It keeps language servers running, so the second call is fast: up to `daemon.max_servers` of them, over all projects. Where no daemon can run, commands do the work themselves.
- **A repository of several projects is read together.** A language server mostly reads only the project of an open file. Symora has it read the others a question reaches: TypeScript packages with a `tsconfig.json` of their own, Rust crates outside the root workspace, Go modules tied by a `replace`, and C/C++ builds with a `compile_commands.json` of their own. So are Go files built for another system alone, as `open_windows.go` is, and Python code set apart by `sys.platform`. References there are found and renamed too. The server's memory grows with the projects it reads, and clangd leaves an index of each build in `.cache/clangd` beside its sources.
- **Declarations need no server.** When a server does not answer, `symbols` reads the file with a built-in grammar, and `backend` says which one answered (`document` or `ast`). Reading or replacing one declaration's source uses the grammar from the start, so it waits for no server.
- **Nothing is made up.** A capability the server lacks is reported as `unsupported`, and a result built from other evidence is marked as one.

### Languages

| Support | Languages |
| --- | --- |
| **Built-in grammar**: symbol search, `symbols` and `edit` work without a server | C/C++ · C# · Dart · Go · Java · JavaScript · Kotlin · Lua · PHP · Python · Ruby · Rust · Scala · Shell · Swift · Terraform · TypeScript |
| **Through a language server** | Clojure · CSS/SCSS · Elixir · Elm · Erlang · F# · Fortran · Haskell · HTML · JSON · Julia · Markdown/MDX · Nix · OCaml · Perl · PowerShell · R · Rego · SQL · TOML · Vue · YAML · Zig |

`symora doctor` shows which servers are installed and how to install the rest. Python is served by [ty](https://docs.astral.sh/ty/), TypeScript and JavaScript by TypeScript 7 or later.

---

## Reading results

Source read with `--body` is printed as the file writes it, under a `==> file:line:column path (kind) <==` line. Every other list is JSON with `count` (found), `showing` (printed) and `items`. A limit on the answer adds one of these markers; no marker means no such limit.

| Marker | Meaning | What to do |
| --- | --- | --- |
| `truncated` | Only some items are printed; `count` is exact | Use the option `hints` names to see the rest |
| `incomplete` · `coverage_gaps` | Something could not be read, so `count` is a lower bound | Fix the cause `hints` names first |
| `indexing: "unconfirmed"` | The server cannot say it has read the whole project, so `count` is a lower bound. Every server but rust-analyzer and ty carries this | Retrying does not clear it. Do not read a zero as "none" |
| `indexing: "partial"` | Some files that use the name are not counted: the server could not read them, they lie outside the directory the command ran in, or the package they import is not installed, or leads to its built declarations or to another checkout's copy and not to the source. `count` is a lower bound | Follow `hints`, which names the files and what to do. Without one, search the name with `rg` |
| `indexing: "timed_out"` | The wait ended before the server was ready | Retry shortly |
| `callers_status: "references_derived"` | Callers were read off references | A function used as a value also counts as called |

> [!IMPORTANT]
> **Zero references does not mean unused.** Reflection, registration, serialization, outside users and uses on a value of unknown type (an unannotated parameter, a mock) are not references. For Python, TypeScript and JavaScript, a hint names the files with such a value among those the object may come to by imports. For Python, hints also name the calls that pass arguments as `**value`, and the strings and settings that write the symbol's path, as `"shop.orders.make"`. A helper that is handed an object and imports nothing of it, and a name put together at run time, are not named. Uses through an interface or base class can be missing too; for Python, Rust and C++, a hint names where else to look. A use in the body of a Rust or C/C++ macro, in `#ifdef`, `#[cfg]` or `//go:build` code the current build leaves out, or in Python code that does not run, such as a branch for another Python version, may not be counted, and a hint names the file.

A failure exits non-zero and prints this to stdout. `hint` is there only when you can act on it.

```json
{ "error": { "code": "not_found", "message": "File not found: nope.ts", "hint": "…" } }
```

<details>
<summary><b>Naming a position or a symbol</b></summary>

| Form | Names |
| --- | --- |
| `file:line` | The declaration on that line or, inside a body, the one around it |
| `file:line:column` | Exactly the name there; at a call, the symbol called |
| `file --symbol name` | The declaration of that name |
| `file --symbol 'Class/method'` · `'*/method'` | The declaration matching the path, which may start at an outer one (`Outer/Class/method`) |
| `file --symbol 'Svc[class]'` | Only that kind among declarations sharing a name |

- `def`, `hover` and `typedef` read a missing column as column 1, so give them one. `rename` takes a line alone only where it declares one symbol.
- When `--symbol` matches several declarations, the command refuses and lists where each one is.
- A Rust `impl` and a Swift or Dart `extension` have kind `impl`: `Circle[impl]` names those blocks, not the type.

</details>

<details>
<summary><b>Output size</b></summary>

Responses aim for `output.max_response_chars` (20,000 characters by default). Source bodies (`body_omitted`) or a rename's diffs (`preview_omitted`) are dropped first, then lists are cut (`truncated`). `count` stays as it was, and `hints` says how to see what was left out.

</details>

---

## Safe edits

| When | What Symora does |
| --- | --- |
| You want to look before writing | `--dry-run` returns the diff and a `preview_id`, and writes nothing |
| You want only the reviewed change applied | `--expect-preview <preview_id>` refuses with `conflict` if the change differs from its preview |
| The file changed after it was read | Nothing is written; the answer is `conflict` |
| You delete a declaration | `edit delete --expect-no-references` deletes only once it has verified there are none |
| A syntax pattern matches more than once | `edit pattern` refuses, writes nothing and lists the lines. Choose one or all with `--index` |
| Renaming a method that a subclass overrides | In Python, TypeScript, Rust and C++, `rename` renames every declaration that overrides it or that it overrides. In Python it also renames an attribute that a subclass sets through `self` and the same parameter of an overriding method, and `hints` says where the old name stays. In Go, a method that implements a renamed interface method may be left, and `hints` names it |
| Renaming a name declared once for each system or build | In Go and Python, `rename` also changes the declarations that the same uses run, and `hints` name one that keeps its name. In Rust and C/C++ it changes the declaration the current build takes in, and `hints` name the files that hold the others |
| The new name cannot be used, or is in use | A name the language cannot hold is refused. Where the same place already has one of that name, `hints` says where |
| Renaming what a library declares, or a Python module | Changing the uses alone would break them, so `rename` refuses and says where the name comes from |
| A rename may be missing places | `rename` refuses to apply. Only an `unconfirmed` answer can be applied, by reviewing the preview and passing `--accept-unconfirmed`. Retry a `timed_out` one, and for a `partial` one settle the files left out as its `hint` says |
| You want to know what kept the old name | It can stay on a value of unknown type, in a string or in a comment, and diagnostics do not report it. In Python, `hints` name the strings and the lines of configuration files that write the path of what was renamed. For the rest, search the old name with `rg --hidden` |
| You want to check the result | Where an edit leaves a syntax error in a file that had none, `edit` gives the place in `syntax_error`, but for C and C++. The parser reads syntax newer than itself as an error too, so run the command in `confirm`. `--with-diagnostics` on `edit` checks the file; `--verify-callers` on `edit replace-body` and `insert-*` also checks the files that reference the symbol |

One file is replaced atomically. `rename` can touch several, and that is not one transaction: if a write fails partway, the error names the files already changed.

---

## Connecting an agent

```bash
symora setup skill
```

This installs the Claude Code skill, as the install script already does. The skill ships inside the binary, so run this again after replacing the binary with another version. Any other agent with a shell runs the same commands: give it [`SKILL.md`](.claude/skills/symora/SKILL.md) as instructions.

---

## Which files are read

Symora reads the files git tracks below the directory you run it in, so run it at the top of the repository. In a directory of one, uses in the rest are not counted: for Python, TypeScript, JavaScript, Go and Rust, `hints` name the files outside that may hold one, and `rename` and `edit delete --expect-no-references` refuse.

A file git does not track is skipped where `.gitignore` matches it, it is hidden or it is installed in `node_modules` or `site-packages` and, where the directory you run it in has no `.gitignore`, in a directory with a name that seldom holds source, such as `build` or `tmp`. An untracked hidden file is read when you name its path, as in `search symbols render --path .storybook`. To leave out a tracked file, list it in `.symora/ignore`.

References and calls in a skipped file are not counted. Where a language server finds a use in one, `hints` names the file, and `rename` edits it too. In Java, C#, PHP and Ruby, those in a hidden directory are not counted even where git tracks the file, nor in Go unless that directory is a module of its own.

A language with a built-in grammar is read by it. In any other language, the language server lists the files that spell the name, and if it is not installed, `coverage_gaps` says so.

To search text that is not a declaration's name, use `rg`.

---

## Configuration

The project's `.symora/config.toml` comes first, then your `~/.config/symora/config.toml`, then the defaults. `symora config init` (`--global` for your own) writes a file listing every key and its default, and `symora config show` prints the values in effect. A `daemon` value applies after `symora daemon restart`.

| Key | Default | Meaning |
| --- | --- | --- |
| `lsp.timeout_secs` | 60 | Total seconds one command may spend on language servers |
| `lsp.refs_limit` · `lsp.calls_limit` | 500 · 100 | Longest reference · call list |
| `output.max_response_chars` | 20000 | Target response size; 0 removes it |
| `test.file_patterns` · `test.dir_patterns` | none | More files · directories to treat as test code |
| `daemon.idle_timeout_mins` | 30 | Minutes before an unused project or server is unloaded. Read from your own config only |
| `daemon.max_servers` | 4 | Language servers to keep running, over all projects; `diagnostics` on Python takes one of its own. Past it, those no running command uses are stopped, the one unused longest first. Read from your own config only |

<details>
<summary><b>Using another language server</b></summary>

```toml
[lsp.servers.typescript]
command = "/path/to/typescript-language-server"
args = ["--stdio"]                                     # the default server's if left out
env = { NODE_OPTIONS = "--max-old-space-size=2048" }   # added to the server's environment

[lsp.servers.python.settings.ty.configuration.environment]
extra-paths = ["packages/core/src"]
```

- The section name is the `language` value `symora doctor` prints.
- `settings` and `initialization_options` are merged into the defaults; an array replaces the whole array.
- A project section for a language replaces your own section for it.
- A changed server setting applies from the next request. A server runs with the environment variables of the command that started it: after changing one it reads, such as `GOOS` or `VIRTUAL_ENV`, run `symora daemon restart --project`.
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
symora self update                  # replace the binary with the latest release, then run `symora setup skill`

symora self uninstall               # remove it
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

Every download is checked against its SHA-256. With `gh` installed, `symora self update` also verifies build provenance.

</details>

---

## Troubleshooting

| Symptom | Fix |
| --- | --- |
| A search finds 0 | Read the response's `hints` and `coverage_gaps` first |
| `server_not_installed` | Install it with the command `symora doctor <language>` prints |
| `doctor` says `installed: true`, `serves: false` | The executable is there but does not work, often a version manager's shim. Run it directly to see why |
| `conflict` | The file changed or another operation is running. Read it again and retry |
| `precondition_failed` | A condition you asked for does not hold. Follow the `hint`; retrying alone does not help |
| `unsupported` | The server has no such feature. Use `search symbols` or `rg` |
| `timeout` | Narrow the request or raise `lsp.timeout_secs` |
| The second call is slow too | Servers stop and start again where you move between more projects, or one project uses more languages, than `daemon.max_servers`. Raise it in your own config and run `symora daemon restart` |
| The daemon does not start | `symora daemon status` says why. Commands work without it |
| Anything else | `symora -v <command>` prints logs |

---

[Developer guide](CLAUDE.md) · [Releases](https://github.com/junyeong-ai/symora/releases) · [Issues](https://github.com/junyeong-ai/symora/issues) · MIT License
