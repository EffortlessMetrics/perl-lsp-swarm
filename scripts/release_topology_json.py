"""Admit an exact top-level release-topology schema before ordinary JSON decoding."""

from decimal import Decimal, InvalidOperation
import json
from typing import Any


class _ObjectPairs(list):
    """Keep object identity and duplicate fields during the admission pass."""


class _NumberToken(str):
    """Retain a JSON-owned numeric token without converting unrelated fields."""


def _reject_non_json_constant(value: str) -> Any:
    """Reject `NaN`/`Infinity` constants the default decoder would accept."""
    raise ValueError(f"release topology forbids non-JSON constant {value}")


def load_topology_json(raw: bytes | str, *, supported_versions=(1, 2)) -> dict[str, Any]:
    """Preserve ordinary decoded values and original evidence bytes after admission.

    Only the root schema field has this exact-number contract. JSON owns key
    escaping and nesting; unrelated fields retain the ordinary decoder behavior.
    """
    allowed = " or ".join(str(version) for version in supported_versions)
    admission_error = f"release topology schema must appear once and be exactly {allowed}"
    exact = json.loads(
        raw,
        parse_int=_NumberToken,
        parse_float=_NumberToken,
        parse_constant=_reject_non_json_constant,
        object_pairs_hook=_ObjectPairs,
    )
    if not isinstance(exact, _ObjectPairs):
        raise ValueError("release topology schema requires a JSON object")
    versions = [value for key, value in exact if key == "schema"]
    if len(versions) != 1 or type(versions[0]) is not _NumberToken:
        raise ValueError(admission_error)
    try:
        version = Decimal(versions[0])
    except InvalidOperation as error:
        raise ValueError("release topology schema has an unsupported numeric representation") from error
    if version not in supported_versions:
        raise ValueError(admission_error)
    return load_unique_json(raw) if version == 4 else json.loads(raw, parse_constant=_reject_non_json_constant)


def load_unique_json(raw: bytes | str, *, exact_numbers: bool = False) -> Any:
    """Reject repeated keys at every depth. Preserve numeric values exactly on request."""
    def object_unique(pairs):
        value = {}
        for key, item in pairs:
            if key in value:
                raise ValueError(f"duplicate JSON key: {key}")
            value[key] = item
        return value
    try:
        return json.loads(
            raw,
            object_pairs_hook=object_unique,
            parse_constant=_reject_non_json_constant,
            parse_int=Decimal if exact_numbers else int,
            parse_float=Decimal if exact_numbers else float,
        )
    except InvalidOperation as error:
        raise ValueError("invalid JSON number") from error
