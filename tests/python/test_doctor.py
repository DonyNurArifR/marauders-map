# owner: py-layer
"""The browser check behind `marauders doctor` (PLAN 4.11)."""

from __future__ import annotations

import sys

import pytest
from _browser_site import browsers_path, require_browser
from marauders_map import doctor

_BROWSERS = browsers_path()


def test_doctor_reports_missing_playwright(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setitem(sys.modules, "playwright.sync_api", None)
    ok, message = doctor.check_browser()
    assert not ok
    assert "marauders-map[browser]" in message and "playwright install chromium" in message


def test_doctor_reports_missing_chromium(
    monkeypatch: pytest.MonkeyPatch, tmp_path_factory: pytest.TempPathFactory
) -> None:
    pytest.importorskip("playwright")
    empty = tmp_path_factory.mktemp("no-browsers")
    monkeypatch.setenv("PLAYWRIGHT_BROWSERS_PATH", str(empty))
    ok, message = doctor.check_browser()
    assert not ok
    assert "playwright install chromium" in message


def test_doctor_finds_an_installed_chromium(monkeypatch: pytest.MonkeyPatch) -> None:
    if _BROWSERS:
        monkeypatch.setenv("PLAYWRIGHT_BROWSERS_PATH", _BROWSERS)
    require_browser()
    ok, _ = doctor.check_browser()
    assert ok
