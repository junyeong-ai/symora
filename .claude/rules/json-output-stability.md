---
paths:
  - "src/cli/response/**/*.rs"
  - "src/cli/output*.rs"
  - "src/cli/errors.rs"
  - "src/cli/blast_radius.rs"
  - "src/cli/file_symbols.rs"
  - "src/cli/analysis.rs"
  - "src/cli/call_graph.rs"
  - "src/cli/python_members.rs"
  - "src/cli/symbol_discovery.rs"
  - "src/models/lsp.rs"
  - "src/cli/commands/**/*.rs"
  - "src/daemon/wire*.rs"
  - "src/daemon/protocol.rs"
  - "src/mcp/tools/**/*.rs"
---

# JSON output contract

CLI JSON is the public API, and an MCP tool returns the same JSON. This rule holds what every command's output shares. What one field means is the doc comment on that field; change it there, with the snapshot and the MCP output schema that state it.

## Shape

- A list that grows with the repository or with findings is a `Section<T>`, whose doc comments define its fields. A bounded summary or ranking may be an array.
- A field that qualifies a list precedes the object's lists, so a reader that sees only the head of a response still has it. Declare every field that is no list before the lists. The integration tests hold each response they parse to that (`tests/common/mod.rs`); a new array that qualifies the lists, as `hints` does, joins `QUALIFYING` there.
- An item states its own position flat (`file`, `line`, `column`, the column at the name's start, which the next query takes) by flattening `LocationOutput`. A related position (`call_site`, `definition`, `target`) is nested in the same shape, without `file` where the item already names it. An end the source did not state is omitted.
- Omit what is unknown. A zero, an empty string or an empty list reads as a fact: a count not taken is absent, with a `*_status` that says why.
- A command that returns source names its body paths through `print_source`, so the size fitter drops whole bodies before items. Never find bodies by key name, and never cut a string or emit invalid JSON to meet the size target.

## Qualifiers are separate facts

| Field | Set when | Not set for |
|---|---|---|
| `truncated` | fewer items are shown than counted; the count stays exact | a short count |
| `incomplete` | the command's own caps or failures make the count a lower bound | a language gap, a stale index, a documented exclusion |
| `coverage_gaps` | a named language, or a Python declaration's workspace member, is not covered, with a reason | a file that could not be read |
| `stale` | returned index rows come from source files changed since their indexing | files added since, which a hint names |
| `indexing` | a server answered without confirmed workspace readiness | a failed query |

Only a server's own workspace status clears `indexing`. A log line, published diagnostics or finished progress does not, however well it seems to match: once the marker clears, a rename applies without asking, and a short edit set then leaves the code half renamed.

A marker set where it does not belong is one agents learn to skip. Build facts and remedies with `response::disclosure`, from the outcome of the source itself, and keep each fact beside its remedy when hints are capped. Prescribe only a remedy that works on the tree as it is now: no rebuild for a language the index cannot extract, no second build beside a running one.

State what was observed, never a verdict. A static zero is not "unused", a test reference is not coverage, and a caller graph is not a risk score.

## Errors and refusals

- A failure is `{ "error": { "code", "message", "hint"? } }` on stdout with a nonzero exit. A section whose own read failed carries the same object as its `error`, never a list missing those items.
- `conflict`: a revision changed or a resource is held, so waiting or re-reading helps. `precondition_failed`: a condition the caller asserted is unmet or could not be verified.
- A mutation that relies on a declaration's references (`rename`, `edit delete --expect-no-references`, `--verify-callers`) is refused before anything is written while its Python workspace member is `member_shadowed` or `member_unresolved`; no flag overrides it. A rename is refused under `indexing: timed_out`, and under `unconfirmed` unless the caller passes `--accept-unconfirmed`.
- A `preview_id` identifies the whole staged change, including each original file revision; the matching `expect_preview` precondition is checked before any file is written.
- An edit that fails after writing some files names them, and its hint must not invite a retry of the whole operation.
- `config_errors` is added by the output layer. A result produced under defaults must not read as though the intended configuration applied.
