# owner: py-layer
"""Extraction API (T3.6): extract, main_content, Schema and their errors.

PLAN 4.12, 4.13 and 4.16.
"""

from __future__ import annotations

import json
import logging
import os
import pathlib
import threading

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
from marauders_map.errors import FetchError, MaraudersError, RequiredFieldMissing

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


@pytest.mark.parametrize("platform", ["darwin", "linux"])
def test_default_signature_dir_is_under_platform_base(
    monkeypatch: pytest.MonkeyPatch, tmp_path: pathlib.Path, platform: str
) -> None:
    from marauders_map import api

    home = tmp_path / "home"
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.delenv("XDG_DATA_HOME", raising=False)
    monkeypatch.setattr(api.sys, "platform", platform)
    if platform == "darwin":
        base = home / "Library" / "Application Support"
    else:
        base = home / ".local" / "share"
    assert api._default_signature_dir() == base / "marauders-map" / "signatures"


def test_default_signature_dir_uses_absolute_xdg_data_home(
    monkeypatch: pytest.MonkeyPatch, tmp_path: pathlib.Path
) -> None:
    from marauders_map import api

    monkeypatch.setattr(api.sys, "platform", "linux")
    monkeypatch.setenv("XDG_DATA_HOME", str(tmp_path / "xdg"))
    assert api._default_signature_dir() == tmp_path / "xdg" / "marauders-map" / "signatures"


# --- Fix round 1 -----------------------------------------------------------


def test_needs_browser_result_raises_extraction_error(server: ServerHandle) -> None:
    # spa_shell is client-rendered: its HTTP body is not a complete page (PLAN 4.16, G101).
    result = fetch(f"{server.base}/f/spa_shell/", Config(ssrf="allow", robots="ignore"))
    assert result.plan.kind == "needs_browser"
    with pytest.raises(ExtractionError) as info:
        extract_fn(result, Schema.load(PRODUCT_SCHEMA))
    assert "needs_browser" in str(info.value)
    with pytest.raises(ExtractionError) as info_main:
        main_content(result)
    assert "needs_browser" in str(info_main.value)


@pytest.mark.skipif(not hasattr(os, "mkfifo"), reason="needs mkfifo (Unix)")
def test_schema_fifo_is_refused_without_blocking(tmp_path: pathlib.Path) -> None:
    fifo = tmp_path / "schema.yaml"
    os.mkfifo(fifo)
    outcome: list[BaseException | str] = []

    def load() -> None:
        try:
            Schema.load(fifo)
        except BaseException as exc:
            outcome.append(exc)
        else:
            outcome.append("loaded")

    worker = threading.Thread(target=load, daemon=True)
    worker.start()
    worker.join(timeout=5)
    assert not worker.is_alive(), "loading a FIFO blocked"
    assert len(outcome) == 1
    assert isinstance(outcome[0], SchemaError)


def test_schema_directory_is_refused(tmp_path: pathlib.Path) -> None:
    schema_dir = tmp_path / "schema.json"
    schema_dir.mkdir()
    with pytest.raises(SchemaError):
        Schema.load(schema_dir)


def test_extract_warnings_have_no_page_text(caplog: pytest.LogCaptureFixture) -> None:
    schema = Schema.load(
        {
            "name": "product",
            "fields": {
                "title": {"css": "h1", "type": "str", "required": True},
                "price": {"css": ".price", "type": "int", "default": None},
                "tags": {"css": ".tag", "type": "list[int]"},
            },
        }
    )
    html = (
        "<h1>Title</h1><span class='price'>PAGE-SECRET-1</span>"
        "<span class='tag'>PAGE-SECRET-2</span><span class='tag'>7</span>"
    )
    caplog.set_level(logging.DEBUG)
    data = extract_fn(html, schema, url=PAGE_URL)
    assert data.fields == {"title": "Title", "price": None, "tags": [7]}
    texts = [record.getMessage() for record in caplog.records]
    assert any("price" in text for text in texts), texts
    assert not any("PAGE-SECRET" in text for text in texts), texts


@pytest.mark.parametrize(
    ("kwargs", "message"),
    [
        ({"signatures": "yes"}, "signatures"),
        ({"signatures": 1}, "signatures"),
        ({"signature_dir": 5}, "signature_dir"),
        ({"signature_dir": ""}, "signature_dir"),
    ],
)
def test_signature_options_are_type_checked(kwargs: dict[str, object], message: str) -> None:
    with pytest.raises(ConfigError, match=message):
        Config(**kwargs)  # type: ignore[arg-type]


def test_signature_dir_expands_user(
    monkeypatch: pytest.MonkeyPatch, tmp_path: pathlib.Path
) -> None:
    monkeypatch.setenv("HOME", str(tmp_path))
    schema = Schema.load(
        {"name": "product", "fields": {"price": {"css": ".price", "type": "float"}}}
    )
    cfg = Config(signatures=True, signature_dir="~/sigs")
    first = '<span class="price" data-testid="price-main">12.5</span>'
    extract_fn(first, schema, url=PAGE_URL, config=cfg)
    assert len(list((tmp_path / "sigs").glob("*.json"))) == 1


def test_deeply_nested_schema_dict_is_schema_error() -> None:
    nested: dict[str, object] = {}
    for _ in range(5000):
        nested = {"x": nested}
    with pytest.raises(SchemaError):
        Schema.load(nested)


def test_schema_file_error_does_not_echo_content(tmp_path: pathlib.Path) -> None:
    marker = "MARKER-SCHEMA-TEXT-XYZ"
    path = tmp_path / "not_a_schema.yaml"
    path.write_text(f"name: p\nfields: [{marker}\n", encoding="utf-8")
    with pytest.raises(SchemaError) as info:
        Schema.load(path)
    assert marker not in str(info.value)


@pytest.mark.parametrize(
    "url",
    [
        "ftp://shop.example.test/p/1",
        "file:///etc/passwd",
        "https://user:SECRET-PASS@shop.example.test/p/1",
        "https://SECRET-USER@shop.example.test/p/1",
    ],
)
def test_raw_html_url_must_be_plain_http(url: str) -> None:
    with pytest.raises(FetchError) as info:
        extract_fn(PRODUCT_HTML, Schema.load(PRODUCT_SCHEMA), url=url)
    assert "SECRET" not in str(info.value)


def test_raw_html_url_keeps_query_and_drops_nothing_else() -> None:
    data = extract_fn(
        PRODUCT_HTML, Schema.load(PRODUCT_SCHEMA), url="https://shop.example.test/p/1?ref=a#frag"
    )
    assert data.url == "https://shop.example.test/p/1?ref=a"


@pytest.mark.parametrize(
    ("text", "secret"),
    [
        ('{"name":"p","fields":"x\\"SECRET1"}', "SECRET1"),
        ('{"name":"p","fields":{"a`SECRET2`":{}}}', "SECRET2"),
        ('{"name":"p","fields":{"a":{"css":"a","type":"SECRET3"}}}', "SECRET3"),
        ('name: p\nfields:\n  a: {css: a, type: "SECRET4"}\n', "SECRET4"),
        ("name: p\nfields:\n  a: {css: a, type: str, colour: SECRET5}\n", "SECRET5"),
        ('name: "SECRET6\n', "SECRET6"),
    ],
)
def test_schema_error_never_echoes_file_text(
    tmp_path: pathlib.Path, text: str, secret: str
) -> None:
    path = tmp_path / "schema.yaml"
    path.write_text(text, encoding="utf-8")
    with pytest.raises(SchemaError) as info:
        Schema.load(path)
    assert secret not in str(info.value)
    assert "line" in str(info.value) or "type" in str(info.value)


@pytest.mark.parametrize(
    "text",
    [
        '{"name":"p","fields":{"a":{"css":"a[SECRET8","type":"str"}}}',
        '{"name":"p","fields":{"a":{"json_path":"$.SECRET9[?(@)]","type":"str"}}}',
        '{"name":"p","fields":{"SECRET10`":{"css":"a[","type":"str"}}}',
        '{"name":"p","fields":{"SECRET11":{"css":"a","type":"str"},"SECRET11":{"css":"b","type":"str"}}}',
    ],
)
def test_schema_error_never_echoes_values_or_keys(tmp_path: pathlib.Path, text: str) -> None:
    path = tmp_path / "schema.json"
    path.write_text(text, encoding="utf-8")
    with pytest.raises(SchemaError) as info:
        Schema.load(path)
    assert "SECRET" not in str(info.value)
