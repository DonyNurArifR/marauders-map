"""Version checks for the release workflow. Run from the repository root.

`check [TAG]` requires Cargo.toml, Cargo.lock and CHANGELOG.md to agree on one
version. With TAG, a real release, the tag must be that version with a leading
`v`, LICENSE-MIT must exist, the CHANGELOG entry must be dated and README.md must
no longer say the package is not on PyPI.
`stamp N` rewrites the version to a development release, so that a dry run
never takes the file names of the real release on TestPyPI.
`published CKSUM` reads a crates.io index file on stdin and prints `yes` if this
version is there with that checksum, `no` if it is absent, and fails otherwise.
`url FILENAME` reads a PyPI release's JSON on stdin and prints that file's URL.

Standard library only, Python 3.10 or newer.
"""

from __future__ import annotations

import json
import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parents[1]
CRATES = ("marauders-core", "marauders-ffi", "marauders-py")
WORKSPACE = re.compile(r'(^\[workspace\.package\]\nversion = ")([^"]+)(")', re.M)
DEPENDENCY = re.compile(r'(^marauders-core = \{[^}\n]*version = ")([^"]+)(")', re.M)
LOCKED = re.compile(rf'(^name = "(?:{"|".join(CRATES)})"\nversion = ")([^"]+)(")', re.M)


def read(name: str) -> str:
    return (ROOT / name).read_text(encoding="utf-8")


def cargo_version() -> str:
    match = WORKSPACE.search(read("Cargo.toml"))
    if match is None:
        raise SystemExit("Cargo.toml has no [workspace.package] version")
    return match[2]


def python_version(version: str) -> str:
    """The form maturin gives the wheel: `0.1.0-dev.3` becomes `0.1.0.dev3`."""
    return version.replace("-dev.", ".dev")


def check(tag: str | None) -> None:
    version = cargo_version()
    found = [m[2] for m in DEPENDENCY.finditer(read("Cargo.toml"))]
    found += [m[2] for m in LOCKED.finditer(read("Cargo.lock"))]
    if found != [version] * (1 + len(CRATES)):
        raise SystemExit(f"Cargo.toml and Cargo.lock disagree with {version}: {found}")
    if tag is not None and tag != f"v{version}":
        raise SystemExit(f"tag {tag!r} does not match version {version}")
    if f"\n## [{version}]" not in read("CHANGELOG.md"):
        raise SystemExit(f"CHANGELOG.md has no entry for {version}")
    if tag is not None:
        check_ready(version)
    print(f"version={version}")
    print(f"python-version={python_version(version)}")


def check_ready(version: str) -> None:
    """What a real release needs and a dry run does not."""
    problems = []
    if not (ROOT / "LICENSE-MIT").is_file():
        problems.append("LICENSE-MIT is missing")
    dated = rf"^## \[{re.escape(version)}\] - \d{{4}}-\d{{2}}-\d{{2}}$"
    if re.search(dated, read("CHANGELOG.md"), re.M) is None:
        problems.append(f"the CHANGELOG.md entry for {version} has no date (YYYY-MM-DD)")
    if "not on pypi" in " ".join(read("README.md").lower().split()):
        problems.append("README.md still says the package is not on PyPI")
    if problems:
        raise SystemExit("not ready to release: " + "; ".join(problems))


def file_url(filename: str) -> None:
    for entry in json.load(sys.stdin)["urls"]:
        if entry["filename"] == filename:
            print(entry["url"])
            return
    raise SystemExit(f"the index does not list {filename}")


def stamp(number: str) -> None:
    if not number.isdecimal():
        raise SystemExit("the development number must be digits")
    version = f"{cargo_version()}-dev.{number}"
    for name, patterns in (("Cargo.toml", (WORKSPACE, DEPENDENCY)), ("Cargo.lock", (LOCKED,))):
        text = read(name)
        for pattern in patterns:
            text = pattern.sub(rf"\g<1>{version}\g<3>", text)
        (ROOT / name).write_bytes(text.encode())
    print(f"version={version}")
    print(f"python-version={python_version(version)}")


def published(checksum: str) -> None:
    version = cargo_version()
    for line in sys.stdin:
        entry = json.loads(line) if line.startswith("{") else {}
        if entry.get("vers") == version:
            if entry.get("cksum") != checksum:
                raise SystemExit(f"crates.io has a different {version}; release a new version")
            print("yes")
            return
    print("no")


def main(argv: list[str]) -> None:
    command, args = (argv[0], argv[1:]) if argv else ("", [])
    if command == "check" and len(args) <= 1:
        check(args[0] if args else None)
    elif command == "stamp" and len(args) == 1:
        stamp(args[0])
    elif command == "published" and len(args) == 1:
        published(args[0])
    elif command == "url" and len(args) == 1:
        file_url(args[0])
    else:
        raise SystemExit(
            "usage: release_version.py check [TAG] | stamp N | published CKSUM | url FILENAME"
        )


if __name__ == "__main__":
    main(sys.argv[1:])
