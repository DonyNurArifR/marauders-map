# owner: py-layer
"""Logging and the crawl summary line (PLAN 4.18, T5.2)."""

from __future__ import annotations

import logging
from collections.abc import Iterator

import pytest
from _server_harness import ServerHandle, running_server
from marauders_map import Config, api, cli

# A phrase from the static fixture body, and URL parts that must never be logged.
BODY_MARKER = "synthetic article has no scripts"
SECRET_USER = "secretuser"  # noqa: S105
SECRET_PASS = "secretpw"  # noqa: S105
SECRET_QUERY = "tokenvalue123"  # noqa: S105
LOCAL = {"ssrf": "allow", "robots": "ignore", "per_host_delay": 0.0}


@pytest.fixture
def handle() -> Iterator[ServerHandle]:
    with running_server() as running:
        yield running


@pytest.fixture
def local_cli(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(cli, "Config", lambda **kw: Config(**{**LOCAL, **kw}))


def test_summary_printed_at_info(handle: ServerHandle, caplog: pytest.LogCaptureFixture) -> None:
    caplog.set_level(logging.INFO, logger="marauders_map")
    with api.crawl([f"{handle.base}/f/static/"], Config(**LOCAL)) as crawler:
        list(crawler)
    lines = [r for r in caplog.records if "crawl summary" in r.getMessage()]
    assert len(lines) == 1
    assert lines[0].levelno == logging.INFO
    assert "pages_ok=1" in lines[0].getMessage()


def test_summary_line_on_stderr_at_info(
    handle: ServerHandle,
    local_cli: None,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    monkeypatch.setenv("MARAUDERS_LOG", "info")
    code = cli.main(["crawl", f"{handle.base}/f/static/", "--csv"])
    err = capsys.readouterr().err
    assert code == 0
    assert "INFO" in err and "crawl summary" in err and "pages_ok=1" in err


def test_no_bodies_in_logs(
    handle: ServerHandle,
    local_cli: None,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
    caplog: pytest.LogCaptureFixture,
) -> None:
    monkeypatch.setenv("MARAUDERS_LOG", "debug")
    caplog.set_level(logging.DEBUG, logger="marauders_map")

    assert cli.main(["crawl", f"{handle.base}/f/static/", "--jsonl"]) == 0
    crawl_out = capsys.readouterr().out
    assert BODY_MARKER not in crawl_out

    secret_url = f"http://{SECRET_USER}:{SECRET_PASS}@127.0.0.1:1/?token={SECRET_QUERY}"
    assert cli.main(["fetch", secret_url, "--ssrf-allow", "--no-robots"]) == 1
    captured = capsys.readouterr()

    logged = caplog.text + captured.err + captured.out
    assert BODY_MARKER not in logged
    for secret in (SECRET_USER, SECRET_PASS, SECRET_QUERY):
        assert secret not in logged
