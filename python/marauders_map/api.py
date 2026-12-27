"""Public functions and `Config` (PLAN 4.16).

Stop outcomes are values: `fetch` returns a `FetchResult` whose plan is a
`StopPlan`, and `check_request` returns a `StopReason`. Neither raises.
"""

from __future__ import annotations

import logging
import os
import pathlib
import re
import sys
import weakref
from collections.abc import Sequence
from dataclasses import replace
from typing import TYPE_CHECKING, cast

from marauders_map import _native
from marauders_map.errors import ConfigError, ExtractionError, MaraudersError
from marauders_map.schema import Schema
from marauders_map.types import (
    CrawlError,
    CrawlSummary,
    Extracted,
    FetchResult,
    Plan,
    SiteKind,
    StopReason,
    crawl_error_from_native,
    crawl_summary_from_native,
    extracted_from_native,
    fetch_result_from_native,
    plan_from_native,
    stop_reason_from_native,
)

if TYPE_CHECKING:
    from marauders_map.browser import BrowserSession, CrawlFallback

_FIELDS = (
    "connect_timeout",
    "read_idle_timeout",
    "total_timeout",
    "max_body_bytes",
    "max_redirects",
    "user_agent",
    "accept",
    "proxy",
    "robots",
    "ssrf",
    "cookies",
    "per_host_concurrency",
    "per_host_delay",
    "max_depth",
    "max_pages",
    "follow_scope",
    "follow_nofollow",
    "sitemaps",
    "cache",
    "cache_ttl",
    "cache_max_bytes",
    "signatures",
    "signature_dir",
    "retries",
    "retry_backoff",
    "max_dom_nodes",
    "max_crawl_duration",
    "browser_pages",
    "browser_timeout",
    "browser_wait_selector",
)


# Fields where `None` means "use the core default". Every other field rejects
# `None` with a ConfigError.
_OPTIONAL = frozenset({"user_agent", "accept", "proxy", "browser_wait_selector", "signature_dir"})

# Fields the native layer never sees. The signature store is chosen per
# `extract` call (PLAN 4.14), so these only shape what `extract` does.
_PYTHON_ONLY = frozenset({"signatures", "signature_dir"})


class Config:
    """Settings for fetch and check_request (PLAN 4.4.1).

    Durations are float seconds. `None` for `user_agent`, `accept`, `proxy`
    or `browser_wait_selector` means the core default; `None` for any other
    field is a `ConfigError`. Assigning an unknown attribute is a `ConfigError`.

    `signatures=True` turns on the signature store for `extract` (PLAN 4.14):
    learned selectors are kept in `signature_dir`, or in the platform data
    directory when that is `None` (see `_default_signature_dir`). `fetch` and
    `check_request` ignore it.

    `cache=True` attaches the process-wide in-memory store (PLAN 4.15). Stores
    are shared by `cache_max_bytes`, so calls with the same limit see each other's
    entries. Entries expire after `cache_ttl` (0 disables reads). Only plain
    successful pages are stored; a response that sets cookies, a stop and a skip
    are not.

    Raises `ConfigError` for an unknown name, a value of the wrong type, a value
    out of range, or a non-finite duration.

    `repr()` shows the proxy without its credentials.
    """

    def __init__(
        self,
        *,
        connect_timeout: float = 10.0,
        read_idle_timeout: float = 15.0,
        total_timeout: float = 30.0,
        max_body_bytes: int = 10 * 1024 * 1024,
        max_redirects: int = 5,
        user_agent: str | None = None,
        accept: str | None = None,
        proxy: str | None = None,
        robots: str = "respect",
        ssrf: str = "block",
        cookies: bool = True,
        per_host_concurrency: int = 2,
        per_host_delay: float = 1.0,
        max_depth: int = 3,
        max_pages: int = 100,
        follow_scope: str = "same_host",
        follow_nofollow: bool = False,
        sitemaps: bool = False,
        cache: bool = False,
        cache_ttl: float = 3600.0,
        cache_max_bytes: int = 256 * 1024 * 1024,
        signatures: bool = False,
        signature_dir: str | os.PathLike[str] | None = None,
        retries: int = 2,
        retry_backoff: float = 0.5,
        max_dom_nodes: int = 500_000,
        max_crawl_duration: float = 3600.0,
        browser_pages: int = 2,
        browser_timeout: float = 30.0,
        browser_wait_selector: str | None = None,
        **unknown: object,
    ) -> None:
        if unknown:
            names = ", ".join(sorted(unknown))
            raise ConfigError(f"unknown option(s): {names}")
        self.connect_timeout = connect_timeout
        self.read_idle_timeout = read_idle_timeout
        self.total_timeout = total_timeout
        self.max_body_bytes = max_body_bytes
        self.max_redirects = max_redirects
        self.user_agent = user_agent
        self.accept = accept
        self.proxy = proxy
        self.robots = robots
        self.ssrf = ssrf
        self.cookies = cookies
        self.per_host_concurrency = per_host_concurrency
        self.per_host_delay = per_host_delay
        self.max_depth = max_depth
        self.max_pages = max_pages
        self.follow_scope = follow_scope
        self.follow_nofollow = follow_nofollow
        self.sitemaps = sitemaps
        self.cache = cache
        self.cache_ttl = cache_ttl
        self.cache_max_bytes = cache_max_bytes
        self.signatures = signatures
        self.signature_dir = signature_dir
        self.retries = retries
        self.retry_backoff = retry_backoff
        self.max_dom_nodes = max_dom_nodes
        self.max_crawl_duration = max_crawl_duration
        self.browser_pages = browser_pages
        self.browser_timeout = browser_timeout
        self.browser_wait_selector = browser_wait_selector

    def __setattr__(self, name: str, value: object) -> None:
        if name not in _FIELDS:
            raise ConfigError(f"unknown option {name!r}")
        if name in ("signatures", "cache") and not isinstance(value, bool):
            raise ConfigError(f"{name} must be a bool")
        if name == "cache_max_bytes" and (
            isinstance(value, bool) or not isinstance(value, int) or value < 0
        ):
            raise ConfigError("cache_max_bytes must be a non-negative int")
        if name == "signature_dir":
            _check_signature_dir(value)
        object.__setattr__(self, name, value)

    def _options(self) -> dict[str, object]:
        # Optional fields that are None are left out, so the core default applies.
        options: dict[str, object] = {}
        for name in _FIELDS:
            if name in _PYTHON_ONLY:
                continue
            value = getattr(self, name)
            if value is None and name in _OPTIONAL:
                continue
            options[name] = value
        return options

    def __repr__(self) -> str:
        shown: list[str] = []
        for name in _FIELDS:
            value = getattr(self, name)
            if name == "proxy" and value is not None:
                value = _redact_proxy(str(value))
            shown.append(f"{name}={value!r}")
        return f"Config({', '.join(shown)})"


def _redact_proxy(proxy: str) -> str:
    """The proxy as scheme://host[:port], without any userinfo.

    An unencoded `#`, `?` or `/` in the password would end a URL parser's
    authority early, so when `@` appears anywhere, only what follows the last
    `@` is kept.
    """
    scheme, sep, rest = proxy.partition("://")
    if not sep:
        return "<unparseable proxy>"
    if "@" in rest:
        rest = rest.rpartition("@")[2]
    hostport = re.split(r"[/?#]", rest, maxsplit=1)[0]
    return f"{scheme}://{hostport}"


def _config_options(config: Config | None) -> dict[str, object]:
    if config is None:
        return Config()._options()
    if not isinstance(config, Config):
        raise ConfigError(f"config must be a Config, not {type(config).__name__}")
    return config._options()


def fetch(url: str, config: Config | None = None, *, browser: bool = False) -> FetchResult:
    """Fetch one URL. Refusals come back as a `StopPlan`, not an exception.

    The result of a `NeedsBrowser` fetch keeps its HTTP body; test `plan.kind`
    to decide what to do with it.

    With `browser=True`, a `needs_browser` result is rendered with headless
    Chromium (PLAN 4.11, needs the `browser` extra) and the rendered page is
    returned. Every request the page makes passes the SSRF and robots rules,
    within the limits listed in the README.

    Raises `ConfigError` for a bad config, `FetchError` for a failed request, a
    URL that is not a clean string or a rendered page over `max_body_bytes`,
    and `BrowserError` when the browser is missing or fails.
    """
    result = fetch_result_from_native(_native.fetch(url, _config_options(config)))
    if not browser or result.plan.kind != "needs_browser":
        return result
    from marauders_map.browser import BrowserSession

    with BrowserSession(config or Config()) as session:
        rendered = session.render(result.final_url)
    warnings = tuple(dict.fromkeys(result.warnings + rendered.warnings))
    return replace(rendered, url=result.url, warnings=warnings)


def _check_result(result: object) -> FetchResult:
    if not isinstance(result, FetchResult):
        raise MaraudersError(f"expected a FetchResult, not {type(result).__name__}")
    return result


def classify(result: FetchResult) -> SiteKind:
    """Return the kind of a result. A result with no body returns its stored kind.

    Raises `ConfigError` for a status out of range or malformed headers, and
    `FetchError` for a final URL that is not a clean string.
    """
    result = _check_result(result)
    if result.body is None:
        return result.kind
    kind = _native.classify(result.final_url, result.status, result.headers, result.body)
    return cast(SiteKind, kind)


def plan(result: FetchResult) -> Plan:
    """Return the plan of a result. A result with no body returns its stored plan.

    Raises the same exceptions as `classify`.
    """
    result = _check_result(result)
    if result.body is None:
        return result.plan
    return plan_from_native(
        _native.plan(result.final_url, result.status, result.headers, result.body)
    )


def check_request(url: str, config: Config | None = None) -> StopReason | None:
    """Return the stop for `url`, or `None` when it may be requested.

    A refusal (SSRF, robots) is returned, not raised. Raises `ConfigError` for a
    bad config and `FetchError` for a URL that is not a clean string or has no
    host.
    """
    data = _native.check_request(url, _config_options(config))
    return None if data is None else stop_reason_from_native(data)


def _default_signature_dir() -> pathlib.Path:
    """The platform data directory for signatures (PLAN 15).

    macOS: `~/Library/Application Support`; Windows: `%APPDATA%`; elsewhere:
    `$XDG_DATA_HOME` when it is absolute, else `~/.local/share`. This only
    computes the path; nothing is created.
    """
    if sys.platform == "darwin":
        base = pathlib.Path.home() / "Library" / "Application Support"
    elif sys.platform == "win32":
        appdata = os.environ.get("APPDATA")
        base = pathlib.Path(appdata) if appdata else pathlib.Path.home() / "AppData" / "Roaming"
    else:
        xdg = os.environ.get("XDG_DATA_HOME", "")
        base = pathlib.Path(xdg) if os.path.isabs(xdg) else pathlib.Path.home() / ".local" / "share"
    return base / "marauders-map" / "signatures"


def _check_signature_dir(value: object) -> None:
    """`signature_dir` is None, or a non-empty string or path (`~` is expanded at use)."""
    if value is None:
        return
    if not isinstance(value, (str, os.PathLike)):
        raise ConfigError("signature_dir must be a string, a path or None")
    if not os.fspath(value):
        raise ConfigError("signature_dir must not be empty")


def _signature_dir(config: Config | None) -> str | None:
    """The signature store directory for `extract`, or None when no store is used."""
    if config is None:
        return None
    if not isinstance(config, Config):
        raise ConfigError(f"config must be a Config, not {type(config).__name__}")
    if not config.signatures:
        return None
    directory = config.signature_dir
    if directory is None:
        return str(_default_signature_dir())
    return os.path.expanduser(os.fspath(directory))


def _body_of(result: FetchResult, function: str) -> str:
    """The body of a result that is complete as text.

    Only the `use_http` plan qualifies. A `needs_browser` body is partial, and a
    stop or skip has no body; each raises `ExtractionError` (PLAN 4.16, G101).
    """
    kind = result.plan.kind
    if result.body is None or kind != "use_http":
        raise ExtractionError(f"{function} needs a complete result; plan is {kind!r}")
    return result.body


def extract(
    result_or_html: FetchResult | str,
    schema: Schema,
    *,
    url: str | None = None,
    config: Config | None = None,
) -> Extracted:
    """Extract the fields of `schema` from a fetch result or from raw HTML.

    A `FetchResult` supplies its body and its final URL (relative links resolve
    against it). Raw HTML needs `url`, which must be a clean http or https URL.
    Only a `use_http` result is extracted. A stop or a skip (no body) and a
    `needs_browser` result (its HTTP body is partial) each raise `ExtractionError`
    naming the plan kind.

    `config` matters only for `signatures`: with it on, learned selectors are
    read and written in the signature store (PLAN 4.14). With no config, nothing
    is learned.

    Raises `RequiredFieldMissing` when a required field is not found,
    `ExtractionError` for a coercion failure, a page past the parse limits, or a
    result with no body, `ConfigError` for raw HTML without `url`, and
    `FetchError` for a URL that is not clean.
    """
    if not isinstance(schema, Schema):
        raise ConfigError(f"schema must be a Schema, not {type(schema).__name__}")
    if isinstance(result_or_html, FetchResult):
        if url is not None:
            raise ConfigError("url is taken from the result; do not pass url with a FetchResult")
        html = _body_of(result_or_html, "extract")
        page_url = result_or_html.final_url
    elif isinstance(result_or_html, str):
        if url is None:
            raise ConfigError("extract needs url= when given raw HTML")
        html, page_url = result_or_html, url
    else:
        given = type(result_or_html).__name__
        raise ConfigError(f"extract needs a FetchResult or str, not {given}")
    data = _native.extract(html, page_url, schema._native, _signature_dir(config))
    return extracted_from_native(data)


def main_content(result_or_html: FetchResult | str, *, url: str | None = None) -> str:
    """Return the main content of a fetch result or raw HTML as plain text (PLAN 4.13).

    Paragraphs are separated by one blank line. `url` is accepted for symmetry
    with `extract`; the text does not depend on it. Only a `use_http` result is
    accepted: a stop, a skip or a `needs_browser` result raises `ExtractionError`.
    """
    if isinstance(result_or_html, FetchResult):
        html = _body_of(result_or_html, "main_content")
    elif isinstance(result_or_html, str):
        html = result_or_html
    else:
        raise ConfigError(
            f"main_content needs a FetchResult or str, not {type(result_or_html).__name__}"
        )
    return _native.main_content(html)


# Bounds on what a caller can hand to the crawl in one call (see `_enqueue`).
_MAX_SEEDS = 10_000
_MAX_ENQUEUE_URLS = 1_000
_MAX_DEPTH = 65_535
_log = logging.getLogger(__name__)
# How long `CrawlIterator.__next__` waits inside Rust before it returns to Python.
# Ctrl-C is delivered between these waits, so this bounds the interrupt delay.
_POLL_SECONDS = 0.1


class CrawlIterator:
    """Iterator over the results of a crawl (PLAN 4.10, 4.16).

    Each item is a `FetchResult` or a `CrawlError`. Stops and skips are
    `FetchResult` values, not errors. The order is completion order and is not
    stable between runs. `summary` is `None` until the iterator is exhausted.

    The crawl runs in the background while you iterate. Closing the iterator
    (`close()`, leaving a `with` block, or garbage collection) cancels it: no new
    request starts and the in-flight tasks are aborted. A second thread that
    calls `next()` while another is waiting gets `MaraudersError`.

    Ctrl-C interrupts a waiting `next()`. Iterators do not survive a fork: after
    `os.fork()`, `next()` raises `MaraudersError`, and `close()` and `_enqueue`
    do not hang.

    Idle protocol (PLAN 4.10.4). When nothing is queued or in flight the crawl
    waits for you. It ends only when you ask for the next item and nothing was
    enqueued since the last time it waited. So while you hold an item, the crawl
    cannot end; URLs you enqueue for that item are fetched before it does.

    `_enqueue` is private. It offers URLs to the running crawl, which applies
    scope, dedup, `max_depth`, `max_pages`, robots and SSRF exactly as for links
    it found itself (PLAN 4.10.4).

    With `browser=True`, a `needs_browser` page is rendered while you wait in
    `next()`, one page at a time, and you get the rendered result instead of
    the placeholder. A render that fails is a `CrawlError` item. The links of a
    rendered page are offered back to the crawl. A missing or broken browser
    raises `BrowserError` from `next()`.
    """

    __slots__ = ("__weakref__", "_depth", "_fallback", "_native", "_summarised")

    def __init__(self, native: _native.CrawlStream, fallback: CrawlFallback | None = None) -> None:
        self._native = native
        self._fallback = fallback
        if fallback is not None:
            weakref.finalize(self, fallback.close, wait=False)
        # Depth of the item `__next__` returned last (PLAN 4.10.4). Private: the
        # browser fallback enqueues its links at this depth + 1.
        self._depth = 0
        self._summarised = False

    def __iter__(self) -> CrawlIterator:
        return self

    def __next__(self) -> FetchResult | CrawlError:
        fallback = self._fallback
        try:
            item = self._next_item()
        except StopIteration:
            if fallback is not None:
                fallback.close()
            self._log_summary()
            raise
        if (
            fallback is not None
            and isinstance(item, FetchResult)
            and item.plan.kind == "needs_browser"
        ):
            return fallback.resolve(item, self)
        return item

    def _next_item(self) -> FetchResult | CrawlError:
        while True:
            state, payload = self._native.poll(_POLL_SECONDS)
            if state in ("item", "error") and payload is not None:
                self._depth = int(payload["depth"])
                if state == "item":
                    return fetch_result_from_native(payload)
                return crawl_error_from_native(payload)
            if state == "ended":
                raise StopIteration
            # "pending": nothing yet. Returning to Python here lets Ctrl-C run.

    def _log_summary(self) -> None:
        """Emit the summary of a finished crawl as one info line (PLAN 4.18). Once per crawl."""
        if self._summarised:
            return
        self._summarised = True
        summary = self.summary
        if summary is None:
            return
        stopped = ", ".join(f"{k}: {v}" for k, v in sorted(summary.pages_stopped.items()))
        _log.info(
            "crawl summary: pages_ok=%d pages_stopped={%s} pages_skipped=%d "
            "pages_needs_browser=%d errors=%d from_cache=%d elapsed=%.3fs "
            "urls_discovered=%d urls_dropped_by_scope=%d urls_dropped_by_limit=%d",
            summary.pages_ok,
            stopped,
            summary.pages_skipped,
            summary.pages_needs_browser,
            summary.errors,
            summary.from_cache,
            summary.elapsed,
            summary.urls_discovered,
            summary.urls_dropped_by_scope,
            summary.urls_dropped_by_limit,
        )

    @property
    def summary(self) -> CrawlSummary | None:
        """The counts of the crawl, once it has ended; `None` before then or after `close`."""
        data = self._native.summary()
        if data is None:
            return None
        summary = crawl_summary_from_native(data)
        return summary if self._fallback is None else self._fallback.adjust(summary)

    @property
    def _browser(self) -> BrowserSession | None:
        return None if self._fallback is None else self._fallback.session

    def close(self) -> None:
        """Cancel the crawl. Later calls to `next()` end the iteration."""
        self._native.close()
        if self._fallback is not None:
            self._fallback.close()

    def __enter__(self) -> CrawlIterator:
        return self

    def __exit__(self, *exc_info: object) -> None:
        self.close()

    def _enqueue(self, urls: Sequence[str], depth: int) -> int:
        """Offer `urls` to the crawl at `depth` (private; used by the browser fallback).

        Returns how many of `urls` parse as URLs and were handed to the frontier.
        Limits (scope, `max_depth`, `max_pages`, dedup) apply when the frontier
        takes them, so a URL can be returned here and still not be fetched.

        Raises `TypeError` for a non-list of str or a non-int depth, `ConfigError`
        for a depth outside 0..65535 or more than 1000 URLs, and `MaraudersError`
        when the crawl has ended.
        """
        if isinstance(urls, (str, bytes)) or not isinstance(urls, (list, tuple)):
            raise TypeError("urls must be a list or tuple of str")
        if len(urls) > _MAX_ENQUEUE_URLS:
            raise ConfigError(f"at most {_MAX_ENQUEUE_URLS} URLs per call")
        for url in urls:
            if not isinstance(url, str):
                raise TypeError("every URL must be a str")
        if isinstance(depth, bool) or not isinstance(depth, int):
            raise TypeError("depth must be an int")
        if not 0 <= depth <= _MAX_DEPTH:
            raise ConfigError(f"depth must be between 0 and {_MAX_DEPTH}")
        return self._native.enqueue(list(urls), depth)


def crawl(
    seeds: Sequence[str],
    config: Config | None = None,
    *,
    browser: bool = False,
) -> CrawlIterator:
    """Start a crawl from `seeds` and return an iterator over its results.

    Seeds are depth 0 and set the scope origin (the first seed). The crawl starts
    when `crawl()` is called: its first requests begin at once. Finished results
    wait in a short buffer until you iterate, so a slow consumer slows the crawl
    down rather than losing results. It follows links within `config.follow_scope`,
    `max_depth` and `max_pages`. Each URL goes through the same robots, SSRF and
    per-host limits as `fetch`.

    Raises `TypeError` when `seeds` is not a list or tuple of str, `ConfigError`
    for a bad config or more than 10,000 seeds, `FetchError` naming the index of
    a seed that is not a clean http or https URL, and `BrowserError` for
    `browser=True` without the `browser` extra or with `Config.proxy` set.
    """
    if not isinstance(seeds, (list, tuple)):
        raise TypeError(f"seeds must be a list or tuple of str, not {type(seeds).__name__}")
    if len(seeds) > _MAX_SEEDS:
        raise ConfigError(f"at most {_MAX_SEEDS} seeds")
    for seed in seeds:
        if not isinstance(seed, str):
            raise TypeError("every seed must be a str")
    options = _config_options(config)
    fallback = None
    if browser:
        from marauders_map.browser import CrawlFallback

        fallback = CrawlFallback(config or Config())
    return CrawlIterator(_native.CrawlStream(list(seeds), options), fallback)


__all__ = [
    "Config",
    "CrawlIterator",
    "check_request",
    "classify",
    "crawl",
    "extract",
    "fetch",
    "main_content",
    "plan",
]
