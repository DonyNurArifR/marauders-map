# ADR-0002: Escalation from HTTP to browser

## Status
Accepted (2026-12-26).

## Context
Most pages can be read over plain HTTP. Some render their content with JavaScript. A browser is much more expensive and is an optional dependency (PLAN 4.5, 4.11).

## Decision
- HTTP first. The core runs the fetch pipeline (URL normalization, cache, SSRF, robots, GET with pinned address, content type, size cap, decode, classify and plan) and returns a `FetchPlan`.
- Only a `NeedsBrowser` plan is escalated, and only by the Python layer's Playwright adapter. The core has no browser dependency.
- The adapter applies the same SSRF and robots rules through `check_request`, before navigating and again on the final URL, and waits on the same per-host delay registry.
- It runs the challenge rules (PLAN 4.7) on the rendered result, uses a new isolated context per URL, and does not modify the fingerprint or add stealth scripts.

## Consequences
- The base install stays small; `browser` is an extra.
- A `StopAndReport` result is never escalated (ADR-0003).
- Browser requests are not address-pinned by the core; the adapter relies on the checks before and after navigation.
