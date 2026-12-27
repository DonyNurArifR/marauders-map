"""The `marauders` command line. Run in-process through `cli.main`."""

from __future__ import annotations

import csv
import io
import json
import math
import os
import pathlib
import socket
import sys
from collections.abc import Iterator
from typing import Any

import pytest
from _server_harness import ServerHandle, running_server
from marauders_map import Config, __version__, api, cli, signature_files
from marauders_map.schema import Schema

LOCAL_FLAGS = ["--ssrf-allow", "--no-robots"]
SCHEMA = {
    "name": "article",
    "fields": {
        "title": {"css": "h1", "type": "str"},
        "tags": {"css": "p", "type": "list[str]"},
    },
}


@pytest.fixture
def server() -> Iterator[ServerHandle]:
    with running_server() as handle:
        yield handle


@pytest.fixture
def local_config(monkeypatch: pytest.MonkeyPatch) -> None:
    """`crawl`, `extract` and `main` take no SSRF or robots flags.

    These tests point the server at loopback, so the CLI's Config is built
    with `ssrf="allow"` and `robots="ignore"`. Flags on `fetch` do the same.
    """

    def local(**options: Any) -> Config:
        return Config(**{"ssrf": "allow", "robots": "ignore", **options})

    monkeypatch.setattr(cli, "Config", local)


def run(argv: list[str], capsys: pytest.CaptureFixture[str]) -> tuple[int, str, str]:
    code = cli.main(argv)
    captured = capsys.readouterr()
    return code, captured.out, captured.err


def closed_port() -> int:
    """A loopback port with nothing listening on it."""
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def write_schema(tmp_path: pathlib.Path) -> pathlib.Path:
    path = tmp_path / "article.json"
    path.write_text(json.dumps(SCHEMA), encoding="utf-8")
    return path


def test_exit_code_0_on_success(server: ServerHandle, capsys: pytest.CaptureFixture[str]) -> None:
    code, out, _ = run(["fetch", f"{server.base}/f/static/", *LOCAL_FLAGS], capsys)
    assert code == 0
    assert "200" in out


def test_exit_code_3_on_challenge(server: ServerHandle, capsys: pytest.CaptureFixture[str]) -> None:
    code, out, _ = run(["fetch", f"{server.base}/f/challenge_header/", *LOCAL_FLAGS], capsys)
    assert code == 3
    assert "challenge" in out.lower()
    assert "Traceback" not in out


def test_exit_code_1_on_network_error(capsys: pytest.CaptureFixture[str]) -> None:
    url = f"http://127.0.0.1:{closed_port()}/"
    code, _, err = run(["fetch", url, *LOCAL_FLAGS], capsys)
    assert code == 1
    assert "error" in err.lower()
    assert "Traceback" not in err


def test_exit_code_2_on_bad_flag(server: ServerHandle, capsys: pytest.CaptureFixture[str]) -> None:
    url = f"{server.base}/f/static/"
    code, _, err = run(["fetch", url, "--timeout", "soon"], capsys)
    assert code == 2
    code, _, err = run(["fetch", url, "--no-such-flag"], capsys)
    assert code == 2
    assert "Traceback" not in err


def test_precedence_2_over_1_over_3(
    server: ServerHandle, local_config: None, capsys: pytest.CaptureFixture[str]
) -> None:
    challenge = f"{server.base}/f/challenge_header/"
    static = f"{server.base}/f/static/"
    dead = f"http://127.0.0.1:{closed_port()}/"
    # 3 alone: a stop with no error.
    code, _, _ = run(["crawl", challenge, "--delay", "0"], capsys)
    assert code == 3
    # 1 beats 3: one seed is refused by a site, another fails on the network.
    # The dead seed is on another port, so the crawl must allow any origin.
    code, _, _ = run(["crawl", static, challenge, dead, "--delay", "0", "--scope", "any"], capsys)
    assert code == 1
    # 2 beats 1 and 3: a bad flag wins over everything else in the same run.
    code, _, _ = run(
        ["crawl", challenge, dead, "--delay", "0", "--scope", "any", "--bogus"], capsys
    )
    assert code == 2
    code, _, _ = run(["fetch", dead, "--bogus", *LOCAL_FLAGS], capsys)
    assert code == 2


def test_out_refuses_overwrite(
    server: ServerHandle,
    local_config: None,
    capsys: pytest.CaptureFixture[str],
    tmp_path: pathlib.Path,
) -> None:
    target = tmp_path / "out.jsonl"
    target.write_text("keep", encoding="utf-8")
    argv = ["crawl", f"{server.base}/f/static/", "--delay", "0", "--jsonl", "--out", str(target)]
    code, _, _ = run(argv, capsys)
    assert code == 2
    assert target.read_text(encoding="utf-8") == "keep"
    assert sorted(p.name for p in tmp_path.iterdir()) == ["out.jsonl"]
    code, _, _ = run([*argv, "--force"], capsys)
    assert code == 0
    assert target.read_text(encoding="utf-8") != "keep"
    assert sorted(p.name for p in tmp_path.iterdir()) == ["out.jsonl"]


def test_out_does_not_follow_a_symlink(
    server: ServerHandle,
    local_config: None,
    capsys: pytest.CaptureFixture[str],
    tmp_path: pathlib.Path,
) -> None:
    elsewhere = tmp_path / "elsewhere.txt"
    elsewhere.write_text("keep", encoding="utf-8")
    link = tmp_path / "link.jsonl"
    try:
        link.symlink_to(elsewhere)
    except OSError:
        pytest.skip("this platform cannot create symlinks here")
    argv = ["crawl", f"{server.base}/f/static/", "--delay", "0", "--jsonl", "--out", str(link)]
    code, _, _ = run(argv, capsys)
    assert code == 2
    assert elsewhere.read_text(encoding="utf-8") == "keep"
    code, _, _ = run([*argv, "--force"], capsys)
    assert code == 0
    assert elsewhere.read_text(encoding="utf-8") == "keep"
    assert not link.is_symlink()


def test_jsonl_summary_last_line(
    server: ServerHandle, local_config: None, capsys: pytest.CaptureFixture[str]
) -> None:
    seeds = [f"{server.base}/f/static/", f"{server.base}/f/challenge_header/"]
    code, out, _ = run(["crawl", *seeds, "--delay", "0", "--jsonl"], capsys)
    assert code == 3
    lines = out.splitlines()
    records = [json.loads(line) for line in lines]
    assert {r["type"] for r in records[:-1]} <= {"result", "error"}
    assert records[-1]["type"] == "summary"
    assert records[-1]["pages_ok"] == 1
    assert sum(1 for r in records if r["type"] == "result") == 2


def test_csv_flattens_nested(
    server: ServerHandle,
    local_config: None,
    capsys: pytest.CaptureFixture[str],
    tmp_path: pathlib.Path,
) -> None:
    code, out, _ = run(
        ["extract", f"{server.base}/f/static/", "--schema", str(write_schema(tmp_path)), "--csv"],
        capsys,
    )
    assert code == 0
    header, row = list(csv.reader(io.StringIO(out)))
    values = dict(zip(header, row, strict=True))
    assert values["title"] == "Placeholder article"
    tags = json.loads(values["tags"])
    assert isinstance(tags, list) and tags

    code, out, _ = run(["crawl", f"{server.base}/f/static/", "--delay", "0", "--csv"], capsys)
    assert code == 0
    rows = list(csv.DictReader(io.StringIO(out)))
    assert len(rows) == 1
    assert rows[0]["plan.kind"] == "use_http"
    assert isinstance(json.loads(rows[0]["warnings"]), list)


def test_no_robots_flag_warns(server: ServerHandle, capsys: pytest.CaptureFixture[str]) -> None:
    url = f"{server.base}/f/static/"
    for _ in range(2):
        code, _, err = run(["fetch", url, "--no-robots", "--ssrf-allow"], capsys)
        assert code == 0
        assert "warning" in err.lower()
        assert "robots" in err.lower()


def test_ssrf_allow_flag_warns(server: ServerHandle, capsys: pytest.CaptureFixture[str]) -> None:
    code, _, err = run(["fetch", f"{server.base}/f/static/", "--ssrf-allow", "--no-robots"], capsys)
    assert code == 0
    assert "warning" in err.lower()
    assert "ssrf" in err.lower()


def test_missing_typer_prints_install_hint(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    monkeypatch.setitem(sys.modules, "typer", None)
    code, out, err = run(["version"], capsys)
    assert code == 1
    assert "marauders-scrape[cli]" in err
    assert "Traceback" not in err and "Traceback" not in out


def test_version_prints_package_version(capsys: pytest.CaptureFixture[str]) -> None:
    code, out, _ = run(["version"], capsys)
    assert code == 0
    assert out.strip() == __version__


def test_version_flag_matches_version_command(capsys: pytest.CaptureFixture[str]) -> None:
    code_cmd, out_cmd, _ = run(["version"], capsys)
    code_flag, out_flag, err_flag = run(["--version"], capsys)
    assert code_flag == 0 == code_cmd
    assert out_flag == out_cmd == f"{__version__}\n"
    assert err_flag == ""


def test_version_flag_is_eager(capsys: pytest.CaptureFixture[str]) -> None:
    # The flag prints and exits before the command after it runs.
    code, out, _ = run(["--version", "doctor"], capsys)
    assert code == 0
    assert out.strip() == __version__


def test_ctrl_c_exits_130(
    server: ServerHandle, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    def interrupted(**_: Any) -> Config:
        raise KeyboardInterrupt

    monkeypatch.setattr(cli, "Config", interrupted)
    code, _, err = run(["fetch", f"{server.base}/f/static/", *LOCAL_FLAGS], capsys)
    assert code == 130
    assert "Traceback" not in err


def test_doctor_exit_code_follows_the_browser_check(
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
    tmp_path_factory: pytest.TempPathFactory,
) -> None:
    monkeypatch.setenv("PLAYWRIGHT_BROWSERS_PATH", str(tmp_path_factory.mktemp("no-browsers")))
    code, out, _ = run(["doctor"], capsys)
    assert code == 1
    assert "browser" in out and "data directory" in out


def test_signatures_list_and_clear_only_remove_store_files(
    server: ServerHandle,
    local_config: None,
    capsys: pytest.CaptureFixture[str],
    tmp_path: pathlib.Path,
) -> None:
    fetched = api.fetch(f"{server.base}/f/static/", Config(ssrf="allow", robots="ignore"))
    schema = Schema.load(write_schema(tmp_path))
    api.extract(fetched, schema, config=Config(signatures=True))

    code, out, _ = run(["signatures", "list"], capsys)
    assert code == 0
    assert "article" in out and "127.0.0.1" in out

    store = signature_files.default_directory()
    foreign = store / "notes.json"
    foreign.write_text("not ours", encoding="utf-8")
    impostor = store / ("0" * 64 + ".json")
    impostor.write_text(
        json.dumps({"version": 1, "schema": "article", "host": "127.0.0.1", "signatures": {}}),
        encoding="utf-8",
    )

    code, out, _ = run(["signatures", "clear", "--schema", "article"], capsys)
    assert code == 0
    assert "removed 1" in out
    assert foreign.read_text(encoding="utf-8") == "not ours"
    assert impostor.exists()
    assert sorted(p.name for p in store.glob("*.json")) == sorted([foreign.name, impostor.name])


def test_terminal_text_drops_escape_sequences() -> None:
    cleaned = cli.terminal_text("ok\x1b[2J\x1b]0;title\x07 \u202egnp\r\nnext\tline")
    assert "\x1b" not in cleaned and "\x07" not in cleaned and "\r" not in cleaned
    assert "\u202e" not in cleaned
    assert "\n" not in cleaned
    assert "\t" not in cleaned


def test_terminal_text_keeps_newlines_when_asked() -> None:
    assert cli.terminal_text("a\n\x1bb", newlines=True) == "a\n\\x1bb"


def test_csv_cells_are_neutralised() -> None:
    for raw in ("=cmd", "+1", "-2", "@SUM(A1)", "\tx", "\rx"):
        assert cli.csv_cell(raw).startswith("'")
    assert cli.csv_cell("plain") == "plain"
    assert cli.csv_cell(["=x"]) == '["=x"]'


def test_json_output_is_valid_for_any_page_data() -> None:
    text = cli.json_line({"value": math.nan, "other": math.inf, "text": "\x1b[31m\ud83d"})
    assert "\n" not in text
    parsed = json.loads(text, parse_constant=_reject_constant)
    assert parsed["value"] == "NaN"
    assert parsed["other"] == "Infinity"


def _reject_constant(name: str) -> None:
    raise AssertionError(f"non-standard JSON constant {name}")


def test_crawl_human_output_and_summary_on_stderr(
    server: ServerHandle, local_config: None, capsys: pytest.CaptureFixture[str]
) -> None:
    dead = f"http://user:hunter2@127.0.0.1:{closed_port()}/?key=abc"
    seeds = [f"{server.base}/f/static/", dead]
    code, out, err = run(["crawl", *seeds, "--delay", "0", "--scope", "any"], capsys)
    assert code == 1
    assert "200" in out and "use_http" in out
    assert "error:" in err and "hunter2" not in err and "key=abc" not in err
    assert "crawl:" in err and "1 ok" in err


def test_crawl_json_is_one_object(
    server: ServerHandle, local_config: None, capsys: pytest.CaptureFixture[str]
) -> None:
    code, out, _ = run(["crawl", f"{server.base}/f/static/", "--delay", "0", "--json"], capsys)
    assert code == 0
    payload = json.loads(out)
    assert payload["items"][0]["type"] == "result"
    assert payload["summary"]["pages_ok"] == 1


def test_crawl_rejects_two_formats_and_bad_scope(
    server: ServerHandle, local_config: None, capsys: pytest.CaptureFixture[str]
) -> None:
    url = f"{server.base}/f/static/"
    assert run(["crawl", url, "--json", "--csv"], capsys)[0] == 2
    assert run(["crawl", url, "--scope", "galaxy"], capsys)[0] == 2
    assert run(["crawl", url, "--max-pages", "0"], capsys)[0] == 2


def test_crawl_out_publish_failure_leaves_nothing(
    server: ServerHandle,
    local_config: None,
    capsys: pytest.CaptureFixture[str],
    tmp_path: pathlib.Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    def appeared(src: str, dst: str) -> None:
        raise FileExistsError(dst)

    monkeypatch.setattr(cli.os, "link", appeared)
    target = tmp_path / "late.jsonl"
    code, _, err = run(
        ["crawl", f"{server.base}/f/static/", "--delay", "0", "--jsonl", "--out", str(target)],
        capsys,
    )
    assert code == 1
    assert "not overwritten" in err
    assert sorted(p.name for p in tmp_path.iterdir()) == []


def test_crawl_out_without_hard_links_renames(
    server: ServerHandle,
    local_config: None,
    capsys: pytest.CaptureFixture[str],
    tmp_path: pathlib.Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    def unsupported(src: str, dst: str) -> None:
        raise OSError("hard links are not supported here")

    monkeypatch.setattr(cli.os, "link", unsupported)
    target = tmp_path / "plain.jsonl"
    argv = ["crawl", f"{server.base}/f/static/", "--delay", "0", "--jsonl", "--out", str(target)]
    assert run(argv, capsys)[0] == 0
    assert target.read_text(encoding="utf-8").count("\n") >= 2
    assert sorted(p.name for p in tmp_path.iterdir()) == ["plain.jsonl"]


def test_extract_human_output_and_stop(
    server: ServerHandle,
    local_config: None,
    capsys: pytest.CaptureFixture[str],
    tmp_path: pathlib.Path,
) -> None:
    schema = str(write_schema(tmp_path))
    code, out, _ = run(["extract", f"{server.base}/f/static/", "--schema", schema], capsys)
    assert code == 0
    assert "title: Placeholder article" in out
    assert "missing optional" not in out

    code, _, err = run(
        ["extract", f"{server.base}/f/challenge_header/", "--schema", schema], capsys
    )
    assert code == 3
    assert "stopped by the site" in err


def test_extract_no_fallback_refuses_fallback_hits(
    server: ServerHandle,
    local_config: None,
    capsys: pytest.CaptureFixture[str],
    tmp_path: pathlib.Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    from marauders_map.types import Extracted

    def fallback_hit(result: object, schema: object, *, config: object) -> Extracted:
        return Extracted(
            url="http://127.0.0.1/",
            fields={"title": "x", "tags": ["a"]},
            missing_optional=[],
            source="Selector",
            fallback_used=["title"],
        )

    monkeypatch.setattr(api, "extract", fallback_hit)
    schema = str(write_schema(tmp_path))
    # An optional field found only by the fallback becomes missing; the page passes.
    code, out, _ = run(
        ["extract", f"{server.base}/f/static/", "--schema", schema, "--no-fallback", "--json"],
        capsys,
    )
    assert code == 0
    record = json.loads(out)
    assert record["missing_optional"] == ["title"]
    assert "title" not in record["fields"] and record["fields"] == {"tags": ["a"]}
    assert record["fallback_used"] == []

    # A required field found only by the fallback still fails the page.
    required = tmp_path / "required.json"
    spec = json.loads(json.dumps(SCHEMA))
    spec["fields"]["title"]["required"] = True
    required.write_text(json.dumps(spec), encoding="utf-8")
    code, _, err = run(
        ["extract", f"{server.base}/f/static/", "--schema", str(required), "--no-fallback"],
        capsys,
    )
    assert code == 1
    assert "--no-fallback" in err and "title" in err
    assert run(["extract", f"{server.base}/f/static/", "--schema", schema], capsys)[0] == 0


def test_extract_bad_schema_is_an_error(
    server: ServerHandle,
    local_config: None,
    capsys: pytest.CaptureFixture[str],
    tmp_path: pathlib.Path,
) -> None:
    broken = tmp_path / "broken.json"
    broken.write_text('{"name": "x", "fields": {"a": {"css": "h1"}}', encoding="utf-8")
    code, _, err = run(
        ["extract", f"{server.base}/f/static/", "--schema", str(broken), "--json"], capsys
    )
    assert code == 1
    assert "Traceback" not in err
    assert (
        run(
            ["extract", f"{server.base}/f/static/", "--json", "--csv", "--schema", str(broken)],
            capsys,
        )[0]
        == 2
    )


def test_fetch_json_with_body_and_browser_note(
    server: ServerHandle, capsys: pytest.CaptureFixture[str]
) -> None:
    code, out, _ = run(
        ["fetch", f"{server.base}/f/static/", "--json", "--body", *LOCAL_FLAGS], capsys
    )
    assert code == 0
    record = json.loads(out)
    assert record["plan"] == {"kind": "use_http"}
    assert record["body_bytes"] > 0 and "Placeholder article" in record["body"]

    code, _, err = run(["fetch", f"{server.base}/f/spa_shell/", *LOCAL_FLAGS], capsys)
    assert code == 0
    assert "needs a browser" in err


def test_main_prints_text_and_stops(
    server: ServerHandle, local_config: None, capsys: pytest.CaptureFixture[str]
) -> None:
    code, out, _ = run(["main", f"{server.base}/f/static/"], capsys)
    assert code == 0
    assert "Placeholder article" in out
    assert run(["main", f"{server.base}/f/challenge_header/"], capsys)[0] == 3


def test_signatures_empty_and_bad_action(capsys: pytest.CaptureFixture[str]) -> None:
    code, out, _ = run(["signatures", "list"], capsys)
    assert code == 0 and "no signatures stored" in out
    code, out, _ = run(["signatures", "clear"], capsys)
    assert code == 0 and "removed 0" in out
    assert run(["signatures", "nope"], capsys)[0] == 2


def test_signature_directory_symlink_is_refused(
    capsys: pytest.CaptureFixture[str], tmp_path: pathlib.Path
) -> None:
    real = tmp_path / "real"
    real.mkdir()
    store = signature_files.default_directory()
    store.parent.mkdir(parents=True)
    try:
        store.symlink_to(real, target_is_directory=True)
    except OSError:
        pytest.skip("this platform cannot create symlinks here")
    code, _, err = run(["signatures", "list"], capsys)
    assert code == 1
    assert "symbolic link" in err


def test_doctor_data_directory_checks(tmp_path: pathlib.Path) -> None:
    from marauders_map import doctor

    assert doctor.check_data_directory(tmp_path / "new" / "deeper")[0]
    blocker = tmp_path / "file.txt"
    blocker.write_text("x", encoding="utf-8")
    ok, message = doctor.check_data_directory(blocker / "child")
    assert not ok and "not a directory" in message


def test_redact_hides_userinfo_and_query() -> None:
    text = cli.redact("failed http://u:p@host.example/x?token=t1 and https://a.example/?k=v")
    assert "u:p" not in text and "t1" not in text and "k=v" not in text
    assert "host.example/x?REDACTED" in text


def test_stdout_that_cannot_encode_the_text_does_not_crash(tmp_path: pathlib.Path) -> None:
    import subprocess

    script = (
        "import sys\n"
        "from marauders_map import cli, signature_files\n"
        "d = signature_files.default_directory(); d.mkdir(parents=True)\n"
        "name = signature_files.digest('art\\u2192icle', '127.0.0.1') + '.json'\n"
        "import json; (d / name).write_text(json.dumps({'version': 1, 'schema': 'art\\u2192icle',\n"
        "  'host': '127.0.0.1', 'signatures': {}}), encoding='utf-8')\n"
        "sys.exit(cli.main(['signatures', 'list']))\n"
    )
    env = {
        "PATH": "",
        # Windows Python cannot start without it.
        "SYSTEMROOT": os.environ.get("SYSTEMROOT", ""),
        "PYTHONIOENCODING": "cp1252",
        "HOME": str(tmp_path),
        "USERPROFILE": str(tmp_path),
        "APPDATA": str(tmp_path / "AppData"),
        "XDG_DATA_HOME": str(tmp_path / "xdg"),
    }
    proc = subprocess.run(  # noqa: S603
        [sys.executable, "-c", script],
        capture_output=True,
        env=env,
        cwd=str(tmp_path),
        check=False,
    )
    assert proc.returncode == 0, proc.stderr
    assert b"Traceback" not in proc.stderr
    assert b"art" in proc.stdout


def test_signatures_list_escapes_fields_and_keeps_tabs(
    capsys: pytest.CaptureFixture[str],
) -> None:
    store = signature_files.default_directory()
    store.mkdir(parents=True)
    schema = "a\x1bb"
    name = signature_files.digest(schema, "h.example") + ".json"
    (store / name).write_text(
        json.dumps({"version": 1, "schema": schema, "host": "h.example", "signatures": {}}),
        encoding="utf-8",
    )
    code, out, _ = run(["signatures", "list"], capsys)
    assert code == 0
    assert "\x1b" not in out and "\\x1b" in out
    line = out.strip().splitlines()[0]
    assert line.count("\t") == 2 and line.split("\t")[1] == "h.example"


@pytest.mark.parametrize(
    "flags",
    [
        ["--timeout", "1e300"],
        ["--timeout", "nan"],
        ["--timeout", "0"],
        ["--timeout", "0.5"],
        ["--timeout", "301"],
    ],
)
def test_out_of_range_fetch_flags_exit_2(
    server: ServerHandle, capsys: pytest.CaptureFixture[str], flags: list[str]
) -> None:
    code, _, err = run(["fetch", f"{server.base}/f/static/", *LOCAL_FLAGS, *flags], capsys)
    assert code == 2
    assert "Traceback" not in err


@pytest.mark.parametrize(
    "flags",
    [
        ["--max-depth", "70000"],
        ["--max-pages", "99999999999999999999"],
        ["--max-pages", "2147483648"],
        ["--delay", "1e300"],
        ["--delay", "-1"],
        ["--delay", "61"],
        ["--max-depth", "51"],
        ["--max-pages", "1000001"],
    ],
)
def test_out_of_range_crawl_flags_exit_2(
    server: ServerHandle,
    local_config: None,
    capsys: pytest.CaptureFixture[str],
    flags: list[str],
) -> None:
    code, _, err = run(["crawl", f"{server.base}/f/static/", *flags], capsys)
    assert code == 2
    assert "Traceback" not in err


def test_signatures_list_survives_hostile_files(capsys: pytest.CaptureFixture[str]) -> None:
    store = signature_files.default_directory()
    store.mkdir(parents=True)
    deep = "[" * 100_000
    (store / ("1" * 64 + ".json")).write_text(deep, encoding="utf-8")
    surrogate = '{"version": 1, "schema": "\\ud800", "host": "h", "signatures": {}}'
    (store / ("2" * 64 + ".json")).write_text(surrogate, encoding="utf-8")
    code, out, err = run(["signatures", "list"], capsys)
    assert code == 0
    assert "Traceback" not in err
    assert "no signatures stored" in out


def test_broken_pipe_exits_without_traceback(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    class Closed:
        def write(self, text: str) -> int:
            raise BrokenPipeError

        def flush(self) -> None:
            raise BrokenPipeError

    monkeypatch.setattr(sys, "stdout", Closed())
    code = cli.main(["version"])
    err = capsys.readouterr().err
    assert code == 1
    assert err == ""


def test_csv_keeps_real_whitespace_and_escapes_other_controls() -> None:
    cell = cli.csv_cell("a\tb\nc\rd\x1be")
    assert "\t" in cell and "\n" in cell and "\r" in cell
    assert "\x1b" not in cell and "\\x1b" in cell
    assert cli.csv_cell("\tx").startswith("'\t")
    assert cli.csv_cell("\rx").startswith("'\r")
    assert cli.csv_cell("=1+1").startswith("'=")


def test_csv_formula_after_leading_newline_is_neutralised() -> None:
    assert cli.csv_cell("\n=1+1").startswith("'\n")
    assert cli.csv_cell(" \n=1").startswith("'")
    assert cli.csv_cell(" \n=1").endswith("=1")
    assert cli.csv_cell("\n").startswith("'")
    assert cli.csv_cell("plain\n=1") == "plain\n=1"


@pytest.mark.skipif(sys.platform == "win32", reason="uses a POSIX shell pipe")
def test_closed_pipe_exits_quietly(tmp_path: pathlib.Path) -> None:
    import subprocess

    env = {
        "PATH": os.environ.get("PATH", ""),
        "HOME": str(tmp_path),
        "XDG_DATA_HOME": str(tmp_path / "xdg"),
    }
    proc = subprocess.run(  # noqa: S603
        ["/bin/sh", "-c", f'"{sys.executable}" -m marauders_map.cli signatures list | true'],
        capture_output=True,
        env=env,
        cwd=str(tmp_path),
        check=False,
    )
    assert b"Exception ignored" not in proc.stderr
    assert b"Traceback" not in proc.stderr
    assert proc.returncode != 120
