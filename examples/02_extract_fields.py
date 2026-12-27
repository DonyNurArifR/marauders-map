"""Pull typed fields out of a page with a schema, then handle a missing required field.

Runs offline against a local server that this script starts itself.
"""

from __future__ import annotations

from local_site import LocalSite, Page
from marauders_map import Config, RequiredFieldMissing, Schema, extract, fetch

SCHEMA = Schema.load(
    {
        "name": "product",
        "fields": {
            "title": {"css": "h1", "type": "str", "required": True},
            "price": {"css": ".price", "type": "float", "default": None},
            "tags": {"css": ".tag", "type": "list[str]"},
            "sku": {"css": ".sku", "type": "str"},
        },
    }
)

# Pages need enough visible text, or the core asks for a browser instead.
FILLER = "<p>" + "Heats quickly and cleans in the dishwasher. " * 6 + "</p>"

ROUTES = {
    "/p/1": Page(
        body=(
            "<html><body><h1> Blue kettle </h1>"
            '<span class="price">1,299.50</span>'
            '<span class="tag">kitchen</span><span class="tag">steel</span>'
            + FILLER
            + "</body></html>"
        )
    ),
    # No <h1>, so the required field cannot be found.
    "/p/2": Page(body=f'<html><body><span class="price">5.00</span>{FILLER}</body></html>'),
}

if __name__ == "__main__":
    config = Config(ssrf="allow", robots="ignore")
    with LocalSite(ROUTES) as site:
        result = fetch(site.base + "/p/1", config=config)
        data = extract(result, SCHEMA)
        print("fields:", dict(data.fields))
        print("missing_optional:", list(data.missing_optional))

        result = fetch(site.base + "/p/2", config=config)
        try:
            extract(result, SCHEMA)
        except RequiredFieldMissing as exc:
            print("required field missing:", exc)
