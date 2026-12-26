"""marauders-map: web scraping library with a Rust core."""

from __future__ import annotations

import logging
import os

from marauders_map import _native
from marauders_map.api import (
    Config,
    CrawlIterator,
    check_request,
    classify,
    crawl,
    extract,
    fetch,
    main_content,
    plan,
)
from marauders_map.errors import (
    BrowserError,
    ConfigError,
    ExtractionError,
    FetchError,
    MaraudersError,
    RequiredFieldMissing,
    SchemaError,
)
from marauders_map.schema import Schema
from marauders_map.types import (
    CrawlError,
    CrawlSummary,
    Extracted,
    ExtractSource,
    FetchResult,
    NeedsBrowserPlan,
    Plan,
    SiteKind,
    SkipPlan,
    StopPlan,
    StopReason,
    UseHttpPlan,
)

__version__: str = _native.version()

_LOG_LEVELS = {
    "error": logging.ERROR,
    "warn": logging.WARNING,
    "info": logging.INFO,
    "debug": logging.DEBUG,
}


def _configure_logging() -> None:
    """Apply MARAUDERS_LOG (PLAN 4.18) to the `marauders_map` logger."""
    raw = os.environ.get("MARAUDERS_LOG")
    if raw is None:
        return
    level = _LOG_LEVELS.get(raw.strip().lower())
    if level is None:
        logging.getLogger(__name__).warning(
            "MARAUDERS_LOG is not one of error, warn, info, debug; ignored"
        )
        return
    logging.getLogger(__name__).setLevel(level)


_configure_logging()

__all__ = [
    "BrowserError",
    "Config",
    "ConfigError",
    "CrawlError",
    "CrawlIterator",
    "CrawlSummary",
    "ExtractSource",
    "Extracted",
    "ExtractionError",
    "FetchError",
    "FetchResult",
    "MaraudersError",
    "NeedsBrowserPlan",
    "Plan",
    "RequiredFieldMissing",
    "Schema",
    "SchemaError",
    "SiteKind",
    "SkipPlan",
    "StopPlan",
    "StopReason",
    "UseHttpPlan",
    "__version__",
    "check_request",
    "classify",
    "crawl",
    "extract",
    "fetch",
    "main_content",
    "plan",
]
