# owner: qa
"""Spawns `python -m tests.server` (PLAN 9.5) for the Python tests."""

from __future__ import annotations

import http.client
import json
import pathlib
import queue
import subprocess
import sys
import threading
from collections.abc import Iterator
from contextlib import contextmanager
from dataclasses import dataclass
from typing import IO

REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]
FIXTURES_DIR = REPO_ROOT / "tests" / "fixtures"
STARTUP_TIMEOUT_S = 20


@dataclass
class ServerHandle:
    """Handle on one running server process. Each test gets its own."""

    host: str
    port: int

    @property
    def base(self) -> str:
        return f"http://{self.host}:{self.port}"

    def request(
        self,
        method: str,
        path: str,
        body: bytes | None = None,
        headers: dict[str, str] | None = None,
    ) -> tuple[int, dict[str, str], bytes]:
        conn = http.client.HTTPConnection(self.host, self.port, timeout=30)
        sent = {"Connection": "close", **(headers or {})}
        try:
            conn.request(method, path, body=body, headers=sent)
            resp = conn.getresponse()
            headers = {k.lower(): v for k, v in resp.getheaders()}
            return resp.status, headers, resp.read()
        finally:
            conn.close()

    def get(self, path: str) -> tuple[int, dict[str, str], bytes]:
        return self.request("GET", path)

    def reset(self) -> None:
        status, _, _ = self.request("POST", "/__reset", b"")
        assert status == 200

    def set_robots(self, payload: dict[str, object]) -> int:
        status, _, _ = self.request("POST", "/__set_robots", json.dumps(payload).encode())
        return status


def _read_ready_lines(stdout: IO[str]) -> list[str]:
    """Read the LISTEN and PORT lines, giving up after STARTUP_TIMEOUT_S."""
    lines: queue.Queue[str] = queue.Queue()

    def pump() -> None:
        for line in stdout:
            lines.put(line)

    threading.Thread(target=pump, daemon=True).start()
    got: list[str] = []
    while len(got) < 2:
        try:
            got.append(lines.get(timeout=STARTUP_TIMEOUT_S).strip())
        except queue.Empty:
            break
    return got


@contextmanager
def running_server(stderr: IO[str] | None = None) -> Iterator[ServerHandle]:
    """Start a server on an ephemeral loopback port. Stop it on exit.

    Pass `stderr` to capture the server's stderr, for example to check for tracebacks.
    """
    proc = subprocess.Popen(
        [sys.executable, "-m", "tests.server"],
        cwd=REPO_ROOT,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=stderr,
        text=True,
    )
    assert proc.stdout is not None and proc.stdin is not None
    listen_line, port_line = [*_read_ready_lines(proc.stdout), "", ""][:2]
    if not listen_line.startswith("LISTEN=") or not port_line.startswith("PORT="):
        proc.kill()
        proc.wait()
        raise AssertionError(f"server did not start: {listen_line!r} {port_line!r}")
    host, _, _ = listen_line.removeprefix("LISTEN=").rpartition(":")
    try:
        yield ServerHandle(host=host, port=int(port_line.removeprefix("PORT=")))
    finally:
        proc.stdin.close()  # EOF on stdin tells the server to stop
        try:
            proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
