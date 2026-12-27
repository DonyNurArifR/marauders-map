"""One timed measurement. `run.py` starts each one as its own process.

Usage: python workers.py OP CORPUS_DIR BASE_URL

OP is one of:
  extract-marauders  schema extraction on in-memory HTML (Operation A)
  extract-bs4        BeautifulSoup 4 with lxml, same selectors (Operation A baseline)
  crawl-marauders    one crawl of the first 500 corpus URLs (Operation B)
  crawl-httpx        httpx AsyncClient, 8 tasks, same URLs (Operation B baseline)

Prints one JSON object as the last line of stdout. Pages are read before the
timer starts, so the timed section covers only the operation itself.
"""

from __future__ import annotations

import asyncio
import json
import resource
import sys
from pathlib import Path
from time import perf_counter, perf_counter_ns
from typing import Any

from gen import SCHEMA, SELECTORS, load_pages, page_url

CRAWL_URLS = 500
CONCURRENCY = 8


def peak_rss_bytes() -> int:
    """Peak resident set size of this process. macOS reports bytes, Linux kilobytes."""
    raw = int(resource.getrusage(resource.RUSAGE_SELF).ru_maxrss)
    return raw if sys.platform == "darwin" else raw * 1024


def baseline_fields(soup: Any) -> dict[str, object]:
    """The five product fields, read with the baseline's selectors and coercions."""
    return {
        "title": soup.select_one(SELECTORS["title"]).get_text(strip=True),
        "price": float(soup.select_one(SELECTORS["price"]).get_text(strip=True)),
        "sku": soup.select_one(SELECTORS["sku"]).get_text(strip=True),
        "rating": float(soup.select_one(SELECTORS["rating"]).get_text(strip=True)),
        "image": soup.select_one(SELECTORS["image"])["src"],
    }


def _extract_result(times_ns: list[int], loaded: int, wall: float, pages: int) -> dict[str, Any]:
    return {
        "kind": "extract",
        "pages": pages,
        "times_ns": times_ns,
        "wall_s": wall,
        "rss_after_load_bytes": loaded,
        "peak_rss_bytes": peak_rss_bytes(),
    }


def extract_marauders(corpus: Path) -> dict[str, Any]:
    import marauders_map

    pages = load_pages(corpus)
    schema = marauders_map.Schema.load(SCHEMA)
    loaded = peak_rss_bytes()
    times: list[int] = []
    start = perf_counter()
    for index, html in enumerate(pages):
        began = perf_counter_ns()
        marauders_map.extract(html, schema, url=page_url(index))
        times.append(perf_counter_ns() - began)
    wall = perf_counter() - start
    return _extract_result(times, loaded, wall, len(pages))


def extract_bs4(corpus: Path) -> dict[str, Any]:
    from bs4 import BeautifulSoup

    pages = load_pages(corpus)
    loaded = peak_rss_bytes()
    times: list[int] = []
    start = perf_counter()
    for html in pages:
        began = perf_counter_ns()
        baseline_fields(BeautifulSoup(html, "lxml"))
        times.append(perf_counter_ns() - began)
    wall = perf_counter() - start
    return _extract_result(times, loaded, wall, len(pages))


def _crawl_urls(base: str) -> list[str]:
    return [f"{base}/f/p{index:04d}/" for index in range(CRAWL_URLS)]


def crawl_marauders(base: str) -> dict[str, Any]:
    import marauders_map

    config = marauders_map.Config(
        per_host_delay=0.0,
        per_host_concurrency=CONCURRENCY,
        max_depth=0,
        # The default of 100 pages would stop the crawl early; 500 seeds need room.
        max_pages=CRAWL_URLS,
        ssrf="allow",
        robots="ignore",
        cache=False,
    )
    seeds = _crawl_urls(base)
    statuses: dict[str, int] = {}
    errors = 0
    start = perf_counter()
    for item in marauders_map.crawl(seeds, config):
        if isinstance(item, marauders_map.CrawlError):
            errors += 1
            continue
        statuses[item.url] = item.status
    wall = perf_counter() - start
    return _crawl_result(statuses, errors, wall, None, seeds)


def _crawl_result(
    statuses: dict[str, int],
    errors: int,
    wall: float,
    latencies_ns: list[int] | None,
    seeds: list[str],
) -> dict[str, Any]:
    ok = sum(1 for url in seeds if statuses.get(url) == 200)
    return {
        "kind": "crawl",
        "urls": len(seeds),
        "urls_with_200": ok,
        "results_seen": len(statuses),
        "errors": errors,
        "wall_s": wall,
        "latencies_ns": latencies_ns,
        "peak_rss_bytes": peak_rss_bytes(),
    }


def crawl_httpx(base: str) -> dict[str, Any]:
    import httpx

    seeds = _crawl_urls(base)
    statuses: dict[str, int] = {}
    latencies: list[int] = []
    errors = 0

    async def run() -> float:
        nonlocal errors
        limits = httpx.Limits(max_connections=CONCURRENCY, max_keepalive_connections=CONCURRENCY)
        queue: asyncio.Queue[str] = asyncio.Queue()
        for url in seeds:
            queue.put_nowait(url)

        async with httpx.AsyncClient(limits=limits, timeout=30.0) as client:

            async def worker() -> None:
                nonlocal errors
                while not queue.empty():
                    url = queue.get_nowait()
                    began = perf_counter_ns()
                    try:
                        response = await client.get(url)
                    except httpx.HTTPError:
                        errors += 1
                        continue
                    latencies.append(perf_counter_ns() - began)
                    statuses[url] = response.status_code

            start = perf_counter()
            await asyncio.gather(*(worker() for _ in range(CONCURRENCY)))
            return perf_counter() - start

    wall = asyncio.run(run())
    return _crawl_result(statuses, errors, wall, latencies, seeds)


def main(argv: list[str]) -> int:
    if len(argv) != 4:
        print(__doc__, file=sys.stderr)
        return 2
    op, corpus, base = argv[1], Path(argv[2]), argv[3]
    if op == "extract-marauders":
        result = extract_marauders(corpus)
    elif op == "extract-bs4":
        result = extract_bs4(corpus)
    elif op == "crawl-marauders":
        result = crawl_marauders(base)
    elif op == "crawl-httpx":
        result = crawl_httpx(base)
    else:
        print(f"unknown op: {op}", file=sys.stderr)
        return 2
    result["op"] = op
    print(json.dumps(result), flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
