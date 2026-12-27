"""The version and readiness checks of the release workflow."""

from __future__ import annotations

import importlib.util
import io
import json
import pathlib
from types import ModuleType

import pytest

SCRIPT = pathlib.Path(__file__).resolve().parents[2] / "scripts" / "release_version.py"


@pytest.fixture
def release(tmp_path: pathlib.Path, monkeypatch: pytest.MonkeyPatch) -> ModuleType:
    """The script, pointed at a small repository that is ready to release 1.2.3."""
    spec = importlib.util.spec_from_file_location("release_version", SCRIPT)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    monkeypatch.setattr(module, "ROOT", tmp_path)
    (tmp_path / "Cargo.toml").write_text(
        '[workspace.package]\nversion = "1.2.3"\n\n'
        '[workspace.dependencies]\nmarauders-core = { path = "c", version = "1.2.3" }\n'
    )
    (tmp_path / "Cargo.lock").write_text(
        "".join(f'[[package]]\nname = "{name}"\nversion = "1.2.3"\n\n' for name in module.CRATES)
    )
    (tmp_path / "CHANGELOG.md").write_text("# Changelog\n\n## [1.2.3] - 2030-01-02\n")
    (tmp_path / "README.md").write_text("# marauders-scrape\n")
    (tmp_path / "LICENSE-MIT").write_text("licence\n")
    return module


def test_ready_release_passes(release: ModuleType) -> None:
    release.main(["check", "v1.2.3"])


def test_wrong_tag_fails(release: ModuleType) -> None:
    with pytest.raises(SystemExit, match="does not match"):
        release.main(["check", "v1.2.4"])


@pytest.mark.parametrize(
    ("name", "content", "message"),
    [
        ("LICENSE-MIT", None, "LICENSE-MIT is missing"),
        ("CHANGELOG.md", "\n## [1.2.3] - unreleased\n", "has no date"),
        ("CHANGELOG.md", "\n## [1.2.3]\n", "has no date"),
        ("README.md", "The package is not on\nPyPI yet.\n", "not on PyPI"),
        ("README.md", "- Not on PyPI yet.\n", "not on PyPI"),
    ],
)
def test_unready_release_fails_only_with_a_tag(
    release: ModuleType, name: str, content: str | None, message: str
) -> None:
    path = release.ROOT / name
    if content is None:
        path.unlink()
    else:
        path.write_text(content)
    release.main(["check"])  # a dry run
    with pytest.raises(SystemExit, match=message):
        release.main(["check", "v1.2.3"])


def test_url_of_a_listed_file(
    release: ModuleType, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    listing = json.dumps({"urls": [{"filename": "a.tar.gz", "url": "https://files.test/a"}]})
    monkeypatch.setattr("sys.stdin", io.StringIO(listing))
    release.main(["url", "a.tar.gz"])
    assert capsys.readouterr().out == "https://files.test/a\n"
    monkeypatch.setattr("sys.stdin", io.StringIO(listing))
    with pytest.raises(SystemExit, match="does not list"):
        release.main(["url", "b.tar.gz"])
