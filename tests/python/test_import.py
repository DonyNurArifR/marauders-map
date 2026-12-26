# owner: py-bindings
from marauders_map import __version__
from marauders_map import _native


def test_import_and_version() -> None:
    assert __version__ == "0.1.0"
    assert _native.version() == "0.1.0"
