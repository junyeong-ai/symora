# Python monorepo fixture

Two-package uv workspace with a cross-package import, used by
`tests/lang_fixtures.rs` to exercise ty end-to-end. `uv sync --frozen` builds
the venv, which holds the pinned ty and is never committed. The Validation
section of [`CLAUDE.md`](../../../../CLAUDE.md) shows how to run the suites.
