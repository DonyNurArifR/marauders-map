"""Checks behind `marauders doctor` (PLAN 4.11, 4.17.1).

The checks only read the system. They never start a download and never create
a directory.
"""

from __future__ import annotations

import os
import pathlib

from marauders_map.browser import _SANDBOX_HINT, INSTALL_HINT, _sandboxed
from marauders_map.signature_files import default_directory


def check_browser() -> tuple[bool, str]:
    """Whether headless Chromium can start, and what to do when it cannot."""
    try:
        from playwright.sync_api import Error, sync_playwright
    except ImportError:
        return False, f"browser support is not installed; {INSTALL_HINT}"
    sandboxed = _sandboxed()
    try:
        with sync_playwright() as playwright:
            playwright.chromium.launch(chromium_sandbox=sandboxed).close()
    except (Error, OSError):
        if sandboxed:
            return False, _SANDBOX_HINT
        return False, f"Chromium is missing or cannot start; {INSTALL_HINT}"
    return True, "Chromium starts"


def check_data_directory(directory: pathlib.Path | None = None) -> tuple[bool, str]:
    """Whether the data directory (signatures live under it) can be used.

    An existing directory must be writable. A missing one is fine when the
    nearest existing parent is a writable directory, because it is created on
    first use.
    """
    target = default_directory().parent if directory is None else directory
    probe = target
    while not probe.exists() and probe != probe.parent:
        probe = probe.parent
    if not probe.is_dir():
        return False, f"{target} is not usable: {probe} is not a directory"
    if not os.access(probe, os.W_OK):
        return False, f"{target} is not writable"
    if probe != target:
        return True, f"{target} will be created on first use"
    return True, f"{target} is writable"


def main() -> int:
    """Print every check and return 0 only when all of them pass."""
    checks = [("browser", check_browser()), ("data directory", check_data_directory())]
    for name, (ok, message) in checks:
        print(f"{name}: {'ok' if ok else 'unavailable'}: {message}")
    return 0 if all(ok for _, (ok, _) in checks) else 1


if __name__ == "__main__":
    raise SystemExit(main())
