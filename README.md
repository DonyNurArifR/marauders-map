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
| Field extraction (CSS, embedded JSON) | yes | not yet |
| Crawling, cache | not yet | not yet |
| Browser rendering, command line tool | not applicable | not yet |

## Build from source

You need Rust (the version in `rust-toolchain.toml`), Python 3.10 or newer, and [uv](https://docs.astral.sh/uv/) or another virtualenv tool.

```sh
uv venv --python 3.12 .venv
source .venv/bin/activate
uv pip install maturin pytest
maturin develop
```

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

A refusal by a site is a normal result, not an exception. Errors (bad config, network failure) raise subclasses of `MaraudersError`.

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
- Schema selectors are a restricted subset of CSS, to keep hostile pages from stalling extraction. XPath is not supported.

## License

MIT OR Apache-2.0.
