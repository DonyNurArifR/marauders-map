# owner: qa
"""Pytest fixtures for the fetch test server. One server process per test."""

from __future__ import annotations

from collections.abc import Iterator

import pytest
from _server_harness import ServerHandle, running_server


@pytest.fixture
def server() -> Iterator[ServerHandle]:
    with running_server() as handle:
        yield handle
