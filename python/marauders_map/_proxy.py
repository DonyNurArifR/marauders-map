"""The loopback proxy that every browser connection goes through.

This is the hard floor of the browser's SSRF guard. The browser never resolves
or connects by itself: it asks this proxy, which takes the addresses from the
core guard and connects to exactly those, so there is no second DNS lookup to
rebind. It covers what request interception cannot see.

Rules:

- `CONNECT` (https, wss): SSRF check of host and port. The path is hidden, so
  robots is not checked here. The tunnel must start as TLS, which refuses
  plain `ws://`.
- Plain `http`: SSRF and robots check of the full URL, `GET`, `HEAD` or
  `OPTIONS` without a body, one request per connection.
- Every client must present the random credentials of this proxy.
"""

from __future__ import annotations

import base64
import contextlib
import hmac
import secrets
import select
import socket
import threading
import time
from collections.abc import Callable
from typing import Any
from urllib.parse import urlsplit

_MAX_HEAD = 64 * 1024
_CHUNK = 64 * 1024
# Authenticated connections per render, and connections served at once.
_MAX_CONNECTIONS = 2_000
_MAX_HANDLERS = 128
# The longest a client may take to send its request head.
_HEAD_SECONDS = 10.0
_METHODS = ("GET", "HEAD", "OPTIONS")
_DROPPED = ("connection", "proxy-connection", "proxy-authorization", "keep-alive", "upgrade")
_TLS_HANDSHAKE = 0x16


def origin_of(url: str) -> str:
    """`scheme://host:port`, the key under which a refusal is recorded."""
    parts = urlsplit(url)
    port = parts.port or (443 if parts.scheme in ("https", "wss") else 80)
    scheme = "https" if parts.scheme in ("https", "wss") else "http"
    return f"{scheme}://{(parts.hostname or '').rstrip('.')}:{port}"


class FilterProxy:
    """A guarded forward proxy on an ephemeral loopback port."""

    def __init__(
        self,
        guard: Any,
        *,
        max_bytes: int,
        connect_timeout: float,
        idle_timeout: float,
        stopped: Callable[[str], dict[str, Any] | None] | None = None,
    ) -> None:
        self._guard = guard
        self._stopped = stopped
        self._handlers = threading.BoundedSemaphore(_MAX_HANDLERS)
        self._max_bytes = max_bytes
        self._connect_timeout = connect_timeout
        self._idle_timeout = idle_timeout
        self.username = secrets.token_hex(8)
        self.password = secrets.token_hex(24)
        token = base64.b64encode(f"{self.username}:{self.password}".encode()).decode()
        self._credentials = f"Basic {token}"
        self._lock = threading.Lock()
        self._sockets: set[socket.socket] = set()
        self._closed = False
        self._bytes = 0
        self._connections = 0
        self.overflowed = False
        #: origin (CONNECT) or URL (http) -> stop dict of a refused request.
        self.refused: dict[str, dict[str, Any]] = {}
        #: origins and URLs that passed the guard but could not be connected.
        self.failed: set[str] = set()
        self._server = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self._server.bind(("127.0.0.1", 0))
        self._server.listen(128)
        self._server.settimeout(0.2)
        self.port: int = self._server.getsockname()[1]
        self._thread = threading.Thread(target=self._accept, daemon=True)
        self._thread.start()

    def __enter__(self) -> FilterProxy:
        return self

    def __exit__(self, *exc_info: object) -> None:
        self.close()

    def reset(self) -> None:
        """Drop every connection and start a new byte budget (one per render)."""
        with self._lock:
            open_sockets = list(self._sockets)
            self._bytes = 0
            self._connections = 0
            self.overflowed = False
            self.refused = {}
            self.failed = set()
        for sock in open_sockets:
            _shutdown(sock)

    def close(self) -> None:
        with self._lock:
            self._closed = True
        self.reset()
        self._thread.join(2.0)
        self._server.close()

    def _accept(self) -> None:
        while not self._closed:
            # At the cap, new connections wait in the listen backlog.
            if not self._handlers.acquire(timeout=0.2):
                continue
            try:
                client, _ = self._server.accept()
                threading.Thread(target=self._serve, args=(client,), daemon=True).start()
            except TimeoutError:
                self._handlers.release()
            except (OSError, RuntimeError):
                self._handlers.release()
                return

    def _track(self, sock: socket.socket) -> None:
        with self._lock:
            self._sockets.add(sock)
            closed = self._closed
        if closed:
            _shutdown(sock)

    def _drop(self, sock: socket.socket) -> None:
        with self._lock:
            self._sockets.discard(sock)
        sock.close()

    def _serve(self, client: socket.socket) -> None:
        self._track(client)
        try:
            head, rest = _read_head(client, _HEAD_SECONDS)
            client.settimeout(self._idle_timeout)
            if head is None:
                return
            lines = head.decode("latin-1").split("\r\n")
            headers = [line.partition(":") for line in lines[1:] if line]
            if not self._authorized(headers):
                _reply(client, "407 Proxy Authentication Required", "Proxy-Authenticate: Basic\r\n")
                return
            # Counted only now, so a stranger cannot spend the page's budget.
            with self._lock:
                self._connections += 1
                if self._connections > _MAX_CONNECTIONS:
                    return
            method, _, target = lines[0].partition(" ")
            target = target.rpartition(" ")[0]
            if method == "CONNECT":
                self._tunnel(client, target, rest)
            else:
                self._forward(client, method, target, headers, rest)
        except Exception:  # a broken or hostile connection ends here
            return
        finally:
            self._drop(client)
            self._handlers.release()

    def _authorized(self, headers: list[tuple[str, str, str]]) -> bool:
        return any(
            name.lower() == "proxy-authorization"
            and hmac.compare_digest(value.strip().encode("latin-1"), self._credentials.encode())
            for name, _, value in headers
        )

    def _connect(self, host: str, port: int, addresses: list[str]) -> socket.socket:
        """Connect to a validated address. Only `ssrf = allow` has none to pin."""
        error: OSError = OSError("no address")
        for address in addresses or [host]:
            try:
                return socket.create_connection((address, port), self._connect_timeout)
            except OSError as exc:
                error = exc
        raise error

    def _ask(self, rule: Callable[[str], dict[str, Any]], url: str) -> dict[str, Any]:
        """A stopped host is refused before anything is asked of it."""
        stop = None if self._stopped is None else self._stopped(url)
        return {"stop": stop} if stop is not None else rule(url)

    def _refuse(self, client: socket.socket, key: str, stop: dict[str, Any]) -> None:
        with self._lock:
            self.refused[key] = stop
        _reply(client, "403 Forbidden")

    def _tunnel(self, client: socket.socket, authority: str, early: bytes) -> None:
        parts = urlsplit(f"https://{authority}")
        if parts.netloc != authority or "@" in authority or not parts.hostname or not parts.port:
            _reply(client, "400 Bad Request")
            return
        key = origin_of(f"https://{authority}")
        verdict = self._ask(self._guard.admit, f"https://{authority}/")
        if verdict["stop"] is not None:
            self._refuse(client, key, verdict["stop"])
            return
        client.sendall(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        first = early or client.recv(_CHUNK)
        if not first or first[0] != _TLS_HANDSHAKE:
            return
        try:
            upstream = self._connect(parts.hostname, parts.port, verdict["addresses"])
        except OSError:
            with self._lock:
                self.failed.add(key)
            return
        self._track(upstream)
        try:
            upstream.sendall(first)
            self._relay(client, upstream, both=True)
        finally:
            self._drop(upstream)

    def _forward(
        self,
        client: socket.socket,
        method: str,
        url: str,
        headers: list[tuple[str, str, str]],
        early: bytes,
    ) -> None:
        parts = urlsplit(url)
        if parts.scheme != "http" or not parts.hostname or "@" in parts.netloc:
            _reply(client, "400 Bad Request")
            return
        has_body = bool(early) or any(
            name.lower() == "transfer-encoding"
            or (name.lower() == "content-length" and value.strip() != "0")
            for name, _, value in headers
        )
        if method not in _METHODS or has_body:
            _reply(client, "405 Method Not Allowed")
            return
        verdict = self._ask(self._guard.check, url)
        if verdict["stop"] is not None:
            self._refuse(client, url, verdict["stop"])
            return
        try:
            upstream = self._connect(parts.hostname, parts.port or 80, verdict["addresses"])
        except OSError:
            with self._lock:
                self.failed.add(url)
            _reply(client, "502 Bad Gateway")
            return
        self._track(upstream)
        try:
            upstream.settimeout(self._idle_timeout)
            path = (parts.path or "/") + (f"?{parts.query}" if parts.query else "")
            kept = [f"{name}:{value}" for name, _, value in headers if name.lower() not in _DROPPED]
            request = "\r\n".join([f"{method} {path} HTTP/1.1", *kept, "Connection: close"])
            upstream.sendall(f"{request}\r\n\r\n".encode("latin-1"))
            head, rest = _read_head(upstream, self._idle_timeout)
            if head is None:
                with self._lock:
                    self.failed.add(url)
                _reply(client, "502 Bad Gateway")
                return
            # The browser must not reuse this connection: a second request on
            # it would not be checked.
            lines = head.decode("latin-1").split("\r\n")
            kept = [
                line
                for line in lines[1:]
                if line and line.partition(":")[0].strip().lower() not in _DROPPED
            ]
            response = "\r\n".join([lines[0], *kept, "Connection: close"])
            if not self._spend(len(rest)):
                return
            client.sendall(f"{response}\r\n\r\n".encode("latin-1") + rest)
            self._relay(client, upstream, both=False)
        finally:
            self._drop(upstream)

    def _spend(self, count: int) -> bool:
        with self._lock:
            self._bytes += count
            if self._bytes > self._max_bytes:
                self.overflowed = True
            return not self.overflowed

    def _relay(self, client: socket.socket, upstream: socket.socket, *, both: bool) -> None:
        """Copy upstream to client; also client to upstream when `both`.

        Without `both`, anything further from the client ends the connection.
        """
        while True:
            ready, _, _ = select.select([client, upstream], [], [], self._idle_timeout)
            if not ready:
                return
            for source in ready:
                data = source.recv(_CHUNK)
                if not data:
                    return
                if source is upstream:
                    if not self._spend(len(data)):
                        return
                    client.sendall(data)
                elif both:
                    upstream.sendall(data)
                else:
                    return


def _shutdown(sock: socket.socket) -> None:
    with contextlib.suppress(OSError):
        sock.shutdown(socket.SHUT_RDWR)


def _reply(client: socket.socket, status: str, extra: str = "") -> None:
    client.sendall(
        f"HTTP/1.1 {status}\r\n{extra}Content-Length: 0\r\nConnection: close\r\n\r\n".encode()
    )


def _read_head(sock: socket.socket, seconds: float) -> tuple[bytes | None, bytes]:
    """The head up to the blank line and what was read past it.

    The whole head must arrive within `seconds`, however slowly it is dripped.
    """
    deadline = time.monotonic() + seconds
    data = b""
    while b"\r\n\r\n" not in data:
        left = deadline - time.monotonic()
        if len(data) > _MAX_HEAD or left <= 0:
            return None, b""
        sock.settimeout(left)
        chunk = sock.recv(_CHUNK)
        if not chunk:
            return None, b""
        data += chunk
    head, _, rest = data.partition(b"\r\n\r\n")
    return head, rest
