"""Run each script in examples/ as its own process and check its output.

The examples start a loopback server themselves and never reach a public host,
so they run offline on Linux and Windows.
"""

from __future__ import annotations

import pathlib
import subprocess
import sys

import pytest

EXAMPLES = pathlib.Path(__file__).resolve().parents[2] / "examples"

# Each entry: script name and a line that must appear in its output.
CASES = [
    ("01_fetch_and_classify.py", "/app      status=200 kind=ClientRendered plan=needs_browser"),
    ("02_extract_fields.py", "required field missing: required field missing: title"),
    ("03_crawl_site.py", "pages: /, /a, /b, /c"),
    ("04_stop_reasons.py", "/challenge  plan=stop reason=challenge body=None"),
]


@pytest.mark.parametrize(("script", "expected"), CASES)
def test_example_runs_and_prints_expected_line(script: str, expected: str) -> None:
    # The script list is fixed above, not user input.
    completed = subprocess.run(  # noqa: S603
        [sys.executable, str(EXAMPLES / script)],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=120,
        check=False,
    )
    assert completed.returncode == 0, completed.stderr
    assert expected in completed.stdout, completed.stdout
