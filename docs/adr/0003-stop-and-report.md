# ADR-0003: Stop and report

## Status
Accepted (2026-12-26).

## Context
Sites may answer with bot challenges, CAPTCHAs, login walls, rate limits or refusals. The library does not evade them (PLAN 4.7).

## Decision
- Challenge signals are checked in order: challenge header, challenge interstitial, CAPTCHA marker. The first match names the signal.
- A match gives `body = None` and a `StopAndReport` plan. It is never retried by another method, including the browser.
- Stops are values (`FetchPlan::StopAndReport` with a `StopReason` on an `Ok` result), not errors. SSRF and robots refusals are stop values too.
- Fixtures are synthetic; no third-party page is copied.

## Consequences
- Callers must inspect the plan; a stop does not raise.
- Some pages that a person could read are not collected. This is intended.
- New challenge signals need a verifiable source and a fixture.
