"""Type stubs for the Rust extension module `marauders_map._native`.

The functions take and return plain values only. `marauders_map.api` and
`marauders_map.types` build the public types from them. Option dicts use the
`Config` field names, with durations in float seconds.
"""

from collections.abc import Sequence
from typing import Any

def version() -> str:
    """Return the version of the native extension."""
    ...

def fetch(url: str, options: dict[str, object]) -> dict[str, Any]:
    """Fetch one URL with the GIL released.

    The result dict has keys: url, final_url, status, headers (list of
    (name, value) tuples), body (str or None), kind (SiteKind name), plan
    (dict with `kind`), fetched_at_micros (int, Unix microseconds, UTC),
    from_cache, warnings (list of str).

    Raises ConfigError for a bad option and FetchError for a request failure.
    A refusal is not raised: it is a plan of kind "stop".
    """
    ...

def check_request(url: str, options: dict[str, object]) -> dict[str, Any] | None:
    """Return the stop dict for `url`, or None when it may be requested.

    The GIL is released while robots.txt and DNS are checked.
    """
    ...

def classify(
    final_url: str, status: int, headers: Sequence[tuple[str, str]], body: str
) -> str:
    """Return the SiteKind name for a response body."""
    ...

def plan(
    final_url: str,
    status: int,
    headers: Sequence[tuple[str, str]],
    body: str,
    rendered: bool = False,
) -> dict[str, Any]:
    """Return the plan dict for a response body. `rendered` marks browser output."""
    ...

def extract_links(html: str, url: str, follow_nofollow: bool) -> list[str]:
    """Return the URLs a crawl would follow from `html`."""
    ...

class HostTurn:
    """A held host slot."""

    def answered(self) -> None: ...
    def release(self) -> None: ...

class HostHold:
    """A held host: nothing new is sent to it until `release`."""

    def release(self) -> None: ...

def try_hold_host(url: str) -> HostHold | None: ...
def host_held(url: str) -> bool: ...

class Guard:
    """SSRF and robots rules for one browser run.

    `check` and `admit` return a dict: `stop` (stop dict or None), `warnings`
    (list of str), `crawl_delay` (seconds or None) and `addresses` (the
    validated addresses to connect to; empty when `ssrf = allow`). `admit`
    skips robots. With `wait`, the robots request takes its host's turn, so
    call it only while holding nothing of that host. Raises FetchError for a bad or unresolvable URL.
    """

    def __init__(self, options: dict[str, object]) -> None: ...
    @property
    def user_agent(self) -> str: ...
    def check(self, url: str, wait: bool = False) -> dict[str, Any]: ...
    def admit(self, url: str) -> dict[str, Any]: ...
    def turn(self, url: str, crawl_delay: float | None) -> HostTurn: ...

class Schema:
    """A validated extraction schema. Built by the static methods only.

    Raises SchemaError (from marauders_map.errors) for an invalid schema.
    """

    @staticmethod
    def from_json(text: str) -> Schema:
        """Parse and validate a JSON schema text (at most 256 KiB)."""
        ...

    @staticmethod
    def from_file(path: str) -> Schema:
        """Read and validate a.json,.yaml or.yml schema file (at most 256 KiB)."""
        ...

    @property
    def name(self) -> str:
        """The schema name, which keys the signature store."""
        ...

    @property
    def required_fields(self) -> list[str]:
        """The names of the fields marked `required`, in schema order."""
        ...

def extract(
    html: str,
    url: str,
    schema: Schema,
    signature_dir: str | None = None,
) -> dict[str, Any]:
    """Extract the fields of `schema` from `html`, with the GIL released.

    The result dict has keys: url (str), fields_json (a JSON object text),
    missing_optional (list of str), source (ExtractSource name) and
    fallback_used (list of str). `signature_dir`, when given, enables the
    signature store in that directory; otherwise nothing is learned.

    Raises ConfigError for a bad html argument, FetchError for a bad URL,
    RequiredFieldMissing and ExtractionError from the core.
    """
    ...

def main_content(html: str) -> str:
    """Return the main content of `html` as plain text, with the GIL released."""
    ...

class CrawlStream:
    """A running crawl in the native layer. `api.CrawlIterator` wraps it.

    `poll` waits at most `wait` seconds (0 to 60) with the GIL released and returns
    `(state, payload)`: ("item", fetch-result dict), ("error", {url, error_class,
    message}), ("pending", None) or ("ended", None). Item payloads carry `depth`,
    the depth the URL was found at. A second thread polling at the same time
    raises MaraudersError. `enqueue`, `summary` and `close` do not wait for the
    lock with the GIL held. Raises ConfigError for a bad option, FetchError for a
    seed that is not a clean URL, and MaraudersError after a fork where the
    runtime is needed.
    """

    def __init__(self, seeds: list[str], options: dict[str, object]) -> None: ...
    def poll(self, wait: float) -> tuple[str, dict[str, Any] | None]: ...
    def enqueue(self, urls: list[str], depth: int) -> int: ...
    def in_scope(self, url: str) -> bool: ...
    def stop_host(
        self,
        url: str,
        reason: str,
        status: int | None = None,
        retry_after_secs: int | None = None,
    ) -> None: ...
    def host_stopped(self, url: str) -> dict[str, Any] | None: ...
    def summary(self) -> dict[str, Any] | None: ...
    def close(self) -> None: ...

def host_name(url: str) -> str: ...
def check_dom_nodes(html: str, url: str, max_dom_nodes: int) -> None: ...
