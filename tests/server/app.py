"""Loopback HTTP server that serves the synthetic fixtures.

Stdlib only, Python 3.9 or newer. The server binds 127.0.0.1 and nothing else.
Each test should start its own server, so counters and robots content never
leak between tests.

Routes
------
- `GET /f/<fixture>/` serves `tests/fixtures/<fixture>/body.html` with the
  status, headers and `content_type` from `response.json`. The query string is
  ignored. Unknown or malformed names get 404.
- `GET /robots.txt` serves the content set by `POST /__set_robots`. With
  nothing set it returns 404 (no robots file).
- `GET /redirect/<n>` redirects n times to `/f/static/`. `n=0` serves the static
  page directly. `GET /redirect/loop` redirects to itself.
- `GET /slow?ms=<n>` sleeps n milliseconds (capped at 60 s), then returns 200.
- `GET /oversize` serves the `oversize_body` fixture (11 MiB).
- `GET /status/<code>` returns that status code with a short text body.
- `GET /sitemap.xml`, `GET /sitemap_index.xml`, `GET /sitemap_part1.xml.gz`
  serve the `sitemap_index` fixture. The `.gz` route gzips its child file.
- `POST /__reset` clears request counters and robots content.
- `POST /__set_robots` takes JSON, either `{"fixture": "<name>"}` (status and
  body from that fixture) or `{"status": <int>, "body": "<text>"}`.

Fixture keys in `response.json` (all optional except `status`)
- `status`, `headers` (list of `[name, value]`), `content_type`. No
  `Content-Type` header is sent unless `content_type` is set. A Content-Type in
  `headers` is sent as listed and replaces `content_type`.
- `body_encoding`: codec used to encode `body.html`. Default `utf-8`.
- `delay_ms`: sleep before the response.
- `first_status`: status for the first request after a reset. Later requests
  get `status`. Used by `flaky_503_then_200`.
- `body_repeat`: `{"unit": <text>, "count": <int>}`. Appends `unit` `count`
  times after `body.html`. Used for bodies too big to commit.

In every body, `{{base}}` is replaced by the server's base URL, for example
`http://127.0.0.1:53124`.

Expectation conventions for `expected.json` live with the fixtures, not here.
"""

from __future__ import annotations

import gzip
import http.cookies
import http.server
import json
import re
import sys
import threading
import time
from pathlib import Path
from typing import Any
from urllib.parse import parse_qs, urlsplit

HOST = "127.0.0.1"
REPO_ROOT = Path(__file__).resolve().parents[2]
FIXTURES_DIR = REPO_ROOT / "tests" / "fixtures"

MAX_REDIRECTS = 1000
MAX_SLOW_MS = 60_000
MAX_POST_BYTES = 1024 * 1024
BOMB_BYTES = 64 * 1024 * 1024
CHUNK_BYTES = 64 * 1024
MAX_RETRY_AFTER = 10**10
FIXTURE_NAME = re.compile(r"^[a-z0-9_]+$")


class FixtureError(Exception):
    """A fixture directory is missing or malformed."""


def load_fixture(fixtures_dir: Path, name: str) -> tuple[dict[str, Any], bytes] | None:
    """Return `(response.json, body.html bytes)` or None when `name` is unknown."""
    if not FIXTURE_NAME.fullmatch(name):
        return None
    folder = fixtures_dir / name
    meta_path = folder / "response.json"
    if not meta_path.is_file():
        return None
    try:
        meta = json.loads(meta_path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as exc:
        raise FixtureError(f"{name}/response.json: {exc}") from exc
    if not isinstance(meta, dict) or not isinstance(meta.get("status"), int):
        raise FixtureError(f"{name}/response.json needs an integer status")
    body_path = folder / "body.html"
    raw = body_path.read_bytes() if body_path.is_file() else b""
    return meta, raw


def render_body(meta: dict[str, Any], raw: bytes, base: str) -> bytes:
    """Apply `body_hex`, `body_repeat`, `{{base}}` and `body_encoding` to a body."""
    if "body_hex" in meta:
        return bytes.fromhex(str(meta["body_hex"]))
    if "body_repeat" in meta:
        repeat = meta["body_repeat"]
        raw = raw + str(repeat["unit"]).encode("utf-8") * int(repeat["count"])
    text = raw.decode("utf-8").replace("{{base}}", base)
    return text.encode(str(meta.get("body_encoding", "utf-8")))


class App:
    """State shared by every handler thread of one server."""

    def __init__(self, fixtures_dir: Path) -> None:
        self.fixtures_dir = fixtures_dir
        self.base = ""
        self._lock = threading.Lock()
        self._hits: dict[str, int] = {}
        self._robots: tuple[int, bytes] | None = None
        self._path_hits: dict[str, int] = {}
        self._bomb: bytes | None = None

    def record_path(self, path: str) -> None:
        with self._lock:
            self._path_hits[path] = self._path_hits.get(path, 0) + 1

    def path_hits(self) -> dict[str, int]:
        with self._lock:
            return dict(self._path_hits)

    def bomb(self) -> bytes:
        """A gzip stream that inflates to BOMB_BYTES of zeros. Built once."""
        with self._lock:
            if self._bomb is None:
                self._bomb = gzip.compress(b"\0" * BOMB_BYTES, compresslevel=9, mtime=0)
            return self._bomb

    def next_hit(self, name: str) -> int:
        """Return how many earlier requests hit `name` since the last reset."""
        with self._lock:
            count = self._hits.get(name, 0)
            self._hits[name] = count + 1
            return count

    def reset(self) -> None:
        with self._lock:
            self._hits.clear()
            self._path_hits.clear()
            self._robots = None

    def set_robots(self, status: int, body: bytes) -> None:
        with self._lock:
            self._robots = (status, body)

    def robots(self) -> tuple[int, bytes]:
        with self._lock:
            return self._robots if self._robots is not None else (404, b"")


class _Handler(http.server.BaseHTTPRequestHandler):
    app: App  # set by make_server through a subclass

    protocol_version = "HTTP/1.0"
    server_version = "marauders-test-server"
    sys_version = ""

    def log_message(self, format: str, *args: object) -> None:
        return  # keep test output quiet

    def do_GET(self) -> None:
        self._record()
        self._route_get()

    def do_POST(self) -> None:
        self._record()
        self._route_post()

    def _record(self) -> None:
        path = urlsplit(self.path).path
        if path not in ("/__hits", "/__reset"):
            self.app.record_path(path)

    # -- GET ---------------------------------------------------------------

    def _route_get(self) -> None:
        parts = urlsplit(self.path)
        path = parts.path
        query = parse_qs(parts.query)

        if path.startswith("/f/"):
            name = path[len("/f/") :].rstrip("/")
            self._serve_fixture(name)
            return
        if path == "/robots.txt":
            status, body = self.app.robots()
            self._send(status, body, "text/plain; charset=utf-8")
            return
        if path == "/redirect/loop":
            self._redirect("/redirect/loop")
            return
        match = re.fullmatch(r"/redirect/(\d+)", path)
        if match:
            self._redirect_n(int(match.group(1)))
            return
        if path == "/slow":
            self._slow(query)
            return
        if path == "/oversize":
            self._serve_fixture("oversize_body")
            return
        match = re.fullmatch(r"/status/(\d+)", path)
        if match:
            self._status(int(match.group(1)))
            return
        if path == "/__hits":
            self._send(
                200, json.dumps(self.app.path_hits(), sort_keys=True).encode(), "application/json"
            )
            return
        if path == "/cookie/set":
            self._send(
                200, b"set", "text/plain; charset=utf-8", [("Set-Cookie", "sid=synthetic; Path=/")]
            )
            return
        if path == "/cookie/echo":
            self._send(200, self.headers.get("Cookie", "").encode(), "text/plain; charset=utf-8")
            return
        if path == "/cookie/check":
            self._cookie_check(query)
            return
        if path.startswith("/gzip/"):
            self._serve_gzip(path[len("/gzip/") :])
            return
        if path == "/bomb/gzip":
            self._send(
                200, self.app.bomb(), "text/html; charset=utf-8", [("Content-Encoding", "gzip")]
            )
            return
        if path == "/oversize/close":
            self._serve_unframed("oversize_body")
            return
        if path == "/oversize/chunked":
            self._serve_chunked("oversize_body")
            return
        if path in ("/flaky503", "/flaky503/"):
            self._flaky_503(query)
            return
        if path == "/delayed503":
            self._delayed_503(query)
            return
        if path == "/sitemap_index.xml":
            self._serve_fixture("sitemap_index")
            return
        if path == "/sitemap.xml":
            self._serve_sitemap_child("sitemap_plain.xml", gz=False)
            return
        if path == "/sitemap_part1.xml.gz":
            self._serve_sitemap_child("sitemap_gz.xml", gz=True)
            return
        self._send(404, b"not found", "text/plain; charset=utf-8")

    def _serve_fixture(self, name: str) -> None:
        loaded = load_fixture(self.app.fixtures_dir, name)
        if loaded is None:
            self._send(404, b"no such fixture", "text/plain; charset=utf-8")
            return
        meta, raw = loaded
        hit = self.app.next_hit(name)
        delay_ms = min(int(meta.get("delay_ms", 0)), MAX_SLOW_MS)
        if delay_ms:
            time.sleep(delay_ms / 1000)
        if hit == 0 and "first_status" in meta:
            first = [(str(k), str(v)) for k, v in meta.get("first_headers", [])]
            listed = any(k.lower() == "content-type" for k, _ in first)
            ctype = None if listed else meta.get("content_type")
            self._send(int(meta["first_status"]), b"", ctype, first)
            return
        body = render_body(meta, raw, self.app.base)
        headers = [(str(k), str(v)) for k, v in meta.get("headers", [])]
        # A Content-Type listed in `headers` wins over the `content_type` key.
        listed = any(k.lower() == "content-type" for k, _ in headers)
        ctype = None if listed else meta.get("content_type")
        self._send(int(meta["status"]), body, ctype, headers)

    def _serve_sitemap_child(self, filename: str, gz: bool) -> None:
        path = self.app.fixtures_dir / "sitemap_index" / filename
        if not path.is_file():
            self._send(404, b"no such fixture", "text/plain; charset=utf-8")
            return
        body = path.read_bytes().decode("utf-8").replace("{{base}}", self.app.base)
        raw = body.encode("utf-8")
        if gz:
            self._send(200, gzip.compress(raw, mtime=0), "application/gzip")
        else:
            self._send(200, raw, "application/xml; charset=utf-8")

    def _cookie_check(self, query: dict[str, list[str]]) -> None:
        name = query.get("name", [""])[0]
        value = query.get("value", [""])[0]
        jar: http.cookies.SimpleCookie = http.cookies.SimpleCookie()
        try:
            jar.load(self.headers.get("Cookie", ""))
        except http.cookies.CookieError:
            jar = http.cookies.SimpleCookie()
        ok = name in jar and jar[name].value == value
        if ok:
            self._send(200, b"ok", "text/plain; charset=utf-8")
        else:
            self._send(403, b"mismatch", "text/plain; charset=utf-8")

    def _serve_gzip(self, name: str) -> None:
        loaded = load_fixture(self.app.fixtures_dir, name)
        if loaded is None:
            self._send(404, b"no such fixture", "text/plain; charset=utf-8")
            return
        meta, raw = loaded
        body = gzip.compress(render_body(meta, raw, self.app.base), mtime=0)
        ctype = meta.get("content_type", "text/html; charset=utf-8")
        self._send(200, body, ctype, [("Content-Encoding", "gzip")])

    def _fixture_body(self, name: str) -> tuple[dict[str, Any], bytes] | None:
        loaded = load_fixture(self.app.fixtures_dir, name)
        if loaded is None:
            return None
        meta, raw = loaded
        return meta, render_body(meta, raw, self.app.base)

    def _serve_unframed(self, name: str) -> None:
        """200 with no Content-Length: the body ends when the connection closes."""
        found = self._fixture_body(name)
        if found is None:
            self._send(404, b"no such fixture", "text/plain; charset=utf-8")
            return
        meta, body = found
        self.send_response(200)
        self.send_header("Content-Type", str(meta.get("content_type", "text/html")))
        self.end_headers()
        self.wfile.write(body)

    def _serve_chunked(self, name: str) -> None:
        """200 with Transfer-Encoding: chunked, sent as HTTP/1.1 and then closed."""
        found = self._fixture_body(name)
        if found is None:
            self._send(404, b"no such fixture", "text/plain; charset=utf-8")
            return
        meta, body = found
        head = (
            "HTTP/1.1 200 OK\r\n"
            f"Content-Type: {meta.get('content_type', 'text/html')}\r\n"
            "Transfer-Encoding: chunked\r\n"
            "Connection: close\r\n\r\n"
        )
        self.wfile.write(head.encode("latin-1"))
        for start in range(0, len(body), CHUNK_BYTES):
            piece = body[start : start + CHUNK_BYTES]
            self.wfile.write(f"{len(piece):x}\r\n".encode("latin-1") + piece + b"\r\n")
        self.wfile.write(b"0\r\n\r\n")

    def _flaky_503(self, query: dict[str, list[str]]) -> None:
        """First request after a reset gets 503 with Retry-After; later ones get 200."""
        try:
            retry = int(query.get("retry_after", ["1"])[0])
        except ValueError:
            self._send(400, b"retry_after must be an integer", "text/plain; charset=utf-8")
            return
        if not 0 <= retry <= MAX_RETRY_AFTER:
            self._send(400, b"retry_after out of range", "text/plain; charset=utf-8")
            return
        if self.app.next_hit("/flaky503") == 0:
            self._send(
                503, b"retry later", "text/plain; charset=utf-8", [("Retry-After", str(retry))]
            )
        else:
            self._serve_fixture("static")

    def _delayed_503(self, query: dict[str, list[str]]) -> None:
        try:
            ms = int(query.get("ms", ["0"])[0])
        except ValueError:
            self._send(400, b"ms must be an integer", "text/plain; charset=utf-8")
            return
        time.sleep(min(max(ms, 0), MAX_SLOW_MS) / 1000)
        self._send(503, b"delayed", "text/plain; charset=utf-8")

    def _redirect(self, location: str) -> None:
        self._send(302, b"", None, [("Location", location)])

    def _redirect_n(self, count: int) -> None:
        if count > MAX_REDIRECTS:
            self._send(400, b"too many redirects requested", "text/plain; charset=utf-8")
            return
        if count == 0:
            self._serve_fixture("static")
        elif count == 1:
            self._redirect("/f/static/")
        else:
            self._redirect(f"/redirect/{count - 1}")

    def _slow(self, query: dict[str, list[str]]) -> None:
        try:
            ms = int(query.get("ms", ["0"])[0])
        except ValueError:
            self._send(400, b"ms must be an integer", "text/plain; charset=utf-8")
            return
        time.sleep(min(max(ms, 0), MAX_SLOW_MS) / 1000)
        self._send(200, b"slow", "text/plain; charset=utf-8")

    def _status(self, code: int) -> None:
        if not 100 <= code <= 599:
            self._send(400, b"status out of range", "text/plain; charset=utf-8")
            return
        headers = [("Location", "/f/static/")] if 300 <= code <= 399 else []
        self._send(code, f"status {code}".encode(), "text/plain; charset=utf-8", headers)

    # -- POST --------------------------------------------------------------

    def _route_post(self) -> None:
        if self.path == "/__reset":
            self.app.reset()
            self._send(200, b"ok", "text/plain; charset=utf-8")
            return
        if self.path == "/__set_robots":
            self._set_robots()
            return
        self._send(404, b"not found", "text/plain; charset=utf-8")

    def _set_robots(self) -> None:
        try:
            length = int(self.headers.get("Content-Length", "0"))
            if not 0 <= length <= MAX_POST_BYTES:
                raise ValueError("body size")
            payload = json.loads(self.rfile.read(length).decode("utf-8"))
            if not isinstance(payload, dict):
                raise ValueError("payload must be an object")
            if "fixture" in payload:
                loaded = load_fixture(self.app.fixtures_dir, str(payload["fixture"]))
                if loaded is None:
                    raise ValueError("unknown fixture")
                meta, raw = loaded
                status = int(meta["status"])
                body = render_body(meta, raw, self.app.base)
            else:
                status = int(payload["status"])
                body = str(payload["body"]).encode("utf-8")
            if not 100 <= status <= 599:
                raise ValueError("status out of range")
        except (KeyError, TypeError, ValueError, UnicodeDecodeError) as exc:
            self._send(400, str(exc).encode("utf-8"), "text/plain; charset=utf-8")
            return
        self.app.set_robots(status, body)
        self._send(200, b"ok", "text/plain; charset=utf-8")

    # -- shared ------------------------------------------------------------

    def _send(
        self,
        status: int,
        body: bytes,
        content_type: object = None,
        headers: list[tuple[str, str]] | None = None,
    ) -> None:
        self.send_response(status)
        if content_type is not None:
            self.send_header("Content-Type", str(content_type))
        for name, value in headers or []:
            self.send_header(name, value)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


class _Server(http.server.ThreadingHTTPServer):
    daemon_threads = True
    # The stdlib default of 5 resets connections when a client opens several at
    # once, which tests and benchmarks then see as network errors and retries.
    request_queue_size = 128

    def handle_error(self, request: object, client_address: object) -> None:
        """Client aborts are expected in tests. Do not print a traceback for them."""
        exc = sys.exc_info()[1]
        if isinstance(exc, (BrokenPipeError, ConnectionResetError, ConnectionAbortedError)):
            return
        super().handle_error(request, client_address)  # type: ignore[arg-type]


def make_server(fixtures_dir: Path = FIXTURES_DIR, port: int = 0) -> _Server:
    """Bind a threaded server on 127.0.0.1. Port 0 picks an ephemeral port."""
    app = App(fixtures_dir)
    handler = type("Handler", (_Handler,), {"app": app})
    server = _Server((HOST, port), handler)
    app.base = f"http://{HOST}:{server.server_address[1]}"
    return server
