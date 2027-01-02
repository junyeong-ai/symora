---
name: symora
metadata:
  version: 0.55.1
description: Use before Grep or rg to find where a function, class or method is declared, used or called, what changing it breaks or what a diff reaches, and to edit or rename it by declaration. The symora CLI tells which declaration each use belongs to, which a text search cannot where names repeat.
allowed-tools: Bash(symora search *), Bash(symora symbols *), Bash(symora def *), Bash(symora refs *), Bash(symora typedef *), Bash(symora implementations *), Bash(symora callers *), Bash(symora callees *), Bash(symora hover *), Bash(symora context *), Bash(symora impact *), Bash(symora diff-impact *), Bash(symora diagnostics *), Bash(symora edit *), Bash(symora rename *), Bash(symora doctor *), Bash(symora daemon restart --project*)
---

# Symora

An answer states its own limits first: read its `hints`, `next_commands` and the markers below before concluding from a count. It is JSON with a list item to a line, so shorten it with `head` or `rg`; `tail` drops the limits. `symbols --body` and `search symbols --body` print the source itself instead, each declaration under a `==> file:line:column name_path (kind) <==` line, so they need no parser. An error's `hint` is its next step, and `symora <command> --help` lists the options.

## Choose a command

```bash
symora symbols src/auth.py --symbol AuthService/login --body   # one declaration's source
symora search symbols AuthService --body                       # the same, file unknown
symora symbols src/auth.py --depth 1 --refs                    # a file's declarations and their reference counts
symora refs src/auth.py --symbol AuthService/login             # every use; or by position, src/auth.py:42
symora context src/auth.py:42 --all                            # callers, callees, types and tests of one declaration
symora callees src/api.py:12 --to src/db.py:80                 # the calls that lead from one function to another
symora diff-impact "$(git merge-base main HEAD)" --callers     # what a branch reaches, and the tests that reference it
```

- Run it at the top of the repository: it reads the directory it runs in, and from one below, a use elsewhere is not counted.
- `search symbols` finds declarations by name in the files as they are now, so a zero with neither `incomplete` nor `coverage_gaps` means none has that name. Use `rg` for any other text.
- A new file in a hidden or an ignored directory (`.github/scripts/x.py`) is not read until git tracks it: `git add` it before you trace or rename what it uses.
- `refs`, `callers`, `callees`, `implementations`, `context` and `impact` read `file:line` as the declaration on that line or around it. Given a line, `def`, `hover` and `typedef` need the column the name starts at too, and `rename` does unless the line declares one symbol.
- Wherever a location is asked for, `<file> --symbol <path>` does instead, so a declaration you can name needs no listing first. A path is a name, `Class/method`, `Outer/Class/method`, `*/method` or a returned `name_path`. A trailing `[kind]` chooses among same-named declarations: `Svc[class]` rather than its constructors, `Circle[impl]` for a Rust `impl` block.
- `test_files` leaves out a test that reaches the change through another function: run the changed module's own tests too.
- A grammar and a server can name a kind differently, so a zero under `--kind` proves nothing.

## Edit

- `replace-body` and `insert-before`/`insert-after` write to the one declaration named or refuse, so apply them directly. Preview a `rename`, `delete` or `pattern` with `--dry-run`, check what it reaches, then apply it with `--expect-preview <preview_id>`.
- `replace-body` takes the whole definition, decorators and doc comment included. Read it with `--body` first; a body marked `body_omitted` is not replacement text.
- Between edits to one file, address by `--symbol`: line numbers move.
- Where a rename's preview says `indexing: unconfirmed`, compare each file's `edit_count` with `refs`, which leaves out the declaration itself and the files its `hints` name, before applying with `--accept-unconfirmed`.
- Afterwards run `symora diagnostics <file>` and the project's own checks. A list with a `status` is unknown, not clean, and rust-analyzer's leaves out borrow-check and clippy errors. After a rename, search the old name as below too: diagnostics pass over one left on a value of unknown type.

## Read a count

An absent marker is false.

| Marker | Meaning |
|---|---|
| `truncated` | Fewer shown than counted; the count is exact. |
| `incomplete`, `coverage_gaps`, `refs_status: indexing_degraded` | The count is a lower bound. |
| `indexing: unconfirmed` | The server cannot say whether it read the whole workspace, so a zero is not "none". Only rust-analyzer and ty can, so retrying does not clear it elsewhere. |
| `indexing: partial` | Files that may hold a use are not counted, so the count is a lower bound and a rename is refused. Do what the hint that names them says; without one, search the name as below. |
| `indexing: timed_out` | Retry once the server is warm. |
| `callers_status: references_derived` | Read off references, so a use as a value counts as a call. |
| `degraded_column` | Check the position in the source before editing there. |
| `member_shadowed`, `member_unresolved` | The Python environment does not resolve this package to this tree. References and edits are short and a retry or a second command agrees with them: do what the hint says first. |

A count holds the uses a server resolves, so zero does not mean unused and a short list may not be every use. Search the name with `rg -nwF --hidden --glob '!.git' -- <name> .` for a value of unknown type (an unannotated parameter, a mock), registration, reflection, serialization, a Rust file another package includes with `#[path]` and external callers; uses through an interface or base class are named in a hint for Python, Rust and C++ alone. For Python, TypeScript and JavaScript, hints name the files that may hold such a use: those the object may come to by imports, and for Python also calls that pass `**value`, and strings and settings that write the symbol's path. They do not name a helper that is handed an object and imports nothing of it, nor a name put together at run time.

## Environment

- A running server keeps the environment variables of the command that started it. After changing one it reads, such as `GOOS` or `VIRTUAL_ENV`, run `symora daemon restart --project`; without `--project` it ends every other project's servers too, so ask the user first.
- Put global flags after the subcommand (`symora refs src/auth.py:42 --format pretty`), where the allowed-tools patterns match.
