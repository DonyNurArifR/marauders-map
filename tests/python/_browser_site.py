"""Loopback sites for the browser tests, and the skip rule for them.

A browser test skips when Playwright or Chromium is missing. With
`MARAUDERS_REQUIRE_BROWSER=1` (set in Linux CI) it fails instead, so CI can
never pass by skipping.
"""

from __future__ import annotations

import functools
import http.server
import os
import pathlib
import socket
import sys
import threading
import time
from collections.abc import Callable, Iterator
from contextlib import contextmanager
from dataclasses import dataclass, field
from typing import Any

import pytest

REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]
_VENV_BROWSERS = REPO_ROOT / ".venv" / "ms-playwright"


def browsers_path() -> str | None:
    """Where Chromium is looked for. Set before the home directory is isolated."""
    found = os.environ.get("PLAYWRIGHT_BROWSERS_PATH")
    if found:
        return found
    return str(_VENV_BROWSERS) if _VENV_BROWSERS.is_dir() else None


@functools.cache
def _unavailable() -> str | None:
    """Why browser tests cannot run here, or None when they can."""
    try:
        from playwright.sync_api import sync_playwright
    except ImportError:
        return "playwright is not installed (pip install 'marauders-scrape[browser]')"
    path = browsers_path()
    if path:
        os.environ["PLAYWRIGHT_BROWSERS_PATH"] = path
    try:
        with sync_playwright() as p:
            sandbox = os.environ.get("MARAUDERS_BROWSER_NO_SANDBOX") != "1"
            p.chromium.launch(chromium_sandbox=sandbox).close()
    except Exception as exc:  # any launch failure means no usable browser
        first = str(exc).splitlines()[0] if str(exc) else type(exc).__name__
        return f"chromium cannot start (run `playwright install chromium`): {first}"
    return None


def require_browser() -> None:
    reason = _unavailable()
    if reason is None:
        return
    if os.environ.get("MARAUDERS_REQUIRE_BROWSER") == "1":
        pytest.fail(f"MARAUDERS_REQUIRE_BROWSER=1 but {reason}")
    pytest.skip(reason)


@dataclass
class Reply:
    body: str | bytes = ""
    status: int = 200
    content_type: str | None = "text/html; charset=utf-8"
    headers: tuple[tuple[str, str], ...] = ()
    delay: float = 0.0
    #: Called before the reply is sent; it may block until something else happens.
    gate: Callable[[], object] | None = None


@dataclass
class Site:
    port: int = 0
    routes: dict[str, Reply] = field(default_factory=dict)
    hits: list[str] = field(default_factory=list)
    requests: list[tuple[str, str, dict[str, str]]] = field(default_factory=list)
    arrivals: list[float] = field(default_factory=list)  # time.monotonic, per request
    connections: int = 0
    active: int = 0
    max_active: int = 0
    lock: threading.Lock = field(default_factory=threading.Lock)

    @property
    def base(self) -> str:
        return f"http://127.0.0.1:{self.port}"

    def url(self, path: str) -> str:
        return self.base + path

    def paths(self) -> list[str]:
        with self.lock:
            return list(self.hits)


def _handler(site: Site) -> type[http.server.BaseHTTPRequestHandler]:
    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: Any) -> None:
            return

        def do_GET(self) -> None:
            self._serve()

        def do_POST(self) -> None:
            self._serve()

        def do_HEAD(self) -> None:
            self._serve()

        def do_DELETE(self) -> None:
            self._serve()

        def do_PUT(self) -> None:
            self._serve()

        def _serve(self) -> None:
            path = self.path.split("?")[0]
            with site.lock:
                site.hits.append(path)
                headers = {k.lower(): v for k, v in self.headers.items()}
                site.arrivals.append(time.monotonic())
                site.requests.append((self.command, self.path, headers))
            reply = site.routes.get(path, Reply("not found", status=404))
            if reply.delay or reply.gate:
                with site.lock:
                    site.active += 1
                    site.max_active = max(site.max_active, site.active)
                if reply.gate:
                    reply.gate()
                time.sleep(reply.delay)
                with site.lock:
                    site.active -= 1
            body = reply.body if isinstance(reply.body, bytes) else reply.body.encode()
            try:
                self.send_response(reply.status)
                if reply.content_type:
                    self.send_header("Content-Type", reply.content_type)
                for name, value in reply.headers:
                    self.send_header(name, value)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                if self.command != "HEAD":
                    self.wfile.write(body)
            except OSError:
                return

    return Handler


class _Server(http.server.ThreadingHTTPServer):
    daemon_threads = True
    site: Site

    def get_request(self) -> tuple[socket.socket, Any]:
        accepted = super().get_request()
        with self.site.lock:
            self.site.connections += 1
        return accepted

    def handle_error(self, request: Any, client_address: Any) -> None:
        if not isinstance(sys.exc_info()[1], OSError):
            super().handle_error(request, client_address)


@contextmanager
def running_site(routes: Callable[[Site], dict[str, Reply]] | None = None) -> Iterator[Site]:
    site = Site()
    server = _Server(("127.0.0.1", 0), _handler(site))
    server.site = site
    site.port = server.server_address[1]
    if routes:
        site.routes.update(routes(site))
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield site
    finally:
        server.shutdown()
        server.server_close()


@contextmanager
def udp_sink() -> Iterator[tuple[int, list[int]]]:
    """A UDP port that records the size of every datagram it gets."""
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.bind(("127.0.0.1", 0))
    sock.settimeout(0.1)
    got: list[int] = []
    stop = threading.Event()

    def pump() -> None:
        while not stop.is_set():
            try:
                got.append(len(sock.recvfrom(4096)[0]))
            except TimeoutError:
                continue
            except OSError:
                if sys.platform != "win32":
                    return

    thread = threading.Thread(target=pump, daemon=True)
    thread.start()
    try:
        yield sock.getsockname()[1], got
    finally:
        stop.set()
        thread.join()
        sock.close()


FILLER = "Lorem ipsum dolor sit amet, consectetur adipiscing elit. " * 6


def page(body: str) -> Reply:
    return Reply(f"<!DOCTYPE html><html><head></head><body>{body}</body></html>")


def spa(script: str, head: str = "") -> Reply:
    """An empty mount point with several scripts: the core plans `needs_browser`."""
    return Reply(
        "<!DOCTYPE html><html><head>"
        f"{head}<script>window.a=1</script><script>window.b=2</script></head>"
        f'<body><div id="root"></div><script>{script}</script></body></html>'
    )


def render_into_root(html: str) -> str:
    """A script that fills the mount point with `html` (no backticks in it)."""
    return f"document.getElementById('root').innerHTML = `{html}`;"
