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
| Browser rendering, command line tool | not yet | not yet |

## Build from source

You need Rust (the version in `rust-toolchain.toml`), Python 3.10 or newer, and [uv](https://docs.astral.sh/uv/) or another virtualenv tool.

```sh
uv venv --python 3.12 .venv
source .venv/bin/activate
uv pip install -e ".[dev]"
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

Limits of the crawl: pages are fetched over plain HTTP, so links that appear only after JavaScript runs are not found. A page that needs a browser is returned with its plan (`needs_browser`) and its links are not followed. `browser=True` is not available yet.

## Develop

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
pytest -q
ruff check python tests
mypy --strict python
```

CI runs on Linux and Windows. macOS is tested locally.

Design notes are in [`docs/adr/`](docs/adr/).

## Limits

- No CAPTCHA solving, fingerprint spoofing or anti-bot evasion.
- No login handling and no access to private or paid content.
- GET requests only.
- Crawling does not render JavaScript. Pages that need a browser are returned as `needs_browser` and their links are not followed.
- Schema selectors are a restricted subset of CSS, to keep hostile pages from stalling extraction. XPath is not supported.

## License

MIT OR Apache-2.0.
