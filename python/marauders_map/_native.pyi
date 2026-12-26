"""Type stubs for the Rust extension module `marauders_map._native`.

The functions take and return plain values only. `marauders_map.api` and
`marauders_map.types` build the public types from them. Option dicts use the
`Config` field names of PLAN 4.4.1, with durations in float seconds.
"""

from collections.abc import Sequence
from typing import Any

def version() -> str:
    """Return the version of the native extension."""
    ...

def fetch(url: str, options: dict[str, object]) -> dict[str, Any]:
    """Fetch one URL with the GIL released.

    The result dict has keys: url, final_url, status, headers (list of
    (name, value) tuples), body (str or None), kind (SiteKind name), plan
    (dict with `kind`), fetched_at_micros (int, Unix microseconds, UTC),
    from_cache, warnings (list of str).

    Raises ConfigError for a bad option and FetchError for a request failure.
    A refusal is not raised: it is a plan of kind "stop".
    """
    ...

def check_request(url: str, options: dict[str, object]) -> dict[str, Any] | None:
    """Return the stop dict for `url`, or None when it may be requested.

    The GIL is released while robots.txt and DNS are checked.
    """
    ...

def classify(
    final_url: str, status: int, headers: Sequence[tuple[str, str]], body: str
) -> str:
    """Return the SiteKind name for a response body."""
    ...

def plan(
    final_url: str, status: int, headers: Sequence[tuple[str, str]], body: str
) -> dict[str, Any]:
    """Return the plan dict for a response body (rendered is false)."""
    ...
