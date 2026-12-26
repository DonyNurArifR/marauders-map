# owner: py-bindings
"""Binding behaviour of the native extension (T2.7): GIL release, error mapping, logging."""

from __future__ import annotations

import logging
import threading
import time
from typing import Any

import pytest
from _server_harness import ServerHandle
from marauders_map import _native
from marauders_map.errors import ConfigError, FetchError

# Loopback is refused by default (SSRF guard), so these tests allow it and
# silence robots. Each test that needs it asserts the matching warnings.
LOCAL: dict[str, Any] = {"ssrf": "allow", "robots": "ignore", "per_host_delay": 0.0}


def test_fetch_releases_gil(server: ServerHandle) -> None:
    # Two threads each run a 1 s fetch. If fetch held the GIL, the second call
    # could not start until the first returned, and the pair would take about
    # 2 s. With the GIL released they overlap and take about 1 s.
    options = {**LOCAL, "per_host_concurrency": 2}
    errors: list[BaseException] = []

    def slow_fetch() -> None:
        try:
            _native.fetch(f"{server.base}/slow?ms=1000", options)
        except BaseException as exc:  # reported on the main thread below
            errors.append(exc)

    workers = [threading.Thread(target=slow_fetch) for _ in range(2)]
    started = time.monotonic()
    for worker in workers:
        worker.start()
    for worker in workers:
        worker.join()
    elapsed = time.monotonic() - started
    assert not errors, errors
    assert elapsed < 1.8, f"two 1 s fetches took {elapsed:.2f} s: the GIL was held"


def test_error_mapping_config_unknown_name_is_config_error() -> None:
    with pytest.raises(ConfigError):
        _native.fetch("https://example.com/", {"no_such_option": 1})


def test_error_mapping_config_out_of_range_is_config_error() -> None:
    with pytest.raises(ConfigError):
        _native.fetch("https://example.com/", {"retries": 9})


@pytest.mark.parametrize("value", [float("nan"), float("inf"), -1.0, 1e300])
def test_error_mapping_bad_duration_is_config_error(value: float) -> None:
    with pytest.raises(ConfigError):
        _native.fetch("https://example.com/", {"connect_timeout": value})


@pytest.mark.parametrize(
    ("name", "value"),
    [("max_pages", -1), ("max_body_bytes", 10**40), ("retries", True), ("retries", "2")],
)
def test_error_mapping_bad_integer_is_config_error(name: str, value: object) -> None:
    # A Python int that does not fit the Rust type must not leak OverflowError.
    with pytest.raises(ConfigError):
        _native.fetch("https://example.com/", {name: value})


def test_error_mapping_invalid_url_is_fetch_error() -> None:
    with pytest.raises(FetchError):
        _native.fetch("not a url", {})


def test_error_mapping_network_failure_is_fetch_error() -> None:
    # Port 1 on loopback is closed, so the connection is refused.
    with pytest.raises(FetchError):
        _native.fetch("http://127.0.0.1:1/", LOCAL)


def test_error_mapping_timeout_is_fetch_error(server: ServerHandle) -> None:
    options = {**LOCAL, "connect_timeout": 1.0, "total_timeout": 1.0}
    with pytest.raises(FetchError):
        _native.fetch(f"{server.base}/slow?ms=5000", options)


def test_log_records_reach_marauders_map_logger(
    server: ServerHandle, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG, logger="marauders_map")
    # robots = ignore logs one warn line per run (4.4.1, 4.18).
    _native.fetch(f"{server.base}/f/static/", LOCAL)
    ours = [r for r in caplog.records if r.name.startswith("marauders_map")]
    assert any(r.levelno == logging.WARNING and "robots" in r.getMessage() for r in ours)
    # Bodies are never logged.
    assert all("<html" not in r.getMessage().lower() for r in caplog.records)
