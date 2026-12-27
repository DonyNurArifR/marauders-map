# owner: py-layer
"""Browser adapter (PLAN 4.11) and crawl fallback (4.10.4), with real Chromium.

Every server is on loopback. Tests that are not about the SSRF guard set
`ssrf="allow"` and `robots="ignore"` and assert the warnings. The guard tests
use `SplitGuard`: the name `public.test` stands for a public host (pinned to
loopback), and everything else gets the real core rules.
"""

from __future__ import annotations

import logging
import os
import select
import signal
import subprocess
import sys
import threading
import time
from collections.abc import Iterator
from typing import Any
from urllib.parse import urlsplit

import pytest
from _browser_site import (
    FILLER,
    REPO_ROOT,
    Reply,
    Site,
    browsers_path,
    page,
    render_into_root,
    require_browser,
    running_site,
    spa,
    udp_sink,
)
from marauders_map import (
    BrowserError,
    Config,
    CrawlError,
    FetchError,
    FetchResult,
    Schema,
    _native,
    crawl,
    extract,
    fetch,
)

_BROWSERS = browsers_path()

SSRF_WARNING = "SSRF guard is disabled (ssrf = allow)"
ROBOTS_WARNING = "robots.txt is ignored (robots = ignore)"


@pytest.fixture(autouse=True)
def _browser(monkeypatch: pytest.MonkeyPatch) -> None:
    if _BROWSERS:
        monkeypatch.setenv("PLAYWRIGHT_BROWSERS_PATH", _BROWSERS)
    require_browser()


def local(**kwargs: Any) -> Config:
    """Loopback fetching mechanics: guard and robots off, no spacing."""
    options: dict[str, Any] = {"ssrf": "allow", "robots": "ignore", "per_host_delay": 0.0}
    options.update(kwargs)
    return Config(**options)


def assert_policy_warnings(result: FetchResult) -> None:
    assert SSRF_WARNING in result.warnings
    assert ROBOTS_WARNING in result.warnings


def render(url: str, config: Config, guard: Any = None) -> FetchResult:
    from marauders_map.browser import BrowserSession

    with BrowserSession(config, guard=guard) as session:
        return session.render(url)


class SplitGuard:
    """`public.test` is allowed and pinned to loopback; the rest is real."""

    def __init__(self, config: Config) -> None:
        self.real = _native.Guard(config._options())
        self.user_agent = self.real.user_agent

    def _public(self, url: str) -> dict[str, Any] | None:
        if urlsplit(url).hostname != "public.test":
            return None
        return {"stop": None, "warnings": [], "crawl_delay": None, "addresses": ["127.0.0.1"]}

    def check(self, url: str) -> dict[str, Any]:
        return self._public(url) or self.real.check(url)

    def admit(self, url: str) -> dict[str, Any]:
        return self._public(url) or self.real.admit(url)

    def turn(self, url: str, crawl_delay: float | None) -> Any:
        return self.real.turn(url, crawl_delay)


def blocking_config() -> Config:
    return Config(ssrf="block", robots="ignore", per_host_delay=0.0)


@pytest.fixture
def site() -> Iterator[Site]:
    with running_site() as handle:
        yield handle


# --- T4.9 -----------------------------------------------------------------


def test_spa_shell_rendered_and_extracted(site: Site) -> None:
    site.routes["/"] = spa(render_into_root(f"<h1>Widget</h1><p>{FILLER}</p>"))
    assert fetch(site.url("/"), local()).plan.kind == "needs_browser"

    result = fetch(site.url("/"), local(), browser=True)

    assert result.plan.kind == "use_http"
    assert result.status == 200
    assert result.body is not None and "Widget" in result.body
    schema = Schema.load({"name": "w", "fields": {"title": {"css": "h1", "type": "str"}}})
    assert extract(result, schema).fields == {"title": "Widget"}
    assert_policy_warnings(result)


def test_fetch_browser_true_keeps_complete_http_result(site: Site) -> None:
    site.routes["/"] = page(f"<main>{FILLER}</main>")
    result = fetch(site.url("/"), local(), browser=True)
    assert result.plan.kind == "use_http"
    assert site.paths() == ["/"]


def test_challenge_after_render_stops(site: Site) -> None:
    widget = '<div class="g-recaptcha">verify</div>'
    site.routes["/captcha"] = spa(render_into_root(widget))
    result = render(site.url("/captcha"), local())
    assert result.plan.kind == "stop"
    assert result.plan.reason == "captcha"
    assert result.body is None
    assert_policy_warnings(result)

    # A challenge response ends the render: its script's requests never leave,
    # so nothing can be "solved".
    script = "<script>fetch('/solve');setTimeout(()=>{location='/solved'},50)</script>"
    site.routes["/wall"] = Reply(
        f"<html><body>checking your browser before accessing{script}</body></html>", status=403
    )
    site.routes["/header"] = Reply(
        f"<html><body>wait{script}</body></html>", headers=(("cf-mitigated", "challenge"),)
    )
    for path in ("/wall", "/header"):
        result = render(site.url(path), local())
        assert result.plan.kind == "stop", path
        assert result.plan.reason in ("challenge", "forbidden"), path
        assert result.body is None
    assert "/solve" not in site.paths()
    assert "/solved" not in site.paths()


def test_login_wall_after_render_stops(site: Site) -> None:
    form = '<form><input type="password" name="p"></form>'
    site.routes["/account"] = spa(render_into_root(form))
    result = render(site.url("/account"), local())
    assert (result.plan.kind, result.body) == ("stop", None)
    assert result.plan.kind == "stop" and result.plan.reason == "login_wall"


def test_a_signin_path_with_content_is_not_a_login_wall(site: Site) -> None:
    site.routes["/designing-signin-flows"] = page(f"<main>{FILLER}</main>")
    result = render(site.url("/designing-signin-flows"), local())
    assert result.plan.kind == "use_http"


def test_crawl_with_no_chromium_raises_instead_of_yielding_errors(
    site: Site, monkeypatch: pytest.MonkeyPatch, tmp_path_factory: pytest.TempPathFactory
) -> None:
    _spa_site(site, 1)
    empty = tmp_path_factory.mktemp("no-browsers")
    monkeypatch.setenv("PLAYWRIGHT_BROWSERS_PATH", str(empty))
    refusal = pytest.raises(BrowserError, match="playwright install chromium")
    with crawl([site.url("/")], local(), browser=True) as crawler, refusal:
        next(crawler)


def test_browser_respects_robots_and_ssrf_on_redirect(site: Site) -> None:
    # robots: the redirect target is disallowed and must never be requested.
    site.routes["/robots.txt"] = Reply(
        "User-agent: *\nDisallow: /private\n", content_type="text/plain"
    )
    site.routes["/go"] = Reply(status=302, headers=(("Location", "/private/x"),))
    site.routes["/js"] = spa("location = '/private/y';")
    cfg = Config(ssrf="allow", per_host_delay=0.0)
    for path in ("/go", "/js"):
        result = render(site.url(path), cfg)
        assert result.plan.kind == "stop", path
        assert result.plan.reason == "robots_disallowed", path
        assert result.body is None
        assert SSRF_WARNING in result.warnings
    assert not [p for p in site.paths() if p.startswith("/private")]

    # SSRF: a public page redirects to a loopback address.
    with running_site() as private:
        private.routes["/secret"] = page("secret")
        site.routes["/hop"] = Reply(status=302, headers=(("Location", private.url("/secret")),))
        start = f"http://public.test:{site.port}/hop"
        result = render(start, blocking_config(), SplitGuard(blocking_config()))
        assert result.plan.kind == "stop"
        assert result.plan.reason == "ssrf_blocked"
        assert result.body is None
        assert private.connections == 0


def test_robots_on_redirect_hops_when_the_proxy_sees_no_path(
    site: Site, monkeypatch: pytest.MonkeyPatch
) -> None:
    # As over https: the proxy can check only the address, so robots on a
    # redirect hop rests on the browser's request interception alone.
    from marauders_map import browser

    class Blind(browser.FilterProxy):
        def __init__(self, guard: Any, **limits: Any) -> None:
            super().__init__(guard, **limits)
            self._guard = type("AddressOnly", (), {"check": guard.admit, "admit": guard.admit})()

    monkeypatch.setattr(browser, "FilterProxy", Blind)
    site.routes["/robots.txt"] = Reply(
        "User-agent: *\nDisallow: /private\n", content_type="text/plain"
    )
    site.routes["/go"] = Reply(status=302, headers=(("Location", "/private/x"),))
    site.routes["/sub"] = Reply(status=302, headers=(("Location", "/private/sub"),))
    site.routes["/"] = spa("fetch('/sub');" + render_into_root(f"<p>{FILLER}</p>"))
    config = Config(ssrf="allow", per_host_delay=0.0)
    result = render(site.url("/go"), config)
    assert result.plan.kind == "stop" and result.plan.reason == "robots_disallowed"
    assert render(site.url("/"), config).plan.kind == "use_http"
    assert "/sub" in site.paths()
    assert [p for p in site.paths() if p.startswith("/private")] == []


def test_loopback_stays_behind_the_proxy_whatever_the_environment(
    site: Site, monkeypatch: pytest.MonkeyPatch
) -> None:
    # Playwright has a switch that lets Chromium connect to loopback directly.
    monkeypatch.setenv("PLAYWRIGHT_DISABLE_FORCED_CHROMIUM_PROXIED_LOOPBACK", "1")
    real = _native.Guard(local()._options())
    threads: set[int] = set()

    class Recording:
        user_agent = real.user_agent
        admit = real.admit
        turn = real.turn

        def check(self, url: str) -> dict[str, Any]:
            threads.add(threading.get_ident())
            return real.check(url)

    site.routes["/"] = page(f"<main>{FILLER}</main>")
    assert render(site.url("/"), local(), Recording()).plan.kind == "use_http"
    assert len(threads) == 2, "the render thread and a proxy thread both checked"


def test_browser_refuses_private_url_before_any_request(site: Site) -> None:
    result = render(site.url("/"), Config(per_host_delay=0.0))
    assert result.plan.kind == "stop" and result.plan.reason == "ssrf_blocked"
    assert site.connections == 0


def test_browser_blocks_every_request_path_to_private_address() -> None:
    with running_site() as public, running_site() as private, udp_sink() as (udp, datagrams):
        target = f"http://127.0.0.1:{private.port}"
        name = f"http://localhost:{private.port}"
        for site_ in (public, private):
            site_.routes["/dw.js"] = Reply(
                f"fetch('{target}/worker',{{mode:'no-cors'}});"
                "fetch('/redirect-worker',{mode:'no-cors'});"
                "new Worker('/nested.js')",
                content_type="text/javascript",
            )
        public.routes["/nested.js"] = Reply(
            f"fetch('{target}/nested',{{mode:'no-cors'}})", content_type="text/javascript"
        )
        public.routes["/sw.js"] = Reply(
            f"onconnect=()=>fetch('{target}/shared',{{mode:'no-cors'}})",
            content_type="text/javascript",
        )
        for path in ("/redirect-img", "/redirect-worker", "/redirect-frame", "/redirect-pre"):
            public.routes[path] = Reply(status=302, headers=(("Location", target + path),))
        public.routes["/popup-hop"] = Reply(
            status=302, headers=(("Location", target + "/popup-hop"),)
        )
        attack = f"""
        const T='{target}';
        const quiet = p => p.catch(()=>{{}});
        for (const u of [T+'/fetch', '{name}/fetch-name', T.replace('http:','https:')+'/tls'])
          quiet(fetch(u,{{mode:'no-cors'}}));
        const x=new XMLHttpRequest(); x.open('GET',T+'/xhr'); x.send();
        navigator.sendBeacon(T+'/beacon','x');
        new Image().src=T+'/img';
        for (const [tag,attr,u] of [['script','src',T+'/script'],['link','href',T+'/css'],
             ['iframe','src',T+'/frame'],['iframe','src','/redirect-frame'],
             ['img','src','/redirect-img'],['object','data',T+'/object']]) {{
          const e=document.createElement(tag); if(tag==='link') e.rel='stylesheet';
          e[attr]=u; document.body.appendChild(e); }}
        const p=document.createElement('link'); p.rel='prefetch'; p.href='/redirect-pre';
        document.head.appendChild(p);
        const pre=document.createElement('link'); pre.rel='preconnect'; pre.href=T;
        document.head.appendChild(pre);
        const s=document.createElement('script'); s.type='speculationrules';
        s.textContent=JSON.stringify({{prefetch:[{{source:'list',urls:[T+'/speculate']}}]}});
        document.head.appendChild(s);
        window.open(T+'/popup'); window.open('/popup-hop');
        try {{ new Worker('/dw.js'); }} catch(e) {{}}
        try {{ new SharedWorker('/sw.js'); }} catch(e) {{}}
        try {{ new WebSocket(T.replace('http','ws')+'/ws'); }} catch(e) {{}}
        try {{ new WebSocket(T.replace('http','wss')+'/wss'); }} catch(e) {{}}
        try {{ new EventSource(T+'/events'); }} catch(e) {{}}
        try {{ quiet(new WebTransport('https://127.0.0.1:{udp}/').ready); }} catch(e) {{}}
        try {{
          const pc=new RTCPeerConnection({{iceServers:[{{urls:'stun:127.0.0.1:{udp}'}},
            {{urls:'turn:127.0.0.1:{private.port}?transport=tcp',username:'a',credential:'b'}}]}});
          pc.createDataChannel('x'); pc.createOffer().then(o=>pc.setLocalDescription(o));
        }} catch(e) {{}}
        document.getElementById('root').innerHTML = `<p>{FILLER}</p>`;
        """
        public.routes["/"] = spa(attack)
        config = Config(
            ssrf="block", robots="ignore", per_host_delay=0.0, browser_wait_selector="#never"
        )
        from marauders_map import browser

        # A short wait cap: the page gets 3 s to try everything.
        with pytest.MonkeyPatch.context() as patch:
            patch.setattr(browser, "_WAIT_CAP_SECONDS", 3.0)
            result = render(f"http://public.test:{public.port}/", config, SplitGuard(config))

        assert result.plan.kind == "use_http", result.plan
        assert "/dw.js" in public.paths(), "the page's script ran"
        assert private.paths() == []
        assert private.connections == 0
        assert datagrams == []


def test_browser_applies_robots_to_subresources_workers_and_popups(site: Site) -> None:
    site.routes["/robots.txt"] = Reply(
        "User-agent: *\nDisallow: /private\n", content_type="text/plain"
    )
    site.routes["/dw.js"] = Reply("fetch('/private/worker')", content_type="text/javascript")
    site.routes["/sw.js"] = Reply(
        "onconnect=()=>fetch('/private/shared')", content_type="text/javascript"
    )
    site.routes["/hop"] = Reply(status=302, headers=(("Location", "/private/hop"),))
    site.routes["/"] = spa(
        "fetch('/private/fetch'); fetch('/hop'); new Image().src='/private/img';"
        "const f=document.createElement('iframe'); f.src='/private/frame';"
        "document.body.appendChild(f); window.open('/private/popup');"
        "new Worker('/dw.js'); new SharedWorker('/sw.js');" + render_into_root(f"<p>{FILLER}</p>")
    )
    result = render(site.url("/"), Config(ssrf="allow", per_host_delay=0.0))
    assert result.plan.kind == "use_http"
    assert "/dw.js" in site.paths()
    assert [p for p in site.paths() if p.startswith("/private")] == []
    assert any("blocked" in w for w in result.warnings)


@pytest.mark.parametrize("proxy_checks_methods", [True, False])
def test_browser_sends_only_get_and_head(
    site: Site, monkeypatch: pytest.MonkeyPatch, proxy_checks_methods: bool
) -> None:
    if not proxy_checks_methods:
        # Over https the proxy sees no method: interception alone must refuse.
        from marauders_map import _proxy

        monkeypatch.setattr(_proxy, "_METHODS", ("GET", "HEAD", "OPTIONS", "DELETE", "PUT"))
    site.routes["/"] = spa(
        "fetch('/api',{method:'POST',body:'x'}); navigator.sendBeacon('/beacon','x');"
        "fetch('/del',{method:'DELETE'}); fetch('/put',{method:'PUT'}); fetch('/ok');"
        + render_into_root(f"<p>{FILLER}</p>")
    )
    render(site.url("/"), local())
    assert "/ok" in site.paths()
    assert [m for m, _, _ in site.requests if m not in ("GET", "HEAD")] == []


def test_popups_are_closed_before_they_can_run(site: Site, monkeypatch: pytest.MonkeyPatch) -> None:
    from marauders_map import browser

    monkeypatch.setattr(browser, "_WAIT_CAP_SECONDS", 3.0)
    site.routes["/popup"] = page("<script>setTimeout(()=>fetch('/popup-ran'),500)</script>")
    site.routes["/"] = spa("window.open('/popup');" + render_into_root(f"<p>{FILLER}</p>"))
    config = local(browser_wait_selector="#never")
    assert render(site.url("/"), config).plan.kind == "use_http"
    assert "/popup-ran" not in site.paths()


def test_browser_uses_configured_user_agent_without_proxy_headers(site: Site) -> None:
    site.routes["/"] = page(f"<main>{FILLER}</main>")
    render(site.url("/"), local(user_agent="probe-agent/1.0"))
    _, _, headers = site.requests[0]
    assert headers["user-agent"] == "probe-agent/1.0"
    assert not [h for h in headers if h.startswith("proxy")]


def test_page_slots_limit(site: Site) -> None:
    for index in range(3):
        site.routes[f"/{index}"] = Reply(f"<main>{FILLER}</main>", delay=1.0)
    for pages, expected in ((1, 1), (2, 2)):
        site.max_active = 0
        config = local(browser_pages=pages, per_host_concurrency=8)
        results: list[str] = []

        def work(index: int, config: Config = config, results: list[str] = results) -> None:
            results.append(render(site.url(f"/{index}"), config).plan.kind)

        threads = [threading.Thread(target=work, args=(i,)) for i in range(3)]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join(60)
        assert results == ["use_http"] * 3
        assert site.max_active == expected


def test_browser_respects_per_host_delay(site: Site) -> None:
    site.routes["/"] = page(f"<main>{FILLER}</main>")
    from marauders_map.browser import BrowserSession

    with BrowserSession(local(per_host_delay=1.5)) as session:
        session.render(site.url("/"))
        started = time.monotonic()
        session.render(site.url("/"))
        assert time.monotonic() - started >= 1.2


def test_context_isolated_between_urls(site: Site) -> None:
    site.routes["/set"] = spa(
        "document.cookie='sid=one'; localStorage.setItem('k','one');"
        + render_into_root(f"<p>{FILLER}</p>")
    )
    site.routes["/get"] = spa(
        "const c=document.cookie||'none', l=localStorage.getItem('k')||'none';"
        "document.getElementById('root').innerHTML="
        f"`<p>cookie=${{c}} storage=${{l}}</p><p>{FILLER}</p>`;"
    )
    from marauders_map.browser import BrowserSession

    with BrowserSession(local()) as session:
        session.render(site.url("/set"))
        result = session.render(site.url("/get"))
    assert result.body is not None and "cookie=none storage=none" in result.body
    assert "sid=one" not in str([h.get("cookie") for _, _, h in site.requests])


def test_hung_page_times_out_and_session_recovers(
    site: Site, monkeypatch: pytest.MonkeyPatch
) -> None:
    from marauders_map import browser

    monkeypatch.setattr(browser, "_WAIT_CAP_SECONDS", 1.0)
    site.routes["/loop"] = spa("setTimeout(()=>{while(true){}},100);")
    site.routes["/ok"] = page(f"<main>{FILLER}</main>")
    with browser.BrowserSession(local(browser_timeout=5.0)) as session:
        started = time.monotonic()
        with pytest.raises(BrowserError):
            session.render(site.url("/loop"))
        assert time.monotonic() - started < 30
        assert session.render(site.url("/ok")).plan.kind == "use_http"


def test_browser_errors_never_carry_the_query_or_page_text(
    site: Site, caplog: pytest.LogCaptureFixture
) -> None:
    site.routes["/slow"] = Reply("PAGE-TEXT-SECRET", delay=5.0)
    with caplog.at_level(logging.DEBUG), pytest.raises(BrowserError) as caught:
        render(site.url("/slow?token=QUERY-SECRET"), local(browser_timeout=1.0))
    shown = f"{caught.value!r} {caught.value.__cause__!r} {caplog.text}"
    assert caught.value.__suppress_context__
    assert "QUERY-SECRET" not in shown and "PAGE-TEXT-SECRET" not in shown


def test_rendered_output_is_capped(site: Site) -> None:
    site.routes["/big"] = spa("document.getElementById('root').textContent='x'.repeat(200000);")
    with pytest.raises(FetchError, match="too large"):
        render(site.url("/big"), local(max_body_bytes=64 * 1024))


def test_non_html_navigation_is_skipped(site: Site) -> None:
    site.routes["/a.txt"] = Reply("plain", content_type="text/plain")
    site.routes["/a.bin"] = Reply("data", content_type="application/octet-stream")
    for path in ("/a.txt", "/a.bin"):
        result = render(site.url(path), local())
        assert result.plan.kind == "skip", path
        assert result.plan.kind == "skip" and result.plan.reason == "unsupported_content"
        assert result.body is None


class _RebindingGuard(SplitGuard):
    """Passes the first two checks of a URL, then answers as a private address."""

    def __init__(self, config: Config) -> None:
        super().__init__(config)
        self.calls = 0

    def check(self, url: str) -> dict[str, Any]:
        self.calls += 1
        answer = super().check(url)
        if self.calls > 2:
            stop = {"reason": "ssrf_blocked", "address": "10.0.0.1"}
            return {**answer, "stop": stop, "addresses": []}
        return answer


def test_an_address_refused_at_connect_time_is_a_stop(site: Site) -> None:
    # DNS rebinding between the check and the connection: the proxy decides
    # again with the addresses it will connect to.
    site.routes["/"] = page("never")
    guard = _RebindingGuard(blocking_config())
    result = render(f"http://public.test:{site.port}/", blocking_config(), guard)
    assert result.plan.kind == "stop" and result.plan.reason == "ssrf_blocked"
    assert result.body is None
    assert site.connections == 0


def test_browser_refuses_a_proxy_config() -> None:
    with pytest.raises(BrowserError, match="proxy"):
        render("http://example.invalid/", local(proxy="http://127.0.0.1:1"))


def test_filter_proxy_requires_its_credentials_and_refuses_plain_tunnels(site: Site) -> None:
    import base64
    import socket

    from marauders_map._proxy import FilterProxy

    guard = _native.Guard(local()._options())
    with FilterProxy(guard, max_bytes=1 << 20, connect_timeout=5, idle_timeout=5) as proxy:

        def talk(head: str, then: bytes = b"") -> bytes:
            with socket.create_connection(("127.0.0.1", proxy.port), timeout=5) as sock:
                sock.sendall(head.encode())
                got = sock.recv(4096)
                if then and b" 200 " in got:
                    sock.sendall(then)
                    got += sock.recv(4096)
                return got

        request = f"GET {site.url('/x')} HTTP/1.1\r\nHost: x\r\n"
        assert b" 407 " in talk(request + "\r\n")
        token = base64.b64encode(f"{proxy.username}:{proxy.password}".encode()).decode()
        auth = f"Proxy-Authorization: Basic {token}\r\n\r\n"
        assert b" 404 " in talk(request + auth)
        before = site.connections
        connect = f"CONNECT 127.0.0.1:{site.port} HTTP/1.1\r\n{auth}"
        reply = talk(connect, then=b"GET /tunnel HTTP/1.1\r\n\r\n")
        assert b"/tunnel" not in reply
        time.sleep(0.3)
        assert "/tunnel" not in site.paths()
        assert site.connections == before


def test_filter_proxy_relays_a_tls_tunnel_both_ways() -> None:
    import base64
    import socket

    from marauders_map._proxy import FilterProxy

    echo = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    echo.bind(("127.0.0.1", 0))
    echo.listen(1)

    def serve() -> None:
        conn, _ = echo.accept()
        with conn:
            while data := conn.recv(1024):
                conn.sendall(data)

    threading.Thread(target=serve, daemon=True).start()
    guard = _native.Guard(local()._options())
    with echo, FilterProxy(guard, max_bytes=64, connect_timeout=5, idle_timeout=5) as proxy:
        token = base64.b64encode(f"{proxy.username}:{proxy.password}".encode()).decode()
        with socket.create_connection(("127.0.0.1", proxy.port), timeout=5) as sock:
            head = f"CONNECT 127.0.0.1:{echo.getsockname()[1]} HTTP/1.1\r\n"
            sock.sendall(f"{head}Proxy-Authorization: Basic {token}\r\n\r\n".encode())
            assert b" 200 " in sock.recv(4096)
            # A TLS record header, then more data in both directions.
            for message in (b"\x16hello", b"again"):
                sock.sendall(message)
                assert sock.recv(1024) == message
            assert not proxy.overflowed
            sock.sendall(b"x" * 100)  # past the byte budget: the tunnel closes
            assert sock.recv(1024) == b""
            assert proxy.overflowed


_CHILD = """
import sys, time
from marauders_map import Config
from marauders_map.browser import BrowserSession
cfg = Config(ssrf="allow", robots="ignore", per_host_delay=0.0, browser_timeout=60.0)
with BrowserSession(cfg) as session:
    print("ready", flush=True)
    try:
        session.render(sys.argv[1])
    except KeyboardInterrupt:
        print("interrupted", flush=True)
"""


def _descendants(root: int) -> set[int]:
    command = ["ps", "-eo", "pid=,ppid="]
    listed = subprocess.run(command, capture_output=True, text=True, check=True)  # noqa: S603
    pairs = [(int(a), int(b)) for a, b in (line.split() for line in listed.stdout.splitlines())]
    found: set[int] = set()
    frontier = {root}
    while frontier:
        frontier = {pid for pid, parent in pairs if parent in frontier} - found
        found |= frontier
    return found


def _alive(pid: int) -> bool:
    command = ["ps", "-o", "stat=", "-p", str(pid)]
    state = subprocess.run(command, capture_output=True, text=True)  # noqa: S603
    return bool(state.stdout.strip()) and not state.stdout.startswith("Z")


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX signals")
def test_ctrl_c_interrupts_render_and_leaves_no_browser(site: Site) -> None:
    site.routes["/hang"] = Reply("x", delay=30.0)
    proc = subprocess.Popen(  # noqa: S603
        [sys.executable, "-c", _CHILD, site.url("/hang")],
        cwd=REPO_ROOT,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        start_new_session=True,
    )
    try:
        deadline = time.monotonic() + 30
        while "/hang" not in site.paths():
            assert time.monotonic() < deadline and proc.poll() is None
            time.sleep(0.05)
        browser_processes = _descendants(proc.pid)
        assert len(browser_processes) >= 2, "the driver and the browser are running"
        started = time.monotonic()
        os.killpg(os.getpgid(proc.pid), signal.SIGINT)
        out, err = proc.communicate(timeout=20)
        assert time.monotonic() - started < 15
        assert "interrupted" in out, err
        time.sleep(1.0)
        assert [pid for pid in browser_processes if _alive(pid)] == []
    finally:
        if proc.poll() is None:
            os.killpg(os.getpgid(proc.pid), signal.SIGKILL)
            proc.wait()


@pytest.mark.skipif(not hasattr(os, "fork"), reason="POSIX fork")
def test_browser_session_in_forked_child_raises(site: Site) -> None:
    site.routes["/"] = page(f"<main>{FILLER}</main>")
    from marauders_map.browser import BrowserSession

    with BrowserSession(local()) as session:
        session.render(site.url("/"))
        read, write = os.pipe()
        pid = os.fork()
        if pid == 0:
            outcome = b"no error"
            try:
                session.render(site.url("/"))
            except BrowserError:
                outcome = b"BrowserError"
            except BaseException as exc:  # reported to the parent
                outcome = type(exc).__name__.encode()
            try:
                session.close()
            finally:
                os.write(write, outcome)
                os._exit(0)
        os.close(write)
        ready, _, _ = select.select([read], [], [], 30)
        if not ready:
            os.kill(pid, signal.SIGKILL)
        outcome = os.read(read, 100) if ready else b"hung"
        os.close(read)
        os.waitpid(pid, 0)
        assert outcome == b"BrowserError"
        # The parent's browser still works.
        assert session.render(site.url("/")).plan.kind == "use_http"


# --- T4.10 ----------------------------------------------------------------


def _spa_site(site: Site, leaves: int) -> None:
    anchors = "".join(f'<a href="/p{i}">p{i}</a>' for i in range(leaves))
    site.routes["/"] = spa(render_into_root(f"<p>{FILLER}</p>{anchors}"))
    for i in range(leaves):
        site.routes[f"/p{i}"] = page(f"<main>leaf {i} {FILLER}</main>")


def test_crawl_discovers_links_from_rendered_spa(site: Site) -> None:
    _spa_site(site, 3)
    crawler = crawl([site.url("/")], local(), browser=True)
    items = list(crawler)
    results = {urlsplit(i.url).path: i for i in items if isinstance(i, FetchResult)}
    assert len(items) == len(results) == 4
    assert set(results) == {"/", "/p0", "/p1", "/p2"}
    assert all(r.plan.kind == "use_http" for r in results.values())
    assert results["/"].body is not None and 'href="/p0"' in results["/"].body
    assert_policy_warnings(results["/"])
    summary = crawler.summary
    assert summary is not None
    assert (summary.pages_ok, summary.pages_needs_browser, summary.errors) == (4, 0, 0)


def test_crawl_without_browser_yields_the_placeholder(site: Site) -> None:
    _spa_site(site, 3)
    items = list(crawl([site.url("/")], local()))
    assert [i.plan.kind for i in items if isinstance(i, FetchResult)] == ["needs_browser"]


def test_browser_fallback_respects_max_pages(site: Site) -> None:
    _spa_site(site, 10)
    items = list(crawl([site.url("/")], local(max_pages=3), browser=True))
    assert len(items) == 3
    assert len([p for p in set(site.paths()) if p.startswith("/p")]) == 2


def test_browser_fallback_respects_max_depth(site: Site) -> None:
    _spa_site(site, 3)
    items = list(crawl([site.url("/")], local(max_depth=0), browser=True))
    assert len(items) == 1


def test_crawl_stops_the_host_after_a_rendered_challenge(site: Site) -> None:
    site.routes["/a"] = spa(render_into_root('<div class="h-captcha">x</div>'))
    site.routes["/b"] = spa(render_into_root(f"<p>{FILLER}</p>"))
    config = local(per_host_concurrency=1, per_host_delay=1.0)
    crawler = crawl([site.url("/a"), site.url("/b")], config, browser=True)
    items = [i for i in crawler if isinstance(i, FetchResult)]
    assert [i.plan.kind for i in items] == ["stop", "stop"]
    assert [i.plan.reason for i in items if i.plan.kind == "stop"] == ["captcha", "captcha"]
    # "/b" got its plain HTTP request at most, never a browser one.
    assert site.paths().count("/b") <= 1
    summary = crawler.summary
    assert summary is not None and summary.pages_stopped == {"Captcha": 2}


def test_crawl_render_failure_is_an_error_item(site: Site) -> None:
    anchors = f'<a href="/ok">ok</a><p>{FILLER}</p>'
    site.routes["/"] = page(f'<main>{anchors}<a href="/big">b</a></main>')
    site.routes["/ok"] = page(f"<main>{FILLER}</main>")
    site.routes["/big"] = spa("document.getElementById('root').textContent='x'.repeat(200000);")
    crawler = crawl([site.url("/")], local(max_body_bytes=64 * 1024), browser=True)
    items = list(crawler)
    errors = [i for i in items if isinstance(i, CrawlError)]
    assert len(items) == 3 and [urlsplit(e.url).path for e in errors] == ["/big"]
    summary = crawler.summary
    assert summary is not None
    assert (summary.pages_ok, summary.errors, summary.pages_needs_browser) == (2, 1, 0)


def test_closing_the_crawl_closes_its_browser(site: Site) -> None:
    _spa_site(site, 2)
    with crawl([site.url("/")], local(), browser=True) as crawler:
        next(crawler)
        session = crawler._browser
        assert session is not None
    assert session.closed
