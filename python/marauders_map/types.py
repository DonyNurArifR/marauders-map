"""Public result types.

Every class is a frozen dataclass. `from_native` helpers build them from the
plain dicts that the native module returns.
"""

from __future__ import annotations

import json
from dataclasses import dataclass
from datetime import datetime, timedelta, timezone
from typing import Any, Literal, TypeAlias

from marauders_map.errors import (
    ConfigError,
    ExtractionError,
    FetchError,
    MaraudersError,
    RequiredFieldMissing,
)

SiteKind: TypeAlias = Literal[
    "Static",
    "ServerRendered",
    "EmbeddedJson",
    "ClientRendered",
    "Php",
    "Blocked",
    "Challenge",
    "Captcha",
    "LoginRequired",
    "UnsupportedContent",
    "Unknown",
]

ExtractSource: TypeAlias = Literal["EmbeddedJson", "Selector", "MainContent"]

_EXTRACT_SOURCES: dict[str, ExtractSource] = {
    "EmbeddedJson": "EmbeddedJson",
    "Selector": "Selector",
    "MainContent": "MainContent",
}

_EPOCH = datetime(1970, 1, 1, tzinfo=timezone.utc)


@dataclass(frozen=True)
class StopReason:
    """Why a request was refused or stopped. `reason` is snake_case of the core variant.

    Only the fields that the variant carries are set; the rest are `None`.
    """

    reason: str
    status: int | None = None
    signal: str | None = None
    provider: str | None = None
    retry_after_secs: int | None = None
    address: str | None = None


@dataclass(frozen=True)
class UseHttpPlan:
    """The body is complete enough to use as it is."""

    kind: Literal["use_http"]


@dataclass(frozen=True)
class NeedsBrowserPlan:
    """The page needs rendering. `reason` says why."""

    kind: Literal["needs_browser"]
    reason: str


@dataclass(frozen=True)
class SkipPlan:
    """The response is not worth processing. `reason` is `unsupported_content` or `empty_body`."""

    kind: Literal["skip"]
    reason: str
    media_type: str | None


@dataclass(frozen=True)
class StopPlan:
    """The fetch stopped. `reason` and the optional fields mirror `StopReason`."""

    kind: Literal["stop"]
    reason: str
    status: int | None
    signal: str | None
    provider: str | None
    retry_after_secs: int | None
    address: str | None


Plan: TypeAlias = UseHttpPlan | NeedsBrowserPlan | SkipPlan | StopPlan


@dataclass(frozen=True)
class FetchResult:
    """The outcome of one fetch.

    `body` is `None` for a stop or a skip. A `NeedsBrowser` result keeps its
    HTTP body, as the core returns it. Callers must test `plan.kind`, not
    `body is None`, to decide what to do next.
    """

    url: str
    final_url: str
    status: int
    headers: tuple[tuple[str, str], ...]
    body: str | None
    kind: SiteKind
    plan: Plan
    fetched_at: datetime
    from_cache: bool
    warnings: tuple[str, ...]


@dataclass(frozen=True)
class Extracted:
    """The fields pulled from one page.

    `fields` maps each schema field that was found to its value: `str`, `int`,
    `float`, `bool`, `str` for a URL (absolute, http or https), or a list. An
    optional field with no value and no default is not in `fields`; its name
    is in `missing_optional`. `fallback_used` names the fields that were
    resolved by the adaptive fallback. `source` is the strongest
    origin used: `EmbeddedJson`, then `Selector`, else `MainContent`.
    """

    url: str
    fields: dict[str, Any]
    missing_optional: list[str]
    source: ExtractSource
    fallback_used: list[str]


def extracted_from_native(data: dict[str, Any]) -> Extracted:
    """Builds an `Extracted` from the native extraction dict."""
    fields = json.loads(str(data["fields_json"]))
    if not isinstance(fields, dict):
        raise TypeError("native fields must be a JSON object")
    name = str(data["source"])
    source = _EXTRACT_SOURCES.get(name)
    if source is None:
        raise ValueError(f"unknown extraction source from the native module: {name!r}")
    return Extracted(
        url=str(data["url"]),
        fields=fields,
        missing_optional=[str(n) for n in data["missing_optional"]],
        source=source,
        fallback_used=[str(n) for n in data["fallback_used"]],
    )


def stop_reason_from_native(data: dict[str, Any]) -> StopReason:
    """Builds a `StopReason` from the native stop dict."""
    return StopReason(
        reason=str(data["reason"]),
        status=_opt_int(data.get("status")),
        signal=_opt_str(data.get("signal")),
        provider=_opt_str(data.get("provider")),
        retry_after_secs=_opt_int(data.get("retry_after_secs")),
        address=_opt_str(data.get("address")),
    )


def plan_from_native(data: dict[str, Any]) -> Plan:
    """Builds the plan union from the native plan dict."""
    kind = data["kind"]
    if kind == "use_http":
        return UseHttpPlan(kind="use_http")
    if kind == "needs_browser":
        return NeedsBrowserPlan(kind="needs_browser", reason=str(data["reason"]))
    if kind == "skip":
        return SkipPlan(
            kind="skip",
            reason=str(data["reason"]),
            media_type=_opt_str(data.get("media_type")),
        )
    if kind == "stop":
        stop = stop_reason_from_native(data)
        return StopPlan(
            kind="stop",
            reason=stop.reason,
            status=stop.status,
            signal=stop.signal,
            provider=stop.provider,
            retry_after_secs=stop.retry_after_secs,
            address=stop.address,
        )
    raise ValueError(f"unknown plan kind from the native module: {kind!r}")


def fetch_result_from_native(data: dict[str, Any]) -> FetchResult:
    """Builds a `FetchResult` from the native result dict."""
    headers = tuple((str(k), str(v)) for k, v in data["headers"])
    body = data["body"]
    return FetchResult(
        url=str(data["url"]),
        final_url=str(data["final_url"]),
        status=int(data["status"]),
        headers=headers,
        body=None if body is None else str(body),
        kind=data["kind"],
        plan=plan_from_native(data["plan"]),
        fetched_at=_EPOCH + timedelta(microseconds=int(data["fetched_at_micros"])),
        from_cache=bool(data["from_cache"]),
        warnings=tuple(str(w) for w in data["warnings"]),
    )


@dataclass(frozen=True)
class CrawlError:
    """An item of a crawl that failed: a network error, a timeout, an oversize
    body or an internal error. Stops are never errors; they are
    `StopPlan` results. `error` carries the message, which never holds a URL's
    userinfo or a page body.
    """

    url: str
    error: MaraudersError


@dataclass(frozen=True)
class CrawlSummary:
    """Counts for a finished crawl.

    `pages_ok + sum(pages_stopped.values) + pages_skipped + pages_needs_browser
    + errors` equals the number of items the crawl yielded. `pages_stopped` counts
    stops per reason name (for example `RobotsDisallowed`). `from_cache` counts
    the `pages_ok` served from the cache. `elapsed` is in seconds.

    `sitemap_warnings` and `sitemap_stops` report the sitemap reading, which
    yields no items; `sitemap_stops` holds reason names as `pages_stopped` does.
    """

    pages_ok: int
    pages_stopped: dict[str, int]
    pages_skipped: int
    pages_needs_browser: int
    errors: int
    from_cache: int
    elapsed: float
    urls_discovered: int
    urls_dropped_by_scope: int
    urls_dropped_by_limit: int
    sitemap_warnings: tuple[str, ...] = ()
    sitemap_stops: tuple[str, ...] = ()


_ERROR_CLASSES: dict[str, type[MaraudersError]] = {
    "ConfigError": ConfigError,
    "FetchError": FetchError,
    "ExtractionError": ExtractionError,
    "RequiredFieldMissing": RequiredFieldMissing,
    "MaraudersError": MaraudersError,
}


def crawl_error_from_native(data: dict[str, Any]) -> CrawlError:
    """Builds a `CrawlError` from the native error dict."""
    cls = _ERROR_CLASSES.get(str(data["error_class"]), MaraudersError)
    return CrawlError(url=str(data["url"]), error=cls(str(data["message"])))


def crawl_summary_from_native(data: dict[str, Any]) -> CrawlSummary:
    """Builds a `CrawlSummary` from the native summary dict."""
    stopped = {str(k): int(v) for k, v in dict(data["pages_stopped"]).items()}
    return CrawlSummary(
        pages_ok=int(data["pages_ok"]),
        pages_stopped=stopped,
        pages_skipped=int(data["pages_skipped"]),
        pages_needs_browser=int(data["pages_needs_browser"]),
        errors=int(data["errors"]),
        from_cache=int(data["from_cache"]),
        elapsed=float(data["elapsed"]),
        urls_discovered=int(data["urls_discovered"]),
        urls_dropped_by_scope=int(data["urls_dropped_by_scope"]),
        urls_dropped_by_limit=int(data["urls_dropped_by_limit"]),
        sitemap_warnings=tuple(str(w) for w in data["sitemap_warnings"]),
        sitemap_stops=tuple(str(s) for s in data["sitemap_stops"]),
    )


def _opt_int(value: object) -> int | None:
    if value is None:
        return None
    if isinstance(value, int) and not isinstance(value, bool):
        return value
    raise TypeError(f"expected an int from the native module, got {type(value).__name__}")


def _opt_str(value: object) -> str | None:
    return None if value is None else str(value)


__all__ = [
    "CrawlError",
    "CrawlSummary",
    "ExtractSource",
    "Extracted",
    "FetchResult",
    "NeedsBrowserPlan",
    "Plan",
    "SiteKind",
    "SkipPlan",
    "StopPlan",
    "StopReason",
    "UseHttpPlan",
]
