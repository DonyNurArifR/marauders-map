# owner: py-layer
"""Extraction API (T3.6): extract, main_content, Schema and their errors.

PLAN 4.12, 4.13 and 4.16.
"""

from __future__ import annotations

import json
import pathlib

import pytest
from _server_harness import ServerHandle
from marauders_map import (
    Config,
    ConfigError,
    Extracted,
    ExtractionError,
    Schema,
    SchemaError,
    fetch,
    main_content,
)
from marauders_map import extract as extract_fn
from marauders_map.errors import MaraudersError, RequiredFieldMissing

PAGE_URL = "https://shop.example.test/p/1"

# Synthetic product page. The nav and the "PAGE-SECRET" marker must never show
# up in an error message.
PRODUCT_HTML = """<!DOCTYPE html>
<html>
<head><title>Synthetic product</title></head>
<body>
<nav><a href="/menu">menu</a></nav>
<h1>  Synthetic   Widget </h1>
<span class="price">1,299.50</span>
<span class="sku">SKU-7</span>
<ul><li class="tag">alpha</li><li class="tag">beta</li></ul>
<img class="hero" src="/img/widget.png">
<main><p>Synthetic description. PAGE-SECRET marker text for the test.</p></main>
</body>
</html>
"""

PRODUCT_SCHEMA: dict[str, object] = {
    "name": "product",
    "fields": {
        "title": {"css": "h1", "type": "str", "required": True},
        "price": {"css": ".price", "type": "float", "default": None},
        "sku": {"css": ".sku", "type": "str"},
        "image": {"css": "img.hero::attr(src)", "type": "url"},
        "tags": {"css": ".tag", "type": "list[str]"},
    },
}

EXPECTED_FIELDS: dict[str, object] = {
    "title": "Synthetic Widget",
    "price": 1299.5,
    "sku": "SKU-7",
    "image": "https://shop.example.test/img/widget.png",
    "tags": ["alpha", "beta"],
}


def test_extract_returns_fields() -> None:
    schema = Schema.load(PRODUCT_SCHEMA)
    data = extract_fn(PRODUCT_HTML, schema, url=PAGE_URL)
    assert isinstance(data, Extracted)
    assert data.fields == EXPECTED_FIELDS
    assert data.url == PAGE_URL
    assert data.source == "Selector"
    assert data.missing_optional == []
    assert data.fallback_used == []


def test_optional_missing_is_listed_and_default_used() -> None:
    schema = Schema.load(
        {
            "name": "product",
            "fields": {
                "title": {"css": "h1", "type": "str", "required": True},
                "price": {"css": ".gone", "type": "float", "default": 9.5},
                "rating": {"css": ".rating", "type": "float"},
            },
        }
    )
    data = extract_fn(PRODUCT_HTML, schema, url=PAGE_URL)
    assert data.fields == {"title": "Synthetic Widget", "price": 9.5}
    assert data.missing_optional == ["rating"]


def test_required_missing_raises_RequiredFieldMissing() -> None:  # noqa: N802
    schema = Schema.load(PRODUCT_SCHEMA)
    html = "<html><body><p>PAGE-SECRET</p></body></html>"
    with pytest.raises(RequiredFieldMissing) as info:
        extract_fn(html, schema, url=PAGE_URL)
    assert isinstance(info.value, ExtractionError)
    assert isinstance(info.value, MaraudersError)
    assert "title" in str(info.value)
    assert "PAGE-SECRET" not in str(info.value)


def test_coercion_error_message_has_no_page_text() -> None:
    schema = Schema.load(
        {
            "name": "product",
            "fields": {
                "title": {"css": "h1", "type": "str", "required": True},
                "price": {"css": ".price", "type": "int", "required": True},
            },
        }
    )
    html = "<h1>Title</h1><span class='price'>PAGE-SECRET</span>"
    with pytest.raises(ExtractionError) as info:
        extract_fn(html, schema, url=PAGE_URL)
    assert "price" in str(info.value)
    assert "PAGE-SECRET" not in str(info.value)


def test_schema_file_yaml_and_json(tmp_path: pathlib.Path) -> None:
    yaml_path = tmp_path / "product.yaml"
    yaml_path.write_text(
        """name: product
fields:
  title: { css: "h1", type: str, required: true }
  price: { css: ".price", type: float, default: null }
  sku: { css: ".sku", type: str }
  image: { css: "img.hero::attr(src)", type: url }
  tags: { css: ".tag", type: "list[str]" }
""",
        encoding="utf-8",
    )
    json_path = tmp_path / "product.json"
    json_path.write_text(json.dumps(PRODUCT_SCHEMA), encoding="utf-8")

    from_yaml = Schema.load(yaml_path)
    from_json = Schema.load(str(json_path))
    assert from_yaml.name == "product"
    assert from_json.name == "product"
    assert extract_fn(PRODUCT_HTML, from_yaml, url=PAGE_URL).fields == EXPECTED_FIELDS
    assert extract_fn(PRODUCT_HTML, from_json, url=PAGE_URL).fields == EXPECTED_FIELDS


def test_schema_errors_raise_schema_error(tmp_path: pathlib.Path) -> None:
    bad_key = {"name": "p", "fields": {"t": {"css": "h1", "type": "str", "nope": 1}}}
    with pytest.raises(SchemaError):
        Schema.load(bad_key)
    two_selectors = {
        "name": "p",
        "fields": {"t": {"css": "h1", "json_path": "$.a", "type": "str"}},
    }
    with pytest.raises(SchemaError):
        Schema.load(two_selectors)
    wrong_suffix = tmp_path / "product.txt"
    wrong_suffix.write_text("name: p\n", encoding="utf-8")
    with pytest.raises(SchemaError):
        Schema.load(wrong_suffix)
    oversize = tmp_path / "big.json"
    oversize.write_text(" " * (256 * 1024 + 1), encoding="utf-8")
    with pytest.raises(SchemaError):
        Schema.load(oversize)
    with pytest.raises(SchemaError):
        Schema.load({"name": "p", "fields": {"t": {"css": "h1", "type": "str", "x": object()}}})


def test_main_content_returns_str() -> None:
    text = main_content(PRODUCT_HTML)
    assert isinstance(text, str)
    assert "Synthetic Widget" in text
    assert "menu" not in text


def test_main_content_accepts_fetch_result(server: ServerHandle) -> None:
    result = fetch(f"{server.base}/f/static/", Config(ssrf="allow", robots="ignore"))
    assert result.plan.kind == "use_http"
    assert isinstance(main_content(result), str)


def test_extract_stopped_result_raises_extraction_error(server: ServerHandle) -> None:
    # Default config: loopback is refused, so the result has no body.
    result = fetch(f"{server.base}/f/static/")
    assert result.plan.kind == "stop"
    with pytest.raises(ExtractionError) as info:
        extract_fn(result, Schema.load(PRODUCT_SCHEMA))
    assert "stop" in str(info.value)
    with pytest.raises(ExtractionError):
        main_content(result)


def test_extract_html_requires_url() -> None:
    with pytest.raises(ConfigError):
        extract_fn(PRODUCT_HTML, Schema.load(PRODUCT_SCHEMA))


def test_extract_bad_url_is_fetch_error() -> None:
    from marauders_map.errors import FetchError

    with pytest.raises(FetchError):
        extract_fn(PRODUCT_HTML, Schema.load(PRODUCT_SCHEMA), url="not a url")


def test_signature_store_learns_in_given_dir(tmp_path: pathlib.Path) -> None:
    schema = Schema.load(
        {
            "name": "product",
            "fields": {"price": {"css": ".price", "type": "float", "required": True}},
        }
    )
    cfg = Config(signatures=True, signature_dir=str(tmp_path))
    first = '<span class="price" data-testid="price-main">12.5</span>'
    assert extract_fn(first, schema, url=PAGE_URL, config=cfg).fields == {"price": 12.5}
    saved = list(tmp_path.glob("*.json"))
    assert len(saved) == 1

    # The class was renamed; the saved data-testid still finds the value.
    renamed = '<span class="cost" data-testid="price-main">13.25</span>'
    data = extract_fn(renamed, schema, url=PAGE_URL, config=cfg)
    assert data.fields == {"price": 13.25}
    assert data.fallback_used == ["price"]
    assert [p.name for p in tmp_path.iterdir()] == [saved[0].name]


def test_no_signature_store_without_config(tmp_path: pathlib.Path) -> None:
    schema = Schema.load(
        {"name": "product", "fields": {"price": {"css": ".price", "type": "float"}}}
    )
    first = '<span class="price" data-testid="price-main">12.5</span>'
    extract_fn(first, schema, url=PAGE_URL, config=Config(signature_dir=str(tmp_path)))
    assert list(tmp_path.iterdir()) == []


def test_default_signature_dir_is_under_app_data(monkeypatch: pytest.MonkeyPatch) -> None:
    from marauders_map import api

    monkeypatch.setenv("HOME", "/nonexistent-home-for-test")
    monkeypatch.setenv("XDG_DATA_HOME", "/nonexistent-xdg-for-test")
    path = api._default_signature_dir()
    assert path.parts[-2:] == ("marauders-map", "signatures")
