"""The `marauders` command line.

Needs the `cli` extra, which installs typer. typer is imported only when the
command runs, so without it `marauders` prints how to install and exits 1.

Exit codes: 0 every requested URL gave a usable result; 1 an
error (network, extraction, schema file, internal) or a `server_error` stop;
2 a usage error (bad flag, refused `--out`); 3 a site stopped a request with
no error. When several apply, 2 beats 1, 1 beats 3 and 3 beats 0. Ctrl-C exits
130 and leaves no partial `--out` file.

Page data is never written raw to the terminal: human output and error text
drop control and bidi characters, CSV cells are neutralised against formula
injection, and JSON output is always valid JSON.
"""

from __future__ import annotations

import contextlib
import csv
import dataclasses
import json
import logging
import math
import os
import pathlib
import re
import secrets
import sys
from collections.abc import Callable, Iterator, Sequence
from contextlib import contextmanager
from typing import IO, Any

from marauders_map import __version__, api, doctor, signature_files
from marauders_map.api import Config
from marauders_map.errors import ConfigError, MaraudersError
from marauders_map.schema import Schema
from marauders_map.types import CrawlError, CrawlSummary, Extracted, FetchResult, StopPlan

OK = 0
ERROR = 1
USAGE = 2
STOPPED = 3
INTERRUPTED = 130

# Higher rank wins when several results apply.
# Flag limits, the same as the core's. Values past them are usage errors.
_MAX_PAGES = 1_000_000
_MAX_DEPTH = 50
_MAX_DELAY = 60.0
_MIN_TIMEOUT = 1.0
_MAX_TIMEOUT = 300.0
_RANK = {OK: 0, STOPPED: 1, ERROR: 2, USAGE: 3}
_INSTALL = "marauders needs the cli extra; install it with: pip install 'marauders-scrape[cli]'"
_SCOPES = {"same-host": "same_host", "same-domain": "same_domain", "any": "any"}
_LOG_LEVELS = {
    "error": logging.ERROR,
    "warn": logging.WARNING,
    "info": logging.INFO,
    "debug": logging.DEBUG,
}
# Cell starts that spreadsheets read as formulas. Tab and CR too.
_CSV_TRIGGERS = ("=", "+", "-", "@", "\t", "\r", "\n")
_CSV_COLUMNS = (
    "url",
    "final_url",
    "status",
    "kind",
    "fetched_at",
    "from_cache",
    "body_bytes",
    "warnings",
    "plan.kind",
    "plan.reason",
    "plan.status",
    "plan.signal",
    "plan.provider",
    "plan.retry_after_secs",
    "plan.address",
    "plan.media_type",
)
# Bidirectional overrides and isolates can reorder what a terminal shows.
_BIDI = frozenset([*range(0x202A, 0x202F), *range(0x2066, 0x206A), 0x2028, 0x2029])
_USERINFO = re.compile(r"(://)\S*@")
_QUERY = re.compile(r"(://[^\s?#]*)\?[^\s#]*")


class _UsageError(Exception):
    """A bad flag or a refused option. Exit code 2."""


# ---------------------------------------------------------------- text safety


def terminal_text(value: str, *, newlines: bool = False, keep_whitespace: bool = False) -> str:
    """`value` with control and bidi characters written as escapes.

    `newlines=True` keeps line feeds, for multi-line text such as a main
    content dump. `keep_whitespace=True` keeps tabs, CRs and line feeds, for CSV
    cells, where the quoting handles them. Other control characters are escaped.
    """
    keep = {"\n"} if newlines else set()
    if keep_whitespace:
        keep |= {"\t", "\r", "\n"}
    out: list[str] = []
    for char in value:
        code = ord(char)
        if char in keep:
            out.append(char)
        elif code < 0x20 or 0x7F <= code <= 0x9F or code in _BIDI:
            out.append(f"\\x{code:02x}" if code < 0x100 else f"\\u{code:04x}")
        else:
            out.append(char)
    return "".join(out)


def redact(text: str) -> str:
    """Hide URL userinfo and query strings in text that goes to stderr or logs."""
    text = _USERINFO.sub(r"\1REDACTED@", text)
    return _QUERY.sub(r"\1?REDACTED", text)


def _json_safe(value: object) -> Any:
    """`value` with NaN and infinities as strings, so the output is strict JSON."""
    if isinstance(value, float):
        if math.isnan(value):
            return "NaN"
        if math.isinf(value):
            return "Infinity" if value > 0 else "-Infinity"
        return value
    if isinstance(value, dict):
        return {str(key): _json_safe(item) for key, item in value.items()}
    if isinstance(value, (list, tuple)):
        return [_json_safe(item) for item in value]
    if value is None or isinstance(value, (bool, int, str)):
        return value
    return str(value)


def json_line(value: object) -> str:
    """One line of strict, ASCII-only JSON. DEL is escaped too; it is never structural."""
    text = json.dumps(_json_safe(value), ensure_ascii=True, allow_nan=False, separators=(",", ":"))
    return text.replace("\x7f", "\\u007f")


def csv_cell(value: object) -> str:
    """A CSV cell: nested values as JSON, formula starts neutralised, controls escaped."""
    if value is None:
        text = ""
    elif isinstance(value, (list, dict, bool)):
        text = json_line(value)
    else:
        text = str(value)
    if text[:1] in _CSV_TRIGGERS or text.lstrip(" \n")[:1] in _CSV_TRIGGERS:
        text = "'" + text
    return terminal_text(text, keep_whitespace=True)


def _say(text: str, *, newlines: bool = False) -> None:
    print(terminal_text(text, newlines=newlines), file=sys.stdout)


def _say_fields(*parts: str) -> None:
    """A tab-separated line. Each part is escaped on its own; the tabs between stay real."""
    print("\t".join(terminal_text(part) for part in parts), file=sys.stdout)


def _silence_stdout() -> None:
    """Point stdout at the null device, so a closed pipe does not fail again at exit."""
    try:
        fd = os.open(os.devnull, os.O_WRONLY)
        os.dup2(fd, sys.stdout.fileno())
    except (AttributeError, OSError, ValueError):
        pass


def _stdio_for_terminal() -> None:
    """Unencodable characters in page data are shown escaped, not raised as errors."""
    for stream in (sys.stdout, sys.stderr):
        reconfigure = getattr(stream, "reconfigure", None)
        if reconfigure is None:
            continue
        with contextlib.suppress(OSError, ValueError):
            reconfigure(errors="backslashreplace")


def _note(text: str) -> None:
    """A message for stderr. Page data in it is escaped and URLs are redacted."""
    print(terminal_text(redact(text)), file=sys.stderr)


# ---------------------------------------------------------------- logging


@contextmanager
def _log_to_stderr() -> Iterator[None]:
    """Send `marauders_map` log records to stderr, at MARAUDERS_LOG (default warn)."""
    logger = logging.getLogger("marauders_map")
    raw = (os.environ.get("MARAUDERS_LOG") or "").strip().lower()
    handler = logging.StreamHandler(sys.stderr)
    handler.setFormatter(logging.Formatter("%(levelname)s %(name)s: %(message)s"))
    previous = logger.level
    logger.addHandler(handler)
    logger.setLevel(_LOG_LEVELS.get(raw, logging.WARNING))
    try:
        yield
    finally:
        logger.removeHandler(handler)
        logger.setLevel(previous)


# ---------------------------------------------------------------- results


def _result_code(result: FetchResult) -> int:
    """Exit code for one result. A `server_error` stop is an error; other stops are results."""
    plan = result.plan
    if isinstance(plan, StopPlan):
        return ERROR if plan.reason == "server_error" else STOPPED
    return OK


def _worst(*codes: int) -> int:
    return max(codes, key=lambda code: _RANK[code])


def _plan_record(plan: Any) -> dict[str, Any]:
    return {k: v for k, v in dataclasses.asdict(plan).items() if v is not None}


def _plan_text(plan: Any) -> str:
    record = _plan_record(plan)
    extras = "".join(f" {k}={v}" for k, v in record.items() if k != "kind")
    return f"{record['kind']}{extras}"


def _fetch_record(result: FetchResult, *, body: bool) -> dict[str, Any]:
    record: dict[str, Any] = {
        "url": result.url,
        "final_url": result.final_url,
        "status": result.status,
        "kind": result.kind,
        "plan": _plan_record(result.plan),
        "fetched_at": result.fetched_at.strftime("%Y-%m-%dT%H:%M:%SZ"),
        "from_cache": result.from_cache,
        "warnings": list(result.warnings),
        "body_bytes": None if result.body is None else len(result.body.encode("utf-8")),
    }
    if body:
        record["body"] = result.body
    return record


def _flat(record: dict[str, Any]) -> dict[str, object]:
    flat: dict[str, object] = {}
    for key, value in record.items():
        if key == "plan":
            flat.update({f"plan.{k}": v for k, v in value.items()})
        else:
            flat[key] = value
    return flat


def _summary_record(summary: CrawlSummary | None) -> dict[str, Any] | None:
    return None if summary is None else dataclasses.asdict(summary)


def _stop_note(result: FetchResult) -> None:
    plan = result.plan
    if isinstance(plan, StopPlan):
        _note(f"stopped by the site: {_plan_text(plan)}")


def _config(**options: Any) -> Config:
    try:
        return Config(**options)
    except ConfigError as exc:
        raise _UsageError(str(exc)) from exc


# ---------------------------------------------------------------- output sink


class _Sink:
    """Where a command writes: stdout, or a new file that appears only when complete.

    With `--out`, output goes to a temporary file in the target's directory. It is
    published with a hard link (so an existing name is never replaced) or, with
    `--force`, with a rename. An error or Ctrl-C removes the temporary file.
    """

    def __init__(self, out: pathlib.Path | None, force: bool) -> None:
        self._out = out
        self._force = force
        self._tmp: pathlib.Path | None = None
        self._handle: IO[str] | None = None
        if out is None:
            return
        if not force and os.path.lexists(out):
            raise _UsageError(f"{out} already exists; pass --force to replace it")
        tmp = out.parent / f".marauders-{secrets.token_hex(8)}.part"
        flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_BINARY", 0)
        fd = os.open(tmp, flags, 0o666)
        self._tmp = tmp
        self._handle = os.fdopen(fd, "w", encoding="utf-8", newline="")

    def write(self, text: str) -> None:
        if self._handle is None:
            sys.stdout.write(text)
        else:
            self._handle.write(text)

    def commit(self) -> None:
        if self._tmp is None or self._out is None or self._handle is None:
            sys.stdout.flush()
            return
        self._handle.close()
        try:
            if self._force:
                os.replace(self._tmp, self._out)
            else:
                _publish_new(self._tmp, self._out)
        finally:
            self._remove_tmp()

    def abort(self) -> None:
        if self._handle is not None:
            self._handle.close()
        self._remove_tmp()

    def _remove_tmp(self) -> None:
        if self._tmp is not None:
            with contextlib.suppress(FileNotFoundError):
                os.unlink(self._tmp)


def _publish_new(tmp: pathlib.Path, out: pathlib.Path) -> None:
    """Give `out` the content of `tmp` without replacing anything already there."""
    try:
        os.link(tmp, out)
    except FileExistsError as exc:
        raise FileExistsError(f"{out} appeared during the run; it was not overwritten") from exc
    except OSError:
        # The file system has no hard links. Check, then rename: a race is possible here.
        if os.path.lexists(out):
            raise FileExistsError(
                f"{out} appeared during the run; it was not overwritten"
            ) from None
        os.replace(tmp, out)


# ---------------------------------------------------------------- commands


def _check_limits(
    *, max_pages: int | None = None, max_depth: int | None = None, delay: float | None = None
) -> None:
    """Flag values the core would reject later, as usage errors before any request."""
    if max_pages is not None and not 1 <= max_pages <= _MAX_PAGES:
        raise _UsageError(f"--max-pages must be between 1 and {_MAX_PAGES}")
    if max_depth is not None and not 0 <= max_depth <= _MAX_DEPTH:
        raise _UsageError(f"--max-depth must be between 0 and {_MAX_DEPTH}")
    if delay is not None and not 0 <= delay <= _MAX_DELAY:
        raise _UsageError(f"--delay must be between 0 and {_MAX_DELAY:g} seconds")


def _cmd_fetch(
    *,
    url: str,
    json_out: bool,
    body: bool,
    browser: bool,
    no_robots: bool,
    ssrf_allow: bool,
    timeout: float | None,
    user_agent: str | None,
) -> int:
    if timeout is not None and not _MIN_TIMEOUT <= timeout <= _MAX_TIMEOUT:
        raise _UsageError(
            f"--timeout must be between {_MIN_TIMEOUT:g} and {_MAX_TIMEOUT:g} seconds"
        )
    options: dict[str, Any] = {}
    if timeout is not None:
        options["total_timeout"] = timeout
        options["connect_timeout"] = min(10.0, timeout)
    if user_agent is not None:
        options["user_agent"] = user_agent
    if no_robots:
        options["robots"] = "ignore"
    if ssrf_allow:
        options["ssrf"] = "allow"
    config = _config(**options)
    if no_robots:
        _note("warning: --no-robots turns off robots.txt checks for this run")
    if ssrf_allow:
        _note("warning: --ssrf-allow lets this run reach private, loopback and metadata addresses")
    result = api.fetch(url, config, browser=browser)
    if json_out:
        _say_raw(json_line(_fetch_record(result, body=body)))
    else:
        _say(f"url: {result.url}")
        _say(f"final url: {result.final_url}")
        _say(f"status: {result.status}")
        _say(f"kind: {result.kind}")
        _say(f"plan: {_plan_text(result.plan)}")
        for warning in result.warnings:
            _say(f"warning: {warning}")
        if body and result.body is not None:
            _say(result.body, newlines=True)
    if result.plan.kind == "needs_browser" and not browser:
        _note("note: the page needs a browser to render; rerun with --browser")
    return _result_code(result)


def _say_raw(text: str) -> None:
    """Structured output (JSON, CSV) is already escaped; it is written as it is."""
    sys.stdout.write(text + "\n")


def _cmd_extract(
    *,
    url: str,
    schema: pathlib.Path,
    json_out: bool,
    csv_out: bool,
    browser: bool,
    no_fallback: bool,
) -> int:
    if json_out and csv_out:
        raise _UsageError("choose one of --json or --csv")
    loaded = Schema.load(schema)
    config = _config(signatures=not no_fallback)
    result = api.fetch(url, config, browser=browser)
    if isinstance(result.plan, StopPlan):
        _stop_note(result)
        return _result_code(result)
    extracted = api.extract(result, loaded, config=config)
    if no_fallback and extracted.fallback_used:
        outcome = _without_fallback(extracted, set(loaded.required_fields))
        if isinstance(outcome, str):
            _note(f"error: {outcome}")
            return ERROR
        extracted = outcome
    if json_out:
        _say_raw(json_line(_extract_record(extracted)))
    elif csv_out:
        writer = csv.writer(sys.stdout, lineterminator="\n")
        writer.writerow([csv_cell(name) for name in extracted.fields])
        writer.writerow([csv_cell(value) for value in extracted.fields.values()])
    else:
        for name, value in extracted.fields.items():
            _say(f"{name}: {value if not isinstance(value, (list, dict)) else json_line(value)}")
        if extracted.missing_optional:
            _say(f"missing optional: {', '.join(extracted.missing_optional)}")
        if extracted.fallback_used:
            _say(f"fallback used: {', '.join(extracted.fallback_used)}")
    return OK


def _without_fallback(extracted: Extracted, required: set[str]) -> Extracted | str:
    """Treat fallback hits as not found: optional ones are missing, a required one fails."""
    refused = [name for name in extracted.fallback_used if name in required]
    if refused:
        names = ", ".join(refused)
        return f"required field(s) found only by the fallback: {names}; --no-fallback refuses them"
    return dataclasses.replace(
        extracted,
        fields={k: v for k, v in extracted.fields.items() if k not in extracted.fallback_used},
        missing_optional=[*extracted.missing_optional, *extracted.fallback_used],
        fallback_used=[],
    )


def _extract_record(extracted: Extracted) -> dict[str, Any]:
    return {
        "url": extracted.url,
        "source": extracted.source,
        "fields": extracted.fields,
        "missing_optional": extracted.missing_optional,
        "fallback_used": extracted.fallback_used,
    }


def _cmd_crawl(
    *,
    urls: list[str],
    max_pages: int | None,
    max_depth: int | None,
    scope: str,
    sitemaps: bool,
    browser: bool,
    json_out: bool,
    jsonl: bool,
    csv_out: bool,
    out: pathlib.Path | None,
    force: bool,
    delay: float | None,
) -> int:
    if sum((json_out, jsonl, csv_out)) > 1:
        raise _UsageError("choose one of --json, --jsonl or --csv")
    if scope not in _SCOPES:
        raise _UsageError("--scope must be same-host, same-domain or any")
    _check_limits(max_pages=max_pages, max_depth=max_depth, delay=delay)
    options: dict[str, Any] = {"follow_scope": _SCOPES[scope], "sitemaps": sitemaps}
    if max_pages is not None:
        options["max_pages"] = max_pages
    if max_depth is not None:
        options["max_depth"] = max_depth
    if delay is not None:
        options["per_host_delay"] = delay
    config = _config(**options)

    sink = _Sink(out, force)
    code = OK
    items: list[dict[str, Any]] = []
    summary: CrawlSummary | None = None
    try:
        if csv_out:
            writer = csv.writer(sink, lineterminator="\n")
            writer.writerow(list(_CSV_COLUMNS))
        with api.crawl(urls, config, browser=browser) as crawler:
            for item in crawler:
                if isinstance(item, CrawlError):
                    code = _worst(code, ERROR)
                    message = redact(str(item.error))
                    url = redact(item.url)
                    if jsonl or json_out:
                        record = {
                            "type": "error",
                            "url": url,
                            "error_class": type(item.error).__name__,
                            "error": message,
                        }
                        _emit_item(sink, record, jsonl=jsonl, collect=items)
                    else:
                        _note(f"error: {url}: {message}")
                    continue
                code = _worst(code, _result_code(item))
                record = {"type": "result", **_fetch_record(item, body=False)}
                if jsonl or json_out:
                    _emit_item(sink, record, jsonl=jsonl, collect=items)
                elif csv_out:
                    writer.writerow([csv_cell(_flat(record).get(c)) for c in _CSV_COLUMNS])
                else:
                    line = f"{item.status} {item.kind} {_plan_text(item.plan)} {item.final_url}"
                    sink.write(terminal_text(line) + "\n")
            summary = crawler.summary
        if jsonl:
            sink.write(json_line({"type": "summary", **(_summary_record(summary) or {})}) + "\n")
        elif json_out:
            payload = {"items": items, "summary": _summary_record(summary)}
            sink.write(json_line(payload) + "\n")
        sink.commit()
    except BaseException:
        sink.abort()
        raise
    if not (jsonl or json_out) and summary is not None:
        stopped = ", ".join(f"{k}={v}" for k, v in sorted(summary.pages_stopped.items()))
        _note(
            f"crawl: {summary.pages_ok} ok, {sum(summary.pages_stopped.values())} stopped"
            f"{' (' + stopped + ')' if stopped else ''}, {summary.pages_skipped} skipped, "
            f"{summary.pages_needs_browser} need a browser, {summary.errors} errors"
        )
        for warning in summary.sitemap_warnings:
            _note(f"warning: {warning}")
    return code


def _emit_item(
    sink: _Sink, record: dict[str, Any], *, jsonl: bool, collect: list[dict[str, Any]]
) -> None:
    if jsonl:
        sink.write(json_line(record) + "\n")
    else:
        collect.append(record)


def _cmd_main(*, url: str, browser: bool) -> int:
    result = api.fetch(url, _config(), browser=browser)
    if isinstance(result.plan, StopPlan):
        _stop_note(result)
        return _result_code(result)
    _say(api.main_content(result), newlines=True)
    return OK


def _cmd_doctor() -> int:
    return doctor.main()


def _cmd_version() -> int:
    _say(__version__)
    return OK


def _cmd_signatures(*, action: str, schema: str | None, host: str | None) -> int:
    if action not in ("list", "clear"):
        raise _UsageError("signatures takes list or clear")
    directory = signature_files.default_directory()
    if action == "clear":
        removed = signature_files.clear_signatures(directory, schema=schema, host=host)
        _say(f"removed {removed} signature file(s)")
        return OK
    found = [
        item
        for item in signature_files.list_signatures(directory)
        if (schema is None or item.schema == schema) and (host is None or item.host == host)
    ]
    if not found:
        _say("no signatures stored")
    for item in found:
        _say_fields(item.schema, item.host, f"{item.fields} field(s)")
    return OK


def _execute(command: Callable[..., int], /, **kwargs: Any) -> None:
    """Run a command body, turn expected failures into messages and an exit code."""
    try:
        code = command(**kwargs)
    except _UsageError as exc:
        _note(f"error: {exc}")
        code = USAGE
    except MaraudersError as exc:
        _note(f"error: {exc}")
        code = ERROR
    except BrokenPipeError:
        # The reader went away (`marauders... | head`). Nothing to report.
        _silence_stdout()
        code = ERROR
    except OSError as exc:
        _note(f"error: {exc}")
        code = ERROR
    except KeyboardInterrupt:
        _note("interrupted")
        code = INTERRUPTED
    if code:
        raise SystemExit(code)


def _build_app() -> Any:
    """The typer application. Raises ImportError when the cli extra is missing."""
    import typer

    app = typer.Typer(
        add_completion=False,
        no_args_is_help=True,
        pretty_exceptions_enable=False,
        help="Fetch, extract and crawl public web pages politely.",
    )

    def _print_version(value: bool) -> None:
        # Same output as `marauders version`. Eager, so it runs before any command.
        if value:
            _say(__version__)
            raise typer.Exit(OK)

    @app.callback()
    def root(
        version_flag: bool = typer.Option(
            False,
            "--version",
            callback=_print_version,
            is_eager=True,
            help="Print the version and exit.",
        ),
    ) -> None:
        """Fetch, extract and crawl public web pages politely."""

    @app.command()
    def fetch(
        url: str,
        json_out: bool = typer.Option(False, "--json", help="Print one JSON object."),
        body: bool = typer.Option(False, "--body", help="Include the body (JSON or text)."),
        browser: bool = typer.Option(False, "--browser", help="Render pages that need it."),
        no_robots: bool = typer.Option(False, "--no-robots", help="Ignore robots.txt. Warns."),
        ssrf_allow: bool = typer.Option(False, "--ssrf-allow", help="Allow private hosts. Warns."),
        timeout: float | None = typer.Option(None, "--timeout", help="Total seconds."),
        user_agent: str | None = typer.Option(None, "--user-agent", help="User agent string."),
    ) -> None:
        """Fetch one URL and report its kind, plan and status."""
        _execute(
            _cmd_fetch,
            url=url,
            json_out=json_out,
            body=body,
            browser=browser,
            no_robots=no_robots,
            ssrf_allow=ssrf_allow,
            timeout=timeout,
            user_agent=user_agent,
        )

    @app.command()
    def extract(
        url: str,
        schema: pathlib.Path = typer.Option(..., "--schema", help="A .json, .yaml or .yml file."),  # noqa: B008
        json_out: bool = typer.Option(False, "--json", help="Print one JSON object."),
        csv_out: bool = typer.Option(False, "--csv", help="Print a header and one row."),
        browser: bool = typer.Option(False, "--browser", help="Render pages that need it."),
        no_fallback: bool = typer.Option(False, "--no-fallback", help="Refuse fallback hits."),
    ) -> None:
        """Extract the fields of a schema from one page."""
        _execute(
            _cmd_extract,
            url=url,
            schema=schema,
            json_out=json_out,
            csv_out=csv_out,
            browser=browser,
            no_fallback=no_fallback,
        )

    @app.command()
    def crawl(
        urls: list[str] = typer.Argument(..., help="Seed URLs."),  # noqa: B008
        max_pages: int | None = typer.Option(None, "--max-pages"),
        max_depth: int | None = typer.Option(None, "--max-depth"),
        scope: str = typer.Option("same-host", "--scope", help="same-host, same-domain or any."),
        sitemaps: bool = typer.Option(False, "--sitemaps", help="Read sitemaps for links."),
        browser: bool = typer.Option(False, "--browser", help="Render pages that need it."),
        json_out: bool = typer.Option(False, "--json", help="One JSON object with items."),
        jsonl: bool = typer.Option(False, "--jsonl", help="One JSON object per line."),
        csv_out: bool = typer.Option(False, "--csv", help="Flattened result rows."),
        out: pathlib.Path | None = typer.Option(  # noqa: B008
            None, "--out", help="Write here; never overwrites."
        ),
        force: bool = typer.Option(False, "--force", help="Replace the --out file."),
        delay: float | None = typer.Option(None, "--delay", help="Seconds between hits per host."),
    ) -> None:
        """Crawl from one or more seed URLs."""
        _execute(
            _cmd_crawl,
            urls=urls,
            max_pages=max_pages,
            max_depth=max_depth,
            scope=scope,
            sitemaps=sitemaps,
            browser=browser,
            json_out=json_out,
            jsonl=jsonl,
            csv_out=csv_out,
            out=out,
            force=force,
            delay=delay,
        )

    @app.command("main")
    def main_content(
        url: str,
        browser: bool = typer.Option(False, "--browser", help="Render pages that need it."),
    ) -> None:
        """Print the main content of one page as text."""
        _execute(_cmd_main, url=url, browser=browser)

    @app.command("doctor")
    def doctor_check() -> None:
        """Check the browser and the data directory."""
        _execute(_cmd_doctor)

    @app.command()
    def signatures(
        action: str = typer.Argument(..., help="list or clear"),
        schema: str | None = typer.Option(None, "--schema", help="Only this schema name."),
        host: str | None = typer.Option(None, "--host", help="Only this host."),
    ) -> None:
        """List or clear the learned selector signatures."""
        _execute(_cmd_signatures, action=action, schema=schema, host=host)

    @app.command()
    def version() -> None:
        """Print the version."""
        _execute(_cmd_version)

    return app


def main(argv: Sequence[str] | None = None) -> int:
    """Entry point of the `marauders` command. Returns the exit code."""
    try:
        app = _build_app()
    except ImportError:
        _note(_INSTALL)
        return ERROR
    _stdio_for_terminal()
    code = OK
    try:
        with _log_to_stderr():
            app(
                args=None if argv is None else list(argv),
                prog_name="marauders",
                standalone_mode=True,
            )
    except SystemExit as exc:
        if exc.code is None:
            code = OK
        elif isinstance(exc.code, int):
            code = exc.code
        else:
            _note(str(exc.code))
            code = ERROR
    return _flush_stdout(code)


def _flush_stdout(code: int) -> int:
    """Flush buffered output inside the guarded path, so a closed pipe is seen here.

    Buffered text would otherwise be written at interpreter exit, where the
    error is printed as "Exception ignored" and the exit code is 120.
    """
    try:
        sys.stdout.flush()
    except BrokenPipeError:
        _silence_stdout()
        return ERROR
    except (AttributeError, OSError, ValueError):
        pass
    return code


if __name__ == "__main__":
    raise SystemExit(main())
