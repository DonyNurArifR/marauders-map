# marauders-scrape

A Python library for collecting public web pages, with a Rust core. It fetches
pages, works out which method each one needs, extracts fields, and crawls within
a site. When a site refuses or challenges access, it stops and says why. It does
not try to get around the refusal.

**Status: early release.** The API may still change before 1.0.

## Contents

- [Support tiers](#support-tiers)
- [Non-goals](#non-goals)
- [Install](#install)
- [Quickstart](#quickstart)
- [Command line](#command-line)
- [Limits](#limits)
- [Development](#development)
- [More documentation](#more-documentation)

## Support tiers

| Tier | Site type | Example | v1 outcome |
|---|---|---|---|
| 1 | Static or server-rendered HTML | A blog, a PHP catalogue, a WordPress article | Extracted without a browser |
| 1 | Public JSON data in HTML | Next.js `__NEXT_DATA__`, Nuxt `__NUXT__`, SvelteKit data script | Extracted from the embedded JSON |
| 2 | Client-rendered SPA | A React or Vue app whose HTML is an empty mount point | Needs `browser=True` and the `browser` extra. Without them the result is `NeedsBrowser` with no body [^1] |
| 3 | Bot challenge, CAPTCHA, rate-limit wall | An interstitial challenge page, a CAPTCHA widget | Detected; returns a stop with reason; body is not returned |
| 4 | Login-gated, paid, or terms-prohibited content | An account dashboard | Out of scope; returns `LoginRequired` or `Forbidden` |

### Notes on the table

- Tier 2 without `browser=True`: `result.plan.kind` is `"needs_browser"`. The HTTP
  body is kept on the result, so test `plan.kind` rather than `body is None`.
- Tier 4: a 403 gives the stop reason `forbidden`. A 401 gives the stop reason
  `login_wall`, and its page kind is `Unknown`, because the classification rules
  need a 200 response. A login page served with status 200 has the page kind
  `LoginRequired` and the stop reason `login_wall`.

[^1]: See [Notes on the table](#notes-on-the-table).

## Non-goals

- Evasion aimed at specific anti-bot vendors, including fingerprint spoofing
- Automated CAPTCHA solving, including third-party solving services
- Login bypass, credential storage, or reading cookies from a user's browser profile
- LLM-based extraction (a v2 plugin)
- Bindings for any language other than Python (the C ABI is built, not bound)
- Access to loopback, private, link-local or metadata addresses (blocked by default)
- Proxy rotation or proxy services (users may pass one proxy URL)
- JavaScript-heavy crawling without a browser (crawl discovers links from HTML only)
- Async Python API (sync in v1)
- Persistent crawl state across processes (resume is v2)
- Form submission, POST and any other non-GET request (GET only over HTTP; browser rendering also sends HEAD and OPTIONS)
- Custom CA bundles or trust-store selection (bundled webpki roots only)

## Install

You need Python 3.10 or newer. The package is published as `marauders-scrape`;
you import it as `marauders_map`.

```sh
python -m pip install "marauders-scrape[cli]"   # the library and the marauders command
```

Prebuilt wheels cover Linux (x86_64 and arm64 with glibc 2.17 or newer, x86_64
with musl 1.2), Windows x86_64 and macOS on Apple silicon. Other platforms,
including Intel Macs, build from source and need a Rust toolchain (on macOS, also
the Xcode Command Line Tools).

To work from a checkout (needs Rust; `rustup` installs the version named in
`rust-toolchain.toml`):

```sh
git clone https://github.com/DonyNurArifR/marauders-scrape.git
cd marauders-scrape
python3 -m venv .venv
source .venv/bin/activate            # Windows: .venv\Scripts\activate
python -m pip install -e ".[cli]"   # the Python library and the marauders command
```

Contributors install every extra with `python -m pip install -e ".[dev,browser,cli]"`.

Optional extras:

- `browser`: Playwright, for pages that need JavaScript. After installing it, run
  `playwright install chromium` once, then `marauders doctor` to check that Chromium starts.
- `cli`: typer, for the `marauders` command. Without it, the command prints the
  install command and exits with 1.

Works on Linux and Windows in CI (x86_64 and, on Linux, arm64). macOS is tested
on developer machines only.

## Quickstart

### Fetch one page

```python
from marauders_map import Config, fetch

result = fetch("https://example.com/", config=Config(per_host_delay=1.0))

if result.plan.kind == "stop":
    print("stopped:", result.plan.reason)         # e.g. robots_disallowed
elif result.plan.kind == "use_http":
    print(result.kind, result.status, len(result.body))
else:
    print(result.plan.kind)                       # needs_browser or skip
```

`fetch` returns a `FetchResult` for every outcome. A refusal from a site is a
stop in `plan`, not an exception. Errors such as a bad config or a network
failure raise an exception that derives from `MaraudersError`.

### Extract fields

A schema names the fields to pull out. It can be a dict, or a `.json`, `.yaml` or `.yml` file:

```python
from marauders_map import Config, Schema, extract, fetch

schema = Schema.load({
    "name": "product",
    "fields": {
        "title": {"css": "h1", "type": "str", "required": True},
        "price": {"css": ".price", "type": "float", "default": None},
        "tags": {"css": ".tag", "type": "list[str]"},
    },
})

result = fetch("https://example.com/p/1", config=Config(per_host_delay=1.0))
data = extract(result, schema)
print(data.fields)            # {"title": "...", "price": 19.99, "tags": [...]}
print(data.missing_optional)  # optional fields that were not found
```

- Field types: `str`, `int`, `float`, `bool`, `url`, and `list[T]` for one of those.
- A field takes one selector: `css`, or `json_path` for embedded JSON. XPath is not supported.
- Attribute values: put `::attr(name)` at the end of a CSS selector, for example
  `{"css": "img.hero::attr(src)", "type": "url"}`.
- `extract` raises `RequiredFieldMissing` when a required field is not found. It raises
  `ExtractionError` when the plan is not `use_http`: a stop, a skip, or a `needs_browser`
  page, which keeps its body but is not extracted.
- `main_content(result)` returns the main text of the page.
- Learned selectors are off by default. Pass `Config(signatures=True)` to keep
  them between runs, in the platform data directory or in `signature_dir`.

### Crawl a site

`crawl` follows links from one or more seed URLs and yields each page as it
finishes. Pages come back in completion order, which can change between runs.

```python
from marauders_map import Config, CrawlError, crawl

cfg = Config(max_pages=50, max_depth=2, per_host_delay=1.0)
with crawl(["https://example.com/"], config=cfg) as pages:
    for item in pages:
        if isinstance(item, CrawlError):
            print("error:", item.error)
        elif item.plan.kind == "use_http":
            print(item.url, item.kind)
        else:
            print(item.url, item.plan.kind)   # a stop, a skip, or needs_browser

print(pages.summary)   # counts, available once the crawl has ended
```

- Links are followed within `follow_scope` (`same_host` by default), up to
  `max_depth` and `max_pages`. Each URL gets the same robots, SSRF and per-host checks as `fetch`.
- A stop is an item, not an exception. Leaving the `with` block cancels the crawl.
- `cache=True` in `Config` keeps successful pages in memory for `cache_ttl` seconds (one hour by default).
  Pages that set cookies, stops and skips are not cached. A page is also not cached, or served
  from the cache, when its request carries a cookie or its `Vary` names `Cookie`,
  `Authorization` or `*`. The cache is not on disk.

### Pages that need a browser

Pages whose HTML is an empty shell need JavaScript. Install the `browser` extra
and pass `browser=True`:

```python
result = fetch("https://example.com/app", browser=True)

with crawl(["https://example.com/"], browser=True) as pages:
    for item in pages:
        ...
```

- Plain HTTP is still tried first. Only a page with plan `needs_browser` is
  rendered, in a fresh browser context per URL.
- A crawl renders one page at a time and follows the links the rendered page
  contains. Links that appear only after a click or a scroll are not found.
- The browser stops at a challenge, CAPTCHA, login wall, rate limit or refusal.
  It does not click through, change the fingerprint, or add a script to hide itself.
- While a page renders, nothing else in the process sends to its host, so pages of
  one host render one at a time.
- Every request the page makes, including redirects, goes through the same SSRF and
  robots checks. See [Limits](#limits) for the gaps.
- Chromium runs with its sandbox. On Ubuntu, allow it with
  `sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0`. Setting
  `MARAUDERS_BROWSER_NO_SANDBOX=1` turns the sandbox off, and every result then carries a warning.
  Use that only if you accept the risk.

### Examples

The scripts in [`examples/`](https://github.com/DonyNurArifR/marauders-scrape/tree/main/examples/) run offline. Each one starts a server on
127.0.0.1 and reads from it, so they do not contact public hosts. They run in CI on Linux and Windows.

```sh
python examples/01_fetch_and_classify.py   # plan for plain, embedded-JSON and client-rendered pages
python examples/02_extract_fields.py       # typed fields and a missing required field
python examples/03_crawl_site.py           # crawl a small site and read the summary
python examples/04_stop_reasons.py         # challenge, rate limit and login stops
```

The examples pass `ssrf="allow"` because their server is on loopback. The default
(`"block"`) refuses loopback addresses. Keep the default for real crawling.

## Command line

The `marauders` command needs the `cli` extra.

```sh
marauders fetch https://example.com/ --json
marauders extract https://example.com/p/1 --schema product.yaml --json
marauders crawl https://example.com/ --max-pages 50 --jsonl --out pages.jsonl
marauders main https://example.com/article
marauders doctor
marauders signatures list
marauders signatures clear --schema product
marauders version        # or: marauders --version
```

Run `marauders COMMAND --help` for every option.

| Command | Purpose |
|---|---|
| `fetch URL` | Fetch one page and report its kind, plan and status. `--body` includes the body. |
| `extract URL --schema FILE` | Extract the fields of a schema from one page. |
| `crawl URL [URL ...]` | Crawl from one or more seeds. `--scope`, `--sitemaps`, `--delay` and `--out` are available. |
| `main URL` | Print the main text of one page. |
| `doctor` | Check that Chromium starts and that the data directory is usable. |
| `signatures list\|clear` | Show or delete learned selectors. `clear` removes only the files the store wrote. |
| `version`, `--version` | Print the version. |

Output:

- `--json` prints one JSON object. `crawl --jsonl` prints one line per result or
  error, and a final line with the summary. `crawl --json` prints one object with
  `items` and `summary`.
- `--csv` prints a header row and one row per result (`crawl`) or one row
  (`extract`). Nested values are JSON text in their cell. A cell that starts with
  `=`, `+`, `-`, `@`, a tab or a line break gets a leading `'`, so a spreadsheet
  does not run it as a formula.
- Human-readable output escapes control characters from the page, so a page cannot
  write terminal escape sequences.
- `--out FILE` never overwrites. It exits 2 if the file exists, unless `--force` is
  given. The file appears only when the run finishes, so an error or Ctrl-C leaves none.

Options that turn a protection off:

- `fetch --no-robots` and `fetch --ssrf-allow` turn that check off for the run, and
  print a warning to stderr on every run.
- `crawl`, `extract` and `main` have no such flags.

Exit codes:

| Code | Meaning |
|---|---|
| 0 | Every requested URL produced a usable result |
| 1 | At least one error (network, extraction, schema file, internal), or a `server_error` stop |
| 2 | Usage error (bad flag, or a refused `--out`) |
| 3 | A site stopped at least one request (challenge, CAPTCHA, login, forbidden, rate limit, robots, SSRF block, redirect limit), and nothing failed |

When several apply, 2 wins over 1, 1 over 3, and 3 over 0. Ctrl-C exits 130.

A `skip`, a `needs_browser` result (without `--browser`), and an HTTP error status such
as 404 are usable results, so they exit 0. `fetch` prints a note on stderr for
`needs_browser`. `extract` and `main` exit 1 for a `needs_browser` page, because they need its body.

Logging: `MARAUDERS_LOG=info` also prints the one-line crawl summary to stderr.
The default is `warn`.

## Limits

These are facts about the current release.

**What the library refuses or does not do**

- No CAPTCHA solving, fingerprint spoofing or anti-bot evasion.
- No login handling, and no access to private or paid content.
- Plain HTTP requests are GET only. Browser rendering also sends `HEAD` and `OPTIONS` requests; other methods are refused.
- JavaScript runs only with `browser=True` and the `browser` extra. Only Chromium is supported.
- Schema selectors are a restricted subset of CSS, to keep hostile pages from
  stalling extraction. XPath is not supported.
- Crawl discovers links from HTML only, so links that appear after JavaScript runs are missed unless `browser=True` renders the page.

**Browser mode**

- Chromium's speculation-rules prefetch and prerender requests are not visible to
  request interception. Over `https` they pass the SSRF check but **not** the
  `robots.txt` check. Over plain `http` the robots check applies.
- Scripts, images and other resources load like a browser loads them. `per_host_delay`
  and Crawl-delay space the page visits, not each resource. One page is limited to
  500 requests and to five times `max_body_bytes` of downloads.
- WebRTC and QUIC (UDP, which the proxy cannot carry) are switched off with Chromium
  flags. This protection depends on Chromium honouring those flags.
- With `ssrf="allow"` the proxy connects by name, with no address check.
- `Config.proxy` cannot be combined with `browser=True`.
- `accept`, `cookies`, the response cache, `retries`, `retry_backoff` and
  `total_timeout` do not apply to rendering. A page load is tried once, within
  `browser_timeout` plus a fixed wait of at most 10 seconds.
- A host that answers 401, 403, 429, with a challenge or CAPTCHA, or with a 5xx
  stops that host for the rest of the browser session or crawl. This memory is not shared between separate
  `fetch()` calls.
- A rendered page with more than `max_dom_nodes` elements raises `ExtractionError`.

**Plain HTTP**

- `fetch()` does not remember a 429 across calls. Each call makes its own request.
  Per-host spacing (`per_host_delay`) is shared by `fetch` and `crawl` in one
  process, and so is the wait asked by a 503 or a robots.txt answer with
  `Retry-After`: until it passes (at most 60 s), a call gets a `rate_limited`
  stop and sends nothing.
- Spacing waits do not count against `total_timeout`. A call that would wait more
  than 120 s for spacing raises `FetchError`.
- Trust roots are the bundled `webpki-roots`. A private CA or a custom trust store is not supported.
- A proxy is trusted to enforce the same address rules: with a proxy, the library
  cannot pin the address of the target.

**Release and platforms**

- macOS wheels are built for Apple silicon only, outside CI.
- CI runs Python 3.10 and 3.13 on Linux (x86_64 and arm64) and Windows. Python 3.11
  and 3.12 are declared as supported but are not run in CI.
- macOS is tested on developer machines only; there are no macOS runners in CI.
- The C ABI is built and tested, and has no bindings in any language.

## Development

```sh
cargo test --workspace --locked
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo deny check
pytest -q
ruff check python tests examples scripts
ruff format --check python tests examples scripts
mypy --strict python
python scripts/check_docs.py
```

- CI runs the test matrix on Linux and Windows. The lint job (`cargo fmt`, `clippy`,
  `cargo deny`, `ruff`, `mypy`, and the docs check) runs on Linux only. Browser tests run on
  Linux, where a missing browser is a failure. Elsewhere they are skipped with the reason shown.
  `MARAUDERS_REQUIRE_BROWSER=1` makes a missing browser fail locally too.
- The Python coverage gate is 90% on Linux.
- `scripts/check_docs.py` checks that the tier table and the non-goals above match the
  copies kept in the script, and that the public documentation names no internal material.
- The examples are run by `tests/python/test_examples.py` and by CI.

### C ABI

`crates/marauders-ffi` exposes fetch and extraction to C. It is not published.

- Build: `cargo build -p marauders-ffi --release` writes a shared library and a static library to `target/release/`.
- Header: [`crates/marauders-ffi/include/marauders.h`](https://github.com/DonyNurArifR/marauders-scrape/blob/main/crates/marauders-ffi/include/marauders.h),
  generated by cbindgen and committed. `cargo test -p marauders-ffi --test header`
  fails when it is stale. Regenerate it with `MARAUDERS_WRITE_HEADER=1 cargo test -p marauders-ffi --test header`.
- Functions: `mm_config_new`, `mm_config_set_u64`, `mm_config_set_bool`, `mm_config_set_str`,
  `mm_config_free`, `mm_fetch`, `mm_result_status`, `mm_result_body`, `mm_result_kind`,
  `mm_result_plan`, `mm_result_stop_reason`, `mm_result_retry_after`, `mm_result_final_url`,
  `mm_result_warning_count`, `mm_result_warning`, `mm_result_free`, `mm_extract_json`, `mm_extracted_json`, `mm_extracted_free`,
  `mm_last_error` and `mm_error_code`.
- Every function that can fail returns an error code (`MM_OK` is 0). Results come
  back through out-parameters. Each handle has one free function, which returns nothing, and freeing NULL is safe.
- A handle is used by one thread at a time. `mm_last_error` returns a string that is per thread and stays valid until the next call on that thread.
- A process forked after its first `mm_fetch` gets `MM_ERR_INTERNAL` from `mm_fetch`.
  Start a new process instead.
- Not in the C ABI yet: crawling, browser rendering, the response cache, and YAML schemas.

## More documentation

- [`docs/architecture.md`](https://github.com/DonyNurArifR/marauders-scrape/blob/main/docs/architecture.md): layers, the fetch pipeline, the
  classification rules, and the notes on behaviour.
- [`docs/adr/`](https://github.com/DonyNurArifR/marauders-scrape/tree/main/docs/adr/): short decision records for the layers, the escalation to a
  browser, stop-and-report, and the synchronous API.
- [`CHANGELOG.md`](https://github.com/DonyNurArifR/marauders-scrape/blob/main/CHANGELOG.md): changes in each version.
- [`docs/releasing.md`](https://github.com/DonyNurArifR/marauders-scrape/blob/main/docs/releasing.md): how a release is made.

## License

Dual-licensed under MIT OR Apache-2.0 (`LICENSE-MIT`, `LICENSE-APACHE`). The bundled Public Suffix List is MPL-2.0;
see the notices in `crates/marauders-core/data/`. The licences of the Rust crates
linked into the wheels are in `THIRD-PARTY-NOTICES.txt`.
