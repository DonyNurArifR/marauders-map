# Benchmarks

This page records how `marauders-map` compares with two common baselines on
synthetic workloads, and the hardware and software the numbers came from.
The harness lives in `benches/`. The numbers in the tables come from one
completed run of `python benches/run.py --runs 5`. Diagnostic runs outside the
harness are labelled as such.

## Result summary

| Operation | Baseline | Metric | `marauders-map` | Baseline | Ratio | Target | Status |
|---|---|---|---|---|---|---|---|
| A. Parse and extract, in memory | BeautifulSoup 4 + lxml | median per page | 0.428 ms | 3.093 ms | 0.14 | ratio ≤ 1.0 | Met |
| A. Parse and extract, in memory | BeautifulSoup 4 + lxml | p95 per page | 0.694 ms | 5.207 ms | 0.13 | (reported) | |
| B. Fetch and classify, 500 URLs | httpx `AsyncClient`, 8 tasks | throughput | 1098 URLs/s | 1434 URLs/s | 0.77 | ratio ≥ 0.8 | **Not met** |

Operation A: `marauders-map` takes about 14% of the baseline's median time per
page, so it meets the target that its median is no slower than the baseline's.

Operation B: `marauders-map` reaches about 77% of the baseline's throughput,
below the 0.8 target. Runs vary widely, because the benchmark server drops
connections under load. The cause is described under
[Why Operation B misses the target](#why-operation-b-misses-the-target). The
result is recorded as is; the target was not changed.

## Environment

| Item | Value |
|---|---|
| Hardware | Apple M4 Pro (Mac16,8), 12 CPU cores, 24 GiB RAM |
| OS | macOS 27.3.1 (build 26C91), arm64 |
| Python | 3.10.17 |
| Rust | 1.98.0 (`rust-toolchain.toml`) |
| marauders-map | commit `da30240`, built with `maturin develop --release` |
| Baselines | beautifulsoup4 4.15.0, lxml 6.2.1, httpx 0.29.0 (the `bench` extra) |
| Load average before and after the run | 3.33 and 2.73 (1-minute), on 12 cores |

The extension was built in release mode for all measurements. The debug build
was restored afterwards with `maturin develop`.

Other processes were running on the machine during the run (the load average
was about 3). Extraction runs were consistent to within about 2% of the median
for `marauders-map` and 4% for the baseline. Crawl runs were not consistent for
`marauders-map`; see Operation B below.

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
  - `marauders-map` runs one `crawl` over the 500 seeds with `per_host_delay=0`,
    `per_host_concurrency=8`, `max_depth=0`, `ssrf="allow"`, `robots="ignore"`
    and `cache=False`. `max_pages` is set to 500, because the default of 100
    would stop the crawl early. Nothing else is changed from the defaults.
  - The baseline runs 8 `asyncio` tasks that share one queue of the same 500
    URLs, using one `httpx.AsyncClient` with `max_connections=8`.

### Server

The benchmark server is `tests/server`, run as its own process with
`python -m tests.server --fixtures-dir <corpus>`. It listens on `127.0.0.1`
only. It is the repository's standard test server, which uses Python's
threaded standard-library HTTP server and HTTP/1.0, so every request opens a new
connection. It keeps the standard library's accept backlog of 5. The benchmark resets its request counters before each crawl and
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
  pages are held in memory by both implementations, so peak RSS includes about
  144 to 150 MiB of corpus. The after-load values are in the raw results.

The driver checks the results on every run:

- Operation A: before the timed runs, both extractors' field dictionaries are
  compared for all 1000 pages. They are equal for every page.
- Operation B: each crawl must return 500 results with status 200 and no errors,
  and the server must have seen each path exactly once.

## Results

### Operation A: parse and extract (1000 pages)

| Metric | `marauders-map` | BeautifulSoup 4 + lxml | Ratio (marauders ÷ baseline) |
|---|---|---|---|
| Median per page (median of 5 runs) | 0.428 ms | 3.093 ms | 0.14 |
| p95 per page (median of 5 runs) | 0.694 ms | 5.207 ms | 0.13 |
| Total wall time for 1000 pages (median of 5 runs) | 0.425 s | 3.207 s | 0.13 |
| Peak RSS (median of 5 runs) | 146.4 MiB | 160.2 MiB | 0.91 |

Per-run median per page, in ms: marauders 0.420, 0.422, 0.428, 0.435, 0.435;
baseline 2.976, 2.984, 3.221, 3.093, 3.099.

The RSS figures include the corpus that both implementations hold in memory.
Measured after the corpus is loaded, the processes were at 143.9 MiB
(`marauders-map`) and 149.7 MiB (baseline). The extraction itself added about
2.5 MiB and about 10.5 MiB respectively.

### Operation B: fetch and classify (500 URLs, 8 concurrent)

| Metric | `marauders-map` `crawl` | httpx `AsyncClient`, 8 tasks |
|---|---|---|
| Throughput (median of 5 runs) | 1098 URLs/s | 1434 URLs/s |
| Ratio (marauders ÷ httpx) | 0.77 | |
| Total wall time for 500 URLs (median of 5 runs) | 0.455 s | 0.349 s |
| Per-URL median latency | not available | 5.36 ms |
| Per-URL p95 latency | not available | 6.20 ms |
| Peak RSS (median of 5 runs) | 39.4 MiB | 51.8 MiB |

Per-run throughput, in URLs/s: `marauders-map` 1160.7, 940.8, 1090.7, 3449.0,
1098.5; httpx 1461.1, 1440.8, 1426.9, 1434.4, 1432.2.

The harness stops if any path is not requested exactly once, or if any request
fails. Five attempts were made for these numbers and one completed. Three
stopped because `marauders-map` retried a request after a connection reset, so
one path was requested twice. One stopped because a baseline request failed.
Since a completed run leaves out runs with a retry, 20 further runs of each
client were timed without that check (diagnostic): median 0.473 s (1058 URLs/s)
for `marauders-map`, ranging from 0.148 to 0.613 s, and 0.357 s (1402 URLs/s)
for httpx, ranging from 0.345 to 0.663 s. The ratio of those medians is 0.75.
Each client had 3 runs with a retried or failed request.

The crawl API does not expose when each request started, so per-URL latency is
reported only for the baseline. The comparison for Operation B is throughput.

## What the baseline does and does not include

Operation B compares transport cost only, as the target defines it. The httpx
baseline does no parsing, no classification, no robots or SSRF checks, and no
per-host limit beyond its 8 connections. `marauders-map` does the work its
crawl performs for each page: it classifies the response and applies its
per-URL checks, even with robots and SSRF turned off. The result therefore
includes that work. It is not a like-for-like measure of HTTP client speed.

The httpx client also sends its own default `User-Agent`, and the crawl sends
the library default. Neither was changed for the benchmark.

Operation A compares complete extraction on both sides: parsing, selector
evaluation, and coercion of the five fields.

## Why Operation B misses the target

The benchmark server cannot accept connections as fast as the crawl opens them.
It speaks HTTP/1.0, so each request needs a new connection, and its accept
backlog is 5. With 8 requests in flight the backlog can overflow. The server
side then resets the connection. The crawl treats that as a network error and
retries after its backoff, about 0.5 s, which is longer than the rest of the
500-URL crawl. A run with such a stall takes 0.4 to 0.6 s and a run without one
about 0.15 s.

A diagnostic run changed only the server's backlog, to 128. `marauders-map`
then took 0.14 to 0.15 s for 500 URLs at 8 concurrent requests (about 3,300
URLs/s), and httpx took 0.37 to 0.38 s. In 80 crawls with that backlog no
request was retried. This is not a benchmark result: the server and the target
are unchanged, and the result above stands as not met.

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
