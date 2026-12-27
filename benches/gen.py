"""Synthetic product pages for the benchmarks.

`write_corpus` writes `PAGE_COUNT` pages in the fixture layout that
`tests/server` serves: `<out>/p0000/body.html` and `<out>/p0000/response.json`.
The output is a pure function of `SEED`, so two runs produce identical bytes.
The corpus is generated into a temporary directory and is never committed.

Every page has the same five product fields, each behind one CSS selector
(see `SELECTORS`). Page sizes are drawn between 20 KB and 200 KB.
"""

from __future__ import annotations

import hashlib
import json
import random
from pathlib import Path

SEED = 20261227
PAGE_COUNT = 1000
MIN_BYTES = 20 * 1024
MAX_BYTES = 200 * 1024
PAGE_BASE_URL = "https://shop.example.test/products/"

# Field name -> CSS selector. The image field reads the `src` attribute of the
# selected element, in both implementations.
SELECTORS: dict[str, str] = {
    "title": ".product-title",
    "price": ".price",
    "sku": ".sku",
    "rating": ".rating",
    "image": "img.product-image",
}

SCHEMA: dict[str, object] = {
    "name": "product",
    "fields": {
        "title": {"css": ".product-title", "type": "str", "required": True},
        "price": {"css": ".price", "type": "float", "default": None},
        "sku": {"css": ".sku", "type": "str"},
        "rating": {"css": ".rating", "type": "float", "default": None},
        "image": {"css": "img.product-image::attr(src)", "type": "url", "default": None},
    },
}

_WORDS = [
    "arrow",
    "bright",
    "cedar",
    "delta",
    "ember",
    "frame",
    "glow",
    "harbor",
    "island",
    "juniper",
    "kettle",
    "lantern",
    "meadow",
    "north",
    "orbit",
    "pillow",
    "quartz",
    "river",
    "signal",
    "timber",
    "umber",
    "velvet",
    "willow",
    "xenon",
    "yarn",
    "zephyr",
    "basalt",
    "copper",
    "dune",
    "fern",
    "granite",
    "hinge",
    "iris",
    "jasper",
    "kite",
    "lumen",
    "maple",
    "split",
]


def page_url(index: int) -> str:
    """The absolute URL the page is extracted as, for raw-HTML extraction."""
    return f"{PAGE_BASE_URL}{index:04d}"


def _sentence(rng: random.Random) -> str:
    words = [rng.choice(_WORDS) for _ in range(rng.randint(8, 18))]
    return " ".join(words).capitalize() + "."


def _page(index: int, rng: random.Random) -> str:
    """Build one page. Fields are drawn first so their values do not depend on the size."""
    title = f"Product {index:04d} {rng.choice(_WORDS)} {rng.choice(_WORDS)}"
    price = f"{rng.uniform(1.0, 999.0):.2f}"
    sku = f"SKU-{rng.randint(10**6, 10**7 - 1)}"
    rating = f"{rng.uniform(0.0, 5.0):.1f}"
    image = f"https://img.shop.example.test/{index:04d}/{rng.getrandbits(64):016x}.jpg"
    target = rng.randint(MIN_BYTES, MAX_BYTES)

    head = (
        '<!DOCTYPE html>\n<html lang="en">\n<head>\n<meta charset="utf-8">\n'
        f"<title>{title}</title>\n"
        '<meta name="viewport" content="width=device-width">\n</head>\n<body>\n'
        '<nav><ul><li><a href="/">Home</a></li><li><a href="/catalogue">Catalogue</a></li>'
        "</ul></nav>\n<main>\n"
        '<section class="product">\n'
        f'<h1 class="product-title">{title}</h1>\n'
        f'<img class="product-image" src="{image}" alt="{title}">\n'
        f'<span class="price">{price}</span>\n'
        f'<span class="sku">{sku}</span>\n'
        f'<span class="rating">{rating}</span>\n'
        '</section>\n<section class="description">\n'
    )
    tail = (
        "</section>\n</main>\n<footer><p>Synthetic benchmark page.</p></footer>\n</body>\n</html>\n"
    )

    parts = [head]
    size = len(head.encode("utf-8")) + len(tail.encode("utf-8"))
    while size < target:
        paragraph = f"<p>{' '.join(_sentence(rng) for _ in range(rng.randint(2, 6)))}</p>\n"
        parts.append(paragraph)
        size += len(paragraph.encode("utf-8"))
    parts.append(tail)
    return "".join(parts)


def write_corpus(out_dir: Path) -> str:
    """Write the corpus under `out_dir` and return its SHA-256 digest.

    The digest covers every `body.html` in index order, so the doc can state
    which corpus was measured.
    """
    rng = random.Random(SEED)  # noqa: S311 - a seeded fixture generator, not for secrets
    digest = hashlib.sha256()
    for index in range(PAGE_COUNT):
        folder = out_dir / f"p{index:04d}"
        folder.mkdir(parents=True, exist_ok=True)
        html = _page(index, rng)
        body = html.encode("utf-8")
        assert MIN_BYTES <= len(body) <= MAX_BYTES, len(body)
        (folder / "body.html").write_bytes(body)
        meta = {"status": 200, "content_type": "text/html; charset=utf-8"}
        (folder / "response.json").write_text(json.dumps(meta), encoding="utf-8")
        digest.update(body)
    return digest.hexdigest()


def load_pages(corpus_dir: Path) -> list[str]:
    """Read every page's HTML in index order."""
    return [
        (corpus_dir / f"p{index:04d}" / "body.html").read_text(encoding="utf-8")
        for index in range(PAGE_COUNT)
    ]
