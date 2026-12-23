"""Release gate 4: the server accepts exactly what the published schemas accept.

The published side is judged by an independent validator (jsonschema, Draft
2020-12), the server side by calling a real server. The corpus is
``fixtures/schema_samples.json`` (hand-written valid and invalid arguments per
tool) plus mechanical mutations of every valid sample: each key dropped, an
unknown key added to every object, and every value swapped for null, a string,
an integer, a float, a boolean, a list and an object.

The differences below are by design and the only ones allowed:

- An explicit ``null`` on an optional field means omission, which the schema
  states by leaving the field out of ``required``.
- Clients send scalars as text or numbers, so the server coerces them
  (``_COERCED_SAMPLES`` and the number 1 for a boolean).
- A window frame needs at least one field, which the client schema subset has
  no keyword for.
"""

from __future__ import annotations

import copy
import json
from pathlib import Path
from typing import TYPE_CHECKING, Any

import pytest
from jsonschema import Draft202012Validator
from tool_surface import TOOL_NAMES

from ._server import Server, published
from .schema_subset_rules import walk

if TYPE_CHECKING:
    from collections.abc import Iterator

SAMPLES = json.loads(
    (Path(__file__).parent / "fixtures" / "schema_samples.json").read_text(encoding="utf-8")
)

# Invalid samples that the server reads as the scalar they spell.
_COERCED_SAMPLES: list[tuple[str, dict[str, Any]]] = [
    ("session_connect", {"enable_accessibility": "yes"}),
    ("window_place", {"window": {"id": "w"}, "frame": {"x": "1"}}),
]

_EMPTY_FRAME = "frame\n  Value error, frame needs at least one of x, y, width or height"

_REPLACEMENTS: tuple[object, ...] = (None, "s", 1, 1.5, True, [], {})

type Path_ = tuple[str | int, ...]


def _leaves(value: object, prefix: Path_ = ()) -> Iterator[Path_]:
    """The path of every value nested in ``value`` (not ``value`` itself)."""
    if isinstance(value, dict):
        for key, sub in value.items():
            yield (*prefix, key)
            yield from _leaves(sub, (*prefix, key))
    elif isinstance(value, list):
        for index, sub in enumerate(value):
            yield (*prefix, index)
            yield from _leaves(sub, (*prefix, index))


def _objects(value: object, prefix: Path_ = ()) -> Iterator[Path_]:
    """The path of every object in ``value``, itself included."""
    if isinstance(value, dict):
        yield prefix
        for key, sub in value.items():
            yield from _objects(sub, (*prefix, key))
    elif isinstance(value, list):
        for index, sub in enumerate(value):
            yield from _objects(sub, (*prefix, index))


def _at(value: Any, path: Path_) -> Any:
    for step in path:
        value = value[step]
    return value


def _mutations(sample: dict[str, Any], lax: set[tuple[str, str]]) -> Iterator[tuple[Any, bool]]:
    """Mutated copies of ``sample``, and whether the server may be laxer than the schema."""
    for key in sample:
        yield {k: v for k, v in sample.items() if k != key}, False
    for path in _objects(sample):
        mutated = copy.deepcopy(sample)
        _at(mutated, path)["bogus_key"] = 1
        yield mutated, False
    for path in _leaves(sample):
        for replacement in _REPLACEMENTS:
            mutated = copy.deepcopy(sample)
            _at(mutated, path[:-1])[path[-1]] = copy.deepcopy(replacement)
            yield mutated, (str(path[-1]), json.dumps(replacement)) in lax


def _lax_replacements(schema: dict[str, Any]) -> set[tuple[str, str]]:
    """(property, JSON value) pairs that the server accepts beyond the schema."""
    lax: set[tuple[str, str]] = set()
    for _pointer, node in walk(schema):
        for name, sub in node.get("properties", {}).items():
            if name not in node.get("required", []) and "default" not in sub:
                lax.add((name, "null"))
            if sub.get("type") == "boolean":
                lax.add((name, "1"))
    return lax


def _refusal(server: Server, tool: str, arguments: dict[str, Any]) -> str | None:
    """The argument error, or None when the arguments were accepted.

    Accepted calls end in "No session running." or, for the session tools, in
    their own error: the server's environment has no desktop.
    """
    failed, text = server.call(tool, arguments)
    refused = failed and ("validation error" in text or "Unknown argument" in text)
    return text if refused else None


@pytest.mark.qa("QA-SURF-015")
def test_server_and_published_schemas_accept_the_same_corpus() -> None:
    assert set(SAMPLES["valid"]) == set(TOOL_NAMES)
    checked = 0
    coerced: list[tuple[str, dict[str, Any]]] = []
    with Server() as server:
        for tool in published():
            name, schema = tool["name"], tool["inputSchema"]
            validator = Draft202012Validator(schema)
            for sample in SAMPLES["invalid"].get(name, []):
                assert not validator.is_valid(sample), (name, sample)
                if _refusal(server, name, sample) is None:
                    coerced.append((name, sample))
            lax = _lax_replacements(schema)
            for base in SAMPLES["valid"][name]:
                assert validator.is_valid(base), (name, base)
                assert _refusal(server, name, base) is None, (name, base)
                for sample, may_be_lax in _mutations(base, lax):
                    checked += 1
                    refusal = _refusal(server, name, sample)
                    if validator.is_valid(sample) == (refusal is None):
                        continue
                    if refusal is None:
                        assert may_be_lax, (name, sample)
                    else:
                        assert _EMPTY_FRAME in refusal, (name, sample, refusal)
    assert coerced == _COERCED_SAMPLES
    assert checked > 1_000
