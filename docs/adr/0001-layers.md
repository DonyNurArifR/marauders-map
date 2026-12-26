# ADR-0001: Layers

## Status
Accepted (2026-12-26).

## Context
The library is a Rust core used from Python, and later possibly from other languages (PLAN 1.1, 4.1).

## Decision
- `python/marauders_map`: typed API, errors, CLI, Playwright adapter.
- `crates/marauders-py`: type conversion, error mapping, log bridge.
- `crates/marauders-core`: config, normalize, fetch, guard, classify, plan, challenge, extract, crawl, cache, signatures.
- `crates/marauders-ffi`: C ABI and header; no Python knowledge.

Dependency direction is strict. `marauders-core` depends on no Python crate. `marauders-py` and `marauders-ffi` depend on `marauders-core`. `python/` reaches the native module only through `marauders_map._native`.

## Consequences
- Core logic is testable in Rust without Python.
- Another binding can be added without changing the core.
- Every public type crossing into Python needs explicit conversion code in `marauders-py`.
- `unsafe` is forbidden in the core; the binding crates are where FFI lives.
