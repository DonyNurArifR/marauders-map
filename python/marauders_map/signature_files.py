"""Listing and clearing the signature store from Python (PLAN 4.14, 4.17.1).

The Rust store (`signatures.rs`) writes one JSON file per (schema, host), named
by the SHA-256 of the length-prefixed schema name and host. The CLI reads that
layout directly so that `signatures list` and `signatures clear` work without
loading a schema.

A file counts as the store's only when all of these hold: its name is a
64-character lowercase hex digest, it is a regular file (not a symlink), it is
at most 256 KiB, it parses as a version 1 store file, and the name equals the
digest of the schema and host it records. Anything else in the directory is
left alone, including files the user put there.
"""

from __future__ import annotations

import hashlib
import json
import os
import pathlib
import re
import stat
import struct
from dataclasses import dataclass
from typing import Any

from marauders_map.api import _default_signature_dir

MAX_FILE_BYTES = 256 * 1024
_FORMAT_VERSION = 1
_NAME = re.compile(r"^[0-9a-f]{64}\.json$")


@dataclass(frozen=True)
class StoredSignatures:
    """One signature file: the schema and host it holds, and how many fields it has."""

    path: pathlib.Path
    schema: str
    host: str
    fields: int


def default_directory() -> pathlib.Path:
    """The signature directory used when `Config.signature_dir` is not set."""
    return _default_signature_dir()


def digest(schema: str, host: str) -> str:
    """The file stem the Rust store gives (schema, host). Mirrors `digest_hex`."""
    hasher = hashlib.sha256()
    for part in (schema, host):
        raw = part.encode("utf-8")
        hasher.update(struct.pack("<Q", len(raw)))
        hasher.update(raw)
    return hasher.hexdigest()


def _check_directory(directory: pathlib.Path) -> bool:
    """Whether the directory exists. Refuses a symlink; a missing directory is empty."""
    try:
        mode = os.lstat(directory).st_mode
    except FileNotFoundError:
        return False
    if stat.S_ISLNK(mode):
        raise OSError(f"signature directory is a symbolic link: {directory}")
    if not stat.S_ISDIR(mode):
        raise NotADirectoryError(f"signature path is not a directory: {directory}")
    return True


def _owned(path: pathlib.Path) -> dict[str, Any] | None:
    """The parsed store file at `path` if it is the store's own, else None."""
    if not _NAME.match(path.name):
        return None
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_BINARY", 0)
    try:
        fd = os.open(path, flags)
    except OSError:
        return None
    with os.fdopen(fd, "rb") as handle:
        if not stat.S_ISREG(os.fstat(fd).st_mode):
            return None
        raw = handle.read(MAX_FILE_BYTES + 1)
    if len(raw) > MAX_FILE_BYTES:
        return None
    try:
        data = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, ValueError, RecursionError):
        return None
    if not isinstance(data, dict) or data.get("version") != _FORMAT_VERSION:
        return None
    schema, host, sigs = data.get("schema"), data.get("host"), data.get("signatures")
    if not isinstance(schema, str) or not isinstance(host, str) or not isinstance(sigs, dict):
        return None
    try:
        expected = digest(schema, host)
    except UnicodeEncodeError:
        return None  # a lone surrogate cannot be the name of anything the store wrote
    if expected != path.name[: -len(".json")]:
        return None
    return data


def list_signatures(directory: pathlib.Path) -> list[StoredSignatures]:
    """Every store file in `directory`, sorted by schema then host.

    Raises `OSError` when the directory is a symlink or is not a directory.
    """
    if not _check_directory(directory):
        return []
    found: list[StoredSignatures] = []
    for path in directory.iterdir():
        data = _owned(path)
        if data is None:
            continue
        found.append(
            StoredSignatures(
                path=path,
                schema=str(data["schema"]),
                host=str(data["host"]),
                fields=len(data["signatures"]),
            )
        )
    return sorted(found, key=lambda item: (item.schema, item.host, item.path.name))


def clear_signatures(
    directory: pathlib.Path, *, schema: str | None = None, host: str | None = None
) -> int:
    """Delete the store files in `directory` that match `schema` and `host`.

    Only files `list_signatures` would report are deleted; nothing else in the
    directory is touched and the directory itself stays. Returns the count.
    """
    removed = 0
    for item in list_signatures(directory):
        if schema is not None and item.schema != schema:
            continue
        if host is not None and item.host != host:
            continue
        os.unlink(item.path)
        removed += 1
    return removed


__all__ = [
    "MAX_FILE_BYTES",
    "StoredSignatures",
    "clear_signatures",
    "default_directory",
    "digest",
    "list_signatures",
]
