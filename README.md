# marauders-map

A Python web scraping library with a Rust core. It fetches public web pages, classifies them, and stops with a clear reason when a site refuses or challenges access.

**Status: early development.** Not on PyPI yet, and the API may change.

## What it does

- Uses the cheapest method that works: plain HTTP first.
- Respects `robots.txt` by default, and limits concurrency and request rate per host.
- Blocks requests to private, loopback and metadata addresses by default (SSRF protection).
- Detects bot challenges, CAPTCHAs, login walls and rate limits. It reports them and does **not** try to get around them.

## What works today

| Feature | Rust core | Python |
|---|---|---|
| Fetch, redirects, retries, size and time limits | yes | yes |
| Page classification and stop reasons | yes | yes |
| `robots.txt` and SSRF checks | yes | yes |
| Field extraction (CSS, embedded JSON) | yes | yes |
| Crawling (scope, depth and page limits, sitemaps) | yes | yes |
| Response cache (in memory, per process) | yes | yes |
| Browser rendering (headless Chromium, optional) | – | yes |
| Command line tool (`marauders`, `cli` extra) | – | yes |

## Build from source

You need Rust (the version in `rust-toolchain.toml`), Python 3.10 or newer, and [uv](https://docs.astral.sh/uv/) or another virtualenv tool.

```sh
uv venv --python 3.12 .venv
source .venv/bin/activate
uv pip install -e ".[dev,browser,cli]"
```

The editable install builds the Rust extension with maturin, so the commands under Develop work straight after it.

## Use

```python
from marauders_map import Config, fetch

result = fetch("https://example.com/", config=Config(per_host_delay=1.0))

if result.plan.kind == "stop":
    print("stopped:", result.plan.reason)   # e.g. robots_disallowed
elif result.plan.kind == "use_http":
    print(result.kind, result.status, len(result.body))
else:
    print(result.plan.kind)                 # needs_browser or skip
```

### Extract fields

A schema names the fields to pull out. It can be a dict or a `.yaml` or `.json` file:

```python
from marauders_map import Config, Schema, extract, fetch

schema = Schema.load({
    "name": "product",
    "fields": {
        "title": {"css": "h1", "type": "str", "required": True},
        "price": {"css": ".price", "type": "float", "default": None},
    },
})

result = fetch("https://example.com/p/1", config=Config(per_host_delay=1.0))
data = extract(result, schema)
print(data.fields)            # {"title": "...", "price": 19.99}
print(data.missing_optional)  # optional fields that were not found
```

`extract` raises `RequiredFieldMissing` when a required field is not found. Pass `Config(signatures=True)` to `extract(..., config=...)` to keep learned selectors between runs, in the platform data directory or in `signature_dir`. Without that config, `extract` learns nothing. `main_content(result)` returns the page's main text.

A refusal by a site is a normal result, not an exception. Errors (bad config, network failure) raise subclasses of `MaraudersError`.

### Crawl a site

`crawl` follows links from one or more seed URLs and yields each page as it finishes. Pages come back in completion order.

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

print(pages.summary)  # counts, once the crawl has ended
```

Links are followed within `follow_scope` (the same host by default), up to `max_depth` and `max_pages`. Each URL goes through the same `robots.txt`, SSRF and per-host checks as `fetch`. A stop is an item, not an exception. Leaving the `with` block (or calling `close()`) cancels the crawl.

Pass `cache=True` to `Config` to keep successful pages in memory for `cache_ttl` seconds (one hour by default). Calls with the same `cache_max_bytes` share the cache. Responses that set cookies, stops and skips are never cached. The cache is not on disk yet.

By default pages are fetched without JavaScript. A page that needs a browser is returned with its plan (`needs_browser`) and its links are not followed. Pass `browser=True` to render such pages.

### Render pages that need a browser

```sh
uv pip install -e ".[dev,browser]"
playwright install chromium        # once
python -m marauders_map.doctor     # checks that Chromium starts
```

```python
result = fetch("https://example.com/app", browser=True)

with crawl(["https://example.com/"], browser=True) as pages:
    for item in pages:
        ...
```

Plain HTTP is still tried first; only a `needs_browser` page is rendered, one fresh browser context per URL. A crawl renders one page at a time and follows the links it finds in the rendered page. Links that appear only after a click or scroll are not found. A challenge, CAPTCHA, login wall or blocked response after rendering is a stop: the page is not interacted with, and no fingerprint is changed and no script added to hide the browser.

#### What a rendered page may reach

All HTTP and TCP traffic of the browser goes through a filtering proxy on loopback that runs inside your process. It resolves names with the same SSRF rules as `fetch` and connects only to the addresses it checked. On top of that, each request and redirect hop is checked against SSRF and `robots.txt` before it is sent. WebSockets are refused: those of the page and its frames by Playwright, and `ws`/`wss` from web workers by a `Content-Security-Policy: connect-src http: https: data: blob:` added to documents and worker scripts (it only tightens the site's own policy). Popups are closed, service workers are blocked, downloads are refused, and only `GET`, `HEAD` and `OPTIONS` are sent, so a page that loads its data with `POST` renders incompletely.

A host that answers 401, 403, 429, a challenge or a server error, to a page or to anything the page loads, gets nothing more from that browser session or crawl. This memory is not shared between separate `fetch()` calls.

Chromium runs with its sandbox. If the system does not allow that, rendering fails with a `BrowserError` that says so; it is never retried without the sandbox. On Ubuntu, allow it with `sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0`. If you accept that a page exploiting a browser bug would then run on your machine, set `MARAUDERS_BROWSER_NO_SANDBOX=1`; every result then carries a warning.

Known gaps and limits:

- Chromium's speculation-rules prefetch and prerender requests are not visible to request interception. Over `https` they pass the SSRF check but **not** the `robots.txt` check.
- A rendered page loads its scripts, images and other resources like a browser does: `per_host_delay` and Crawl-delay space the page visits, not each resource. One page is limited to 500 requests and to five times `max_body_bytes` downloaded.
- WebRTC and QUIC (UDP, which a proxy cannot carry) are switched off with Chromium flags. The protection depends on Chromium honouring them.
- With `ssrf="allow"` the proxy connects by name, with no address check.
- `Config.proxy` cannot be combined with `browser=True`. `accept`, `cookies`, the response cache, `retries`, `retry_backoff` and `total_timeout` do not apply to rendering: a page load is tried once, within `browser_timeout` plus a fixed wait of at most 10 seconds.
- `max_redirects` counts, for one rendered page, each HTTP redirect of the page and each further navigation its scripts start. One more is a `redirect_limit` stop. Redirects already followed by the plain HTTP request are not counted again. A rendered page with more than `max_dom_nodes` elements raises `ExtractionError`.
- For what a page loads, stops are judged from the status and headers only, not the body.

## Command line

The `marauders` command needs the `cli` extra: `uv pip install -e ".[cli]"` or `pip install "marauders-map[cli]"`. Without it, the command prints how to install the extra and exits 1.

```sh
marauders fetch https://example.com/ --json
marauders extract https://example.com/p/1 --schema product.yaml --json
marauders crawl https://example.com/ --max-pages 50 --jsonl --out pages.jsonl
marauders main https://example.com/article
marauders doctor
marauders signatures list
marauders signatures clear --schema product
```

Run `marauders COMMAND --help` for every option.

- `fetch --no-robots` and `fetch --ssrf-allow` turn a check off for that run and print a warning on every run. `crawl`, `extract` and `main` have no such flags.
- `--json` prints one JSON object. `crawl --jsonl` prints one line per result or error, and the last line is the summary. `crawl --json` prints one object with `items` and `summary`.
- `--csv` prints a header row and one row per result (`crawl`) or one row (`extract`). Nested values are JSON text in their cell. A cell that starts with `=`, `+`, `-`, `@`, a tab, a carriage return or a line feed (ignoring leading spaces and line feeds) gets a leading `'`, so a spreadsheet does not run it as a formula.
- Human-readable output escapes control characters from the page, so a page cannot write terminal escape sequences.
- `--out FILE` never overwrites a file: the command exits 2 when the file exists. `--force` replaces it. The file is published only when the run finishes; an error or Ctrl-C leaves no partial file.
- Exit codes: 0, every requested URL gave a usable result; 1, an error (network, extraction, schema file or internal) or a `server_error` stop; 2, a usage error (bad flag or a refused `--out`); 3, a site stopped a request (challenge, CAPTCHA, login, forbidden, rate limit, robots, SSRF block or redirect limit) and nothing failed. When several apply, 2 wins over 1, 1 over 3 and 3 over 0. Ctrl-C exits 130.
- `MARAUDERS_LOG=info` also prints the one-line crawl summary to stderr. `warn` is the default.
- `marauders doctor` checks that Chromium starts and that the data directory is usable. It exits 1 when either check fails.
- `marauders signatures clear` deletes only the signature files the store wrote. Other files in the directory are left alone.

## C ABI

The `marauders-ffi` crate exposes fetch and extraction to C. It is not published to crates.io (`publish = false`). It has no bindings for other languages.

- Build: `cargo build -p marauders-ffi --release` writes a shared library and a static library to `target/release/`. The static library needs the system libraries it depends on. List them with `cargo rustc -p marauders-ffi --release --lib --crate-type staticlib -- --print native-static-libs` (on macOS this includes frameworks such as Security).
- Header: [`crates/marauders-ffi/include/marauders.h`](crates/marauders-ffi/include/marauders.h). It is generated by cbindgen 0.29.4 and committed. `cargo test -p marauders-ffi --test header` fails when it is stale. Regenerate it with `MARAUDERS_WRITE_HEADER=1 cargo test -p marauders-ffi --test header`.
- Functions: `mm_config_new`, `mm_config_set_u64`, `mm_config_set_bool`, `mm_config_set_str`, `mm_config_free`, `mm_fetch`, `mm_result_status`, `mm_result_body`, `mm_result_kind`, `mm_result_free`, `mm_extract_json`, `mm_extracted_json`, `mm_extracted_free`, `mm_last_error` and `mm_error_code`.
- Functions that can fail return an error code (`MM_OK` is 0). Results come back through out-parameters. Each handle has one free function, and freeing NULL is safe. A string borrowed from a handle is valid until that handle is freed.
- Strings passed in are UTF-8 and NUL-terminated, and are copied before the call returns.
- A panic inside the library is caught and returned as `MM_ERR_PANIC`. Invalid UTF-8, NULL pointers and invalid configuration are error codes.
- A handle is used by one thread at a time. `mm_last_error` is per thread.
- A process forked after its first `mm_fetch` gets `MM_ERR_INTERNAL` from `mm_fetch`. Start a new process instead.
- Not in the C ABI yet: crawling, browser rendering, the response cache, and schemas in YAML.
- Leak check: `tests/rust/ffi_smoke.c` runs under valgrind in Linux CI and under `leaks` on macOS. The test skips with the reason printed on Windows, or where no C compiler or leak tool is installed.

## Develop

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
pytest -q
ruff check python tests
mypy --strict python
```

CI runs on Linux and Windows; the browser tests run on Linux. macOS is tested locally. Browser tests are skipped when Playwright or Chromium is missing, unless `MARAUDERS_REQUIRE_BROWSER=1`.

Design notes are in [`docs/adr/`](docs/adr/).

## Limits

- No CAPTCHA solving, fingerprint spoofing or anti-bot evasion.
- No login handling and no access to private or paid content.
- GET requests only.
- JavaScript runs only with `browser=True` (optional `browser` extra, Chromium only).
- Schema selectors are a restricted subset of CSS, to keep hostile pages from stalling extraction. XPath is not supported.

## License

MIT OR Apache-2.0.
