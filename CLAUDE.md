# Symora — Agent Guide

Symora is a code-intelligence CLI (`symora …`) that AI agents drive from a shell, and every command answers in JSON. It keeps no copy of the source: grammars and language servers read the files as they are.

## Invariants

Source comments cite these by number, so keep the numbers.

1. **Positions are transcoded.** CLI input and JSON output use 1-indexed lines and 1-indexed Unicode-scalar columns; a language server's columns are offsets in the encoding it negotiated. A ±1 shift passes every ASCII test and then puts an edit in the wrong place on the first line holding a wider character. See `.claude/rules/position-indexing.md`.
2. **JSON output is the public API.** Renaming or removing a field, or changing when it is present, is a breaking change. An agent parses every key, so emit none it would not act on. See `src/cli/CLAUDE.md`.
3. **Daemon and in-process runs mean the same.** Configuration, deadlines, fallbacks and error mapping agree across the two. Startup and retries spend one budget, and a daemon request carries what remains of it. That deadline never stops a source write midway: a write finishes or reports what it applied.
4. **No plausible substitute.** Where a server lacks a capability or a source could not be read, the response says so. A fallback that can return wrong data is worse than `unsupported`.

## Validation

```bash
cargo fmt
cargo clippy --all-targets -- -D warnings
cargo test
```

Prose needs no build; check a changed example or output claim against the binary. The exception is the skill, which the binary embeds and tests check: run `cargo test`, and try the workflow the change affects. After a behaviour change, also run the affected commands from `target/debug/symora` on this repository and on one other.

A change to the language-server layer or the daemon also runs the real-server suites, which `cargo test` skips. Install rust-analyzer, then:

```bash
(cd tests/fixtures/python/monorepo && uv sync --frozen)
(cd tests/fixtures/typescript && npm ci --ignore-scripts)
PATH="$PWD/tests/fixtures/python/monorepo/.venv/bin:$PWD/tests/fixtures/typescript/node_modules/.bin:$PATH" \
  cargo test --test lang_fixtures --test parity -- --include-ignored
```

Put `node`'s own directory on `PATH` ahead of a version manager's shim: the tests hide the shim's global configuration, so it cannot start `node` and tsc never answers.

Write a test so that it can fail, and inject the defect once to see it:

- A test that skips where the environment cannot produce its condition (permission bits do not bind root) probes the environment itself, never the output under test.
- An assertion that a field is absent first establishes that the command succeeded (`json_ok`), since an `error` response lacks every field.
- A test that reaches a daemon runs its own copy of the binary: a daemon belongs to an executable's path, so one a manual run left behind would answer.

## Publishing

- Pushing a `v*` tag publishes release binaries that `symora self update` installs. The release workflow runs no tests, so tag only a commit whose CI passed.
- This repository is public. Name no outside repository in code, comments, docs, tests or commit messages; state a measurement by what was measured (a 4,000-file Python workspace).

## Where knowledge goes

State a behaviour once, in the doc comment of the declaration that implements it. A guide or rule holds only what spans files or what an edit would break without warning. Do not repeat a doc comment, a test or a command inventory there.

`.claude/skills/symora/SKILL.md` tells an agent what neither a response nor `--help` says; what one of those can say belongs there instead.

## Anti-goals

- A parallel command where an existing one can be extended.
- A heuristic tuned from one example.
- A compatibility shim. Flags and output change outright.
- A stored index of the source. It has to be built for every work tree and is out of date after every edit; parsing only the files that spell the query needs neither.
