# owner: qa
"""Framework fixtures: fetch each synthetic page and extract the shared product schema (T3.7).

Each fixture folder has an `expected.json` with the classification (`kind`,
`plan`) and the extraction (`extract`). `{base}` in an expected URL stands for
the test server's address. The fixtures are synthetic, loopback only.
"""

from __future__ import annotations

import json
import pathlib

import pytest
from _server_harness import ServerHandle
from marauders_map import Config, Schema, extract, fetch
from marauders_map.errors import ExtractionError

FIXTURES_DIR = pathlib.Path(__file__).resolve().parents[2] / "tests" / "fixtures"
SCHEMA_PATH = FIXTURES_DIR / "schemas" / "product.yaml"

# Loopback is refused by default; these fixtures are served from loopback.
LOCAL = Config(ssrf="allow", robots="ignore", per_host_delay=0.0)

FRAMEWORK_FIXTURES = (
    "nextjs_pages",
    "nextjs_app_streaming",
    "nuxt",
    "sveltekit",
    "spa_shell",
    "php_form",
    "wordpress_like",
)

# The Rust names in expected.json, mapped to the Python plan kinds.
PLAN_KINDS = {"UseHttp": "use_http", "NeedsBrowser": "needs_browser"}
ERRORS = {"ExtractionError": ExtractionError}

# Embedded JSON fixtures and the schema that reads each one with json_path (T3.7, fix round 1).
EMBEDDED_FIXTURES = (
    ("nextjs_pages", "product_nextjs.yaml"),
    ("nuxt", "product_nuxt.yaml"),
    ("sveltekit", "product_sveltekit.yaml"),
)


def _expected(name: str) -> dict[str, object]:
    data: dict[str, object] = json.loads(
        (FIXTURES_DIR / name / "expected.json").read_text(encoding="utf-8")
    )
    return data


def _resolve(value: object, base: str) -> object:
    if isinstance(value, str):
        return value.replace("{base}", base)
    if isinstance(value, list):
        return [_resolve(item, base) for item in value]
    if isinstance(value, dict):
        return {key: _resolve(item, base) for key, item in value.items()}
    return value


@pytest.mark.parametrize(
    "name",
    FRAMEWORK_FIXTURES,
    ids=lambda fixture: f"framework_fixture_{fixture}_extracts_expected",
)
def test_framework_fixture_extracts_expected(server: ServerHandle, name: str) -> None:
    expected = _expected(name)
    result = fetch(f"{server.base}/f/{name}/", LOCAL)

    assert result.kind == expected["kind"]
    assert result.plan.kind == PLAN_KINDS[str(expected["plan"])]

    schema = Schema.load(SCHEMA_PATH)
    wanted = expected["extract"]
    assert isinstance(wanted, dict)
    if "error" in wanted:
        error = ERRORS[str(wanted["error"])]
        with pytest.raises(error) as info:
            extract(result, schema)
        assert str(wanted["contains"]) in str(info.value)
        return

    data = extract(result, schema)
    assert data.fields == _resolve(wanted["fields"], server.base)
    assert data.missing_optional == wanted["missing_optional"]
    assert data.source == wanted["source"]


@pytest.mark.parametrize(
    ("name", "schema_file"),
    EMBEDDED_FIXTURES,
    ids=[
        "framework_fixture_nextjs_pages_embedded_json_extracts_expected",
        "framework_fixture_nuxt_embedded_json_extracts_expected",
        "framework_fixture_sveltekit_embedded_json_extracts_expected",
    ],
)
def test_framework_fixture_embedded_json_extracts_expected(
    server: ServerHandle, name: str, schema_file: str
) -> None:
    expected = _expected(name)
    wanted = expected["extract_embedded"]
    assert isinstance(wanted, dict)
    result = fetch(f"{server.base}/f/{name}/", LOCAL)
    assert result.plan.kind == "use_http"

    data = extract(result, Schema.load(FIXTURES_DIR / "schemas" / schema_file))
    assert data.source == "EmbeddedJson"
    assert data.fields == _resolve(wanted["fields"], server.base)
    assert data.missing_optional == wanted["missing_optional"]
