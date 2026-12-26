# owner: qa
"""Checks the fetch test server against the fixture catalog (PLAN 9.3, 9.5)."""

from __future__ import annotations

import gzip
import json
import pathlib
import socket
import subprocess
import sys
from typing import Any

import pytest
from _server_harness import FIXTURES_DIR, REPO_ROOT, ServerHandle, running_server

MIB = 1024 * 1024

# Pinned so a fixture added or removed without updating this set fails the run.
FIXTURE_NAMES = frozenset(
    [
        "always_503",
        "binary_pdf",
        "broken_json",
        "captcha_script_hcaptcha",
        "captcha_script_recaptcha",
        "captcha_script_turnstile",
        "captcha_widget",
        "challenge_header",
        "challenge_header_aws_waf_captcha",
        "challenge_header_aws_waf_challenge",
        "challenge_header_cf_mitigated",
        "charset_header_cp1252",
        "charset_meta",
        "dom_bomb",
        "empty_body",
        "flaky_503_retry_after",
        "flaky_503_then_200",
        "forbidden_403",
        "interstitial_403",
        "interstitial_403_challenge_wording",
        "invalid_utf8",
        "link_hub",
        "login_wall",
        "nextjs_app_streaming",
        "nextjs_pages",
        "no_content_type",
        "no_false_positive_on_normal_page",
        "nuxt",
        "oversize_body",
        "php_form",
        "rate_limited_429",
        "redirect_loop",
        "redirect_to_private",
        "robots_disallow",
        "robots_malformed",
        "robots_missing",
        "robots_unauthorized",
        "server_rendered",
        "short_unknown",
        "sitemap_index",
        "slow_timeout",
        "spa_shell",
        "static",
        "sveltekit",
        "wordpress_like",
    ]
)


def _fixture_names() -> list[str]:
    return sorted(p.name for p in FIXTURES_DIR.iterdir() if (p / "response.json").is_file())


def _expected_body(meta: dict[str, Any], raw: bytes, base: str) -> bytes:
    if "body_hex" in meta:
        return bytes.fromhex(str(meta["body_hex"]))
    if "body_repeat" in meta:
        repeat = meta["body_repeat"]
        raw = raw + str(repeat["unit"]).encode() * int(repeat["count"])
    text = raw.decode("utf-8").replace("{{base}}", base)
    return text.encode(str(meta.get("body_encoding", "utf-8")))


def test_server_serves_every_fixture(server: ServerHandle) -> None:
    names = _fixture_names()
    assert set(names) == FIXTURE_NAMES, "fixture set changed; update FIXTURE_NAMES"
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


def test_server_binds_loopback_only() -> None:
    # PLAN 9.5 name. The module's own factory must bind 127.0.0.1 only.
    code = (
        "import sys; sys.path.insert(0, '.');"
        "from tests.server.app import make_server;"
        "s = make_server(); print(s.server_address[0]); s.server_close()"
    )
    out = subprocess.run(  # noqa: S603 - fixed argv
        [sys.executable, "-c", code], cwd=REPO_ROOT, capture_output=True, text=True, check=True
    )
    assert out.stdout.strip() == "127.0.0.1"


def test_cookie_set_echo_and_check(server: ServerHandle) -> None:
    status, headers, _ = server.get("/cookie/set")
    assert status == 200
    assert headers["set-cookie"].startswith("sid=synthetic")
    assert server.get("/cookie/echo")[2] == b""
    status, _, body = server.request("GET", "/cookie/echo", headers={"Cookie": "sid=synthetic"})
    assert (status, body) == (200, b"sid=synthetic")
    assert (
        server.request(
            "GET", "/cookie/check?name=sid&value=synthetic", headers={"Cookie": "sid=synthetic"}
        )[0]
        == 200
    )
    assert server.request("GET", "/cookie/check?name=sid&value=synthetic")[0] == 403


def test_gzip_content_encoding_route(server: ServerHandle) -> None:
    import gzip

    status, headers, body = server.get("/gzip/static")
    assert status == 200
    assert headers["content-encoding"] == "gzip"
    assert gzip.decompress(body) == (FIXTURES_DIR / "static" / "body.html").read_bytes()


def test_compression_bomb_route(server: ServerHandle) -> None:
    import zlib

    status, headers, body = server.get("/bomb/gzip")
    assert status == 200
    assert headers["content-encoding"] == "gzip"
    assert len(body) < 1 * MIB  # small on the wire
    decoder = zlib.decompressobj(wbits=31)
    total = 0
    data = body
    while data and total < 128 * MIB:
        total += len(decoder.decompress(data, 1 << 20))
        data = decoder.unconsumed_tail
    assert total >= 64 * MIB


def test_oversize_without_content_length(server: ServerHandle) -> None:
    for path in ("/oversize/close", "/oversize/chunked"):
        status, headers, body = server.get(path)
        assert status == 200, path
        assert 11 * MIB <= len(body) < 11 * MIB + 100, path
        if path == "/oversize/close":
            assert "content-length" not in headers
        else:
            assert headers.get("transfer-encoding") == "chunked"


def test_charset_header_and_invalid_utf8_bodies(server: ServerHandle) -> None:
    status, headers, body = server.get("/f/charset_header_cp1252/")
    assert status == 200
    assert headers["content-type"] == "text/html; charset=windows-1252"
    assert "\u20ac12.50".encode("cp1252") in body
    status, _, body = server.get("/f/invalid_utf8/")
    assert status == 200
    assert b"\xff\xfe" in body
    with pytest.raises(UnicodeDecodeError):
        body.decode("utf-8")


def test_flaky_retry_after_honours_headers(server: ServerHandle) -> None:
    server.reset()
    status, headers, _ = server.get("/f/flaky_503_retry_after/")
    assert (status, headers["retry-after"]) == (503, "120")
    assert server.get("/f/flaky_503_retry_after/")[0] == 200
    server.reset()
    status, headers, _ = server.get("/flaky503/?retry_after=86400")
    assert (status, headers["retry-after"]) == (503, "86400")
    assert server.get("/flaky503/?retry_after=86400")[0] == 200


def test_delayed_503_route(server: ServerHandle) -> None:
    import time

    started = time.monotonic()
    status, _, _ = server.get("/delayed503?ms=300")
    assert status == 503
    assert time.monotonic() - started >= 0.25


def test_hits_counts_per_path_and_reset_clears(server: ServerHandle) -> None:
    import json as _json

    server.reset()
    server.get("/f/static/")
    server.get("/f/static/?n=2")
    server.get("/robots.txt")
    status, _, body = server.get("/__hits")
    assert status == 200
    hits = _json.loads(body)
    assert hits["/f/static/"] == 2
    assert hits["/robots.txt"] == 1
    server.reset()
    assert _json.loads(server.get("/__hits")[2]) == {}


def test_client_abort_prints_no_traceback(tmp_path: pathlib.Path) -> None:
    import socket

    err = tmp_path / "stderr.txt"
    with err.open("w+") as stderr, running_server(stderr=stderr) as server:
        raw = socket.create_connection((server.host, server.port), timeout=10)
        raw.sendall(b"GET /oversize/close HTTP/1.1\r\nHost: x\r\n\r\n")
        raw.recv(1024)
        raw.close()
        assert server.get("/f/static/")[0] == 200
    assert "Traceback" not in err.read_text()
