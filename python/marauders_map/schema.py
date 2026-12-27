"""Extraction schemas (PLAN 4.12.4, 4.16).

A `Schema` is validated by the Rust core when it is created, so an invalid
schema fails at load time with `SchemaError`, never later during extraction.
"""

from __future__ import annotations

import json
import os
from collections.abc import Mapping

from marauders_map import _native
from marauders_map._native import Schema as _NativeSchema
from marauders_map.errors import SchemaError

_NATIVE_SCHEMA = _native.Schema


class Schema:
    """A validated extraction schema. Create one with `Schema.load`.

    `name` keys the signature store (PLAN 4.14). Instances are immutable.
    """

    __slots__ = ("_native",)

    _native: _NativeSchema

    def __init__(self, native: _NativeSchema) -> None:
        # Use `Schema.load`; this constructor only wraps an already-validated value.
        object.__setattr__(self, "_native", native)

    def __setattr__(self, name: str, value: object) -> None:
        raise AttributeError("Schema is immutable")

    @classmethod
    def load(cls, source: str | os.PathLike[str] | Mapping[str, object]) -> Schema:
        """Load a schema from a `.json`, `.yaml` or `.yml` file, or from a dict.

        A path is read as a file with its extension choosing the format. A dict
        has the same shape as the JSON file: `name` and `fields`, where each
        field is a mapping with exactly one of `css` or `json_path`, and `type`.

        Raises `SchemaError` for an unknown extension, an unreadable or oversize
        file (256 KiB), an unknown key, a bad selector or type, or a dict that
        is not JSON-serializable.
        """
        if isinstance(source, Mapping):
            try:
                text = json.dumps(source, allow_nan=False)
            except (TypeError, ValueError, RecursionError) as exc:
                # RecursionError: a dict nested too deeply to serialize (not a valid schema either).
                raise SchemaError("schema dict is not JSON-serializable") from exc
            return cls(_NATIVE_SCHEMA.from_json(text))
        if isinstance(source, (str, os.PathLike)):
            return cls(_NATIVE_SCHEMA.from_file(os.fspath(source)))
        raise SchemaError(f"schema must be a dict or a path, not {type(source).__name__}")

    @property
    def name(self) -> str:
        """The schema name."""
        return str(self._native.name)

    @property
    def required_fields(self) -> tuple[str, ...]:
        """The names of the fields marked `required`, in schema order."""
        return tuple(str(name) for name in self._native.required_fields)

    def __repr__(self) -> str:
        return f"Schema(name={self.name!r})"


__all__ = ["Schema"]
