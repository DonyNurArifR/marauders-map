"""Exceptions raised by marauders_map (PLAN 4.16).

The native module raises these classes, so they are defined here in Python
and nowhere else. A refusal (SSRF, robots, challenge, ...) is never raised:
it is a stop value on a result (see `types.StopReason`).
"""

from __future__ import annotations


class MaraudersError(Exception):
    """Base class of every exception raised by marauders_map."""


class ConfigError(MaraudersError):
    """A `Config` option is unknown, has the wrong type, or is out of range."""


class FetchError(MaraudersError):
    """The request failed: bad URL, network error, timeout or oversize body."""


class ExtractionError(MaraudersError):
    """Extraction from a page failed, or the result has no body to extract from."""


# The name is fixed by PLAN 4.16, so the N818 suffix rule does not apply.
class RequiredFieldMissing(ExtractionError):  # noqa: N818
    """A required schema field was not found in the page."""


class BrowserError(MaraudersError):
    """The browser layer is unavailable or failed."""


class SchemaError(MaraudersError):
    """A schema file is invalid."""


__all__ = [
    "BrowserError",
    "ConfigError",
    "ExtractionError",
    "FetchError",
    "MaraudersError",
    "RequiredFieldMissing",
    "SchemaError",
]
