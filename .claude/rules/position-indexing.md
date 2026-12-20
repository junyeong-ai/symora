---
paths:
  - "src/cli/location.rs"
  - "src/cli/analysis.rs"
  - "src/cli/file_symbols.rs"
  - "src/cli/utils/symbol_nav.rs"
  - "src/cli/response/mod.rs"
  - "src/cli/commands/**/*.rs"
  - "src/services/lsp/**/*.rs"
  - "src/services/ast_query.rs"
  - "src/services/symbols.rs"
  - "src/services/store/**/*.rs"
  - "src/services/daemon_lsp.rs"
  - "src/daemon/wire.rs"
  - "src/infra/ast/**/*.rs"
  - "src/infra/lsp/**/*.rs"
  - "src/models/lsp.rs"
  - "src/models/diagnostic.rs"
  - "src/models/symbol/**/*.rs"
---

# Position indexing

Three column units meet in this code: symora's 1-indexed Unicode scalars, a language server's 0-indexed offsets in the encoding it negotiated (UTF-8 or UTF-16), and tree-sitter's byte columns. They coincide on ASCII, so a missed conversion passes ASCII tests and corrupts the first line holding a wider character. A line converts by ±1; a column never does.

- **Input:** resolve a position argument through `ParsedLocation::resolve`, which refuses one past the file's end before any server is asked.
- **Outbound to a server:** build the position from scalar columns with `to_lsp_position`. Never advance a wire offset (`offset + len`).
- **Inbound from a server:** decode every range through `PositionConverter` (`services/lsp/position.rs`) and carry its `degraded` flag onto the `Location`. It marks a column guessed on an unreadable line, reaches the JSON as `degraded_column`, and is all that tells an agent not to edit there. The edit path refuses instead of guessing (`scalar_offset_checked`).
- **From tree-sitter:** convert the byte column where the grammar reader builds the position (`scalar_position`, `char_column`).
- **Across the daemon wire:** positions are already scalar, `Location` 1-indexed and native edit ranges 0-indexed. Do not convert them again.

Read the encoding from the client for each request; a server that names none uses UTF-16.

Test both ends of a range on a line holding an emoji and CJK text.
