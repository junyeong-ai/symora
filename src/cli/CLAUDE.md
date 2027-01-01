# CLI command layer

A command that goes around one of these answers about another symbol, miscounts or overwrites work, and nothing downstream can tell:

- **What a location means.** `anchor_of` reads it, and `utils::symbol_nav` reads it for a declaration edit. `declared_by_path` resolves a `--symbol` to the one declaration it names, `[kind]` included, or refuses. Ask a server about a declaration a file lists only through `FileSymbols::served_as`: the grammar's position may be another declaration to the server, and then the count is `unavailable`. Read a path for its source through `declared_source`, so the lines an agent reads are the lines its edit replaces.
- **What a search covers.** Apply the paths `resolve_search_paths` gives to each source, each qualifier and each follow-up it suggests; a source left unconfined inflates the count.
- **Writing source.** Every write goes through `commands/edit/`: `write_file` under `lock_edits`, or `apply_workspace_edits`.

## Responses

- An agent runs a `next_commands` entry or hint as printed. Encode every dynamic argument with `utils::shell_arg`, put positional values after `--`, and write option values as `--flag=value`. Suggest a text search only as `utils::text_search` writes it: a bare `rg` skips hidden directories, and without a path it can wait on standard input for ever.
- Omit what is unknown. A zero, an empty string or an empty list reads as a fact: a count not taken is absent, with a `*_status` that says why.
- Give an answer about a symbol's uses the `left_out_hints` of its `Indexed::left_out` along with its `indexing`: `partial` alone does not say which files are not counted, and uses in files that are not the project's source are left out with no marker at all.
- State what was observed, never a verdict. A static zero is not "unused", a test reference is not coverage, and a caller graph is not a risk score.
- Declare every field that is no list before the lists: a reader may see only the head of a response.
- Give a list that grows with the project the shared `Section` shape, and name in `Cutting::sources` the source a response can do without. The size limit can shorten nothing else, so a bare array or source left unnamed takes the room of the lists beside it.
