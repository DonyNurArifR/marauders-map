"""Benchmark driver for marauders-scrape against BeautifulSoup and httpx.

Usage (from the repository root, with the `bench` extra installed and the
extension built with `maturin develop --release`):

    python benches/run.py [--runs 5] [--json-out PATH]

What it does:
  1. Generates the synthetic corpus (benches/gen.py) into a temporary directory.
  2. Starts `python -m tests.server --fixtures-dir <corpus>` as its own process
     on 127.0.0.1 and keeps its stdin open until the end.
  3. Checks that both extractors return the same field dict for all pages.
  4. Runs each operation in a fresh process, `--runs` times. The order of the
     four operations alternates between runs.
  5. Checks the crawl results and the server's hit counts after every run.
  6. Prints a summary and optionally writes it as JSON.

Each measurement is a separate process, so peak RSS is per operation.
"""

from __future__ import annotations

import argparse
import json
import math
import os
import platform
import statistics
import subprocess
import sys
import tempfile
import urllib.request
from pathlib import Path
from typing import Any

BENCH_DIR = Path(__file__).resolve().parent
REPO_ROOT = BENCH_DIR.parent
sys.path.insert(0, str(BENCH_DIR))

from gen import PAGE_COUNT, SCHEMA, load_pages, page_url, write_corpus  # noqa: E402
from workers import CRAWL_URLS, baseline_fields  # noqa: E402

OPERATIONS = ("extract-marauders", "extract-bs4", "crawl-marauders", "crawl-httpx")


def start_server(corpus: Path) -> tuple[subprocess.Popen[str], str]:
    """Start tests/server as its own process and return it with its base URL."""
    proc = subprocess.Popen(  # noqa: S603
        [sys.executable, "-m", "tests.server", "--fixtures-dir", str(corpus)],
        cwd=REPO_ROOT,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        text=True,
    )
    assert proc.stdout is not None
    for line in proc.stdout:
        if line.startswith("PORT="):
            return proc, f"http://127.0.0.1:{int(line.split('=', 1)[1])}"
    raise RuntimeError("test server exited before printing its port")


def stop_server(proc: subprocess.Popen[str]) -> None:
    if proc.stdin is not None:
        proc.stdin.close()  # the server stops at end-of-file on stdin
    proc.wait(timeout=20)


def server_request(base: str, path: str, method: str = "GET") -> Any:
    request = urllib.request.Request(  # noqa: S310
        base + path, method=method, data=b"" if method == "POST" else None
    )
    with urllib.request.urlopen(request, timeout=30) as response:  # noqa: S310
        body = response.read()
    return json.loads(body) if method == "GET" else None


def run_worker(op: str, corpus: Path, base: str) -> dict[str, Any]:
    proc = subprocess.run(  # noqa: S603
        [sys.executable, str(BENCH_DIR / "workers.py"), op, str(corpus), base],
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        timeout=900,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"{op} failed:\n{proc.stderr}")
    return json.loads(proc.stdout.strip().splitlines()[-1])


def verify_extraction(corpus: Path) -> int:
    """Both extractors must return the same field dict for every page."""
    import marauders_map
    from bs4 import BeautifulSoup

    schema = marauders_map.Schema.load(SCHEMA)
    pages = load_pages(corpus)
    for index, html in enumerate(pages):
        ours = marauders_map.extract(html, schema, url=page_url(index)).fields
        theirs = baseline_fields(BeautifulSoup(html, "lxml"))
        if ours != theirs:
            raise AssertionError(f"page {index}: marauders {ours!r} != baseline {theirs!r}")
    return len(pages)


def verify_crawl_run(result: dict[str, Any], base: str, name: str) -> None:
    if result["urls"] != CRAWL_URLS or result["urls_with_200"] != CRAWL_URLS:
        raise AssertionError(f"{name}: expected {CRAWL_URLS} x 200, got {result}")
    if result["errors"]:
        raise AssertionError(f"{name}: {result['errors']} errors")
    hits = server_request(base, "/__hits")
    for index in range(CRAWL_URLS):
        path = f"/f/p{index:04d}/"
        if hits.get(path) != 1:
            raise AssertionError(f"{name}: {path} hit {hits.get(path)} times")


def percentile(sorted_values: list[int], pct: float) -> int:
    """Nearest-rank percentile of an ascending list."""
    rank = max(1, math.ceil(pct * len(sorted_values) / 100))
    return sorted_values[rank - 1]


def summarize_extract(runs: list[dict[str, Any]]) -> dict[str, Any]:
    per_run = []
    for run in runs:
        times = sorted(run["times_ns"])
        per_run.append(
            {
                "median_ms": statistics.median(times) / 1e6,
                "p95_ms": percentile(times, 95) / 1e6,
                "wall_s": run["wall_s"],
                "peak_rss_mib": run["peak_rss_bytes"] / 2**20,
                "rss_after_load_mib": run["rss_after_load_bytes"] / 2**20,
            }
        )
    return _aggregate(per_run)


def summarize_crawl(runs: list[dict[str, Any]]) -> dict[str, Any]:
    per_run = []
    for run in runs:
        entry: dict[str, Any] = {
            "wall_s": run["wall_s"],
            "throughput_per_s": run["urls"] / run["wall_s"],
            "peak_rss_mib": run["peak_rss_bytes"] / 2**20,
        }
        if run["latencies_ns"]:
            times = sorted(run["latencies_ns"])
            entry["median_ms"] = statistics.median(times) / 1e6
            entry["p95_ms"] = percentile(times, 95) / 1e6
        per_run.append(entry)
    return _aggregate(per_run)


def _aggregate(per_run: list[dict[str, Any]]) -> dict[str, Any]:
    """Median over runs for each numeric key; `runs` keeps the raw per-run values."""
    keys = [k for k in per_run[0] if isinstance(per_run[0][k], float)]
    summary: dict[str, Any] = {k: statistics.median(r[k] for r in per_run) for k in keys}
    summary["runs"] = per_run
    return summary


def environment() -> dict[str, str]:
    mac = platform.mac_ver()[0]
    return {
        "os": f"macOS {mac}" if mac else f"{platform.system()} {platform.release()}",
        "machine": platform.machine(),
        "python": platform.python_version(),
        "load_average_start": " ".join(f"{x:.2f}" for x in os.getloadavg()),
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    parser.add_argument("--runs", type=int, default=5)
    parser.add_argument("--json-out", type=Path)
    args = parser.parse_args()

    env = environment()
    with tempfile.TemporaryDirectory(prefix="marauders-bench-") as tmp:
        corpus = Path(tmp) / "corpus"
        digest = write_corpus(corpus)
        print(f"corpus: {PAGE_COUNT} pages, sha256 {digest}", flush=True)
        pages_checked = verify_extraction(corpus)
        print(f"extraction outputs equal for {pages_checked} pages", flush=True)

        proc, base = start_server(corpus)
        try:
            runs: dict[str, list[dict[str, Any]]] = {op: [] for op in OPERATIONS}
            for number in range(args.runs):
                order = OPERATIONS if number % 2 == 0 else tuple(reversed(OPERATIONS))
                for op in order:
                    if op.startswith("crawl"):
                        server_request(base, "/__reset", method="POST")
                    result = run_worker(op, corpus, base)
                    if op.startswith("crawl"):
                        verify_crawl_run(result, base, f"run {number + 1} {op}")
                    runs[op].append(result)
                    print(
                        f"run {number + 1}/{args.runs} {op}: wall {result['wall_s']:.3f}s",
                        flush=True,
                    )
        finally:
            stop_server(proc)

    env["load_average_end"] = " ".join(f"{x:.2f}" for x in os.getloadavg())
    summary = {
        "environment": env,
        "corpus_sha256": digest,
        "extraction": {
            "marauders": summarize_extract(runs["extract-marauders"]),
            "bs4_lxml": summarize_extract(runs["extract-bs4"]),
        },
        "crawl": {
            "marauders": summarize_crawl(runs["crawl-marauders"]),
            "httpx": summarize_crawl(runs["crawl-httpx"]),
        },
    }
    text = json.dumps(summary, indent=2)
    print(text)
    if args.json_out:
        args.json_out.write_text(text + "\n", encoding="utf-8")
    return 0


if __name__ == "__main__":
    sys.exit(main())
