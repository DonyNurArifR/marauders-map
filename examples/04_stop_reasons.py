"""Sites that refuse or challenge access give a stop, not an exception, and no body.

Runs offline against a local server that this script starts itself.
"""

from __future__ import annotations

from local_site import LocalSite, Page
from marauders_map import Config, check_request, fetch

ROUTES = {
    "/forbidden": Page(body="<html><body>Access denied</body></html>", status=403),
    "/limited": Page(
        body="<html><body>Slow down</body></html>",
        status=429,
        headers={"Retry-After": "30"},
    ),
    "/challenge": Page(
        body="<html><body>Checking your browser</body></html>",
        status=403,
        headers={"cf-mitigated": "challenge"},
    ),
    "/login": Page(body='<html><body><form><input type="password" name="pw"></form></body></html>'),
}

if __name__ == "__main__":
    with LocalSite(ROUTES) as site:
        config = Config(ssrf="allow", robots="ignore")
        for path in ("/forbidden", "/limited", "/challenge", "/login"):
            result = fetch(site.base + path, config=config)
            print(
                f"{path:11} plan={result.plan.kind} reason={result.plan.reason} body={result.body}"
            )

        # With the default settings, loopback addresses are refused before any request.
        refused = check_request(site.base + "/", Config())
        print("default config, loopback:", refused.reason if refused else "allowed")
