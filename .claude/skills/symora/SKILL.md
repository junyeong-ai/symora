---
name: symora
metadata:
  version: 0.41.1
description: Provides symbol discovery, semantic navigation, static impact analysis, and symbol-aware edits through the symora CLI. Use when locating code, tracing references or callers, reviewing changes, or editing or renaming a known declaration.
allowed-tools: Bash(symora search *), Bash(symora symbols *), Bash(symora map *), Bash(symora def *), Bash(symora refs *), Bash(symora typedef *), Bash(symora implementations *), Bash(symora callers *), Bash(symora callees *), Bash(symora hover *), Bash(symora context *), Bash(symora impact *), Bash(symora diff-impact *), Bash(symora diagnostics *), Bash(symora edit *), Bash(symora rename *), Bash(symora actions *), Bash(symora doctor *), Bash(symora daemon restart --project*)
---

# Symora

Every response is JSON that states its own limits: read its `hints` and `next_commands` before concluding from a count, and take options from `--help`. This page holds what neither tells you.

## Before anything that is hard to undo

- **Source edits.** Run `edit`, `rename` and `actions apply` with `--dry-run` first and check `target_symbol`, `lines` and `preview`. Apply with `--expect-preview <preview_id>` to bind the write to the reviewed change; on conflict, preview again. `rename` and `actions apply` check every file before writing any, but a write that fails partway leaves earlier files modified: inspect the files the error names before retrying.
- **`replace-body` replaces the whole definition**, signature, decorators and doc comment included. Read it with `--body` first; a body marked `body_omitted` is not replacement text.
- **Renaming under `indexing: unconfirmed`** (every server but rust-analyzer). Compare each file's `edit_count` in the dry run with `refs` for the target, which leaves out the declaration itself. Apply with `--accept-unconfirmed` only if they agree, then check that the old name is gone.
- **Zero references does not mean unused.** Before deleting, look for registration, reflection, serialization, external callers, and uses through an interface or base class, which a hint names for Python, Rust and C++ alone. `edit delete --expect-no-references` refuses under `unconfirmed`: check `refs` yourself, then delete without it.
- **`member_shadowed` or `member_unresolved`** (Python uv workspaces): the server resolves this package to another checkout or to an unknown place. References, callers and edit sets are short, a dry run and `refs` agree and prove nothing, and retrying does not help. Build this tree's own environment as the hint says, then run `symora daemon restart --project`. Never `uv sync` through a `.venv` linked to another checkout: it changes that checkout's environment.
- **`symora daemon restart` without `--project`** drops every other project's sessions. Ask the user first.

## Choose a command

```bash
symora search symbols AuthService --lang python --body    # a name, file unknown
symora symbols src/auth.py --depth 1 --refs               # a known file, with reference counts
symora context src/auth.py:42 --all                       # callers, callees, types and tests of one symbol
symora refs src/auth.py:42
symora diff-impact "$(git merge-base main HEAD)" --callers
```

- Use `search symbols` for names, `search ast` for syntax a name cannot express, and `search content` for strings. Content search reads only code unless `--lang` names a format such as `markdown`.
- Do not start with `map` or an index build when the file or declaration is known. A scoped `search symbols --path` reads current declarations without building a global index. The first unscoped search in a git work tree builds the index itself.
- `diff-impact` compares tracked changes with one revision, never a range. Untracked files are not in it. Split a large diff with `--path`.

## Name the target exactly

- Lines and columns are 1-indexed, and columns count Unicode characters. Take positions from results.
- `refs`, `callers`, `callees`, `implementations`, `context` and `impact` read `file:line` as the declaration on that line or around it. `def`, `hover`, `typedef` and `rename` are exact: without a column they read column 1, which is rarely the name.
- Only `symbols` and the `edit` commands that act on a declaration take `--symbol`; every other command takes a location, which `symbols <file> --symbol …` gives. Its value is a name, `Class/method`, `*/method` or a returned `name_path`. A trailing `[kind]` selects among same-named declarations (`Svc[class]`, not its constructors). A Rust `impl` or a Swift or Dart `extension` has kind `impl` and the name of its type, so `Circle[impl]` is its blocks.
- Kinds differ between the index and a server, so a zero under `--kind` proves nothing.
- Read the echoed `target`. An `anchor_status` of `not_a_symbol` or `unavailable` means the counts are about no declaration.
- Between successive edits to one file, address by symbol path: line numbers move.
- `edit pattern` rewrites syntax nodes in one file and so leaves strings and comments alone. It replaces the first node the pattern captures, and only in the first match unless given `--index all`.

## Read the answer

An absent marker is false.

| Marker | Meaning |
|---|---|
| `truncated` | Fewer shown than counted; the count is exact. |
| `incomplete`, `coverage_gaps`, `refs_status: indexing_degraded` | The count is a lower bound. |
| `stale`, or a hint that the index is behind | Run `symora search index build` before relying on the list. |
| `indexing: unconfirmed` | The server cannot confirm it read the workspace. Only rust-analyzer can, so retrying does not clear it elsewhere. |
| `indexing: timed_out` | Retry once the server is warm. |
| `callers_status: references_derived` | Read off references, so a use as a value counts as a call. |
| `degraded_column` | Check the position in the source before editing there. |
| `config_errors` | Settings were ignored, so the answer rests on defaults. Fix them first. |

A pyright started during the command answers from its open files alone and can be far short. The first hint says so once; an immediate re-run can still be short and says nothing, so wait before re-running.

## After an edit

Run `symora diagnostics <file>` or pass `--with-diagnostics`, then the project's own checks. A list with status `unconfirmed`, `unsupported` or `unavailable` is unknown, not clean. A caller the edit did not touch may still show its list from before the edit. rust-analyzer reports no borrow-check or clippy errors.

## When a command fails

- `server_not_installed`, `lsp_unavailable`: run `symora doctor <lang>` and read `serves`; `installed` is true for a version manager's broken shim too.
- `unsupported`: use index, AST or content search, or `--deterministic`, which asks no server.
- `conflict`: wait as the hint says, then read again. `cancelled`: resolve the target again.
- A running server keeps the environment it started in. After creating a virtual environment, run `symora daemon restart --project`.
- A timeout spends one budget (`lsp.timeout_secs`) on startup, requests and retries. Narrow the query; repeating it adds nothing.

Put global flags after the subcommand (`symora refs src/auth.py:42 --format pretty`), where the allowed-tools patterns match.
