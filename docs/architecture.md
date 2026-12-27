# Architecture

This document describes how marauders-map is built: its layers, the fetch
pipeline, the contracts between them, and the behaviour notes at the end. The user-facing guide is the [README](../README.md).

## Layers

```
Python user code
   |  python/marauders_map     typed API, errors, CLI, Playwright adapter
   |  PyO3 calls; GIL released during I/O
   v
crates/marauders-py          type conversion, error mapping, log bridge
   |
   v
crates/marauders-core        config, normalize, fetch, guard, classify, plan,
   ^                         challenge, extract, crawl, cache, signatures
   |  C ABI
crates/marauders-ffi         C header; no Python knowledge
```

The dependency direction is strict:

- `marauders-core` depends on no Python crate.
- `marauders-py` and `marauders-ffi` depend on `marauders-core`.
- `python/` reaches the native module only through `marauders_map._native`.

The Rust core is built in this repository so other bindings can use it later. Only
Python is bound in this release, and no crate is published. The C ABI is built and tested, but has no binding in any language.

## Core data model

The core passes these types between its stages (`crates/marauders-core/src/types.rs`):

- **`ResponseParts`**: the URL, status, lowercased headers, decoded body text
  and media type of one response.
- **`Signals`**: measured once per body (see [Classification](#classification)).
- **`SiteKind`**: `Static`, `ServerRendered`, `EmbeddedJson`, `ClientRendered`,
  `Php`, `Blocked`, `Challenge`, `Captcha`, `LoginRequired`,
  `UnsupportedContent`, `Unknown`.
- **`FetchPlan`**: `UseHttp`, `NeedsBrowser { reason }`, `Skip { reason }` or
  `StopAndReport { reason }`.
- **`StopReason`**: `Challenge`, `Captcha`, `LoginWall`, `RateLimited`,
  `Forbidden`, `RobotsDisallowed`, `SsrfBlocked`, `RedirectLimit`, `ServerError`.
- **`FetchResult`**: the URL requested, the final URL after redirects, status,
  headers, body (absent for a skip or a stop), kind, plan, fetch time, whether it
  came from the cache, and warnings.
- **`Extracted`**, **`Schema`**, **`FieldSpec`**, **`Selector`**, **`FieldType`**:
  the extraction input and output (see [Extraction](#extraction)).
- **`Cache`** and **`SignatureStore`**: traits for the response cache and the
  learned-selector store, kept separate.

Public core functions: `fetch`, `measure`, `classify`, `check_request`, `plan`,
`extract`, `main_content`, `extract_links` and `crawl`.

## Errors

The core error type has these variants: `Config`, `InvalidUrl`, `Timeout`,
`SpacingLimit`, `Network`, `BodyTooLarge`, `Extraction`, `RequiredMissing`,
`Cache` and `Internal`.

Refusals and stops are not errors. A site's refusal, a robots disallow and an
SSRF block all come back as `FetchPlan::StopAndReport` on a successful result.
Python follows the same rule: `fetch` and `check_request` return stops as values.

## Configuration

`Config` (`crates/marauders-core/src/config.rs`) holds these fields. Defaults are
shown; each field is validated on entry to `fetch`.

| Field | Default | Notes |
|---|---|---|
| `connect_timeout` | 10 s | 1 to 60 s |
| `read_idle_timeout` | 15 s | Each body chunk must arrive within this |
| `total_timeout` | 30 s | Covers all attempts and backoff for one request. Per-host spacing waits do not count |
| `max_body_bytes` | 10 MiB | Counts decoded bytes |
| `max_redirects` | 5 | Followed by hand |
| `user_agent` | `marauders-map/<version> (+https://pypi.org/project/marauders-map/)` | |
| `robots` | `respect` | `ignore` warns on every result |
| `ssrf` | `block` | `allow` warns on every result |
| `cookies` | on | One in-memory jar per client; never written to disk |
| `per_host_concurrency` | 2 | |
| `per_host_delay` | 1 s | Crawl-delay can raise it, never lower it |
| `max_depth`, `max_pages` | 3, 100 | Crawl only |
| `follow_scope` | same host | Also `same-domain` and `any` in the CLI |
| `cache`, `cache_ttl`, `cache_max_bytes` | off, 1 h, 256 MiB | Python `cache=True` creates an in-memory store |
| `retries`, `retry_backoff` | 2, 500 ms | GET only, see [Retries](#retries) |
| `max_dom_nodes` | 500 000 | Checked after parsing |
| `browser_pages`, `browser_timeout` | 2, 30 s | Python browser layer only |

Environment proxy variables are never read. `proxy` is the only proxy setting,
and it accepts `http`, `https` or `socks5` URLs.

## Fetch pipeline

`fetch` (`crates/marauders-core/src/fetch.rs`) runs these steps for each request:

1. Normalize the URL. Reject schemes other than http and https.
2. On a cache hit, run the SSRF and robots checks, then classify the stored body
   again. The robots check fetches `robots.txt` again, because that cache lasts only for
   one call. No page request is made.
3. SSRF check. A refused address returns `SsrfBlocked`.
4. Robots check, once per host per run. A disallow returns `RobotsDisallowed`.
5. Send a GET to the pinned address, retrying as described in [Retries](#retries).
   Follow redirects by hand, repeating steps 1 and 3 for each hop and step 4 for
   each new host. Too many redirects return `RedirectLimit`.
6. Check the `Content-Type` before reading the body. Media types other than
   HTML, XHTML and JSON are skipped with `UnsupportedContent`. A missing header
   is treated as HTML, with a warning.
7. Read the body as a stream up to `max_body_bytes`. The cap counts decoded
   bytes, so a compression bomb stops at the cap. A zero-byte body is skipped
   with `EmptyBody`.
8. Decode the body. The charset comes from the header, then from a `<meta>` tag
   in the first 1024 bytes, then UTF-8. Invalid bytes become U+FFFD with a warning.
   Build the signals, and refuse the page if it has more elements than `max_dom_nodes`.
9. Classify and plan (see [Classification](#classification)).
10. Store the result in the cache, but only for a plain success (see [Cache](#cache)).

## Classification

### Measured signals

Measured once per body, in one pass over the parsed tree:

- `visible_text_len`: characters of text outside `script`, `style`, `noscript`,
  `template` and comments, with whitespace collapsed.
- `script_count`: `script` elements, inline and external together.
- `has_next_data`, `has_nuxt_data`, `has_sveltekit_data`: the embedded-data
  markers. A Next.js `__NEXT_DATA__` script must parse as JSON with a `props`
  key. SvelteKit is detected by its `data-sveltekit-fetched` attribute, which
  was checked against SvelteKit's source.
- `mount_point`: an empty `root`, `app`, `__next`, `__nuxt` or `svelte` element,
  or an empty `app-root` element.
- `php_markers`, `login_markers`, `dom_nodes`.

"Little visible text" means fewer than 200 characters.

### Rule table

The first matching rule wins.

| Order | Condition | Kind | Plan |
|---|---|---|---|
| 1 | Challenge signal | `Challenge` | stop: `Challenge` |
| 2 | CAPTCHA marker | `Captcha` | stop: `Captcha` |
| 3 | Status 403, no challenge signal | `Blocked` | stop: `Forbidden` |
| 4 | Status 429, or 503 with `Retry-After` | `Blocked` | stop: `RateLimited` |
| 4b | Status 5xx still present after retries | `Blocked` | stop: `ServerError` |
| 5 | Login markers, little text, status 200 | `LoginRequired` | stop: `LoginWall` |
| 6 | Embedded data marker | `EmbeddedJson` | `UseHttp` |
| 7 | Mount point, little text, 3 or more scripts | `ClientRendered` | `NeedsBrowser` |
| 8 | PHP markers, enough text | `Php` | `UseHttp` |
| 9 | Enough text, at least one script | `ServerRendered` | `UseHttp` |
| 10 | Enough text, no script | `Static` | `UseHttp` |
| 11 | Little text, not rule 7 | `Unknown` | `NeedsBrowser` |
| 12 | Anything else | `Unknown` | `UseHttp` |

Rules 4 and 4b see the response after retries. Other 4xx statuses, such as 404,
are returned as data with their kind and are not stops. Status 401 on a page request is
checked before the table: it is a `login_wall` stop, and its kind is `Unknown`, because
rule 5 needs a 200 response.

Rule 11 sends very short pages to the browser. A page that is still short after
rendering is kept as `Unknown` with a warning. Rules 7 and 11 do not apply to a
rendered body, so the browser fallback cannot loop.

### Challenge and CAPTCHA signals

Checked in this order; the first match names the signal:

1. A challenge response header from a fixed table (for example a `cf-mitigated`
   header with the value `challenge`). Each row has a fixture.
2. An interstitial: status 403 or 503, little text, and challenge wording from a fixed list.
   Over plain HTTP, `fetch` searches only the first 64 KiB (decoded) of such a body,
   for at most 5 seconds within the time budget, then drops it: it is not returned,
   cached, logged or extracted. A challenge is not retried. If the body cannot be
   read, the status decides as usual. The body of a 429 is not read, and a CAPTCHA
   widget on a 403 or 503 page is reported by the status.
3. A CAPTCHA provider script, frame or class name from a fixed list.

Any match gives `body = None` and a stop. The stop is not retried, and the
browser does not try again on that page. Test fixtures are synthetic.

## Robots, sitemaps and URL normalization

**Robots.** `robots.txt` is fetched once per host per run, through the same
SSRF check and redirect rules as any page, and read up to 500 KiB.

- 200: parsed. 404 and 410: everything is allowed. 401 and 403: everything is disallowed.
- 429, or 503, with `Retry-After`: the host gets no request for that time (at
  most 60 s is kept). The file is retried only after it has passed, and not at
  all if it is longer than 60 s or than what is left of `total_timeout`; the
  host is then disallowed for the run.
- Any other status, a network error, or a body that is not text: the file is
  unavailable. The fetch logs a warning, retries once after 5 s, and then
  disallows the host for the rest of the run.
- A body with no allow or disallow lines allows everything, with a warning.
- Matching uses the product token of the configured user agent (the text before
  `/`), then `*`. Longest match wins; Allow wins ties. Wildcards `*` and `$` work.
- Crawl-delay raises the host's delay, capped at 60 s.

The parser is in-house (`guard/rfc9309.rs`). It is bounded: a file with more than
1000 allow or disallow lines, or a pattern longer than 512 bytes, disallows the
host with a warning.

**Sitemaps** are read only with `sitemaps = true`. Limits per sitemap: 50 000
URLs, `max_body_bytes` (10 MiB by default) as received, and 50 MiB after gunzip.
Index depth is 2, with 50 sitemap requests per run. Gzipped sitemaps are
accepted. Problems and stops met while reading them are in the crawl summary
(`sitemap_warnings`, `sitemap_stops`). Only a stop that would end a host for a
page ends it for the crawl.

**URL normalization** runs in this order: lowercase scheme and host; drop the
default port; convert the host to punycode; drop the fragment; use `/` for an
empty path; resolve `.` and `..`; drop `utm_*`, `fbclid`, `gclid`, `mc_cid` and
`mc_eid` parameters; sort the remaining parameters. Normalization is idempotent.

## SSRF guard

Refused address classes (the listed ranges, plus some extra ones):

- IPv4: `0/8`, `10/8`, `100.64/10`, `127/8`, `169.254/16`, `172.16/12`,
  `192.0.0/24`, `192.168/16`, `198.18/15`, multicast, reserved and broadcast.
- IPv6: unspecified, loopback, IPv4-mapped (checked as IPv4), `fc00::/7`,
  `fe80::/10`, multicast, `2001:db8::/32`, and the NAT64 and 6to4 prefixes
  (checked against the embedded IPv4 address). Cloud metadata addresses such as
  `169.254.169.254` (in `169.254.0.0/16`) and `fd00:ec2::254` (in `fc00::/7`) are
  refused by those ranges.

Resolution: an IP literal is checked directly. A name is resolved, and the
request is refused if any address is in a refused class. A resolution failure is
a network error, not an SSRF stop.

**Pinning.** The validated address list is written just before the request, and
the connection resolver returns exactly that list. The `Host` header and the TLS
server name stay the original host. Redirects repeat the check for the new host.
This stops DNS rebinding between the check and the connection.

**With a proxy** the proxy makes the connection, so the client cannot pin. The
guard still resolves and checks the target, and each result carries the warning
`ssrf pinning unavailable with proxy`. The proxy must enforce the same rules.

## Crawl

`crawl` (`crates/marauders-core/src/crawl/`) is HTTP first.

- **Frontier.** A FIFO queue of normalized URLs with depth and origin. Each URL
  is enqueued at most once. Depth is limited by `max_depth` and the total by
  `max_pages`. Every request still goes through robots, SSRF and the per-host
  limits when it is dequeued.
- **Link discovery** reads `a[href]`, `area[href]`, `link[rel=next|prev]` and
  `iframe[src]`. It skips `javascript:`, `mailto:`, `tel:` and `data:` links,
  `nofollow` links unless allowed, and `download` links. A `<base href>` is
  honoured. Iframes are reported but never followed.
- **Scope.** `same-host` (the default) compares scheme, host and port.
  `same-domain` compares the registrable domain, using a bundled Public Suffix
  List. `any` has no scope limit but keeps the SSRF and robots checks. Links
  outside the scope are dropped when they are found.
- **Browser fallback.** A `NeedsBrowser` page is yielded as a placeholder with no
  links. The Python layer renders it, extracts the links from the rendered HTML
  and enqueues them, then re-classifies the rendered body.
- **Output** is in completion order, so it differs between runs. Every item is
  either a result or a `CrawlError`. Stops are results, never errors.
- **Summary** counts `pages_ok`, `pages_stopped` (by reason), `pages_skipped`,
  `pages_needs_browser`, `errors`, `from_cache`, and the discovery and scope counts.

## Browser adapter

The browser layer is in Python (`python/marauders_map/browser.py`, with a
filtering proxy in `_proxy.py`). It uses Playwright's sync API with headless
Chromium. It is used only for pages whose plan is `needs_browser`.

- One fresh, isolated browser context per URL. A default viewport of 1280 by 800.
  No stealth scripts and no fingerprint changes.
- Every connection goes through a loopback proxy that runs in the process. The
  proxy resolves names with the same SSRF rules and connects only to the
  addresses it checked.
- In the browser, every request and redirect hop is checked for SSRF and
  `robots.txt`, including requests from scripts, images and frames. WebSockets
  are refused. Popups, service workers and downloads are blocked. Only `GET`,
  `HEAD` and `OPTIONS` are sent.
- A 401, 403, 429, challenge, CAPTCHA or 5xx response, in the page or in anything it
  loads, stops that host for the rest of the session.
- Some stops show only in the rendered page. While a page is rendering, `fetch`,
  `crawl` and other renders in the same process send nothing new to its host, or to
  a host it redirects to. Requests already sent are not affected. So renders of one
  host run one at a time, and `browser_pages` applies across hosts. A page that
  moves to a host another render holds is dropped and rendered again at the new
  address once that host is free. A request a page makes to such a host, other than
  a navigation, is blocked. Connections the browser makes without showing the
  request (see the speculation-rules limit) are not covered.
- Chromium runs with its sandbox. If the sandbox cannot start, rendering fails
  with `BrowserError` and is not retried without it. The variable
  `MARAUDERS_BROWSER_NO_SANDBOX=1` turns the sandbox off and adds a warning to every result.
- Rendering reads the rendered `<html>` contents, so attributes on the `<html>` element are lost.

## Extraction

`extract` (`crates/marauders-core/src/extract/`) fills a schema from one page.

**Resolution per field**, in order:

1. A `json_path` selector is evaluated against the embedded JSON in the page.
   CSS selectors never read embedded JSON.
2. A CSS selector is evaluated against the HTML.
3. If a CSS selector matches nothing, the fallback runs (see below). `json_path`
   fields do not use the fallback.
4. If nothing is found: a required field fails the page with `RequiredMissing`;
   an optional field takes its default, or is listed in `missing_optional`.

**Selectors.** CSS only. XPath is not supported: `xpath` keys are rejected when a
schema is loaded. Attribute values are read with a `::attr(name)` suffix, for
example `img.hero::attr(src)`. A selector is limited to 1024 bytes and to 8
combinators, and general sibling combinators (`~`) are refused. Each field is
limited to 10 000 matches. Matching runs under a 2-second time budget that covers
the whole extraction, so a hostile page stops with an error instead of running
for a long time.

**Types.** `str` (whitespace collapsed), `int`, `float`, `bool`, `url` (resolved
against the page URL; http or https only), and `list[T]`. A coercion error on a
required field fails the page. In a list, one bad item is dropped with a warning.

**Schema files** are JSON or YAML, or a dict in Python. Unknown keys are rejected
at load time, and so are duplicate names, fields with no selector or two selectors,
and `default` values that do not match the type. A `json_path` supports `$`,
`.name`, `['name']`, `[n]` and `[*]`. Filters, recursion and slices are rejected.

**Main content** (`main_content`) removes script, style, navigation, header,
footer, aside, form and hidden elements. It returns the `article` or `main`
element if it has at least 300 characters. Otherwise it scores `div`, `section`
and `td` elements by text length times `1 - link density` and returns the best
one with at least 300 characters, or the body text.

## Adaptive selector fallback

When a CSS selector matches nothing, `extract` tries, in order:

1. **Text anchor.** The element whose visible text is a label such as `Price:`,
   and then the text of its next element sibling. The label comes from the saved
   signature or from the field's `text_anchor`.
2. **Saved signature.** The `data-testid`, `data-test`, `data-qa`, `id`, `name`
   or `itemprop` attribute recorded on an earlier run.

On every primary match, `extract` records a signature for the field. Signatures
are stored in a JSON file per schema and host, under the platform data directory
(or `Config.signature_dir`), created with user-only permissions. They do not
expire. `marauders signatures clear` removes them. A failure to write a signature
is logged and does not fail the page. The signature store is separate from the
response cache.

## Cache

- **Key.** SHA-256 of the method, the normalized URL, `accept`, `user_agent`,
  `max_body_bytes`, `max_dom_nodes`, `cookies` and `proxy`. Each of the last four
  changes the stored result, so they are part of the key.
- **What is stored.** Only results from the network with a 2xx status, a plan of
  `use_http`, a body, no redirect, and no `Set-Cookie` header. Stops, skips,
  errors and redirected results are never stored.
- **Reads.** An entry is fresh for `cache_ttl` seconds after it was stored. A hit
  still runs the robots and SSRF checks. A stop from those checks is returned.
- **Memory store** (used by Python `cache=True`): least-recently-used, at most
  1000 entries and `cache_max_bytes` in total. Calls with the same byte limit share it.
- **Disk store** (in the Rust core only): one file per key, written to a temporary
  file and then renamed. The directory is created with mode 0700 on Unix. A corrupt
  file is deleted and treated as a miss. Python does not use it, so the cache is
  in memory only.
- Cache errors are logged as warnings and treated as misses. They never fail a fetch.

## Python API

`python/marauders_map/api.py` wraps the core. The main points:

- `Config` is a checked object. Unknown names raise `ConfigError`. Durations are
  float seconds, and enum options are strings (`robots`, `ssrf`, `follow_scope`).
- `fetch(url, config, *, browser=False)` returns a `FetchResult`.
- `classify(result)` and `plan(result)` give the core's kind and plan for a result.
- `check_request(url, config)` returns a `StopReason` or `None`. It never raises for a refusal.
- `extract(result_or_html, schema, *, url=None, config=None)` and
  `main_content(result_or_html, *, url=None)` raise `ExtractionError` when the
  plan is not `use_http`: a stop, a skip, or a `needs_browser` result, which keeps its
  body but is not extracted. They never return partial data.
- `crawl(seeds, config, *, browser=False)` returns a `CrawlIterator`. It can be
  used in a `with` block; its `summary` is set once the iterator is exhausted.
- Results (`FetchResult`, `Extracted`, `CrawlSummary`) are frozen dataclasses. Errors
  derive from `MaraudersError`: `ConfigError`, `FetchError`, `ExtractionError`,
  `RequiredFieldMissing` (a subclass of `ExtractionError`), `BrowserError` and `SchemaError`.
- The package ships `py.typed`, and the API is synchronous.

## CLI

`marauders` (`python/marauders_map/cli.py`) needs the `cli` extra. Its commands:
`fetch`, `extract`, `crawl`, `main`, `doctor`, `signatures` (`list` or `clear`),
`version`, and the `--version` flag, which prints the same text as `version`.

Exit codes: 0 when every requested URL gave a usable result; 1 for an error or a
`server_error` stop; 2 for a usage error or a refused `--out`; 3 when a site
stopped a request and nothing failed; 130 on Ctrl-C. When several apply, 2 wins,
then 1, then 3, then 0. The [command line section](../README.md#command-line) of the README gives the
exit code of each stop reason.

## Logging and observability

- Rust code uses `tracing`. Each request has a span with `url`, `status`, `kind`,
  `plan` and `elapsed_ms`. Rule matches and fallbacks are logged at `debug`.
  Page bodies are never logged.
- Python uses the logger `marauders_map`. `pyo3-log` forwards Rust events to it.
  `MARAUDERS_LOG` sets the level (`error`, `warn`, `info` or `debug`). The default is `warn`.
- A finished crawl logs its summary once at `info`, and the same summary is returned.

## C ABI

`crates/marauders-ffi` exposes fetch and extraction to C. It is not published.

- Opaque handles: a configuration, a result and an extraction result. Each handle has one free function, which returns nothing. Freeing NULL is safe.
- Every function returns an error code (`MM_OK` is 0). Results come back through
  out-parameters. Input strings are UTF-8, NUL-terminated and copied before the call returns.
- A panic inside the library is caught and returned as `MM_ERR_PANIC`.
- The header is generated by cbindgen and committed. A test fails when the
  committed header is out of date. The header has `MM_ABI_VERSION`, currently 1.
- `mm_last_error` returns a string that is per thread and valid until the next call on
that thread. A handle is used by one thread at a time.
- A process that forks after its first fetch gets `MM_ERR_INTERNAL`.
- A result gives the status, body, page kind, plan, stop reason, `Retry-After`
  seconds, final URL and warnings. A stop is `MM_OK`, so read the plan.
- `mm_extract_json` takes only http and https URLs and drops their userinfo.
- Crawling, browser rendering, the response cache and YAML schemas are not in the C ABI yet.

## Versioning

The Rust result types and enums are `#[non_exhaustive]`, so new fields and
variants do not break callers. `guard`, `runtime` and the per-host turn functions
are hidden from the docs: they serve the bindings and are not part of the API.

The Python package and the `marauders-core` crate share one version, from the
workspace `Cargo.toml`. Before 1.0, breaking changes come with a minor version
bump. There is no changelog yet, and nothing is published to PyPI or crates.io. Schema files have no version field in this release.

## Runtime and concurrency

- One process-wide Tokio multi-thread runtime, created on first use. It has at
  most 8 worker threads.
- Synchronous Python calls block on the runtime with the GIL released.
- A crawl runs its frontier loop on the runtime and sends items through a bounded
  channel of 64. A slow consumer slows the crawl down. Closing the iterator
  cancels the crawl; in-flight requests finish or time out.
- Per-host limits and crawl-delay live in one in-memory registry, keyed by scheme,
  host and port. `fetch` and `crawl` share it, so repeated `fetch` calls to one
  host are spaced out.
- Each browser session runs headless Chromium through Playwright's sync API on its own
  thread, rendering one URL at a time. `browser_pages` caps how many pages render at once
  in the process.

## Retries

- Only GET requests are retried. A retry happens inside the fetch pipeline, before
  the classification rules see the response.
- Retried: connection errors, resets, DNS failures that are not refusals, and
  HTTP 500, 502, 503 and 504. A 503 with `Retry-After` waits for that time, capped at 60 s.
- Not retried: any other 4xx (403 and 429 are stops), SSRF refusals, robots refusals,
  and any attempt that would start after `total_timeout`.
- Waiting for per-host spacing (`per_host_delay`, Crawl-delay) does not count
  against `total_timeout`. One call waits at most 120 s this way; past that it
  fails with a spacing limit error (`FetchError` in Python).
- While a `Retry-After` holds a host, no page or robots request is sent to it. A
  call that cannot wait it out within its time gets a `rate_limited` stop with
  status 0.
- `check_request` takes the same per-host slot, spacing and holds for its robots
  request, and ends within `total_timeout` (spacing waits aside). Inside a
  browser render, robots requests of subresource and redirect hosts are not
  spaced, like the resources themselves.
- Attempts: one plus `retries`. Backoff doubles each time with ±20% jitter.
- A 429 is never retried. The library does not press a rate-limited site.
- The robots fetch has its own single retry.

## Behaviour notes

These are the places where behaviour differs from what the API or a reader might
expect.

| Topic | Behaviour |
|---|---|
| Tier 2 result | Without `browser=True`, the plan is `needs_browser` and the HTTP body is kept. Check `plan.kind`, not `body`. |
| Tier 4 result | A 403 is a `forbidden` stop. A 401 is a `login_wall` stop with page kind `Unknown`. A login page served with status 200 has kind `LoginRequired`. |
| Robots parser | In-house and bounded. A file with more than 1000 allow or disallow lines, or a pattern longer than 512 bytes, disallows the host. |
| XPath | Not supported. `xpath` keys are rejected at schema load. |
| Selector attributes | Written as a `::attr(name)` suffix on a CSS selector. |
| Selector limits | Matching has a 2-second time budget per extraction. |
| Signature learning (Python) | Off unless `Config(signatures=True)`. The CLI `extract` turns it on. |
| Exit codes | The `ssrf_blocked` and `redirect_limit` stops exit 3. |
| Crawl summary keys | `pages_stopped` keys are PascalCase, such as `RobotsDisallowed`. |
| `follow_scope` values | `same_host`, `same_domain` and `any` in Python; `same-host`, `same-domain` and `any` in the CLI. |
| Crawl channels | Results pass through a bounded channel of 64. Enqueue commands use an unbounded channel. |
| Browser SSRF checks | Every browser connection goes through a loopback proxy, and every request and redirect hop is checked. |
| Browser sandbox | On by default. Off only with `MARAUDERS_BROWSER_NO_SANDBOX=1`, which adds a warning to every result. |
| Disk cache | Implemented in the Rust core. Python uses the memory store only. |
| Cache key | Method, normalized URL, `accept`, `user_agent`, `max_body_bytes`, `max_dom_nodes`, `cookies` and `proxy`. |
| Cache stores | Only 2xx results that were not redirected, with a body, no `Set-Cookie` header, a request without cookies, and no `Vary` on `Cookie`, `Authorization` or `*`. A request that carries a cookie is not served from the cache. |
| Python versions | CI runs 3.10 and 3.13. 3.11 and 3.12 are declared but not run in CI. |
| Platforms | CI runs Linux x86_64 and arm64 and Windows. macOS is tested locally only. Musl is not tested. |
| CLI crawl JSON | `--json` prints one object with `items` and `summary`, in addition to `--jsonl` and `--csv`. |
| CLI `--version` | Prints the same text as `marauders version`. |
