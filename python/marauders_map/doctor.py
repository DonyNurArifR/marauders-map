"""Checks behind `marauders doctor` (PLAN 4.11). The CLI command comes in T5.1;
until then run `python -m marauders_map.doctor`."""

from __future__ import annotations

from marauders_map.browser import INSTALL_HINT


def check_browser() -> tuple[bool, str]:
    """Whether headless Chromium can start, and what to do when it cannot."""
    try:
        from playwright.sync_api import Error, sync_playwright
    except ImportError:
        return False, f"browser support is not installed; {INSTALL_HINT}"
    try:
        with sync_playwright() as playwright:
            playwright.chromium.launch().close()
    except (Error, OSError):
        return False, f"Chromium is missing or cannot start; {INSTALL_HINT}"
    return True, "Chromium starts"


def main() -> int:
    ok, message = check_browser()
    print(f"browser: {'ok' if ok else 'unavailable'}: {message}")
    return 0 if ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
