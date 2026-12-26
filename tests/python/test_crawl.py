# owner: py-bindings
"""Crawl iterator, `_enqueue` and `CrawlSummary` (PLAN 4.10, 4.16, 4.21).

A small loopback site is served from this file so every link is known. The
config allows loopback (`ssrf="allow"`) and skips robots and spacing, so the
tests measure the crawl, not the politeness delays.
"""

from __future__ import annotations

import http.server
import os
import threading
import time
from collections.abc import Iterator
from dataclasses import dataclass, field

import marauders_map
import pytest
from marauders_map import (
    BrowserError,
    Config,
    ConfigError,
    CrawlError,
    CrawlSummary,
    FetchError,
    FetchResult,
    MaraudersError,
    crawl,
)


def _page(links: list[str], text: str = "page") -> bytes:
    # The filler keeps the page above the core's "too little text" thresholds,
    # so its links are read from a `use_http` page.
    filler = "Lorem ipsum dolor sit amet, consectetur adipiscing elit. " * 6
    anchors = "".join(f'<a href="{href}">link</a>' for href in links)
    return (f"<html><body><main><p>{text} {filler}</p>{anchors}</main></body></html>").encode()


# Path -> links on the page. "/many" links to 40 pages, "/far" to a chain.
SITE_LINKS: dict[str, list[str]] = {
    "/": ["/a", "/b", "https://other.invalid/x"],
    "/a": ["/c", "/d"],
    "/b": ["/d", "/a?session=secret-token"],
    "/c": [],
    "/d": [],
    "/many": [f"/p{i}" for i in range(40)],
    **{f"/p{i}": [] for i in range(40)},
}


@dataclass
class Site:
    base: str
    hits: dict[str, int] = field(default_factory=dict)
    lock: threading.Lock = field(default_factory=threading.Lock)

    def hit_total(self) -> int:
        with self.lock:
            return sum(self.hits.values())

    def hit_count(self, path: str) -> int:
        with self.lock:
            return self.hits.get(path, 0)


def _handler(site_state: Site) -> type[http.server.BaseHTTPRequestHandler]:
    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: object) -> None:
            return

        def do_GET(self) -> None:
            path, _, query = self.path.partition("?")
            with site_state.lock:
                site_state.hits[path] = site_state.hits.get(path, 0) + 1
            if path == "/slow":
                time.sleep(float(query.removeprefix("ms=") or "0") / 1000)
                path = "/"
            if path in SITE_LINKS:
                body = _page(SITE_LINKS[path], text=path)
            else:
                self.send_response(404)
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    return Handler


@pytest.fixture
def site() -> Iterator[Site]:
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), http.server.BaseHTTPRequestHandler)
    port = server.server_address[1]
    state = Site(base=f"http://127.0.0.1:{port}")
    server.RequestHandlerClass = _handler(state)  # type: ignore[assignment]
    server.daemon_threads = True
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield state
    finally:
        server.shutdown()
        server.server_close()


def _cfg(**overrides: object) -> Config:
    options: dict[str, object] = {
        "ssrf": "allow",
        "robots": "ignore",
        "per_host_delay": 0.0,
        "per_host_concurrency": 4,
        "max_depth": 5,
        "max_pages": 200,
    }
    options.update(overrides)
    return Config(**options)  # type: ignore[arg-type]


def _urls(items: list[FetchResult]) -> set[str]:
    return {item.url for item in items}


def test_crawl_iterator_yields_items(site: Site) -> None:
    crawler = crawl([site.base + "/"], _cfg())
    assert crawler.summary is None
    with crawler:
        items = list(crawler)
    assert all(isinstance(item, FetchResult) for item in items)
    assert _urls(items) == {
        site.base + "/",
        site.base + "/a",
        site.base + "/b",
        site.base + "/c",
        site.base + "/d",
        site.base + "/a?session=secret-token",  # a query is a distinct URL
    }
    summary = crawler.summary
    assert isinstance(summary, CrawlSummary)
    assert summary.pages_ok == 6
    assert summary.errors == 0
    assert summary.urls_dropped_by_scope >= 1  # the other.invalid link
    assert summary.elapsed >= 0.0


def test_enqueue_adds_links_within_limits(site: Site) -> None:
    # Seed is /c (no links), so the only budget use is what _enqueue offers.
    # max_pages=3 caps the whole crawl at three URLs.
    crawler = crawl([site.base + "/c"], _cfg(max_pages=3, max_depth=2))
    first = next(crawler)
    assert isinstance(first, FetchResult)
    accepted = crawler._enqueue(
        [
            site.base + "/d",
            site.base + "/a",
            site.base + "/p0",  # over max_pages once /d and /a are queued
            "https://other.invalid/out-of-scope",  # out of scope
            site.base + "/d",  # duplicate
            "not a url",  # invalid, dropped
        ],
        1,
    )
    assert accepted == 5  # every parseable string is handed to the frontier; limits apply there
    rest = [item for item in crawler if isinstance(item, FetchResult)]
    fetched = _urls([first, *rest])
    assert fetched == {site.base + "/c", site.base + "/d", site.base + "/a"}
    summary = crawler.summary
    assert summary is not None
    assert summary.urls_dropped_by_limit >= 1
    assert summary.urls_dropped_by_scope >= 1


def test_enqueue_refuses_depth_beyond_max_depth(site: Site) -> None:
    crawler = crawl([site.base + "/"], _cfg(max_depth=1))
    next(crawler)
    crawler._enqueue([site.base + "/c"], 2)  # deeper than max_depth: never fetched
    rest = list(crawler)
    assert all(isinstance(item, FetchResult) for item in rest)
    assert site.base + "/c" not in _urls([i for i in rest if isinstance(i, FetchResult)])


def test_enqueue_rejects_bad_arguments(site: Site) -> None:
    crawler = crawl([site.base + "/"], _cfg())
    with pytest.raises(TypeError):
        crawler._enqueue("http://127.0.0.1/", 1)  # a bare string is not a list
    with pytest.raises(TypeError):
        crawler._enqueue([1], 1)  # type: ignore[list-item]
    with pytest.raises(TypeError):
        crawler._enqueue([site.base + "/c"], True)  # bool is not a depth
    with pytest.raises(ConfigError):
        crawler._enqueue([site.base + "/c"], -1)
    with pytest.raises(ConfigError):
        crawler._enqueue([site.base + "/c"] * 1001, 1)
    crawler.close()


def test_no_deadlock_with_slow_consumer(site: Site) -> None:
    crawler = crawl([site.base + "/many"], _cfg(max_depth=1, per_host_concurrency=8))
    done = threading.Event()
    seen: list[object] = []

    def consume() -> None:
        for item in crawler:
            seen.append(item)
            time.sleep(0.02)  # slower than the crawl produces items
        done.set()

    worker = threading.Thread(target=consume, daemon=True)
    worker.start()
    assert done.wait(timeout=60), "crawl did not finish with a slow consumer"
    assert len(seen) == 41  # /many plus its 40 links
    assert all(isinstance(item, FetchResult) for item in seen)


def test_ctrl_c_interrupts_blocked_next(site: Site) -> None:
    crawler = crawl([site.base + "/slow?ms=10000"], _cfg())
    timer = threading.Timer(0.3, _interrupt_main)
    started = time.monotonic()
    timer.start()
    try:
        with pytest.raises(KeyboardInterrupt):
            next(crawler)
    finally:
        timer.cancel()
        crawler.close()
    assert time.monotonic() - started < 5


def _interrupt_main() -> None:
    import _thread

    _thread.interrupt_main()


def test_close_cancels_crawl_and_stops_requests(site: Site) -> None:
    crawler = crawl([site.base + "/many"], _cfg(max_depth=1, per_host_concurrency=2))
    next(crawler)
    crawler.close()
    time.sleep(0.3)
    after_close = site.hit_total()
    time.sleep(0.5)
    assert site.hit_total() == after_close  # nothing new is requested after close
    assert list(crawler) == []


def test_dropping_iterator_cancels_crawl(site: Site) -> None:
    crawler = crawl([site.base + "/many"], _cfg(max_depth=1, per_host_concurrency=2))
    next(crawler)
    del crawler
    time.sleep(0.3)
    after_drop = site.hit_total()
    time.sleep(0.5)
    assert site.hit_total() == after_drop


def test_concurrent_next_from_second_thread_is_clean_error(site: Site) -> None:
    crawler = crawl([site.base + "/slow?ms=2000"], _cfg())
    result: dict[str, object] = {}

    def blocked() -> None:
        try:
            result["first"] = next(crawler)
        except BaseException as exc:  # recorded for the assertion below
            result["first_error"] = exc

    worker = threading.Thread(target=blocked, daemon=True)
    worker.start()
    time.sleep(0.2)
    with pytest.raises(MaraudersError):
        next(crawler)
    worker.join(timeout=30)
    assert "first_error" not in result
    assert isinstance(result.get("first"), FetchResult)
    crawler.close()


@pytest.mark.skipif(not hasattr(os, "fork"), reason="os.fork is POSIX only")
def test_fork_after_use_raises_marauders_error(site: Site) -> None:
    crawler = crawl([site.base + "/"], _cfg())
    assert isinstance(next(crawler), FetchResult)
    pid = os.fork()
    if pid == 0:  # child: never return into pytest
        code = 3
        try:
            next(crawler)
        except MaraudersError:
            code = 0
        except BaseException:
            code = 2
        try:
            crawl([site.base + "/"], _cfg())
        except MaraudersError:
            code = code if code else 0
        except BaseException:
            code = 4
        os._exit(code)
    _, status = os.waitpid(pid, 0)
    assert os.WIFEXITED(status) and os.WEXITSTATUS(status) == 0
    crawler.close()


def test_crawl_rejects_bad_arguments() -> None:
    with pytest.raises(TypeError):
        crawl("http://127.0.0.1/")  # type: ignore[arg-type]
    with pytest.raises(TypeError):
        crawl([1])  # type: ignore[list-item]
    with pytest.raises(ConfigError):
        crawl(["http://127.0.0.1/"], config="cfg")  # type: ignore[arg-type]
    with pytest.raises(BrowserError):
        crawl(["http://127.0.0.1/"], _cfg(), browser=True)


def test_invalid_seed_error_does_not_echo_url() -> None:
    # A made-up credential and token: they must never appear in the message.
    bad_seed = "http://user:hunter2@[bad/?token=abc123"
    with pytest.raises(FetchError) as info:
        crawl([bad_seed], _cfg())
    message = str(info.value)
    assert "hunter2" not in message
    assert "abc123" not in message


def test_crawl_error_item_is_a_value(site: Site) -> None:
    # A stopped page is a value, not an error (4.10.5): nothing raises.
    crawler = crawl([site.base + "/missing"], _cfg())
    items = list(crawler)
    assert len(items) == 1
    assert isinstance(items[0], (FetchResult, CrawlError))


def test_crawl_summary_is_frozen_dataclass(site: Site) -> None:
    crawler = crawl([site.base + "/"], _cfg())
    list(crawler)
    summary = crawler.summary
    assert summary is not None
    with pytest.raises(AttributeError):
        summary.pages_ok = 99  # type: ignore[misc]
    assert isinstance(summary.pages_stopped, dict)


def test_crawl_is_exported() -> None:
    for name in ("crawl", "CrawlError", "CrawlSummary"):
        assert name in marauders_map.__all__
        assert hasattr(marauders_map, name)
