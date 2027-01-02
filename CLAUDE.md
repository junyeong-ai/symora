# Symora — Agent Guide

Symora is a code-intelligence CLI (`symora …`) that AI agents drive from a shell.

## Invariants

Source comments cite these by number, so keep the numbers.

1. **Positions are transcoded.** CLI input and JSON output use 1-indexed lines and 1-indexed Unicode-scalar columns. A language server and a grammar each count columns in a unit of their own, and every position crossing to or from one is converted.
2. **Output is the public API.** Renaming or removing a JSON field, or changing when it is present, is a breaking change. An agent parses every key, so emit none it would not act on. Source asked for by itself is printed as text, which states whatever qualifies the answer in JSON.
3. **Daemon and in-process runs mean the same.** Configuration, deadlines, fallbacks and error mapping agree across the two. Startup and retries spend one budget, and a daemon request carries what remains of it. That deadline never stops a source write midway: a write finishes or reports what it applied. A server is started and configured by the environment of the command that needs it (`Environment::current`), never by the daemon's own, which is that of the shell it was first run from. A command is answered from every change on disk made before it: the sources are compared with what the servers were told last (`Stamps`), since a system drops reports of changes without a word, and a report is waited for only of what is no source (`Markers`). A server that would go on answering from before one is replaced (`LspClient::is_outdated_by`). A list of files a daemon keeps from a walk of the tree is read again once `.gitignore`, `.symora/ignore` or what git tracks says otherwise (`LspClient::follows_ignore_rules`).
4. **No plausible substitute.** Where a server lacks a capability or a source could not be read, the response says so. A fallback that can return wrong data is worse than `unsupported`. A server that says it is ready speaks for the projects it loaded, rust-analyzer for one of the crates that share a file and gopls for one build, not for the tree. What an answer about a symbol's uses leaves out is given to the server (`give_uses`), added (`beyond`) or disclosed (`left_out_hints`).

## Validation

```bash
cargo fmt
cargo clippy --all-targets -- -D warnings
cargo test
```

After a behaviour change, also run the affected commands from `target/debug/symora` on this repository and on one other. Time a change to what a question about one symbol costs on `diff-impact` over a tree of thousands of files as well: it asks that question for every symbol a diff touches. Hold an answer to what shares none of its sources, since another answer of symora or its server misses the same thing: uses and calls, asked about from either end, to every place the source spells the name; `diagnostics`, cold as well as warm, to the checker's own command; a rename, made for real in a copy of a repository and for hundreds of its declarations, to what the checker finds then and to the repository's own tests, since a checker passes over an attribute that a subclass sets by its old name; an option sent to a server to the defaults of the version at hand. Check an example or an output claim in prose against the binary. The binary embeds the skill and tests check it, so a change to the skill runs `cargo test` too.

A change to the language-server layer or the daemon also runs the real-server suites, which `cargo test` skips. Install rust-analyzer, gopls and clangd, then:

```bash
(cd tests/fixtures/python/monorepo && uv sync --frozen)
(cd tests/fixtures/typescript && npm ci --ignore-scripts)
PATH="$PWD/tests/fixtures/python/monorepo/.venv/bin:$PWD/tests/fixtures/typescript/node_modules/.bin:$PATH" \
  cargo test --test lang_fixtures --test parity -- --include-ignored
```

Put the own directories of `cargo`, `node` and `go` on `PATH` ahead of a version manager's shims: the tests hide the shims' global configuration, so they start nothing and the servers never answer.

Write a test so that it can fail, and inject the defect once to see it:

- A use an answer misses, or a change a running server does not follow, is added to the marked sample of its language (`tests/fixtures/uses`, its marks in `tests/marked_uses`), which holds every command to it in every state. Only what the sample cannot show gets a test of its own.
- A form answered of one thing may be missed of another that is come by in another way. Where a miss turns on that, add the way or the form to the tables of `tests/combined_uses`, which tries every pair from the top of a repository and from a directory of it. Find such pairs by making programs of them, renaming for real and running them: one that breaks and that no hint names is a defect, and no use to mark as one that nothing tells of.
- An answer from before a change comes now and then. Follow an edit by its question some dozens of times, and have whole packages, crates and settings come and go as files do.
- A test that skips where the environment cannot produce its condition (permission bits do not bind root) probes the environment itself, never the output under test.
- An assertion that a field is absent first establishes that the command succeeded (`json_ok`), since an `error` response lacks every field.
- A test reads a response through `common::parse_response`, which holds it to the field order and truncation every command promises.
- A test that reaches a daemon runs its own copy of the binary: a daemon belongs to an executable's path, so one a manual run left behind would answer.

## Publishing

- Pushing a `v*` tag publishes release binaries that `symora self update` installs. The release workflow starts each binary but runs no tests, so tag only a commit whose CI passed.
- This repository is public. Name no outside repository in code, comments, docs, tests or commit messages; state a measurement by what was measured (a 4,000-file Python workspace).

## Where knowledge goes

- State a behaviour once, in the doc comment of the declaration that implements it. A guide or rule holds only what spans files or what an edit would break without warning, never a doc comment, a test or a command inventory again.
- `.claude/skills/symora/SKILL.md` tells an agent what neither a response nor `--help` says. What one of those can say belongs there instead. Keep its `description` opening on when to use it: a small model passes over one that opens on what the skill does.

## Anti-goals

- A parallel command where an existing one can be extended.
- A heuristic tuned from one example.
- A compatibility shim. Flags and output change outright.
- A stored index of the source. It has to be built for every work tree and is out of date after every edit; parsing only the files that spell the query needs neither.
