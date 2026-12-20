# MCP server

- **Never expose** `setup`, `self update`, `self uninstall`, `config` or `daemon`. They replace binaries, write other programs' configuration, run package managers and stop a daemon other projects use. `doctor` is exposed only as the read-only `check_language_support`.
- **HTTP has no authentication of its own**, so loosen neither the loopback bind nor the Host and Origin checks. Remote access goes through an authenticated proxy.
- **Where a tool's text goes.** Claude Code loads the instructions at session start, a tool's description and input schema only when the tool is searched for, and never shows the model an output schema. So `instructions.rs` holds how to choose a tool and what every result shares, and a tool's description or parameter holds what concerns it alone, how to read its result included.
