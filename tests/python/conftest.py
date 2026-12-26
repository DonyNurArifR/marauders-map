# owner: qa
"""Pytest fixtures for the fetch test server and home-directory isolation."""

from __future__ import annotations

import pathlib
from collections.abc import Iterator

import pytest
from _server_harness import ServerHandle, running_server

# Every environment variable that Path.home(), os.path.expanduser() or the
# platform data-directory code reads, on any OS. HOME is POSIX-only and
# USERPROFILE / HOMEDRIVE / HOMEPATH are what ntpath uses on Windows.
_HOME_VARS = (
    "HOME",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "XDG_DATA_HOME",
    "APPDATA",
    "LOCALAPPDATA",
)


@pytest.fixture(autouse=True)
def isolated_home(
    monkeypatch: pytest.MonkeyPatch, tmp_path_factory: pytest.TempPathFactory
) -> pathlib.Path:
    """Point every home and data-directory variable at a per-test temp dir.

    Runs for every test on every OS, so no test can read or write the real
    user profile. Tests that need a different value still use monkeypatch.
    """
    home = tmp_path_factory.mktemp("home")
    for name in _HOME_VARS:
        monkeypatch.delenv(name, raising=False)
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setenv("USERPROFILE", str(home))
    monkeypatch.setenv("APPDATA", str(home / "AppData" / "Roaming"))
    monkeypatch.setenv("LOCALAPPDATA", str(home / "AppData" / "Local"))
    return home


@pytest.fixture
def server() -> Iterator[ServerHandle]:
    with running_server() as handle:
        yield handle
