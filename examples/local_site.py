"""A small HTTP server the examples start themselves, on 127.0.0.1 and a free port.

The examples never contact public hosts. Because the server is on loopback,
the examples pass `ssrf="allow"` to `Config`; the default (`"block"`) refuses
loopback addresses, as it should for real crawling.
"""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from threading import Thread
from types import TracebackType


@dataclass(frozen=True)
class Page:
    """One response: status, media type, body text and extra headers."""

    body: str
    status: int = 200
    content_type: str = "text/html; charset=utf-8"
    headers: Mapping[str, str] = field(default_factory=dict)


class LocalSite:
    """Serve `routes` (path -> Page) until the `with` block ends. Unknown paths get 404."""

    def __init__(self, routes: Mapping[str, Page]) -> None:
        self._routes = dict(routes)
        self._server: ThreadingHTTPServer | None = None
        self._thread: Thread | None = None

    @property
    def base(self) -> str:
        if self._server is None:
            raise RuntimeError("the site is not running")
        host, port = self._server.server_address[:2]
        return f"http://{host}:{port}"

    def __enter__(self) -> LocalSite:
        routes = self._routes

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self) -> None:
                page = routes.get(self.path.split("?", 1)[0])
                if page is None:
                    page = Page(body="not found", status=404, content_type="text/plain")
                payload = page.body.encode("utf-8")
                self.send_response(page.status)
                self.send_header("Content-Type", page.content_type)
                self.send_header("Content-Length", str(len(payload)))
                for name, value in page.headers.items():
                    self.send_header(name, value)
                self.end_headers()
                self.wfile.write(payload)

            def log_message(self, format: str, *args: object) -> None:
                return  # keep the example output clean

        self._server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self._thread = Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()
        return self

    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc: BaseException | None,
        tb: TracebackType | None,
    ) -> None:
        if self._server is not None:
            self._server.shutdown()
            self._server.server_close()
        if self._thread is not None:
            self._thread.join(timeout=5)
        self._server = None
        self._thread = None
