"""Headless Chromium rendering for pages that need a browser (PLAN 4.11).

Playwright is imported only when a browser is started, so the base install
works without it.

Two layers guard what the page can reach. Both use the core's SSRF and robots
rules.

1. `_proxy.FilterProxy` carries every HTTP and TCP connection of the browser.
   It connects only to addresses the guard validated.
2. A browser-wide DevTools `Fetch` interception sees each request and each
   redirect hop before it is sent, and applies robots to the full URL.

WebSockets of the page and its frames are refused, popups are closed, service
workers are blocked, downloads are refused and only `GET`, `HEAD` and `OPTIONS`
are sent. The known gaps (speculation-rules fetches and `wss` from workers are
SSRF-checked only) are listed in the README.

Each URL gets a fresh browser context. Nothing about the browser fingerprint is
changed and no script is added. A challenge, CAPTCHA, login wall or blocked
response ends the render with a stop; the page is never interacted with.
"""

from __future__ import annotations

import atexit
import logging
import os
import queue
import re
import threading
import time
import weakref
from collections.abc import Callable
from dataclasses import dataclass, replace
from datetime import datetime, timezone
from typing import TYPE_CHECKING, Any, cast
from urllib.parse import urlsplit

from marauders_map import _native
from marauders_map._proxy import FilterProxy, origin_of
from marauders_map.errors import BrowserError, FetchError, MaraudersError
from marauders_map.types import (
    CrawlError,
    CrawlSummary,
    FetchResult,
    Plan,
    SiteKind,
    SkipPlan,
    StopPlan,
    UseHttpPlan,
    plan_from_native,
    stop_reason_from_native,
)

if TYPE_CHECKING:
    from marauders_map.api import Config, CrawlIterator

_log = logging.getLogger(__name__)

INSTALL_HINT = (
    "install it with: pip install 'marauders-map[browser]' && playwright install chromium"
)

# Fixed cap on the wait after navigation (PLAN 4.11 step 5), and on reading the
# rendered page.
_WAIT_CAP_SECONDS = 10.0
_MAX_REQUESTS = 500
# Bytes the browser may download for one URL, as a multiple of `max_body_bytes`.
_BYTES_FACTOR = 5
_METHODS = frozenset({"GET", "HEAD", "OPTIONS"})
_HTML_TYPES = frozenset({"", "text/html", "application/xhtml+xml", "application/json"})
_HOST_STOPS = frozenset(
    {"challenge", "captcha", "login_wall", "rate_limited", "forbidden", "server_error"}
)
_ARGS = (
    # WebRTC and QUIC use UDP, which does not go through a proxy.
    "--force-webrtc-ip-handling-policy=disable_non_proxied_udp",
    "--disable-quic",
    # The browser resolves no name itself; only the proxy does.
    "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1",
)


class _PageSlots:
    """The process-wide count of pages being rendered (`browser_pages`)."""

    def __init__(self) -> None:
        self.reset()

    def reset(self) -> None:
        self._cond = threading.Condition()
        self._active = 0

    def acquire(self, limit: int, cancelled: threading.Event) -> None:
        with self._cond:
            while self._active >= limit:
                if cancelled.is_set():
                    raise BrowserError("the render was cancelled")
                self._cond.wait(0.1)
            self._active += 1

    def release(self) -> None:
        with self._cond:
            self._active -= 1
            self._cond.notify_all()


_slots = _PageSlots()
_sessions: weakref.WeakSet[BrowserSession] = weakref.WeakSet()


def _close_sessions() -> None:
    for session in list(_sessions):
        session.close()


atexit.register(_close_sessions)
if hasattr(os, "register_at_fork"):
    os.register_at_fork(after_in_child=_slots.reset)


class _UnavailableError(BrowserError):
    """No browser can be started at all, so no URL can be rendered."""


def _import_playwright() -> Any:
    try:
        from playwright import sync_api
    except ImportError:
        raise _UnavailableError(f"browser support is not installed; {INSTALL_HINT}") from None
    return sync_api


@dataclass
class _Job:
    url: str
    done: threading.Event
    result: FetchResult | None = None
    error: BaseException | None = None


class _Render:
    """What happens during the render of one URL."""

    def __init__(self, guard: Any) -> None:
        self.guard = guard
        self.main_frame = ""
        #: A stop for the page itself: the render ends with it.
        self.stop: dict[str, Any] | None = None
        #: Set once the page is a stop: no further request leaves.
        self.halted = False
        #: URL, status and headers of the last main-frame document.
        self.document: tuple[str, int, dict[str, str]] | None = None
        self.requests = 0
        self.blocked = 0
        self.warnings: list[str] = []

    def warn(self, warnings: list[str]) -> None:
        self.warnings.extend(w for w in warnings if w not in self.warnings)

    def allows(self, event: dict[str, Any]) -> bool:
        """Whether a paused request (or redirect hop) may be sent."""
        request = event["request"]
        url = str(request["url"])
        navigation = (
            event.get("resourceType") == "Document" and event.get("frameId") == self.main_frame
        )
        if self.halted or self.stop is not None:
            return False
        if urlsplit(url).scheme not in ("http", "https") or request["method"] not in _METHODS:
            return False
        self.requests += 1
        if self.requests > _MAX_REQUESTS:
            return False
        verdict = self.guard.check(url)
        self.warn(verdict["warnings"])
        if verdict["stop"] is not None:
            if navigation:
                self.stop = verdict["stop"]
            return False
        return True


class BrowserSession:
    """One headless Chromium, on its own thread, rendering one URL at a time.

    robots.txt is fetched once per origin for the life of the session. Each URL
    gets a new browser context, so no cookie or storage carries over. A session
    belongs to the process that created it. `close()` ends the browser; a
    `with` block does that too.

    Raises `BrowserError` when Playwright is not installed or `Config.proxy` is
    set (the browser cannot chain to it, so rendering would bypass it).
    """

    def __init__(self, config: Config, guard: Any = None) -> None:
        if config.proxy is not None:
            raise BrowserError("browser rendering does not support Config.proxy")
        _import_playwright()
        self._config = config
        self._guard = guard if guard is not None else _native.Guard(config._options())
        self._owner = os.getpid()
        self._jobs: queue.Queue[_Job | None] = queue.Queue()
        self._cancelled = threading.Event()
        self._lock = threading.Lock()
        self._thread: threading.Thread | None = None
        self._proxy: FilterProxy | None = None
        self.closed = False
        _sessions.add(self)

    def __enter__(self) -> BrowserSession:
        return self

    def __exit__(self, *exc_info: object) -> None:
        self.close()

    def render(self, url: str) -> FetchResult:
        """Render `url`. A refusal or challenge is a result with a stop plan.

        Raises `BrowserError` when the browser is missing, fails or times out,
        and `FetchError` for a URL that is not clean, an unresolvable host or
        a page over `max_body_bytes`. Messages never carry the URL.
        """
        if os.getpid() != self._owner:
            raise BrowserError("browser session used in a forked child; start a new one")
        job = _Job(url, threading.Event())
        with self._lock:
            if self.closed:
                raise BrowserError("the browser session is closed")
            if self._thread is None:
                self._thread = threading.Thread(target=self._work, daemon=True)
                self._thread.start()
            self._jobs.put(job)
        # The hard limit, should the browser stop answering altogether.
        deadline = time.monotonic() + self._config.browser_timeout + 4 * _WAIT_CAP_SECONDS + 180
        try:
            # Short waits, so Ctrl-C is delivered.
            while not job.done.wait(0.1):
                if time.monotonic() > deadline:
                    raise BrowserError("the browser stopped responding")
        except BaseException:
            self.close()
            raise
        if job.error is not None:
            raise job.error
        assert job.result is not None  # noqa: S101 - a job sets one of the two
        return job.result

    def close(self, *, wait: bool = True) -> None:
        """End the browser and the proxy. Safe to call more than once."""
        if os.getpid() != self._owner:
            return
        with self._lock:
            if self.closed:
                return
            self.closed = True
            self._cancelled.set()
            self._jobs.put(None)
        # Breaks the connections a navigation may be waiting on.
        if self._proxy is not None:
            self._proxy.close()
        if wait and self._thread is not None and self._thread is not threading.current_thread():
            self._thread.join(15.0)

    # --- the worker thread: every Playwright call happens here ---------------

    def _work(self) -> None:
        state = _Worker(self._config, self._guard, self._cancelled)
        try:
            while True:
                job = self._jobs.get()
                if job is None:
                    return
                try:
                    if self._cancelled.is_set():
                        raise BrowserError("the browser session is closed")
                    job.result = state.render(job.url, self._publish)
                except MaraudersError as error:
                    job.error = error
                except Exception as error:
                    # Playwright messages quote URLs, so only the type is kept.
                    state.discard()
                    failure = BrowserError(f"the browser failed ({type(error).__name__})")
                    failure.__suppress_context__ = True
                    job.error = failure
                finally:
                    job.done.set()
        finally:
            state.discard()

    def _publish(self, proxy: FilterProxy) -> None:
        self._proxy = proxy
        if self._cancelled.is_set():
            proxy.close()


class _Worker:
    """The Playwright objects of one session, owned by its thread."""

    def __init__(self, config: Config, guard: Any, cancelled: threading.Event) -> None:
        self.config = config
        self.guard = guard
        self.cancelled = cancelled
        self.playwright: Any = None
        self.browser: Any = None
        self.proxy: FilterProxy | None = None
        self.current: _Render | None = None
        self.sandboxed = True

    def discard(self) -> None:
        for close in (
            getattr(self.browser, "close", None),
            getattr(self.playwright, "stop", None),
            getattr(self.proxy, "close", None),
        ):
            if close is not None:
                try:
                    close()
                except Exception:  # already gone
                    _log.debug("browser cleanup failed")
        self.browser = self.playwright = self.proxy = None

    def start(self, publish: Callable[[FilterProxy], None]) -> Any:
        if self.browser is not None and self.browser.is_connected():
            return self.browser
        self.discard()
        sync_api = _import_playwright()
        self.proxy = FilterProxy(
            self.guard,
            max_bytes=_BYTES_FACTOR * self.config.max_body_bytes,
            connect_timeout=self.config.connect_timeout,
            idle_timeout=self.config.read_idle_timeout,
        )
        publish(self.proxy)
        self.playwright = sync_api.sync_playwright().start()
        options = {
            "args": list(_ARGS),
            "proxy": {
                "server": f"http://127.0.0.1:{self.proxy.port}",
                # Without this Chromium connects to loopback hosts directly.
                "bypass": "<-loopback>",
                "username": self.proxy.username,
                "password": self.proxy.password,
            },
        }
        for sandboxed in (True, False):
            try:
                self.browser = self.playwright.chromium.launch(
                    chromium_sandbox=sandboxed, **options
                )
            except sync_api.Error:
                continue
            self.sandboxed = sandboxed
            break
        else:
            self.discard()
            raise _UnavailableError(f"Chromium cannot start; {INSTALL_HINT}")
        if not self.sandboxed:
            _log.warning("the Chromium sandbox is unavailable; rendering without it")
        session = self.browser.new_browser_cdp_session()

        def paused(event: dict[str, Any]) -> None:
            try:
                allowed = self.current is not None and self.current.allows(event)
            except Exception:  # an unanswered check refuses the request
                allowed = False
            if not allowed and self.current is not None:
                self.current.blocked += 1
            command = {"requestId": event["requestId"]}
            if not allowed:
                command["errorReason"] = "BlockedByClient"
            try:
                session.send("Fetch.continueRequest" if allowed else "Fetch.failRequest", command)
            except Exception:  # the request is already gone
                _log.debug("a paused request vanished")

        session.on("Fetch.requestPaused", paused)
        session.send("Fetch.enable", {"patterns": [{"urlPattern": "*", "requestStage": "Request"}]})
        return self.browser

    def render(self, url: str, publish: Callable[[FilterProxy], None]) -> FetchResult:
        first = self.guard.check(url)  # step 1
        render = _Render(self.guard)
        render.warn(first["warnings"])
        if first["stop"] is not None:
            return self.stopped(url, url, 0, {}, first["stop"], render)
        _slots.acquire(self.config.browser_pages, self.cancelled)  # step 2
        try:
            turn = self.guard.turn(url, first["crawl_delay"])  # step 3
            try:
                browser = self.start(publish)
                assert self.proxy is not None  # noqa: S101 - set by start
                self.proxy.reset()
                if not self.sandboxed:
                    render.warn(["chromium sandbox unavailable; rendered without it"])
                context = browser.new_context(  # step 4
                    user_agent=self.guard.user_agent,
                    viewport={"width": 1280, "height": 800},
                    service_workers="block",
                    accept_downloads=False,
                )
                self.current = render
                try:
                    return self.visit(context, url, render)
                finally:
                    render.halted = True
                    context.close()  # step 9: nothing is kept
                    self.current = None
                    self.proxy.reset()
            finally:
                turn.release()
        finally:
            _slots.release()

    def visit(self, context: Any, url: str, render: _Render) -> FetchResult:
        sync_api = _import_playwright()
        assert self.proxy is not None  # noqa: S101 - set by start
        context.route_web_socket(re.compile(""), lambda socket: socket.close())
        page = context.new_page()
        session = context.new_cdp_session(page)
        render.main_frame = session.send("Page.getFrameTree")["frameTree"]["frame"]["id"]
        context.on("page", lambda popup: popup.close())
        page.on("response", lambda response: self.observe(page, response, render))

        def ended() -> FetchResult | None:
            """The stop that already decides this render, if any."""
            assert self.proxy is not None  # noqa: S101 - set by start
            document_url, status, headers = render.document or (url, 0, {})
            stop = render.stop
            if stop is None:
                refused = self.proxy.refused
                for target in (url, document_url, page.url):
                    if target.startswith(("http:", "https:")):
                        stop = refused.get(target) or (
                            refused.get(origin_of(target)) if target.startswith("https:") else None
                        )
                    if stop is not None:
                        break
            if stop is None:
                return None
            return self.stopped(url, document_url, status, headers, stop, render)

        try:  # step 5
            page.goto(
                url, wait_until="domcontentloaded", timeout=self.config.browser_timeout * 1000
            )
        except sync_api.Error as error:
            if (result := ended()) is not None:
                return result
            if "Download is starting" in str(error):
                return self.skipped(url, None, render)
            found = re.search(r"net::ERR_[A-Z_]+", str(error))
            reason = found.group(0) if found else type(error).__name__
            raise BrowserError(f"navigation failed ({reason})") from None
        if (result := ended()) is not None:
            return result
        self.settle(page, render)

        if (result := ended()) is not None:
            return result
        if self.cancelled.is_set():
            raise BrowserError("the render was cancelled")
        if render.document is None:
            raise BrowserError("the browser got no document")
        _, status, headers = render.document
        if self.proxy.failed & {url, page.url}:
            raise FetchError("the browser could not connect to the host")
        media_type = headers.get("content-type", "").split(";")[0].strip().lower()
        if media_type not in _HTML_TYPES:  # step 6
            return self.skipped(url, media_type, render)
        try:
            # Read with a timeout, outside the page's own scripts.
            inner = page.locator(":root").inner_html(timeout=_WAIT_CAP_SECONDS * 1000)
        except sync_api.Error:
            if (result := ended()) is not None:
                return result
            raise BrowserError("the page did not respond") from None
        if (result := ended()) is not None:
            return result
        final_url = page.url
        if not final_url.startswith(("http:", "https:")):
            raise BrowserError("the page left the web")
        last = self.guard.check(final_url)  # step 7
        render.warn(last["warnings"])
        if last["stop"] is not None:
            return self.stopped(url, final_url, status, headers, last["stop"], render)
        if self.proxy.overflowed:
            raise FetchError("page download too large")
        html = f"<!DOCTYPE html><html>{inner}</html>"
        if len(html.encode("utf-8", "replace")) > self.config.max_body_bytes:
            raise FetchError("rendered body too large")
        html = html.encode("utf-8", "replace").decode("utf-8")

        pairs = list(headers.items())  # step 8
        plan = plan_from_native(_native.plan(final_url, status, pairs, html, True))
        kind = cast(SiteKind, _native.classify(final_url, status, pairs, html))
        if status == 401:
            return self.stopped(url, final_url, status, headers, {"reason": "login_wall"}, render)
        if isinstance(plan, StopPlan):
            return _result(url, final_url, status, headers, None, kind, plan, self.notes(render))
        if kind == "Unknown":
            render.warn(["page has little text after rendering"])
        return _result(
            url, final_url, status, headers, html, kind,
            UseHttpPlan(kind="use_http"), self.notes(render),
        )  # fmt: skip

    def settle(self, page: Any, render: _Render) -> None:
        """Wait for the selector or a quiet network, at most the fixed cap."""
        sync_api = _import_playwright()
        selector = self.config.browser_wait_selector
        cap = _WAIT_CAP_SECONDS * 1000
        try:
            if selector is None:
                page.wait_for_load_state("networkidle", timeout=cap)
            else:
                page.wait_for_selector(selector, state="attached", timeout=cap)
        except sync_api.TimeoutError:
            render.warn(["browser wait timed out"])
        except sync_api.Error:
            # A stop or a navigation can end the wait; a bad selector cannot.
            if selector is not None and render.stop is None and not render.halted:
                raise BrowserError("waiting for browser_wait_selector failed") from None

    def observe(self, page: Any, response: Any, render: _Render) -> None:
        """Record each main-frame document, and end the page at a stop response."""
        try:
            request = response.request
            if not request.is_navigation_request() or request.frame != page.main_frame:
                return
            status = int(response.status)
            if 300 <= status < 400:
                return
            headers = {str(k).lower(): str(v) for k, v in response.headers.items()}
            render.document = (str(response.url), status, headers)
            if self.proxy is not None and str(response.url) in self.proxy.refused:
                return  # the proxy's answer, not the site's
            early = plan_from_native(
                _native.plan(str(response.url), status, list(headers.items()), "", True)
            )
        except Exception:  # an unreadable response is judged after the wait
            return
        stop: dict[str, Any] | None = None
        if status == 401:
            stop = {"reason": "login_wall"}
        elif isinstance(early, StopPlan) and early.reason != "login_wall":
            stop = {
                "reason": early.reason,
                "status": early.status,
                "signal": early.signal,
                "provider": early.provider,
                "retry_after_secs": early.retry_after_secs,
            }
        if stop is not None and render.stop is None:
            render.stop = stop
            render.halted = True

    def notes(self, render: _Render) -> tuple[str, ...]:
        if render.blocked:
            render.warn([f"browser blocked {render.blocked} request(s)"])
        return tuple(render.warnings)

    def stopped(
        self,
        url: str,
        final_url: str,
        status: int,
        headers: dict[str, str],
        stop: dict[str, Any],
        render: _Render,
    ) -> FetchResult:
        reason = stop_reason_from_native(stop)
        plan = StopPlan(
            kind="stop",
            reason=reason.reason,
            status=reason.status,
            signal=reason.signal,
            provider=reason.provider,
            retry_after_secs=reason.retry_after_secs,
            address=reason.address,
        )
        kinds: dict[str, SiteKind] = {
            "challenge": "Challenge",
            "captcha": "Captcha",
            "login_wall": "LoginRequired",
        }
        kind = kinds.get(reason.reason, "Blocked")
        return _result(url, final_url, status, headers, None, kind, plan, self.notes(render))

    def skipped(self, url: str, media_type: str | None, render: _Render) -> FetchResult:
        plan = SkipPlan(kind="skip", reason="unsupported_content", media_type=media_type)
        _, status, headers = render.document or (url, 0, {})
        return _result(
            url, url, status, headers, None, "UnsupportedContent", plan, self.notes(render)
        )


def _result(
    url: str,
    final_url: str,
    status: int,
    headers: dict[str, str],
    body: str | None,
    kind: SiteKind,
    plan: Plan,
    warnings: tuple[str, ...],
) -> FetchResult:
    return FetchResult(
        url=url,
        final_url=final_url,
        status=status,
        headers=tuple(headers.items()),
        body=body,
        kind=kind,
        plan=plan,
        fetched_at=datetime.now(timezone.utc),
        from_cache=False,
        warnings=warnings,
    )


class CrawlFallback:
    """The Python side of the crawl's browser fallback (PLAN 4.10.4)."""

    def __init__(self, config: Config) -> None:
        self.config = config
        self.session: BrowserSession | None = BrowserSession(config)
        self._lock = threading.Lock()
        self._until = time.monotonic() + config.max_crawl_duration
        self._stopped_hosts: dict[str, StopPlan] = {}
        self._rendered = 0
        self._ok = 0
        self._skipped = 0
        self._errors = 0
        self._stops: dict[str, int] = {}

    def close(self, *, wait: bool = True) -> None:
        if self.session is not None:
            self.session.close(wait=wait)

    def resolve(self, item: FetchResult, crawler: CrawlIterator) -> FetchResult | CrawlError:
        """The rendered result for a `needs_browser` item of `crawler`."""
        if time.monotonic() > self._until:
            return item  # past max_crawl_duration: nothing new is requested
        host = urlsplit(item.final_url).hostname or ""
        known = self._stopped_hosts.get(host)
        if known is not None:
            return self._count(replace(item, body=None, plan=known))
        if self.session is None or self.session.closed:
            self.session = BrowserSession(self.config)  # after an interrupt
        try:
            rendered = self.session.render(item.final_url)
            links = self._links(rendered)
        except _UnavailableError:
            raise
        except MaraudersError as error:
            self._rendered += 1
            self._errors += 1
            return CrawlError(url=item.url, error=error)
        if links:
            self._offer(crawler, links)
        warnings = tuple(dict.fromkeys(item.warnings + rendered.warnings))
        result = replace(rendered, url=item.url, warnings=warnings)
        plan = result.plan
        if isinstance(plan, StopPlan) and plan.reason in _HOST_STOPS:
            self._stopped_hosts[urlsplit(result.final_url).hostname or ""] = plan
            crawler._native.stop_host(result.final_url, plan.reason)
        return self._count(result)

    def _links(self, rendered: FetchResult) -> list[str]:
        if rendered.body is None:
            return []
        return _native.extract_links(rendered.body, rendered.final_url, self.config.follow_nofollow)

    def _offer(self, crawler: CrawlIterator, links: list[str]) -> None:
        depth = min(crawler._depth + 1, 65_535)
        try:
            for start in range(0, len(links), 1_000):
                crawler._enqueue(links[start : start + 1_000], depth)
        except MaraudersError:
            # The crawl ended (its time limit) or too many URLs are waiting.
            _log.warning("some links of a rendered page were not queued")

    def _count(self, result: FetchResult) -> FetchResult:
        self._rendered += 1
        if isinstance(result.plan, StopPlan):
            self._stops[result.plan.reason] = self._stops.get(result.plan.reason, 0) + 1
        elif result.plan.kind == "skip":
            self._skipped += 1
        else:
            self._ok += 1
        return result

    def adjust(self, summary: CrawlSummary) -> CrawlSummary:
        """The core counted each rendered URL as `needs_browser`; recount it."""
        stopped = dict(summary.pages_stopped)
        for reason, count in self._stops.items():
            # The core keys its counts by variant name: `login_wall` -> `LoginWall`.
            name = "".join(part.title() for part in reason.split("_"))
            stopped[name] = stopped.get(name, 0) + count
        return replace(
            summary,
            pages_needs_browser=max(summary.pages_needs_browser - self._rendered, 0),
            pages_ok=summary.pages_ok + self._ok,
            pages_stopped=stopped,
            pages_skipped=summary.pages_skipped + self._skipped,
            errors=summary.errors + self._errors,
        )
