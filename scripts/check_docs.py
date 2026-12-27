"""Check the public documentation: tier table, non-goals, and generic reference hygiene.

Run from the repository root: `python scripts/check_docs.py`. Exit 0 when every
check passes, 1 otherwise. CI runs it in the lint job.

Checks:
1. README.md has a "Support tiers" table with exactly the rows of EXPECTED_TIERS.
   A trailing footnote marker such as `[^1]` in a cell is ignored, and the README
   must define every footnote it uses.
2. README.md has a "Non-goals" section that contains every line of NON_GOALS.
3. README.md, CHANGELOG.md, docs/ and examples/ contain no identifiers of the form used for
   tasks, decisions or reviews (forms such as T1.2, D-1 and G64).
4. No Markdown file under those paths links into a private folder.
"""

from __future__ import annotations

import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parents[1]

EXPECTED_HEADER = ["Tier", "Site type", "Example", "v1 outcome"]

EXPECTED_TIERS: list[list[str]] = [
    [
        "1",
        "Static or server-rendered HTML",
        "A blog, a PHP catalogue, a WordPress article",
        "Extracted without a browser",
    ],
    [
        "1",
        "Public JSON data in HTML",
        "Next.js `__NEXT_DATA__`, Nuxt `__NUXT__`, SvelteKit data script",
        "Extracted from the embedded JSON",
    ],
    [
        "2",
        "Client-rendered SPA",
        "A React or Vue app whose HTML is an empty mount point",
        "Needs `browser=True` and the `browser` extra. Without them the result is "
        "`NeedsBrowser` with no body",
    ],
    [
        "3",
        "Bot challenge, CAPTCHA, rate-limit wall",
        "An interstitial challenge page, a CAPTCHA widget",
        "Detected; returns a stop with reason; body is not returned",
    ],
    [
        "4",
        "Login-gated, paid, or terms-prohibited content",
        "An account dashboard",
        "Out of scope; returns `LoginRequired` or `Forbidden`",
    ],
]

NON_GOALS = [
    "- Evasion aimed at specific anti-bot vendors, including fingerprint spoofing",
    "- Automated CAPTCHA solving, including third-party solving services",
    "- Login bypass, credential storage, or reading cookies from a user's browser profile",
    "- LLM-based extraction (a v2 plugin)",
    "- Bindings for any language other than Python (the C ABI is built, not bound)",
    "- Access to loopback, private, link-local or metadata addresses (blocked by default)",
    "- Proxy rotation or proxy services (users may pass one proxy URL)",
    "- JavaScript-heavy crawling without a browser (crawl discovers links from HTML only)",
    "- Async Python API (sync in v1)",
    "- Persistent crawl state across processes (resume is v2)",
    "- Form submission, POST and any other non-GET request (GET only over HTTP; "
    "browser rendering also sends HEAD and OPTIONS)",
    "- Custom CA bundles or trust-store selection (bundled webpki roots only)",
]

# Identifiers of the form used for tasks, decisions and reviews.
FORBIDDEN = [
    (re.compile(r"\bT\d+\.\d+[a-z]?\b"), "task identifier"),
    (re.compile(r"\bD-\d+\b"), "decision identifier"),
    (re.compile(r"\bG\d{2,3}\b"), "review identifier"),
]

# A link whose target points into a private folder.
PRIVATE_LINK = re.compile(r"\]\(([^)]*private[^)]*)\)")

FOOTNOTE_MARK = re.compile(r"\s*\[\^\d+\]$")

PUBLIC_DOCS = [
    ROOT / "README.md",
    ROOT / "CHANGELOG.md",
    *sorted((ROOT / "docs").rglob("*.md")),
    *sorted((ROOT / "examples").rglob("*.md")),
]
PUBLIC_SOURCES = [*PUBLIC_DOCS, *sorted((ROOT / "examples").rglob("*.py"))]


def _table_rows(text: str, heading: str) -> list[list[str]] | None:
    """Cells of the first Markdown table under `heading`, without the separator row."""
    match = re.search(rf"^## {re.escape(heading)}\n(.*?)(?=^## |\Z)", text, re.M | re.S)
    if match is None:
        return None
    rows: list[list[str]] = []
    for line in match.group(1).splitlines():
        if not line.startswith("|"):
            if rows:
                break
            continue
        if re.fullmatch(r"\|[\s:|-]+\|", line.strip()):
            continue
        cells = [cell.strip() for cell in line.strip().strip("|").split("|")]
        rows.append([FOOTNOTE_MARK.sub("", cell) for cell in cells])
    return rows


def check_tiers(readme: str) -> list[str]:
    rows = _table_rows(readme, "Support tiers")
    if rows is None:
        return ["README.md has no 'Support tiers' section"]
    if not rows:
        return ["the 'Support tiers' section has no table"]
    errors: list[str] = []
    if rows[0] != EXPECTED_HEADER:
        errors.append(f"tier table header is {rows[0]!r}, expected {EXPECTED_HEADER!r}")
    body = rows[1:]
    if body != EXPECTED_TIERS:
        errors.append("tier table rows differ from the expected copy")
        for index, expected in enumerate(EXPECTED_TIERS):
            actual = body[index] if index < len(body) else None
            if actual != expected:
                errors.append(f"  row {index + 1}: expected {expected!r}, found {actual!r}")
    used = set(
        re.findall(
            r"\[\^(\d+)\]", "\n".join(line for line in readme.splitlines() if line.startswith("|"))
        )
    )
    defined = set(re.findall(r"^\[\^(\d+)\]:", readme, re.M))
    for number in sorted(used - defined):
        errors.append(f"footnote [^{number}] is used in the tier table but not defined")
    return errors


def check_non_goals(readme: str) -> list[str]:
    match = re.search(r"^## Non-goals\n(.*?)(?=^## |\Z)", readme, re.M | re.S)
    if match is None:
        return ["README.md has no 'Non-goals' section"]
    section_lines = {line.strip() for line in match.group(1).splitlines()}
    return [
        f"non-goal missing from README: {line}" for line in NON_GOALS if line not in section_lines
    ]


def check_identifiers(paths: list[pathlib.Path]) -> list[str]:
    errors: list[str] = []
    for path in paths:
        text = path.read_text(encoding="utf-8")
        for number, line in enumerate(text.splitlines(), start=1):
            for pattern, label in FORBIDDEN:
                if pattern.search(line):
                    rel = path.relative_to(ROOT).as_posix()
                    errors.append(f"{rel}:{number}: {label}: {line.strip()[:100]}")
    return errors


def check_links(paths: list[pathlib.Path]) -> list[str]:
    errors: list[str] = []
    for path in paths:
        text = path.read_text(encoding="utf-8")
        for target in PRIVATE_LINK.findall(text):
            errors.append(
                f"{path.relative_to(ROOT).as_posix()}: link into a private folder: {target}"
            )
    return errors


def main() -> int:
    readme = (ROOT / "README.md").read_text(encoding="utf-8")
    errors = check_tiers(readme) + check_non_goals(readme)
    errors += check_identifiers(PUBLIC_SOURCES)
    errors += check_links(PUBLIC_DOCS)
    if errors:
        for message in errors:
            print(message)
        print(f"check_docs: {len(errors)} problem(s)")
        return 1
    print("check_docs: tier table, non-goals and identifiers are OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
