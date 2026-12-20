# Backend services

`LspService` and `StoreService` each have an in-process (`Default*`) and a daemon (`Daemon*`) implementation, chosen once. Change both together; their results and errors mean the same.

## Index store

An index that answers wrongly is worse than one that reads as never built.

- **Schema.** Bump `SCHEMA_VERSION` and the `user_version` in `SCHEMA_STAMP` together with any change to the on-disk shape. A build replaces a mismatched schema and moves the old file to `.bak`; a read leaves it intact. Write no `ALTER TABLE` migration.
- **Extraction code.** Rows are retired by the release version, the queries and the grammars, not by other code in `symbols.rs`. After changing that code, run `search index build --force` before judging a result, or unchanged files answer with their old rows.
- **Completion marker.** An index answers only while its marker stands, read in the same transaction as the rows and inventory. Anything that destroys rows first opens a build window (marker off, epoch advanced) and publishes only while it still owns that epoch. Never cache the marker in a handle: another process may have taken it away.
- **Locks.** The index lock serializes builds, clears and refreshes, and the epoch catches a lock that did not hold. Neither replaces the other. Upkeep after a build waits on no lock.
- **Coverage.** `content_languages` and `indexed_languages` decide what search treats as settled without asking a server. Widening what a build claims turns a missing row into a false absence.
- **Reads create nothing.** A read without a usable index reports `NotInitialized`. Only a build or an edit writes `.symora/`; a search builds only when unscoped, inside a git work tree and never from a read-only MCP server.
- **Never clear the index** on daemon idle or shutdown.

## Reading source

- **Declarations.** `symbols.rs` has one query per language, and the index, the AST fallback, signatures and `diff-impact` all read what it reads, so a form it misses is reported absent. Add a form or language to `DECLARATION_FIXTURES` with its query, and compare with the language server's document symbols where one is installed. Locals and parameters are not declarations unless the language makes them members. Two declarations in a file never share a name position, which is the index's and the server join's key.
- **C and C++ macros.** Blank a macro only where the grammar's structure proves it one, never by its spelling. A blank can change the reading elsewhere in the file, and no check on the result tells a better reading from a worse one.
- **Imports and visibility.** A module reference is what the grammar reads as one, never a line that spells a path. `is_exported` speaks of the declaration itself, not of re-exports or enclosing types; omit it where syntax does not settle it. A missing export wrapper in JavaScript or TypeScript settles nothing unless that form cannot be exported at all.
- **Test code.** A language's test regions come from its conditional-compilation rule, not from a framework's naming.

Rename hashes the document before its first attempt and checks that hash through every retry and server restart, so an edit set computed for older content is never applied.
