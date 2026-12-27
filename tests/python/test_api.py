# owner: py-layer
"""Public API and types (T2.8): result fields, stop values, Config checks."""

from __future__ import annotations

import dataclasses
import logging
import math
import os
import pathlib
import subprocess
import sys
from datetime import datetime, timedelta, timezone

import pytest
from _server_harness import ServerHandle
from marauders_map import (
    Config,
    ConfigError,
    FetchResult,
    StopPlan,
    StopReason,
    UseHttpPlan,
    check_request,
    classify,
    fetch,
    plan,
)
from marauders_map.errors import BrowserError, FetchError, MaraudersError

REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]

# Loopback is refused by default. These tests allow it, silence robots, and
# assert the warnings that the weakened policy must produce.
LOCAL = Config(ssrf="allow", robots="ignore", per_host_delay=0.0)


def test_fetch_result_fields(server: ServerHandle) -> None:
    result = fetch(f"{server.base}/f/static/", LOCAL)
    assert isinstance(result, FetchResult)
    assert isinstance(result.url, str)
    assert isinstance(result.final_url, str)
    assert result.status == 200
    assert ("content-type", "text/html") in [(k.lower(), v) for k, v in result.headers]
    assert result.body is not None
    assert result.kind == "Static"
    assert isinstance(result.plan, UseHttpPlan)
    assert result.plan.kind == "use_http"
    assert result.from_cache is False
    assert result.fetched_at.tzinfo is not None
    assert result.fetched_at.utcoffset() == timedelta(0)
    assert isinstance(result.fetched_at, datetime)
    assert result.fetched_at.tzinfo == timezone.utc
    assert "robots.txt is ignored (robots = ignore)" in result.warnings
    assert "SSRF guard is disabled (ssrf = allow)" in result.warnings


def test_fetch_result_is_frozen(server: ServerHandle) -> None:
    result = fetch(f"{server.base}/f/static/", LOCAL)
    with pytest.raises(dataclasses.FrozenInstanceError):
        result.status = 500  # type: ignore[misc]


def test_stop_is_value_not_exception(server: ServerHandle) -> None:
    # Default config: loopback is blocked, so this is a refusal, not an error.
    result = fetch(f"{server.base}/f/static/")
    assert result.body is None
    assert isinstance(result.plan, StopPlan)
    assert result.plan.kind == "stop"
    assert result.plan.reason == "ssrf_blocked"
    assert result.plan.address is not None


def test_check_request_returns_stop_value(server: ServerHandle) -> None:
    stop = check_request(f"{server.base}/f/static/")
    assert isinstance(stop, StopReason)
    assert stop.reason == "ssrf_blocked"


def test_check_request_none_when_allowed(server: ServerHandle) -> None:
    assert check_request(f"{server.base}/f/static/", LOCAL) is None


def test_check_request_robots_disallowed_is_value(server: ServerHandle) -> None:
    assert server.set_robots({"fixture": "robots_disallow"}) == 200
    allowed = check_request(f"{server.base}/f/static/", Config(ssrf="allow"))
    assert allowed is None
    # The fixture disallows /private/ for every agent.
    stop = check_request(f"{server.base}/private/x", Config(ssrf="allow"))
    assert stop == StopReason(reason="robots_disallowed")


def test_classify_and_plan_from_result(server: ServerHandle) -> None:
    result = fetch(f"{server.base}/f/spa_shell/", LOCAL)
    assert classify(result) == "ClientRendered"
    stopped = plan(result)
    assert stopped.kind == "needs_browser"
    assert stopped.reason


def test_result_without_body_uses_stored_values(server: ServerHandle) -> None:
    result = fetch(f"{server.base}/f/static/")
    assert result.body is None
    assert classify(result) == result.kind
    assert plan(result) == result.plan


def test_config_rejects_unknown_names() -> None:
    with pytest.raises(ConfigError):
        Config(no_such_option=1)  # type: ignore[call-arg]


def test_cache_option_is_a_bool() -> None:
    # `cache=True` attaches the in-memory store (T4.8); the fetch tests use it.
    assert Config(cache=True).cache is True
    with pytest.raises(ConfigError):
        Config(cache="yes")  # type: ignore[arg-type]


def test_browser_true_without_playwright_raises_browser_error(
    server: ServerHandle, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setitem(sys.modules, "playwright", None)
    with pytest.raises(BrowserError, match="playwright install chromium"):
        fetch(f"{server.base}/f/spa_shell/", LOCAL, browser=True)


def test_durations_are_checked_not_overflowed() -> None:
    with pytest.raises(ConfigError):
        fetch("https://example.com/", Config(per_host_delay=math.nan))


def test_errors_share_one_base_class() -> None:
    with pytest.raises(MaraudersError):
        fetch("not a url")


def test_default_config_matches_plan_defaults() -> None:
    options = Config()._options()
    assert options["connect_timeout"] == 10.0
    assert options["max_redirects"] == 5
    assert options["robots"] == "respect"
    assert options["ssrf"] == "block"
    assert "user_agent" not in options  # None means the core default


def test_marauders_log_env_sets_level() -> None:
    env = {**os.environ, "MARAUDERS_LOG": "error"}
    code = (
        "import logging, marauders_map;"
        "print(logging.getLogger('marauders_map').getEffectiveLevel())"
    )
    # Fixed argv: this interpreter and a literal snippet, no outside input.
    out = subprocess.run(  # noqa: S603
        [sys.executable, "-c", code],
        cwd=REPO_ROOT,
        env=env,
        capture_output=True,
        text=True,
        check=True,
    )
    assert out.stdout.strip() == str(logging.ERROR)


def test_repr_redacts_proxy_password() -> None:
    cfg = Config(proxy="http://user:SECRETPW@proxy.example:8080")
    shown = repr(cfg)
    assert "SECRETPW" not in shown
    assert "user:" not in shown
    assert "proxy.example:8080" in shown


def test_unknown_attribute_assignment_raises() -> None:
    cfg = Config()
    with pytest.raises(ConfigError):
        cfg.ssrff = "allow"  # type: ignore[attr-defined]


def test_non_config_argument_raises_config_error() -> None:
    with pytest.raises(ConfigError):
        fetch("https://example.com/", {"ssrf": "allow"})  # type: ignore[arg-type]


def test_none_for_required_enum_is_rejected() -> None:
    with pytest.raises(ConfigError):
        fetch("https://example.com/", Config(robots=None))  # type: ignore[arg-type]


def test_lone_surrogate_url_raises_fetch_error() -> None:
    with pytest.raises(FetchError):
        fetch("http://example.com/\ud800")


def test_lone_surrogate_option_raises_config_error() -> None:
    with pytest.raises(ConfigError):
        fetch("https://example.com/", Config(user_agent="bad\ud800"))


def test_huge_status_in_classify_raises_maraudererror() -> None:
    result = FetchResult(
        url="https://example.com/",
        final_url="https://example.com/",
        status=10**40,
        headers=(("content-type", "text/html"),),
        body="<html></html>",
        kind="Unknown",
        plan=UseHttpPlan(kind="use_http"),
        fetched_at=datetime(2026, 1, 1, tzinfo=timezone.utc),
        from_cache=False,
        warnings=(),
    )
    with pytest.raises(MaraudersError):
        classify(result)


def test_needs_browser_result_keeps_body(server: ServerHandle) -> None:
    result = fetch(f"{server.base}/f/spa_shell/", LOCAL)
    assert result.plan.kind == "needs_browser"
    assert result.body is not None


def test_repr_hides_password_after_hash() -> None:
    shown = repr(Config(proxy="http://user:SECRET#x@h"))
    assert "SECRET" not in shown
    assert "http://h" in shown


def test_repr_hides_password_after_question_mark() -> None:
    shown = repr(Config(proxy="http://user:SEC?RET@h:8080"))
    assert "SEC" not in shown
    assert "h:8080" in shown


def test_network_error_message_drops_query() -> None:
    # Port 1 on loopback is closed; the query carries a marker that must not leak.
    with pytest.raises(FetchError) as info:
        fetch(
            "http://127.0.0.1:1/?k=ERRSECRET",
            Config(ssrf="allow", robots="ignore"),
        )
    assert "ERRSECRET" not in str(info.value)


def _hand_built(headers: object) -> FetchResult:
    return FetchResult(
        url="https://example.com/",
        final_url="https://example.com/",
        status=200,
        headers=headers,  # type: ignore[arg-type]
        body="<html></html>",
        kind="Static",
        plan=UseHttpPlan(kind="use_http"),
        fetched_at=datetime(2026, 1, 1, tzinfo=timezone.utc),
        from_cache=False,
        warnings=(),
    )


def test_classify_none_raises_maraudererror() -> None:
    with pytest.raises(MaraudersError):
        classify(None)  # type: ignore[arg-type]


def test_plan_none_raises_maraudererror() -> None:
    with pytest.raises(MaraudersError):
        plan(None)  # type: ignore[arg-type]


def test_classify_headers_none_raises_maraudererror() -> None:
    with pytest.raises(MaraudersError):
        classify(_hand_built(None))


def test_plan_headers_none_raises_maraudererror() -> None:
    with pytest.raises(MaraudersError):
        plan(_hand_built(None))
