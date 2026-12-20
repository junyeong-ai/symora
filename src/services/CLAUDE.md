# Backend services

- **Reading declarations.** The index, the AST fallback, signatures and `diff-impact` all read what the queries in `symbols.rs` read, so a form they miss is reported absent. Add a form or language to `DECLARATION_FIXTURES` with its query, and compare with the language server's document symbols where one is installed.
- **Trying a change to the extraction code.** Index rows are retired by the release version, the queries and the grammars, not by other code in `symbols.rs`. Run `search index build --force` before judging a result, or unchanged files answer with their old rows.
