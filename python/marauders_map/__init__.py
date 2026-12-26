"""marauders-map: web scraping library with a Rust core."""

from marauders_map import _native

__version__: str = _native.version()

__all__ = ["__version__"]
