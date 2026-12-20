# MCP server

Each tool runs one CLI command and returns its JSON unchanged. A tool that needs another output shape gets it in the command first.

- **Adding or changing a tool or option.** Change the catalog entry, the input struct, the `dispatch` branch and the two test registries beside the structs together; the tests in `tools/mod.rs` name what is missing. A property carries the name of the command's own field, so `path` and `file` differ between tools on purpose.
- **Locations.** Flatten `LocationInput` into a navigation or analysis tool's input and `EditTargetInput` into an edit tool's.
- **Mutation.** Construct a tool that writes with `ToolDefinition::mutating`. The read-only profile hides and refuses tools by that hint alone, so a writer marked `read_only` writes under a profile the user chose to prevent it. A visible tool that writes as a side effect needs its own gate, as `search_symbols` has for building an index (`IndexWrites`).
- **Never expose** `setup`, `self update`, `self uninstall`, `config` or `daemon`. They replace binaries, write other programs' configuration, run package managers and stop a daemon other projects use. `doctor` is exposed only as the read-only `check_language_support`.
- **Transport.** The rmcp SDK owns the protocol; add no second JSON-RPC path. HTTP binds to loopback and validates Host and Origin, and has no authentication of its own, so loosen neither: remote access goes through an authenticated proxy.

## Where a tool's text goes

Claude Code loads a server's instructions and tool names at session start, and a tool's description and input schema only when the tool is searched for. It cuts instructions at 4,096 characters and does not give the model an output schema.

- `instructions.rs` holds how to choose a tool and what every result shares. Backticks there mark tool names only, which a test checks.
- What concerns one tool goes in its description or parameter, including what an agent needs to read its result.
