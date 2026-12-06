"""Helpers for checking captured REST exchanges against the reference spec."""

from __future__ import annotations

import re
from collections.abc import Iterator
from typing import Any


def exchanges(value: Any) -> Iterator[dict[str, Any]]:
    """Find recorded request/response exchanges anywhere in a capture."""
    if isinstance(value, dict):
        if (
            isinstance(value.get("request"), dict)
            and isinstance(value.get("response"), dict)
            and "method" in value["request"]
            and "path" in value["request"]
            and "status" in value["response"]
        ):
            yield value
            return
        for child in value.values():
            yield from exchanges(child)
    elif isinstance(value, (list, tuple)):
        for child in value:
            yield from exchanges(child)


def spec_coverage(snapshot: dict[str, Any]) -> tuple[set[tuple[str, str]], set[tuple[str, str]]]:
    """Return covered and missing spec path-method pairs from captured exchanges.

    Literal path components take priority over parameterized ones, so a call to
    a named route cannot incorrectly count as coverage of a generic entity route.
    """
    paths = snapshot["rest_spec"]["paths"]
    expected = {(path, method.upper()) for path, methods in paths.items() for method in methods}
    patterns = []
    for path in paths:
        parts = re.split(r"(\{[^{}]+\})", path)
        pattern = "".join("[^/]+" if part.startswith("{") and part.endswith("}") else re.escape(part)
                          for part in parts)
        literal_size = sum(len(part) for part in parts if not part.startswith("{"))
        patterns.append((literal_size, path, re.compile(f"^{pattern}/?$")))

    covered = set()
    for exchange in exchanges(snapshot):
        request = exchange["request"]
        path = request["path"]
        prefix = re.match(r"^/api/v1(?:\.1)?(?=/|$)", path)
        if not prefix:
            continue
        relative = path[prefix.end():] or "/"
        matches = [(size, template) for size, template, pattern in patterns if pattern.fullmatch(relative)]
        if matches:
            _, template = max(matches)
            pair = template, request["method"].upper()
            if pair in expected:
                covered.add(pair)
    return covered, expected - covered
