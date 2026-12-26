# ADR-0004: Public API and sync choice

## Status
Accepted (2026-12-26).

## Context
The users are Python developers who want one library to fetch, classify, extract and crawl (PLAN 1.1, 4.16).

## Decision
- v1 has a synchronous API: `Config`, `fetch`, `classify`, `plan`, `extract`, `main_content`, `crawl` (an iterator with `.summary`), `check_request`, `Schema`.
- One process-wide Tokio runtime is owned by `marauders-core`. Python calls block on it with the GIL released.
- Exceptions inherit from `MaraudersError`. Stop outcomes are returned, not raised.
- Public functions and classes have type hints and docstrings; `py.typed` is shipped.

## Consequences
- Simple to call from scripts; no event loop needed.
- Async callers must use a thread. An async API is deferred to v2.
- Crawl concurrency happens inside the core, not in the caller's code.
