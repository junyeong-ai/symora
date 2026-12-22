# Backend services

- **Reading declarations.** Symbol search, the grammar fallback, signatures and `diff-impact` all read what the queries in `symbols.rs` read, so a form they miss is reported absent. Add a form or language to `DECLARATION_FIXTURES` with its query, and compare with the language server's document symbols where one is installed.
