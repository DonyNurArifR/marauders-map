"""Public functions and `Config` (PLAN 4.16).

Stop outcomes are values: `fetch` returns a `FetchResult` whose plan is a
`StopPlan`, and `check_request` returns a `StopReason`. Neither raises.
"""

from __future__ import annotations

from typing import cast

from marauders_map import _native
from marauders_map.errors import BrowserError, ConfigError
from marauders_map.types import (
    FetchResult,
    Plan,
    SiteKind,
    StopReason,
    fetch_result_from_native,
    plan_from_native,
    stop_reason_from_native,
)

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
    "retries",
    "retry_backoff",
    "max_dom_nodes",
    "max_crawl_duration",
    "browser_pages",
    "browser_timeout",
    "browser_wait_selector",
)


class Config:
    """Settings for fetch and check_request (PLAN 4.4.1).

    Durations are float seconds. `None` for `user_agent`, `accept`, `proxy`
    or `browser_wait_selector` means the core default. Unknown names raise `ConfigError`. Values are
    checked by the native module, which raises `ConfigError` for a value out of
    range, of the wrong type, or not a finite number.

    `cache=True` and `signatures=True` raise `ConfigError` until their stores
    exist (T4.7 and T3.5).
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
        self.retries = retries
        self.retry_backoff = retry_backoff
        self.max_dom_nodes = max_dom_nodes
        self.max_crawl_duration = max_crawl_duration
        self.browser_pages = browser_pages
        self.browser_timeout = browser_timeout
        self.browser_wait_selector = browser_wait_selector

    def _options(self) -> dict[str, object]:
        # `None` means "the core default", so it is left out of the dict.
        values = {name: getattr(self, name) for name in _FIELDS}
        return {name: value for name, value in values.items() if value is not None}

    def __repr__(self) -> str:
        shown = ", ".join(f"{name}={getattr(self, name)!r}" for name in _FIELDS)
        return f"Config({shown})"


def fetch(url: str, config: Config | None = None, *, browser: bool = False) -> FetchResult:
    """Fetch one URL. Refusals come back as a `StopPlan`, not an exception.

    Raises `ConfigError` for a bad config, `FetchError` for a failed request,
    and `BrowserError` for `browser=True`, which needs the browser adapter (T4.9).
    """
    if browser:
        raise BrowserError("browser=True needs the browser adapter, which lands in T4.9")
    cfg = config if config is not None else Config()
    return fetch_result_from_native(_native.fetch(url, cfg._options()))


def classify(result: FetchResult) -> SiteKind:
    """Return the kind of a result. A result with no body returns its stored kind."""
    if result.body is None:
        return result.kind
    kind = _native.classify(result.final_url, result.status, list(result.headers), result.body)
    return cast(SiteKind, kind)


def plan(result: FetchResult) -> Plan:
    """Return the plan of a result. A result with no body returns its stored plan."""
    if result.body is None:
        return result.plan
    return plan_from_native(
        _native.plan(result.final_url, result.status, list(result.headers), result.body)
    )


def check_request(url: str, config: Config | None = None) -> StopReason | None:
    """Return the stop for `url`, or `None` when it may be requested.

    A refusal (SSRF, robots) is returned, not raised.
    """
    cfg = config if config is not None else Config()
    data = _native.check_request(url, cfg._options())
    return None if data is None else stop_reason_from_native(data)


__all__ = ["Config", "check_request", "classify", "fetch", "plan"]
