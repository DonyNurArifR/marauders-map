"""Crawl iterator, `_enqueue` and `CrawlSummary`.

A small loopback site is served from this file so every link is known. The
config allows loopback (`ssrf="allow"`) and skips robots and spacing, so the
tests measure the crawl, not the politeness delays.
"""

from __future__ import annotations

import http.server
import os
import select
import socket
import threading
import time
from collections.abc import Callable, Iterator
from dataclasses import dataclass, field

import marauders_map
import pytest
from marauders_map import (
    BrowserError,
    Config,
    ConfigError,
    CrawlError,
    CrawlIterator,
    CrawlSummary,
    FetchError,
    FetchResult,
    MaraudersError,
    crawl,
    fetch,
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
    # 300 pages, each slow to answer: a crawl of this site takes a while, so
    # cancelling it early must leave most of them unrequested.
    "/wide": [f"/q{i}" for i in range(300)],
    **{f"/q{i}": [] for i in range(300)},
}


@dataclass
class Site:
    base: str
    hits: dict[str, int] = field(default_factory=dict)
    lock: threading.Lock = field(default_factory=threading.Lock)
    # Slow pages whose client hung up before they answered.
    disconnects: int = 0

    def disconnect_total(self) -> int:
        with self.lock:
            return self.disconnects

    def hit_total(self) -> int:
        with self.lock:
            return sum(self.hits.values())

    def hit_count(self, path: str) -> int:
        with self.lock:
            return self.hits.get(path, 0)


def _client_closed(conn: socket.socket, seconds: float) -> bool:
    """True when the client closes the connection within `seconds`.

    The client sends nothing while it waits for a page, so a readable socket
    with no data means the client hung up (its read returns end-of-file).
    """
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        ready, _, _ = select.select([conn], [], [], 0.02)
        if ready:
            return conn.recv(1, socket.MSG_PEEK) == b""
    return False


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
            elif path.startswith("/q") and _client_closed(self.connection, 1.5):
                with site_state.lock:
                    site_state.disconnects += 1
                self.close_connection = True
                return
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
    # 300 slow pages. Cancelling after the first item must leave most of them
    # unrequested, and nothing new may be requested once close returns.
    crawler = crawl([site.base + "/wide"], _cfg(max_depth=1, per_host_concurrency=4))
    next(crawler)
    time.sleep(0.3)  # let the first slow pages get in flight
    crawler.close()
    time.sleep(0.3)
    after_close = site.hit_total()
    time.sleep(0.5)
    assert site.hit_total() == after_close  # nothing new is requested after close
    assert after_close < 60, f"{after_close} of 301 requests were made before close"
    # The in-flight requests were aborted: their clients hung up (the handler
    # sees it). Without the abort the clients would wait for their pages.
    assert site.disconnect_total() >= 1
    assert list(crawler) == []


def test_dropping_iterator_cancels_crawl(site: Site) -> None:
    crawler = crawl([site.base + "/wide"], _cfg(max_depth=1, per_host_concurrency=4))
    next(crawler)
    time.sleep(0.3)
    del crawler
    time.sleep(0.3)
    after_drop = site.hit_total()
    time.sleep(0.5)
    assert site.hit_total() == after_drop
    assert after_drop < 60, f"{after_drop} of 301 requests were made before the drop"
    assert site.disconnect_total() >= 1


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


def _forked_child_report(crawler: CrawlIterator, spare: list[CrawlIterator], site: Site) -> str:
    """Forks; the child uses a crawl started before the fork and reports each outcome.

    Returns the child's report, one `step=outcome` line per call. The child never
    returns into pytest.
    """
    read_end, write_end = os.pipe()
    pid = os.fork()
    if pid == 0:  # child
        os.close(read_end)
        lines: list[str] = []

        def step(name: str, call: Callable[[], object]) -> None:
            try:
                call()
                lines.append(f"{name}=returned")
            except MaraudersError as exc:
                lines.append(f"{name}=MaraudersError: {exc}")
            except BaseException as exc:
                lines.append(f"{name}=UNEXPECTED {type(exc).__name__}: {exc}")

        step("next", lambda: next(crawler))
        step("crawl", lambda: crawl([site.base + "/"], _cfg()))
        step("close", crawler.close)
        step("summary", lambda: crawler.summary)
        step("enqueue", lambda: crawler._enqueue([site.base + "/c"], 1))
        # Dropping the spare iterator in the child runs its destructor path.
        spare.clear()
        step("drop", lambda: None)
        os.write(write_end, "\n".join(lines).encode())
        os.close(write_end)
        os._exit(0)
    os.close(write_end)
    deadline = time.monotonic() + 30
    while True:
        done_pid, status = os.waitpid(pid, os.WNOHANG)
        if done_pid == pid:
            break
        if time.monotonic() > deadline:
            os.kill(pid, 9)
            os.waitpid(pid, 0)
            os.close(read_end)
            pytest.fail("forked child hung")
        time.sleep(0.02)
    report = b""
    while chunk := os.read(read_end, 65536):
        report += chunk
    os.close(read_end)
    assert os.WIFEXITED(status) and os.WEXITSTATUS(status) == 0, report.decode()
    return report.decode()


@pytest.mark.skipif(not hasattr(os, "fork"), reason="os.fork is POSIX only")
def test_fork_after_use_raises_marauders_error(site: Site) -> None:
    # Repeated forks: a child that touched the parent's runtime or locks failed
    # in a fraction of forks, so one fork is not enough to see it.
    for attempt in range(8):
        crawler = crawl([site.base + "/wide"], _cfg(max_depth=1, per_host_concurrency=4))
        assert isinstance(next(crawler), FetchResult)
        time.sleep(0.2)  # let slow pages get in flight before the fork
        spare = [crawl([site.base + "/wide"], _cfg())]
        assert isinstance(next(spare[0]), FetchResult)
        report = _forked_child_report(crawler, spare, site)
        outcomes = dict(line.split("=", 1) for line in report.splitlines())
        for name in ("next", "crawl", "summary", "enqueue"):
            assert outcomes.get(name, "").startswith("MaraudersError"), (
                f"attempt {attempt}: child report:\n{report}"
            )
        # close and dropping are no-ops in a forked child.
        for name in ("close", "drop"):
            assert outcomes.get(name) == "returned", f"attempt {attempt}: child report:\n{report}"
        crawler.close()


def test_crawl_rejects_bad_arguments() -> None:
    with pytest.raises(TypeError):
        crawl("http://127.0.0.1/")  # type: ignore[arg-type]
    with pytest.raises(TypeError):
        crawl([1])  # type: ignore[list-item]
    with pytest.raises(ConfigError):
        crawl(["http://127.0.0.1/"], config="cfg")  # type: ignore[arg-type]
    with pytest.raises(BrowserError, match="proxy"):
        crawl(["http://127.0.0.1/"], Config(proxy="http://127.0.0.1:1"), browser=True)


def test_invalid_seed_error_does_not_echo_url() -> None:
    # A made-up credential and token: they must never appear in the message.
    bad_seed = "http://user:hunter2@[bad/?token=abc123"
    with pytest.raises(FetchError) as info:
        crawl([bad_seed], _cfg())
    message = str(info.value)
    assert "hunter2" not in message
    assert "abc123" not in message


def test_crawl_error_item_is_a_value(site: Site) -> None:
    # A stopped page is a value, not an error: nothing raises.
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


def test_closed_port_is_a_crawl_error() -> None:
    # A refused connection is a failure, so the item is a CrawlError.
    listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    listener.bind(("127.0.0.1", 0))
    port = listener.getsockname()[1]
    listener.close()
    items = list(crawl([f"http://127.0.0.1:{port}/"], _cfg()))
    assert len(items) == 1
    item = items[0]
    assert isinstance(item, CrawlError)
    assert isinstance(item.error, FetchError)


def test_items_carry_depth_for_the_browser_fallback(site: Site) -> None:
    crawler = crawl([site.base + "/"], _cfg(max_depth=3))
    depths: dict[str, int] = {}
    for item in crawler:
        assert isinstance(item, FetchResult)
        depths[item.url] = crawler._depth
    assert depths[site.base + "/"] == 0
    assert depths[site.base + "/a"] == 1
    assert depths[site.base + "/c"] == 2


def test_enqueue_after_holding_last_item_is_fetched(site: Site) -> None:
    # The crawl has nothing left, so it is waiting. The consumer holds the last
    # item for a while; the URL it enqueues for that item must still be fetched.
    crawler = crawl([site.base + "/c"], _cfg(max_depth=2))
    held = next(crawler)
    assert isinstance(held, FetchResult)
    time.sleep(0.3)
    assert crawler._enqueue([site.base + "/d"], crawler._depth + 1) == 1
    rest = [item for item in crawler if isinstance(item, FetchResult)]
    assert _urls(rest) == {site.base + "/d"}


def test_userinfo_never_reaches_items_or_dedup(site: Site) -> None:
    # Same page under two credentials is one page, and no credential is returned.
    host = site.base.removeprefix("http://")
    seeds = [f"http://u1:pw-one@{host}/c", f"http://u2:pw-two@{host}/c"]
    crawler = crawl(seeds, _cfg())
    first = next(crawler)
    assert isinstance(first, FetchResult)
    assert "@" not in first.url
    assert "pw-" not in repr(first)
    # Enqueued while the crawl is still open: the same page again is a duplicate.
    assert crawler._enqueue([f"http://u3:pw-three@{host}/c"], 1) == 1
    assert list(crawler) == []


def test_cache_true_serves_second_fetch_from_cache(site: Site) -> None:
    cfg = _cfg(cache=True)
    first = fetch(site.base + "/d", cfg)
    second = fetch(site.base + "/d", cfg)
    assert first.from_cache is False
    assert second.from_cache is True
    assert second.body == first.body
    assert site.hit_count("/d") == 1


def test_cache_off_by_default_fetches_twice(site: Site) -> None:
    fetch(site.base + "/c", _cfg())
    again = fetch(site.base + "/c", _cfg())
    assert again.from_cache is False
    assert site.hit_count("/c") == 2


def test_crawl_summary_counts_cache_hits(site: Site) -> None:
    first = crawl([site.base + "/c"], _cfg(cache=True))
    list(first)
    second = crawl([site.base + "/c"], _cfg(cache=True))
    list(second)
    assert first.summary is not None and second.summary is not None
    assert first.summary.from_cache == 0
    assert second.summary.from_cache == second.summary.pages_ok == 1


def test_cache_fields_are_type_checked() -> None:
    with pytest.raises(ConfigError):
        Config(cache="yes")  # type: ignore[arg-type]
    with pytest.raises(ConfigError):
        Config(cache_max_bytes=-1)
    with pytest.raises(ConfigError):
        Config(cache_max_bytes=True)  # type: ignore[arg-type]


def test_the_summary_reports_sitemap_problems(site: Site) -> None:
    with crawl([site.base + "/"], _cfg(sitemaps=True)) as crawler:
        list(crawler)
    summary = crawler.summary
    assert summary is not None
    assert summary.sitemap_warnings, "this site has no sitemap, and the crawl says so"
    assert summary.sitemap_stops == ()
