# CLI command layer

The MCP tools run these same commands, so an option or output change here also touches `src/mcp/tools/`.

- **Suggested commands.** An agent runs a `next_commands` entry or hint as printed. Encode every dynamic argument with `utils::shell_arg`, put positional values after `--`, and write option values as `--flag=value`.
- **Search scope.** Every search resolves `--path` through `resolve_search_paths` and applies it to each source, each qualifier and each follow-up it suggests; a source left unconfined inflates the count. `diff-impact --path` is the exception: its values are git pathspecs, and one may name a file the diff deleted, so it is never checked on disk.
- **Ranking.** `symbol_rank` orders every symbol surface by how the text matches. Do not read intent from a query's length or suffix.

## Which declaration a location means

A wrong answer here edits or counts another symbol, and nothing downstream can tell.

- Commands about a symbol resolve their location through `anchor_of`, and declaration edits through `utils::symbol_nav`. Without a column, a line means the declaration on it, else the innermost one enclosing it. With a column, it means exactly that token: an unrelated body token never falls back to the enclosing declaration.
- What the symbol tree does not list (a local, a parameter) is a `binding`, never an invented symbol.
- Read `--symbol` and `[kind]` through `PathPattern`, so a server's nested tree, the flat AST and index rows match alike.
- Where the grammar supplied a declaration the server's tree lacks, ask the server about it only through `FileSymbols::served_as`. A count taken at a position the server reads as something else belongs to another declaration; report it `unavailable`.
- `refs`, `context` and `impact` project from one `LocationAnalysis`. Classify a reference as test code by position (`TestClassifier`), not by its file.
- Walk callers and callees through `call_graph::walk`, whose sorted frontier keeps daemon and in-process answers identical.

## Writing source

A mistake here destroys a user's uncommitted work.

- Every source write goes through `commands/edit/`: `write_file` with the content the edit was planned on, under the lock from `lock_edits` held from resolution to the last write. `atomic_write` checks no prior content and is only for host configuration.
- Language-server edits go through `apply_workspace_edits`, which checks every file before writing any and names those already written when a later one fails.
- Read stdin before taking the lock. A dry run takes none.
