# Changelog

Notable changes to this project are listed here. Versions follow
[Semantic Versioning](https://semver.org/); before 1.0 the API may change.

## [Unreleased]

### Changed

- The default user agent is now `marauders-scrape/<version>`, so `robots.txt`
  rules are matched against the `marauders-scrape` product token. The import name
  `marauders_map`, the `marauders` command and the crate names are unchanged.
- Saved selector signatures are stored under a `marauders-scrape` data folder.
  Signatures saved by 0.1.0 are not moved.

## [0.1.0] - 2026-12-27

First version.

### Added

- `fetch` for one page: classifies it and returns a plan, with a stop reason when
  a site refuses or challenges access.
- `extract` with a schema of CSS or JSON path selectors and typed fields,
  including data embedded in HTML. Optional learned selector fallback.
- `main_content` for the main text of a page.
- `crawl` within a site, with scope, depth and page limits, sitemaps, per-host
  delay, retries and an in-memory cache.
- `robots.txt` is respected by default, and loopback, private, link-local and
  metadata addresses are blocked by default.
- Optional browser rendering with Playwright and Chromium, for client-rendered pages.
- The `marauders` command (`cli` extra): `fetch`, `extract`, `crawl`, `main`,
  `doctor`, `signatures` and `version`.
- The `marauders-core` Rust crate, and a C ABI built from source.

### Platforms

- Python 3.10 or newer.
- Wheels for Linux x86_64 and arm64 (glibc 2.17 or newer), Linux x86_64 with musl
  1.2, and Windows x86_64. Other platforms, including macOS, build from the source
  distribution and need Rust.
