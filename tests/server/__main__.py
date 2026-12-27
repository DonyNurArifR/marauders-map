"""Entry point: `python -m tests.server`.

Prints `LISTEN=127.0.0.1:<port>` and `PORT=<port>` on stdout, then serves
until its stdin reaches end-of-file. The parent process must keep stdin open;
closing it stops the server, so an orphaned server exits with its parent.

`--fixtures-dir DIR` serves the fixture layout found in DIR instead of
`tests/fixtures`. The benchmarks use it to serve their generated corpus.
"""

from __future__ import annotations

import argparse
import sys
import threading
from pathlib import Path

from tests.server.app import FIXTURES_DIR, make_server


def _stop_on_stdin_eof(server: object) -> None:
    try:
        if sys.stdin is not None:
            sys.stdin.buffer.read()
    except OSError:
        pass
    shutdown = getattr(server, "shutdown", None)
    if callable(shutdown):
        shutdown()


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(prog="python -m tests.server")
    parser.add_argument("--fixtures-dir", type=Path, default=FIXTURES_DIR)
    args = parser.parse_args(argv)
    server = make_server(fixtures_dir=args.fixtures_dir)
    host, port = server.server_address[0], server.server_address[1]
    print(f"LISTEN={host}:{port}", flush=True)
    print(f"PORT={port}", flush=True)
    threading.Thread(target=_stop_on_stdin_eof, args=(server,), daemon=True).start()
    try:
        server.serve_forever()
    finally:
        server.server_close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
