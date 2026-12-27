import importlib.metadata

from marauders_map import __version__, _native


def test_import_and_version() -> None:
    assert __version__
    assert __version__ == importlib.metadata.version("marauders-scrape")
    assert _native.version() == __version__
