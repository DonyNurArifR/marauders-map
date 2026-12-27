"""Smoke-test an installed marauders-scrape package.

Run with the Python of a clean environment that has the package and its `cli`
extra installed: `python -I scripts/smoke_wheel.py`. It starts its own server on
127.0.0.1, so it contacts no other host. Exit 0 on success.
"""

from __future__ import annotations

import shutil
import subprocess
import sys
import sysconfig
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import marauders_map
from marauders_map import Config, fetch

BODY = "<html><body><h1>Smoke test</h1>" + "<p>Served on loopback. </p>" * 20 + "</body></html>"


class Handler(BaseHTTPRequestHandler):
    def do_GET(self) -> None:
        found = self.path == "/"
        payload = (BODY if found else "not found").encode()
        self.send_response(200 if found else 404)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, format: str, *args: object) -> None:
        return


def check_command() -> None:
    """`marauders --version` from this environment prints the package version."""
    command = shutil.which("marauders", path=sysconfig.get_path("scripts"))
    if command is None:
        raise SystemExit("the marauders command is not installed")
    done = subprocess.run(  # noqa: S603 - the installed console script, fixed arguments
        [command, "--version"], check=True, capture_output=True, text=True, timeout=60
    )
    if done.stdout.strip() != marauders_map.__version__:
        raise SystemExit(f"--version printed {done.stdout!r}")


def check_fetch() -> None:
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        url = f"http://127.0.0.1:{server.server_address[1]}/"
        # ssrf="allow" because the server is on loopback.
        result = fetch(url, config=Config(ssrf="allow", per_host_delay=0.0))
    finally:
        server.shutdown()
        server.server_close()
    outcome = (result.status, result.plan.kind)
    if outcome != (200, "use_http") or "Smoke test" not in str(result.body):
        raise SystemExit(f"unexpected fetch result: {outcome}")


if __name__ == "__main__":
    check_command()
    check_fetch()
    version = marauders_map.__version__
    print(f"smoke_wheel: marauders-scrape {version} OK on {sys.version.split()[0]}")
