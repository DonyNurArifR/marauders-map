"""Browser adapter and crawl fallback, with real Chromium.

Every server is on loopback. Tests that are not about the SSRF guard set
`ssrf="allow"` and `robots="ignore"` and assert the warnings. The guard tests
use `SplitGuard`: the name `public.test` stands for a public host (pinned to
loopback), and everything else gets the real core rules.
"""

from __future__ import annotations

import contextlib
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
    ExtractionError,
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

    def check(self, url: str, wait: bool = False) -> dict[str, Any]:
        return self._public(url) or self.real.check(url, wait)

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


# --- -----------------------------------------------------------------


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

        def check(self, url: str, wait: bool = False) -> dict[str, Any]:
            threads.add(threading.get_ident())
            return real.check(url, wait)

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
    # Two hosts: renders of one host never overlap.
    urls = [f"http://{host}:{site.port}/{i}" for i, host in enumerate(("127.0.0.1", "localhost"))]
    both = threading.Barrier(2)

    def meet() -> None:
        with contextlib.suppress(threading.BrokenBarrierError):
            both.wait(20)

    for pages, expected in ((1, 1), (2, 2)):
        for index in range(2):
            # With two slots each reply waits for the other request.
            site.routes[f"/{index}"] = Reply(
                f"<main>{FILLER}</main>", delay=1.0, gate=meet if pages == 2 else None
            )
        site.max_active = 0
        config = local(browser_pages=pages, per_host_concurrency=8, read_idle_timeout=60.0)
        results: list[str] = []

        def work(index: int, config: Config = config, results: list[str] = results) -> None:
            results.append(render(urls[index], config).plan.kind)

        threads = [threading.Thread(target=work, args=(i,)) for i in range(2)]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join(60)
        assert results == ["use_http"] * 2
        assert site.max_active == expected


@pytest.mark.parametrize("slow_step", ["none", "start", "connect"])
@pytest.mark.parametrize("crawl_delay", [False, True])
def test_browser_respects_per_host_delay(
    site: Site, monkeypatch: pytest.MonkeyPatch, slow_step: str, crawl_delay: bool
) -> None:
    """The gap between requests as the server sees them, also when the first
    one is slow to leave: at browser start, or while connecting."""
    from marauders_map import browser

    if slow_step != "none":
        owner, name = (
            (browser._Worker, "start")
            if slow_step == "start"
            else (browser.FilterProxy, "_connect")
        )
        real = getattr(owner, name)
        calls: list[int] = []

        def slow(*args: Any) -> Any:
            calls.append(1)
            if len(calls) == 1:
                time.sleep(1.0)
            return real(*args)

        monkeypatch.setattr(owner, name, slow)
    site.routes["/"] = page(f"<main>{FILLER}</main>")
    config = local(per_host_delay=1.5)
    delay = 1.5
    if crawl_delay:
        site.routes["/robots.txt"] = Reply(
            "User-agent: *\nCrawl-delay: 2\n", content_type="text/plain"
        )
        config = local(per_host_delay=0.5, robots="respect")
        delay = 2.0
    with browser.BrowserSession(config) as session:
        session.render(site.url("/"))
        session.render(site.url("/"))
    # The delay is between request starts, so measure where they arrive. Timing
    # from the end of the first render depends on how long that render took.
    first, second = [t for t, r in zip(site.arrivals, site.requests, strict=True) if r[1] == "/"]
    assert second - first >= delay - 0.05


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

    def check(self, url: str, wait: bool = False) -> dict[str, Any]:
        self.calls += 1
        answer = super().check(url, wait)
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


# --- ----------------------------------------------------------------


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


# --- review round 1: sandbox ------------------------------------------------


def _recording_launch(monkeypatch: pytest.MonkeyPatch, *, sandbox_works: bool) -> list[bool]:
    from playwright.sync_api import BrowserType
    from playwright.sync_api import Error as PlaywrightError

    real = BrowserType.launch
    calls: list[bool] = []

    def launch(self: Any, *args: Any, **kwargs: Any) -> Any:
        calls.append(bool(kwargs.get("chromium_sandbox")))
        if kwargs.get("chromium_sandbox") and not sandbox_works:
            raise PlaywrightError("No usable sandbox!")
        return real(self, *args, **kwargs)

    monkeypatch.setattr(BrowserType, "launch", launch)
    return calls


def test_a_failed_sandbox_refuses_to_render(site: Site, monkeypatch: pytest.MonkeyPatch) -> None:
    site.routes["/"] = page(f"<main>{FILLER}</main>")
    monkeypatch.delenv("MARAUDERS_BROWSER_NO_SANDBOX", raising=False)
    for value in (None, "0", "true"):
        if value is not None:
            monkeypatch.setenv("MARAUDERS_BROWSER_NO_SANDBOX", value)
        with monkeypatch.context() as patch:
            calls = _recording_launch(patch, sandbox_works=False)
            with pytest.raises(BrowserError) as caught:
                render(site.url("/"), local())
        assert calls == [True], "no unsandboxed retry"
        message = str(caught.value)
        assert "sandbox" in message and "MARAUDERS_BROWSER_NO_SANDBOX=1" in message
        assert "kernel.apparmor_restrict_unprivileged_userns=0" in message
    assert site.paths() == []


def test_the_sandbox_is_off_only_on_request(site: Site, monkeypatch: pytest.MonkeyPatch) -> None:
    site.routes["/"] = page(f"<main>{FILLER}</main>")
    monkeypatch.delenv("MARAUDERS_BROWSER_NO_SANDBOX", raising=False)
    with monkeypatch.context() as patch:
        calls = _recording_launch(patch, sandbox_works=True)
        result = render(site.url("/"), local())
    assert calls == [True]
    assert not [w for w in result.warnings if "sandbox" in w]
    monkeypatch.setenv("MARAUDERS_BROWSER_NO_SANDBOX", "1")
    calls = _recording_launch(monkeypatch, sandbox_works=False)
    result = render(site.url("/"), local())
    assert calls == [False]
    assert any("sandbox" in w for w in result.warnings)


# --- review round 1: host stops ---------------------------------------------


def _wait_for(condition: Any) -> None:
    deadline = time.monotonic() + 20
    while not condition():
        assert time.monotonic() < deadline
        time.sleep(0.05)
    time.sleep(0.5)  # let the crawl act on the response


def test_crawl_does_not_render_a_host_the_core_has_stopped(site: Site) -> None:
    site.routes["/shell"] = spa(render_into_root(f"<p>{FILLER}</p>"))
    site.routes["/r"] = Reply("slow down", status=429)
    crawler = crawl(
        [site.url("/shell"), site.url("/r")], local(per_host_concurrency=1), browser=True
    )
    _wait_for(lambda: "/r" in site.paths())
    items = [i for i in crawler if isinstance(i, FetchResult)]
    assert [(i.plan.kind, getattr(i.plan, "reason", "")) for i in items] == [
        ("stop", "rate_limited")
    ] * 2
    assert site.paths().count("/shell") == 1, "only the plain HTTP request"
    summary = crawler.summary
    assert summary is not None and summary.pages_stopped == {"RateLimited": 2}
    assert summary.pages_needs_browser == 0


def test_a_rendered_navigation_never_reaches_a_stopped_host(site: Site) -> None:
    with running_site() as other:
        other.routes["/r"] = Reply("slow down", status=429)
        other.routes["/x"] = page("never")
        target = f"http://localhost:{other.port}"
        site.routes["/shell"] = spa(f"location = '{target}/x';")
        crawler = crawl(
            [site.url("/shell"), f"{target}/r"],
            local(follow_scope="any", per_host_concurrency=1),
            browser=True,
        )
        _wait_for(lambda: "/r" in other.paths())
        items = [i for i in crawler if isinstance(i, FetchResult)]
        assert all(i.plan.kind == "stop" for i in items), items
        assert "/x" not in other.paths()


def test_a_session_does_not_ask_a_stopped_host_again(site: Site) -> None:
    from marauders_map.browser import BrowserSession

    site.routes["/limited"] = Reply("no", status=429, headers=(("Retry-After", "60"),))
    site.routes["/other"] = page("never")
    with BrowserSession(local()) as session:
        first = session.render(site.url("/limited"))
        second = session.render(site.url("/limited"))
        third = session.render(site.url("/other"))
    for result in (first, second, third):
        assert result.plan.kind == "stop" and result.plan.reason == "rate_limited"
    assert site.paths() == ["/limited"]


@pytest.mark.parametrize(
    ("status", "reason", "headers"),
    [
        (429, "rate_limited", ()),
        (403, "forbidden", ()),
        (401, "login_wall", ()),
        (200, "challenge", (("cf-mitigated", "challenge"),)),
        (500, "server_error", ()),
        (502, "server_error", ()),
    ],
)
@pytest.mark.parametrize("in_worker", [False, True])
def test_a_refused_subresource_ends_requests_to_its_host(
    site: Site,
    status: int,
    reason: str,
    headers: tuple[tuple[str, str], ...],
    in_worker: bool,
) -> None:
    from marauders_map.browser import BrowserSession

    with running_site() as other:
        other.routes["/ok"] = Reply("ok", headers=(("Access-Control-Allow-Origin", "*"),))
        loop = (
            "(async()=>{for(let i=0;i<20;i++){try{await fetch(BASE+'/api/'+i)}catch(e){}}"
            f"try{{await fetch('http://localhost:{other.port}/ok')}}catch(e){{}}DONE}})()"
        ).replace("BASE", f"'{site.base}'")
        site.routes["/api/0"] = Reply("no", status=status, headers=headers)
        show = render_into_root(f"<p>{FILLER}</p>")
        if in_worker:
            site.routes["/w.js"] = Reply(
                loop.replace("DONE", "postMessage(1)"), content_type="text/javascript"
            )
            site.routes["/"] = spa("new Worker('/w.js').onmessage=()=>{" + show + "};")
        else:
            site.routes["/"] = spa(loop.replace("DONE", show))
        site.routes["/next"] = page("never")
        with BrowserSession(local(browser_wait_selector="#root p")) as session:
            result = session.render(site.url("/"))
            later = session.render(site.url("/next"))
        assert result.plan.kind == "use_http"
        assert [p for p in site.paths() if p.startswith("/api/")] == ["/api/0"]
        assert other.paths() == ["/ok"], "other hosts are not affected"
        assert later.plan.kind == "stop" and later.plan.reason == reason
        assert "/next" not in site.paths()


def test_crawl_stops_a_host_that_refused_a_subresource(site: Site) -> None:
    site.routes["/api"] = Reply("no", status=429)
    site.routes["/"] = spa(
        "fetch('/api').finally(()=>{"
        + render_into_root(f'<p>{FILLER}</p><a href="/next">n</a>')
        + "});"
    )
    site.routes["/next"] = page("never")
    items = [i for i in crawl([site.url("/")], local(), browser=True)]
    kinds = {urlsplit(i.url).path: i.plan.kind for i in items if isinstance(i, FetchResult)}
    assert kinds == {"/": "use_http", "/next": "stop"}
    assert "/next" not in site.paths()


# --- M4 review ---------------------------------------------------------------


def test_the_crawl_stops_a_host_as_soon_as_the_browser_sees_it_stop(site: Site) -> None:
    site.routes["/spa"] = spa("fetch('/forbidden')")
    site.routes["/forbidden"] = Reply("no", status=403)
    slow = [f"/slow{i}" for i in range(30)]
    for path in slow:
        site.routes[path] = page("slow")
    seeds = [site.url(p) for p in ["/spa", *slow]]
    config = local(per_host_delay=0.2, browser_wait_selector="#never")

    items = list(crawl(seeds, config, browser=True))

    paths = site.paths()
    after = paths[paths.index("/forbidden") + 1 :]
    # One request may already be on its way when the 403 arrives.
    assert len(after) <= 1, after
    assert len(items) == len(seeds)


def _redirecting_spa(site: Site) -> None:
    """A script navigation followed by two HTTP redirects: three in all."""
    site.routes["/"] = spa("location = '/r1';")
    site.routes["/r1"] = Reply("", status=302, headers=(("Location", "/r2"),))
    site.routes["/r2"] = Reply("", status=302, headers=(("Location", "/done"),))
    site.routes["/done"] = page("done")


def test_rendered_redirects_over_max_redirects_stop(site: Site) -> None:
    _redirecting_spa(site)
    result = render(site.url("/"), local(max_redirects=2))
    assert result.plan.kind == "stop" and result.plan.reason == "redirect_limit"
    assert result.body is None
    assert "/done" not in site.paths()


def test_rendered_redirects_within_max_redirects_are_followed(site: Site) -> None:
    _redirecting_spa(site)
    result = render(site.url("/"), local(max_redirects=3))
    assert result.plan.kind == "use_http"
    assert result.final_url == site.url("/done")


def test_a_rendered_page_over_max_dom_nodes_is_an_extraction_error(site: Site) -> None:
    site.routes["/"] = spa(
        "for (let i = 0; i < 200; i++) document.body.appendChild(document.createElement('p'));"
    )
    with pytest.raises(ExtractionError, match="limit is 50"):
        render(site.url("/"), local(max_dom_nodes=50))


def test_a_rendered_page_out_of_scope_queues_no_links(site: Site) -> None:
    with running_site() as other:
        other.routes["/out"] = page(f'<p>{FILLER}</p><a href="{site.url("/leak")}">back</a>')
        site.routes["/"] = spa(f"location = 'http://localhost:{other.port}/out';")
        site.routes["/leak"] = page("never")
        items = list(crawl([site.url("/")], local(), browser=True))
    assert [i.final_url for i in items if isinstance(i, FetchResult)] == [
        f"http://localhost:{other.port}/out"
    ]
    assert "/leak" not in site.paths()


# --- review round 1: size, proxy limits, worker sockets -----------------------


def test_an_oversize_dom_is_not_copied_out_of_the_browser(
    site: Site, monkeypatch: pytest.MonkeyPatch
) -> None:
    from playwright.sync_api import Locator

    real = Locator.inner_html
    copied: list[int] = []

    def inner_html(self: Any, **kwargs: Any) -> str:
        text = real(self, **kwargs)
        copied.append(len(text))
        return text

    monkeypatch.setattr(Locator, "inner_html", inner_html)
    site.routes["/big"] = spa(
        "document.getElementById('root').textContent='x'.repeat(2000000);"
        "Object.defineProperty(Element.prototype,'innerHTML',{get(){return ''}});"
    )
    with pytest.raises(FetchError, match="too large"):
        render(site.url("/big"), local(max_body_bytes=64 * 1024))
    assert max(copied, default=0) <= 64 * 1024


def _proxy_auth(proxy: Any) -> str:
    import base64

    token = base64.b64encode(f"{proxy.username}:{proxy.password}".encode()).decode()
    return f"Proxy-Authorization: Basic {token}\r\n\r\n"


def _ask(port: int, head: str) -> bytes:
    import socket

    with socket.create_connection(("127.0.0.1", port), timeout=5) as sock:
        sock.sendall(head.encode())
        return sock.recv(4096)


def test_proxy_budget_counts_only_authenticated_connections(
    site: Site, monkeypatch: pytest.MonkeyPatch
) -> None:
    from marauders_map import _proxy

    monkeypatch.setattr(_proxy, "_MAX_CONNECTIONS", 1)
    guard = _native.Guard(local()._options())
    request = f"GET {site.url('/x')} HTTP/1.1\r\nHost: x\r\n"
    with _proxy.FilterProxy(guard, max_bytes=1 << 20, connect_timeout=5, idle_timeout=5) as proxy:
        for _ in range(5):
            assert b" 407 " in _ask(proxy.port, request + "\r\n")
        assert b" 404 " in _ask(proxy.port, request + _proxy_auth(proxy))
        assert b" 404 " not in _ask(proxy.port, request + _proxy_auth(proxy))


def test_proxy_caps_concurrent_handlers(site: Site, monkeypatch: pytest.MonkeyPatch) -> None:
    import socket

    from marauders_map import _proxy

    monkeypatch.setattr(_proxy, "_MAX_HANDLERS", 2, raising=False)
    guard = _native.Guard(local()._options())
    request = f"GET {site.url('/x')} HTTP/1.1\r\nHost: x\r\n"
    with _proxy.FilterProxy(guard, max_bytes=1 << 20, connect_timeout=5, idle_timeout=30) as proxy:
        before = threading.active_count()
        silent = [socket.create_connection(("127.0.0.1", proxy.port)) for _ in range(6)]
        try:
            time.sleep(0.5)
            assert threading.active_count() - before <= 2
            with socket.create_connection(("127.0.0.1", proxy.port), timeout=1) as sock:
                sock.sendall((request + _proxy_auth(proxy)).encode())
                with pytest.raises(TimeoutError):
                    sock.recv(4096)
        finally:
            for sock in silent:
                sock.close()
        assert b" 404 " in _ask(proxy.port, request + _proxy_auth(proxy))


@pytest.mark.parametrize("scheme", ["ws", "wss"])
@pytest.mark.parametrize("kind", ["url", "blob", "data", "nested", "shared"])
def test_workers_cannot_open_websockets(site: Site, scheme: str, kind: str) -> None:
    with running_site() as target:
        socket_code = (
            f"try{{const w=new WebSocket('{scheme}://127.0.0.1:{target.port}/ws');"
            "w.onerror=w.onopen=()=>fetch(BASE+'/done')}catch(e){fetch(BASE+'/done')}"
        ).replace("BASE", f"'{site.base}'")
        worker = socket_code
        if kind == "shared":
            worker = f"onconnect=()=>{{{socket_code}}}"
        site.routes["/w.js"] = Reply(worker, content_type="text/javascript")
        site.routes["/outer.js"] = Reply("new Worker('/w.js')", content_type="text/javascript")
        start = {
            "url": "new Worker('/w.js');",
            "nested": "new Worker('/outer.js');",
            "shared": "new SharedWorker('/w.js');",
            "blob": f"new Worker(URL.createObjectURL(new Blob([{socket_code!r}])));",
            "data": f"new Worker('data:text/javascript,'+encodeURIComponent({socket_code!r}));",
        }[kind]
        site.routes["/"] = spa(start + render_into_root(f"<p>{FILLER}</p>"))
        from marauders_map import browser

        with pytest.MonkeyPatch.context() as patch:
            patch.setattr(browser, "_WAIT_CAP_SECONDS", 2.0)
            render(site.url("/"), local(browser_wait_selector="#never"))
        assert target.connections == 0


def test_a_compressed_document_still_renders(site: Site) -> None:
    import gzip

    raw = str(page(f"<main>{FILLER}<p>caf\u00e9</p></main>").body).encode()
    site.routes["/gz"] = Reply(
        gzip.compress(raw),
        content_type="text/html; charset=utf-8",
        headers=(("Content-Encoding", "gzip"),),
    )
    result = render(site.url("/gz"), local())
    assert result.body is not None and "caf\u00e9" in result.body


@pytest.mark.parametrize("framed", [False, True])
def test_a_dripping_document_cannot_hold_the_renderer(site: Site, framed: bool) -> None:
    import socket

    from marauders_map.browser import BrowserSession

    server = socket.create_server(("127.0.0.1", 0))
    stop = threading.Event()

    def drip(client: socket.socket) -> None:
        # The other end hangs up whenever it likes.
        with contextlib.suppress(OSError), client:
            path = client.recv(4096).split(b" ")[1]
            if path == b"/robots.txt":
                client.sendall(b"HTTP/1.1 404 x\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                return
            client.sendall(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n<p>")
            while not stop.wait(0.2):
                client.sendall(b"x")

    def accept() -> None:
        while not stop.is_set():
            try:
                client, _ = server.accept()
            except OSError:
                return
            threading.Thread(target=drip, args=(client,), daemon=True).start()

    threading.Thread(target=accept, daemon=True).start()
    try:
        started = time.monotonic()
        dripping = f"http://127.0.0.1:{server.getsockname()[1]}/"
        site.routes["/framed"] = spa(
            f"const f=document.createElement('iframe');f.src='{dripping}';document.body.append(f);"
            + render_into_root(f"<p>{FILLER}</p>")
        )
        site.routes["/after"] = page(f"<main>{FILLER}</main>")
        with BrowserSession(local(browser_timeout=2)) as session:
            if framed:
                assert session.render(site.url("/framed")).plan.kind == "use_http"
            else:
                with pytest.raises((BrowserError, FetchError)):
                    session.render(dripping)
            after = session.render(site.url("/after"))
        assert after.plan.kind == "use_http"
        assert time.monotonic() - started < 40
    finally:
        stop.set()
        server.close()


# --- review round 2: status codes the browser has no name for ----------------


def test_an_unknown_5xx_document_is_a_server_error_that_stops_the_host(site: Site) -> None:
    from marauders_map.browser import BrowserSession

    site.routes["/down"] = Reply("<p>origin error</p>", status=520)
    site.routes["/next"] = page("never")
    with BrowserSession(local(browser_timeout=5)) as session:
        result = session.render(site.url("/down"))
        later = session.render(site.url("/next"))
    assert result.status == 520
    for item in (result, later):
        assert item.plan.kind == "stop" and item.plan.reason == "server_error"
    assert site.paths() == ["/down"]


@pytest.mark.parametrize("status", [299, 520])
def test_an_unknown_status_on_a_script_does_not_hang_the_page(site: Site, status: int) -> None:
    site.routes["/s.js"] = Reply("", status=status, content_type="text/javascript")
    site.routes["/"] = Reply(
        '<!DOCTYPE html><div id="root"></div><script src="/s.js"></script>'
        f"<script>{render_into_root(f'<p>{FILLER}</p>')}</script>"
    )
    started = time.monotonic()
    result = render(site.url("/"), local(browser_timeout=5))
    assert result.plan.kind == "use_http"
    assert time.monotonic() - started < 9, "the script request was left paused"


def test_a_299_document_renders(site: Site) -> None:
    site.routes["/"] = Reply(page(f"<main>{FILLER}</main>").body, status=299)
    result = render(site.url("/"), local(browser_timeout=5))
    assert result.status == 299 and result.plan.kind == "use_http"


def test_a_response_the_browser_will_not_take_is_failed(
    site: Site, monkeypatch: pytest.MonkeyPatch
) -> None:
    from playwright.sync_api import CDPSession

    real = CDPSession.send

    def send(self: Any, method: str, params: Any = None) -> Any:
        if method == "Fetch.fulfillRequest":
            raise RuntimeError("rejected")
        return real(self, method, params)

    monkeypatch.setattr(CDPSession, "send", send)
    site.routes["/"] = page(f"<main>{FILLER}</main>")
    started = time.monotonic()
    with pytest.raises(BrowserError, match="ERR_FAILED"):
        render(site.url("/"), local(browser_timeout=8))
    assert time.monotonic() - started < 7


_LATE_LOGIN = (
    "setTimeout(()=>{"
    + render_into_root('<form><input type="password" name="p"></form>')
    + "},1500);"
)


def _arrival(site: Site, path: str) -> float:
    with site.lock:
        return site.arrivals[site.hits.index(path)]


@pytest.mark.parametrize("redirected", [False, True])
def test_nothing_is_sent_to_a_host_while_its_render_is_judged(site: Site, redirected: bool) -> None:
    host = "localhost" if redirected else "127.0.0.1"
    other = f"http://{host}:{site.port}/other"
    site.routes["/late"] = spa(_LATE_LOGIN)
    site.routes["/go"] = Reply(
        status=302, headers=(("Location", f"http://{host}:{site.port}/late"),)
    )
    site.routes["/other"] = page(f"<main>{FILLER}</main>")
    start = site.url("/go" if redirected else "/late")
    results: list[FetchResult] = []
    cfg = local(browser_wait_selector="input", per_host_concurrency=4)
    thread = threading.Thread(target=lambda: results.append(render(start, cfg)))
    thread.start()
    _wait_for(lambda: "/late" in site.paths())

    fetch(other, local(per_host_concurrency=4))
    thread.join(30)

    assert results[0].plan.kind == "stop"
    assert _arrival(site, "/other") - _arrival(site, "/late") >= 1.4


def test_a_render_that_fails_releases_its_host(site: Site) -> None:
    site.routes["/stuck"] = Reply("late", delay=3.0)
    site.routes["/other"] = page(f"<main>{FILLER}</main>")
    with pytest.raises(BrowserError):
        render(site.url("/stuck"), local(browser_timeout=1.0))
    started = time.monotonic()
    assert fetch(site.url("/other"), local()).status == 200
    assert time.monotonic() - started < 5


def _in_thread(url: str, config: Config, results: dict[str, FetchResult]) -> threading.Thread:
    thread = threading.Thread(target=lambda: results.__setitem__(url, render(url, config)))
    thread.start()
    return thread


def _on(host: str, site: Site, path: str) -> str:
    return f"http://{host}:{site.port}{path}"


def _moved(host: str, site: Site, path: str) -> Reply:
    return Reply(status=302, headers=(("Location", _on(host, site, path)),))


def test_a_redirect_to_a_held_host_waits_for_its_verdict(site: Site) -> None:
    site.routes["/late"] = spa(_LATE_LOGIN)
    site.routes["/go"] = _moved("localhost", site, "/target")
    site.routes["/target"] = page(f"<main>{FILLER}</main>")
    results: dict[str, FetchResult] = {}
    cfg = local(browser_wait_selector="input, main")
    held = _on("localhost", site, "/late")
    first = _in_thread(held, cfg, results)
    _wait_for(lambda: "/late" in site.paths())

    moved = render(site.url("/go"), cfg)
    first.join(30)

    assert results[held].plan.kind == "stop"
    assert moved.plan.kind == "use_http"
    assert moved.url == site.url("/go")
    assert moved.final_url == _on("localhost", site, "/target")
    assert _arrival(site, "/target") - _arrival(site, "/late") >= 1.4
    assert site.paths().count("/go") <= 2


def test_renders_that_redirect_to_each_other_do_not_deadlock(site: Site) -> None:
    body = f"<main>{FILLER}</main>"
    for here, there in (("127.0.0.1", "localhost"), ("localhost", "127.0.0.1")):
        key = here[0]
        site.routes[f"/{key}"] = Reply(
            status=302, headers=(("Location", _on(there, site, f"/to-{key}")),), delay=0.5
        )
        site.routes[f"/to-{key}"] = page(body)
    results: dict[str, FetchResult] = {}
    urls = [_on("127.0.0.1", site, "/1"), _on("localhost", site, "/l")]
    threads = [_in_thread(url, local(), results) for url in urls]
    for thread in threads:
        thread.join(30)
    assert [results[url].plan.kind for url in urls] == ["use_http"] * 2


def test_a_subresource_to_a_held_host_is_not_sent(
    site: Site, monkeypatch: pytest.MonkeyPatch
) -> None:
    from marauders_map import browser

    # The first render holds its host until the second one is over, however
    # long that takes.
    monkeypatch.setattr(browser, "_WAIT_CAP_SECONDS", 90.0)
    asked = threading.Event()
    site.routes["/gate"] = Reply("x", content_type="text/plain", gate=lambda: asked.wait(60))
    site.routes["/late"] = spa(
        "fetch('/gate').then(() => {"
        + render_into_root('<form><input type="password" name="p"></form>')
        + "});"
    )
    site.routes["/sub"] = Reply("x", content_type="text/plain")
    script = f"fetch('{_on('localhost', site, '/sub')}', {{mode: 'no-cors'}});"
    site.routes["/asks"] = spa(script + render_into_root(f"<main>{FILLER}</main>"))
    results: dict[str, FetchResult] = {}
    cfg = local(browser_wait_selector="input, main", read_idle_timeout=90.0)
    held = _on("localhost", site, "/late")
    first = _in_thread(held, cfg, results)
    _wait_for(lambda: "/gate" in site.paths())

    asking = render(site.url("/asks"), cfg)
    asked.set()
    first.join(30)

    assert asking.plan.kind == "use_http"
    assert "/sub" not in site.paths()


def test_renders_queued_on_one_host_leave_page_slots_to_others(
    site: Site, monkeypatch: pytest.MonkeyPatch
) -> None:
    from marauders_map import browser

    other_arrived, queued = threading.Event(), threading.Event()
    overlapped: list[bool] = []
    real = browser._Worker.attempt

    def attempt(worker: Any, url: str, *args: Any) -> Any:
        if url.endswith("/a2"):
            queued.set()
        return real(worker, url, *args)

    monkeypatch.setattr(browser._Worker, "attempt", attempt)
    body = f"<main>{FILLER}</main>"
    # The first render ends only once the other host has been asked, so no
    # clock decides the outcome: a queued render that kept a page slot would
    # leave this gate to time out.
    site.routes["/a1"] = Reply(body, gate=lambda: overlapped.append(other_arrived.wait(20)))
    site.routes["/a2"] = page(body)
    site.routes["/b"] = Reply(body, gate=other_arrived.set)
    results: dict[str, FetchResult] = {}
    cfg = local(browser_pages=2, read_idle_timeout=60.0)
    threads = [_in_thread(site.url("/a1"), cfg, results)]
    _wait_for(lambda: "/a1" in site.paths())
    threads.append(_in_thread(site.url("/a2"), cfg, results))
    assert queued.wait(30)
    time.sleep(0.5)  # the second render of the host is now waiting for it
    threads.append(_in_thread(_on("localhost", site, "/b"), cfg, results))
    for thread in threads:
        thread.join(60)
    assert overlapped == [True], "the other host waited for the first render"
    assert len(results) == 3


def test_a_host_deferred_by_retry_after_is_not_sent_to(site: Site) -> None:
    site.routes["/busy"] = Reply(status=503, headers=(("Retry-After", "60"),))
    assert fetch(site.url("/busy"), local()).plan.kind == "stop"
    sent = len(site.paths())

    for robots in ("ignore", "respect"):
        result = render(site.url("/page"), local(robots=robots))
        assert result.plan.kind == "stop" and result.plan.reason == "rate_limited"
    checked = _native.Guard(local(robots="respect")._options()).check(site.url("/page"))
    assert checked["stop"]["reason"] == "rate_limited"
    # The proxy's tunnel check, which does not read robots.txt.
    tunnel = _native.Guard(local()._options()).admit(site.url("/page"))
    assert tunnel["stop"]["reason"] == "rate_limited" and not tunnel["addresses"]
    assert len(site.paths()) == sent


def test_a_browser_stop_keeps_status_and_retry_after_in_the_crawl_gate(site: Site) -> None:
    site.routes["/"] = spa("fetch('/api');")
    site.routes["/api"] = Reply(status=503, headers=(("Retry-After", "30"),))
    cfg = local(browser_wait_selector="#never")
    with crawl([site.url("/")], cfg, browser=True) as crawler:
        list(crawler)
        stop = crawler._native.host_stopped(site.url("/"))
    assert stop is not None and stop["reason"] == "rate_limited"
    assert stop["retry_after_secs"] == 30


def test_a_browser_server_error_keeps_its_status_in_the_crawl_gate(site: Site) -> None:
    site.routes["/"] = spa("fetch('/api');")
    site.routes["/api"] = Reply(status=502)
    with crawl([site.url("/")], local(browser_wait_selector="#never"), browser=True) as crawler:
        list(crawler)
        stop = crawler._native.host_stopped(site.url("/"))
    assert stop is not None and stop["reason"] == "server_error"
    assert stop["status"] == 502


@pytest.mark.parametrize("case", ["robots", "ssrf", "401"])
def test_browser_and_http_report_the_same_kind_for_a_refusal(site: Site, case: str) -> None:
    options: dict[str, Any] = {}
    if case == "robots":
        site.routes["/robots.txt"] = Reply(
            "User-agent: *\nDisallow: /\n", content_type="text/plain"
        )
        options["robots"] = "respect"
    elif case == "ssrf":
        options["ssrf"] = "block"
    else:
        site.routes["/page"] = Reply(status=401)
    cfg = local(**options)
    over_http = fetch(site.url("/page"), cfg)
    rendered = render(site.url("/page"), cfg)
    assert over_http.plan.kind == rendered.plan.kind == "stop"
    assert (rendered.kind, rendered.plan.reason) == (over_http.kind, over_http.plan.reason)
