"""Fetch three pages and see which method each one needs.

Runs offline against a local server that this script starts itself.
"""

from __future__ import annotations

from local_site import LocalSite, Page
from marauders_map import Config, fetch

ARTICLE = "<h1>Garden notes</h1>" + "<p>Tomatoes like sun and steady water. " * 12 + "</p>"

ROUTES = {
    # Plain HTML with enough visible text: no browser needed.
    "/article": Page(body=f"<html><body>{ARTICLE}</body></html>"),
    # Next.js data embedded in the HTML: read from the JSON, no browser.
    "/data": Page(
        body=(
            '<html><body><script id="__NEXT_DATA__" type="application/json">'
            '{"props": {"pageProps": {"title": "Hello"}}}</script></body></html>'
        )
    ),
    # Empty mount point with several scripts: a client-rendered app.
    "/app": Page(
        body=(
            '<html><body><div id="root"></div>'
            '<script src="/a.js"></script><script src="/b.js"></script>'
            '<script src="/c.js"></script></body></html>'
        )
    ),
}

if __name__ == "__main__":
    # ssrf="allow" only because this server is on loopback; keep the default in real use.
    config = Config(ssrf="allow", robots="ignore")
    with LocalSite(ROUTES) as site:
        for path in ("/article", "/data", "/app"):
            result = fetch(site.base + path, config=config)
            print(
                f"{path:9} status={result.status} kind={result.kind} "
                f"plan={result.plan.kind} body_chars={len(result.body or '')}"
            )
