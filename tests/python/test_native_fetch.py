# owner: py-bindings
"""Binding behaviour of the native extension (T2.7): GIL release, error mapping, logging."""

from __future__ import annotations

import logging
import os
import threading
import time
from collections.abc import Iterator
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any

import pytest
from _server_harness import ServerHandle
from marauders_map import _native
from marauders_map.errors import ConfigError, FetchError, MaraudersError

# Loopback is refused by default (SSRF guard), so these tests allow it and
# silence robots. Each test that needs it asserts the matching warnings.
LOCAL: dict[str, Any] = {"ssrf": "allow", "robots": "ignore", "per_host_delay": 0.0}


def test_fetch_releases_gil(server: ServerHandle) -> None:
    # Two threads each run a 1 s fetch. If fetch held the GIL, the second call
    # could not start until the first returned, and the pair would take about
    # 2 s. With the GIL released they overlap and take about 1 s.
    options = {**LOCAL, "per_host_concurrency": 2}
    errors: list[BaseException] = []

    def slow_fetch() -> None:
        try:
            _native.fetch(f"{server.base}/slow?ms=1000", options)
        except BaseException as exc:  # reported on the main thread below
            errors.append(exc)

    workers = [threading.Thread(target=slow_fetch) for _ in range(2)]
    started = time.monotonic()
    for worker in workers:
        worker.start()
    for worker in workers:
        worker.join()
    elapsed = time.monotonic() - started
    assert not errors, errors
    assert elapsed < 1.8, f"two 1 s fetches took {elapsed:.2f} s: the GIL was held"


def test_error_mapping_config_unknown_name_is_config_error() -> None:
    with pytest.raises(ConfigError):
        _native.fetch("https://example.com/", {"no_such_option": 1})


def test_error_mapping_config_out_of_range_is_config_error() -> None:
    with pytest.raises(ConfigError):
        _native.fetch("https://example.com/", {"retries": 9})


@pytest.mark.parametrize("value", [float("nan"), float("inf"), -1.0, 1e300])
def test_error_mapping_bad_duration_is_config_error(value: float) -> None:
    with pytest.raises(ConfigError):
        _native.fetch("https://example.com/", {"connect_timeout": value})


@pytest.mark.parametrize(
    ("name", "value"),
    [("max_pages", -1), ("max_body_bytes", 10**40), ("retries", True), ("retries", "2")],
)
def test_error_mapping_bad_integer_is_config_error(name: str, value: object) -> None:
    # A Python int that does not fit the Rust type must not leak OverflowError.
    with pytest.raises(ConfigError):
        _native.fetch("https://example.com/", {name: value})


def test_error_mapping_invalid_url_is_fetch_error() -> None:
    with pytest.raises(FetchError):
        _native.fetch("not a url", {})


def test_error_mapping_network_failure_is_fetch_error() -> None:
    # Port 1 on loopback is closed, so the connection is refused.
    with pytest.raises(FetchError):
        _native.fetch("http://127.0.0.1:1/", LOCAL)


def test_error_mapping_timeout_is_fetch_error(server: ServerHandle) -> None:
    options = {**LOCAL, "connect_timeout": 1.0, "total_timeout": 1.0}
    with pytest.raises(FetchError):
        _native.fetch(f"{server.base}/slow?ms=5000", options)


def test_log_records_reach_marauders_map_logger(
    server: ServerHandle, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG, logger="marauders_map")
    # robots = ignore logs one warn line per run (4.4.1, 4.18).
    _native.fetch(f"{server.base}/f/static/", LOCAL)
    ours = [r for r in caplog.records if r.name.startswith("marauders_map")]
    assert any(r.levelno == logging.WARNING and "robots" in r.getMessage() for r in ours)
    # Bodies are never logged.
    assert all("<html" not in r.getMessage().lower() for r in caplog.records)


BODY_MARKER = "SECRET-BODY-MARKER-7731"
COOKIE_MARKER = "SECRET-COOKIE-MARKER-4420"
HIDDEN_MARKER = "SECRET-HIDDEN-MARKER-9053"


class _MarkerHandler(BaseHTTPRequestHandler):
    def do_GET(self) -> None:
        body = (
            f"<html><body><p>{BODY_MARKER}</p>"
            f'<form><input type="hidden" name="t" value="{HIDDEN_MARKER}"></form>'
            "</body></html>"
        ).encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Set-Cookie", f"session={COOKIE_MARKER}; Path=/")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, format: str, *args: object) -> None:
        return


@pytest.fixture
def marker_server() -> Iterator[str]:
    """A loopback server whose page and cookie carry known markers."""
    httpd = ThreadingHTTPServer(("127.0.0.1", 0), _MarkerHandler)
    thread = threading.Thread(target=httpd.serve_forever, daemon=True)
    thread.start()
    try:
        yield f"http://127.0.0.1:{httpd.server_address[1]}/page"
    finally:
        httpd.shutdown()
        httpd.server_close()


def test_debug_logs_carry_no_body_or_cookie(
    marker_server: str, caplog: pytest.LogCaptureFixture
) -> None:
    # Every library at DEBUG: html5ever, cookie_store, reqwest, ours.
    caplog.set_level(logging.DEBUG)
    result = _native.fetch(marker_server, LOCAL)
    assert result["body"] is not None
    _native.classify(marker_server, 200, result["headers"], result["body"])
    _native.plan(marker_server, 200, result["headers"], result["body"])
    text = "\n".join(r.getMessage() for r in caplog.records)
    for marker in (BODY_MARKER, COOKIE_MARKER, HIDDEN_MARKER):
        assert marker not in text, f"{marker} reached a log record"
    # Only marauders targets may log: nothing from third-party libraries.
    assert all(r.name.startswith("marauders_map") for r in caplog.records)


def test_classify_releases_gil() -> None:
    # Two threads classify a large page at once. If classify held the GIL, the
    # pair would take about twice as long as one call; with the GIL released
    # the parsing overlaps (needs more than one CPU core).
    row = "<div class='row'><span>item</span><a href='/x'>link</a></div>\n"
    body = "<html><body>" + row * 20_000 + "</body></html>"
    headers: list[tuple[str, str]] = [("content-type", "text/html")]
    url = "https://example.com/big"

    def run() -> None:
        _native.classify(url, 200, headers, body)

    started = time.monotonic()
    run()
    single = time.monotonic() - started

    workers = [threading.Thread(target=run) for _ in range(2)]
    started = time.monotonic()
    for worker in workers:
        worker.start()
    for worker in workers:
        worker.join()
    pair = time.monotonic() - started
    assert single > 0.05, "the page must be large enough to measure"
    assert pair < 1.7 * single, f"pair {pair:.3f}s vs single {single:.3f}s: GIL held"


@pytest.mark.skipif(not hasattr(os, "fork"), reason="needs os.fork (Unix)")
def test_fork_child_gets_maraudererror_not_panic(server: ServerHandle) -> None:
    # Warm the runtime in the parent, then fetch in a forked child.
    _native.fetch(f"{server.base}/f/static/", LOCAL)
    pid = os.fork()
    if pid == 0:  # child: report through the exit code only, never return
        code = 3
        try:
            _native.fetch(f"{server.base}/f/static/", LOCAL)
            code = 0
        except MaraudersError:
            code = 1
        except BaseException:  # a panic or any other exception is a failure
            code = 2
        finally:
            os._exit(code)
    deadline = time.monotonic() + 30
    while True:
        done, status = os.waitpid(pid, os.WNOHANG)
        if done == pid:
            break
        if time.monotonic() > deadline:
            os.kill(pid, 9)
            os.waitpid(pid, 0)
            pytest.fail("forked child hung")
        time.sleep(0.05)
    assert os.waitstatus_to_exitcode(status) in (0, 1), "child raised a non-Marauders error"
