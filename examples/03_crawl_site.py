"""Crawl a small site: follow links within the same host, then read the summary.

Runs offline against a local server that this script starts itself.
"""

from __future__ import annotations

from local_site import LocalSite, Page
from marauders_map import Config, CrawlError, crawl

PAGE = "<p>" + "Compost feeds the soil. " * 12 + "</p>"

ROUTES = {
    "/": Page(body=f'<html><body>{PAGE}<a href="/a">a</a><a href="/b">b</a></body></html>'),
    "/a": Page(body=f'<html><body>{PAGE}<a href="/b">b</a></body></html>'),
    "/b": Page(body=f'<html><body>{PAGE}<a href="/c">c</a></body></html>'),
    "/c": Page(body=f"<html><body>{PAGE}</body></html>"),
}

if __name__ == "__main__":
    with LocalSite(ROUTES) as site:
        # per_host_delay=0 keeps the local demo fast; the default is 1 second per request.
        config = Config(ssrf="allow", robots="ignore", per_host_delay=0.0, max_depth=3)
        urls: list[str] = []
        with crawl([site.base + "/"], config=config) as pages:
            for item in pages:
                if isinstance(item, CrawlError):
                    print("error:", item.error)
                else:
                    urls.append(item.url[len(site.base) :] or "/")
        print("pages:", ", ".join(sorted(urls)))
        summary = pages.summary
        if summary is None:
            raise RuntimeError("the crawl did not finish")
        print(f"ok={summary.pages_ok} errors={summary.errors} skipped={summary.pages_skipped}")
