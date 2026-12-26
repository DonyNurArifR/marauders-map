# owner: qa
"""Checks the fetch test server against the fixture catalog (PLAN 9.3, 9.5)."""

from __future__ import annotations

import gzip
import json
import socket
from typing import Any

import pytest
from _server_harness import FIXTURES_DIR, ServerHandle, running_server

MIB = 1024 * 1024


def _fixture_names() -> list[str]:
    return sorted(p.name for p in FIXTURES_DIR.iterdir() if (p / "response.json").is_file())


def _expected_body(meta: dict[str, Any], raw: bytes, base: str) -> bytes:
    if "body_repeat" in meta:
        repeat = meta["body_repeat"]
        raw = raw + str(repeat["unit"]).encode() * int(repeat["count"])
    text = raw.decode("utf-8").replace("{{base}}", base)
    return text.encode(str(meta.get("body_encoding", "utf-8")))


def test_server_serves_every_fixture(server: ServerHandle) -> None:
    names = _fixture_names()
    assert len(names) >= 18, "PLAN 9.3 requires at least 18 fixtures"
    for name in names:
        folder = FIXTURES_DIR / name
        meta = json.loads((folder / "response.json").read_text(encoding="utf-8"))
        expected = json.loads((folder / "expected.json").read_text(encoding="utf-8"))
        assert "kind" in expected and "plan" in expected, name
        raw_path = folder / "body.html"
        raw = raw_path.read_bytes() if raw_path.is_file() else b""

        server.reset()
        status, headers, body = server.get(f"/f/{name}/?n=1")
        want_first = meta.get("first_status", meta["status"])
        assert status == want_first, f"{name}: first status"
        if "first_status" in meta:
            status, headers, body = server.get(f"/f/{name}/?n=2")
            assert status == meta["status"], f"{name}: status after first request"

        for key, value in meta.get("headers", []):
            assert headers.get(key.lower()) == value, f"{name}: header {key}"
        listed = any(k.lower() == "content-type" for k, _ in meta.get("headers", []))
        if listed:
            pass  # checked above
        elif "content_type" in meta:
            assert headers.get("content-type") == meta["content_type"], name
        else:
            assert "content-type" not in headers, f"{name}: unexpected Content-Type"

        if name in {"dom_bomb", "oversize_body"}:
            assert len(body) == len(_expected_body(meta, raw, server.base)), name
        elif "first_status" not in meta or status == meta["status"]:
            assert body == _expected_body(meta, raw, server.base), f"{name}: body"


def test_server_refuses_public_network_connections(server: ServerHandle) -> None:
    # The server reports the address it bound. It must be loopback only.
    assert server.host == "127.0.0.1"
    # A connection to loopback works.
    assert server.get("/f/static/")[0] == 200

    # Find this machine's non-loopback address, if it has one. A server bound
    # only to 127.0.0.1 refuses connections to it. Connecting to a local
    # interface address sends no packet off the machine.
    probe = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    try:
        probe.connect(("192.0.2.1", 9))  # TEST-NET address; UDP connect sends nothing
        local_ip = probe.getsockname()[0]
    except OSError:
        pytest.skip("no route, so no non-loopback address to test")
    finally:
        probe.close()
    if local_ip.startswith("127."):
        pytest.skip("no non-loopback interface address on this machine")

    with pytest.raises(OSError), socket.create_connection((local_ip, server.port), timeout=5):
        pass


def test_server_routes_redirects_and_status(server: ServerHandle) -> None:
    status, headers, _ = server.get("/redirect/1")
    assert (status, headers["location"]) == (302, "/f/static/")
    status, headers, _ = server.get("/redirect/3")
    assert (status, headers["location"]) == (302, "/redirect/2")
    assert server.get("/redirect/0")[0] == 200
    status, headers, _ = server.get("/redirect/loop")
    assert (status, headers["location"]) == (302, "/redirect/loop")
    assert server.get("/status/429")[0] == 429
    assert server.get("/status/999")[0] == 400
    assert server.get("/no/such/route")[0] == 404
    assert server.get("/f/../etc/passwd")[0] == 404
    assert server.get("/f/static/extra/")[0] == 404


def test_server_routes_slow_and_oversize(server: ServerHandle) -> None:
    status, _, body = server.get("/slow?ms=50")
    assert (status, body) == (200, b"slow")
    assert server.get("/slow?ms=nope")[0] == 400
    status, headers, body = server.get("/oversize")
    assert status == 200
    # The fixture is 11 MiB of filler plus a short HTML prefix.
    assert 11 * MIB <= len(body) < 11 * MIB + 100
    assert headers["content-length"] == str(len(body))


def test_server_robots_set_and_reset(server: ServerHandle) -> None:
    assert server.get("/robots.txt")[0] == 404
    assert server.set_robots({"fixture": "robots_disallow"}) == 200
    status, _, body = server.get("/robots.txt")
    assert status == 200
    assert b"Disallow: /private/" in body
    assert server.set_robots({"status": 401, "body": "no"}) == 200
    assert server.get("/robots.txt")[0] == 401
    assert server.set_robots({"status": 42, "body": ""}) == 400
    assert server.set_robots({"nope": 1}) == 400
    server.reset()
    assert server.get("/robots.txt")[0] == 404


def test_server_sitemaps_and_gzip(server: ServerHandle) -> None:
    status, headers, body = server.get("/sitemap_index.xml")
    assert status == 200
    assert f"{server.base}/sitemap.xml".encode() in body
    status, _, body = server.get("/sitemap.xml")
    assert status == 200 and b"<urlset" in body
    status, headers, body = server.get("/sitemap_part1.xml.gz")
    assert status == 200 and headers["content-type"] == "application/gzip"
    assert b"wordpress_like" in gzip.decompress(body)


def test_flaky_fixture_is_503_once_after_reset(server: ServerHandle) -> None:
    server.reset()
    assert server.get("/f/flaky_503_then_200/")[0] == 503
    assert server.get("/f/flaky_503_then_200/")[0] == 200
    server.reset()
    assert server.get("/f/flaky_503_then_200/")[0] == 503


def test_each_server_has_its_own_state() -> None:
    with running_server() as first, running_server() as second:
        assert first.port != second.port
        first.reset()
        assert first.get("/f/flaky_503_then_200/")[0] == 503
        # The second server has not seen the request, so its first hit is 503 too.
        assert second.get("/f/flaky_503_then_200/")[0] == 503
        assert first.get("/f/flaky_503_then_200/")[0] == 200
        assert second.get("/f/flaky_503_then_200/")[0] == 200
        assert second.set_robots({"fixture": "robots_disallow"}) == 200
        assert first.get("/robots.txt")[0] == 404
