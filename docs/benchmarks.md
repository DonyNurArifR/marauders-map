# Benchmarks

This page records how `marauders-scrape` compares with two common baselines on
synthetic workloads, and the hardware and software the numbers came from.
The harness lives in `benches/`. Every number in the tables comes from one run
of `python benches/run.py --runs 5`.

## Result summary

| Operation | Baseline | Metric | `marauders-scrape` | Baseline | Ratio | Target | Status |
|---|---|---|---|---|---|---|---|
| A. Parse and extract, in memory | BeautifulSoup 4 + lxml | median per page | 0.419 ms | 2.989 ms | 0.14 | ratio ≤ 1.0 | Met |
| A. Parse and extract, in memory | BeautifulSoup 4 + lxml | p95 per page | 0.682 ms | 5.049 ms | 0.14 | (reported) | |
| B. Fetch and classify, 500 URLs | httpx `AsyncClient`, 8 tasks | throughput | 2580 URLs/s | 1435 URLs/s | 1.80 | ratio ≥ 0.8 | Met |

Operation A: `marauders-scrape` takes about 14% of the baseline's median time per
page, so it meets the target that its median is no slower than the baseline's.

Operation B: `marauders-scrape` reaches about 1.8 times the baseline's throughput,
so it meets the target of at least 0.8. This result depends on a change to the
benchmark server, described under [Server backlog](#server-backlog).

## Environment

| Item | Value |
|---|---|
| Hardware | Apple M4 Pro (Mac16,8), 12 CPU cores, 24 GiB RAM |
| OS | macOS 27.3.1 (build 26C91), arm64 |
| Python | 3.10.17 |
| Rust | 1.98.0 (`rust-toolchain.toml`) |
| marauders-scrape | commit `a1a20ba`, built with `maturin develop --release` |
| Baselines | beautifulsoup4 4.15.0, lxml 6.2.1, httpx 0.29.0 (the `bench` extra) |
| Load average before and after the run | 1.81 and 1.80 (1-minute), on 12 cores |

The extension was built in release mode for all measurements. The debug build
was restored afterwards with `maturin develop`.

Other processes were running on the machine during the run (the load average
was about 2). Extraction runs were consistent to within about 2% of the median
and crawl runs to within about 1.5%.

## Method

### Workload

- **Corpus.** `benches/gen.py` writes 1000 synthetic product pages from a fixed
  seed (`20261227`). Each page is between 20 KB and 200 KB. The corpus digest,
  the SHA-256 of all page bodies in index order, is
  `eeec939e6519af852590bfb11b09bb1c1fcc0c4739df7a8def6f41a300c72b83`. The
  corpus is generated into a temporary directory on each run and is not
  committed.
- **Schema.** Five fields, each read with one CSS selector: `title`
  (`.product-title`), `price` (`.price`), `sku` (`.sku`), `rating` (`.rating`)
  and `image` (`img.product-image`, the `src` attribute). The baseline reads the
  same selectors and applies the same coercions (text to `float` for price and
  rating, and the `src` attribute as the URL).
- **Operation A (parse and extract).** Each page's HTML string is extracted in
  memory with no network. Pages are read before the timer starts. Both
  implementations run once per page, and the timer covers only the extraction
  call, including parsing. The per-page times are the operation's samples.
- **Operation B (fetch and classify).** The first 500 corpus pages are served by
  the test server at distinct paths (`/f/p0000/` to `/f/p0499/`).
  - `marauders-scrape` runs one `crawl` over the 500 seeds with `per_host_delay=0`,
    `per_host_concurrency=8`, `max_depth=0`, `ssrf="allow"`, `robots="ignore"`
    and `cache=False`. `max_pages` is set to 500, because the default of 100
    would stop the crawl early. Nothing else is changed from the defaults.
  - The baseline runs 8 `asyncio` tasks that share one queue of the same 500
    URLs, using one `httpx.AsyncClient` with `max_connections=8`.

### Server

The benchmark server is `tests/server`, run as its own process with
`python -m tests.server --fixtures-dir <corpus>`. It listens on `127.0.0.1`
only. It is the repository's standard test server, which uses Python's
threaded standard-library HTTP server (no version number of its own; it is the
one at the commit above) and HTTP/1.0, so every request opens a new
connection. Its accept backlog is 128 (see [Server backlog](#server-backlog)). The benchmark resets its request counters before each crawl and
checks afterwards that each of the 500 paths was requested exactly once.

### Processes and measurements

Each measurement runs in a fresh process, so peak RSS is measured per operation.
The driver runs the four operations five times, alternating the order between
runs. For each operation it records:

- **Median and p95 per operation.** Within a run, the median and p95 of the
  per-page times (Operation A) or the per-URL times (Operation B, baseline only).
  The headline figures are the medians of the five per-run values.
- **Total wall time.** The time from the start of the first operation to the end
  of the last, within one run. The headline figure is the median of the five.
- **Throughput (Operation B).** URLs divided by the wall time of one run. The
  headline figure is the median of the five.
- **Peak RSS.** The process's maximum resident set size. In Operation A, the
  pages are held in memory by both implementations, so peak RSS includes the
  interpreter, imports and corpus; the after-load values are given under Results.

The driver checks the results on every run:

- Operation A: before the timed runs, both extractors' field dictionaries are
  compared for all 1000 pages. They are equal for every page.
- Operation B: each crawl must return 500 results with status 200 and no errors,
  and the server must have seen each path exactly once.

## Results

### Operation A: parse and extract (1000 pages)

| Metric | `marauders-scrape` | BeautifulSoup 4 + lxml | Ratio (marauders ÷ baseline) |
|---|---|---|---|
| Median per page (median of 5 runs) | 0.419 ms | 2.989 ms | 0.14 |
| p95 per page (median of 5 runs) | 0.682 ms | 5.049 ms | 0.14 |
| Total wall time for 1000 pages (median of 5 runs) | 0.415 s | 3.090 s | 0.13 |
| Peak RSS (median of 5 runs) | 145.9 MiB | 159.9 MiB | 0.91 |

Per-run median per page, in ms: marauders 0.419, 0.419, 0.419, 0.420, 0.424;
baseline 2.989, 2.947, 2.971, 2.999, 2.996.

The RSS figures include the corpus that both implementations hold in memory.
Measured after the corpus is loaded, the processes were at 143.8 MiB
(`marauders-scrape`) and 149.7 MiB (baseline). The extraction itself added about
2 MiB and about 10 MiB respectively.

### Operation B: fetch and classify (500 URLs, 8 concurrent)

| Metric | `marauders-scrape` `crawl` | httpx `AsyncClient`, 8 tasks |
|---|---|---|
| Throughput (median of 5 runs) | 2580 URLs/s | 1435 URLs/s |
| Ratio (marauders ÷ httpx) | 1.80 | |
| Total wall time for 500 URLs (median of 5 runs) | 0.194 s | 0.348 s |
| Per-URL median latency | not available | 5.35 ms |
| Per-URL p95 latency | not available | 6.23 ms |
| Peak RSS (median of 5 runs) | 38.7 MiB | 52.3 MiB |

Per-run throughput, in URLs/s: `marauders-scrape` 2553.4, 2586.7, 2575.3, 2614.3,
2579.7; httpx 1422.6, 1422.4, 1435.2, 1436.5, 1436.0.

The crawl API does not expose when each request started, so per-URL latency is
reported only for the baseline: median and p95 per operation are missing for
`marauders-scrape` in Operation B. The comparison for Operation B is throughput.

## What the baseline does and does not include

Operation B compares transport cost only, as the target defines it. The httpx
baseline does no parsing, no classification, no robots or SSRF checks, and no
per-host limit beyond its 8 connections. `marauders-scrape` does the work its
crawl performs for each page: it classifies the response and applies its
per-URL checks, even with robots and SSRF turned off. The result therefore
includes that work. It is not a like-for-like measure of HTTP client speed.

The httpx client also sends its own default `User-Agent`, and the crawl sends
the library default. Neither was changed for the benchmark.

Operation A compares complete extraction on both sides: parsing, selector
evaluation, and coercion of the five fields.

## Server backlog

The test server's accept backlog was raised from the standard library's default
of 5 to 128. The server speaks HTTP/1.0, so each request opens a new
connection. With a backlog of 5 and 8 requests in flight, the server reset some
connections. The crawl treated a reset as a network error and retried after
about 0.5 s, longer than the rest of the 500-URL crawl, so the benchmark mostly
timed resets and backoff. The harness, which requires every path to be requested
exactly once, also rejected most attempts.

The result with a backlog of 5, at commit `da30240`, was 1098 URLs/s
for `marauders-scrape` and 1434 URLs/s for httpx, a ratio of 0.77, below the
target. It came from the one run of five attempts that the harness accepted.
The workload, the client settings and the target are the same in both results.

With the backlog at 128, commit `b42d2c4` measured 3237 URLs/s (ratio 2.25).
The crawl has since been made stricter about refusals: it sends nothing to a
host while a response from that host is still being judged. That is the likely
reason for the lower figure above, though it has not been isolated by profiling.

## Reproducing

```sh
python -m pip install -e ".[bench]"       # baselines, plus the dev build
maturin develop --release                 # release build used for the numbers
python benches/run.py --runs 5 --json-out results.json
maturin develop                           # back to the debug build
```

`benches/run.py` builds the corpus, starts the server, checks outputs, runs the
measurements and prints a JSON summary. Results depend on the machine and on
its background load, so compare ratios from the same run and machine rather
than absolute times across machines.
