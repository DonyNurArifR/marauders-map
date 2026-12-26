# owner: qa
"""Spawns `python -m tests.server` (PLAN 9.5) for the Python tests."""

from __future__ import annotations

import http.client
import json
import pathlib
import subprocess
import sys
from collections.abc import Iterator
from contextlib import contextmanager
from dataclasses import dataclass

REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]
FIXTURES_DIR = REPO_ROOT / "tests" / "fixtures"


@dataclass
class ServerHandle:
    """Handle on one running server process. Each test gets its own."""

    host: str
    port: int

    @property
    def base(self) -> str:
        return f"http://{self.host}:{self.port}"

    def request(
        self, method: str, path: str, body: bytes | None = None
    ) -> tuple[int, dict[str, str], bytes]:
        conn = http.client.HTTPConnection(self.host, self.port, timeout=30)
        try:
            conn.request(method, path, body=body, headers={"Connection": "close"})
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


@contextmanager
def running_server() -> Iterator[ServerHandle]:
    """Start a server on an ephemeral loopback port. Stop it on exit."""
    proc = subprocess.Popen(
        [sys.executable, "-m", "tests.server"],
        cwd=REPO_ROOT,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        text=True,
    )
    assert proc.stdout is not None and proc.stdin is not None
    listen_line = proc.stdout.readline().strip()
    port_line = proc.stdout.readline().strip()
    if not listen_line.startswith("LISTEN=") or not port_line.startswith("PORT="):
        proc.kill()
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
