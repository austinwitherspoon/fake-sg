"""Run a server on the bundled empty site with a signed-in administrator.

Tests of behavior that needs no cloned data share this setup. The caller is a
real HumanUser, because the server only records events, read states, and
``updated_by`` for callers it can find.
"""

from __future__ import annotations

from collections.abc import Iterator
from contextlib import contextmanager
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import fake_sg

PASSWORD = "admin-password"
PNG = (
    b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x04\x00\x00\x00\xb5\x1c\x0c\x02"
    b"\x00\x00\x00\x0bIDATx\xdacd\xf8\x0f\x00\x01\x05\x01\x01'\x18\xe3f\x00\x00\x00\x00IEND\xaeB`\x82"
)


@contextmanager
def admin_site(**options: Any) -> Iterator[SimpleNamespace]:
    """Yield a server, its administrator's client and link, and a Project.

    ``options`` go to ``fake_sg.start_server``; the site is in memory unless
    they name a database.
    """
    options.setdefault("in_memory", "database" not in options)
    with fake_sg.start_server(**options) as server:
        client = server.sg()
        role = client.find_one(
            "PermissionRuleSet", [["code", "is", "admin"], ["entity_type", "is", "HumanUser"]]
        )
        user = client.create("HumanUser", {
            "login": client.config.user_login, "firstname": "Fake", "lastname": "Admin",
            "email": "admin@example.invalid", "permission_rule_set": role, "password_proxy": PASSWORD,
        })
        project = client.create("Project", {"name": "Site"})
        yield SimpleNamespace(
            server=server, client=client, user=link(user), project=link(project),
        )


def link(record: dict[str, Any]) -> dict[str, Any]:
    """Return only a record's type and ID."""
    return {"type": record["type"], "id": record["id"]}


def latest_event(client: Any) -> int:
    """Return the newest event's ID, to list only what follows it."""
    newest = client.find_one("EventLogEntry", [], order=[{"field_name": "id", "direction": "desc"}])
    return newest["id"]


def events_after(client: Any, event_id: int, fields: tuple[str, ...] = ()) -> list[dict[str, Any]]:
    """Return the events logged after one ID, oldest first."""
    return client.find(
        "EventLogEntry", [["id", "greater_than", event_id]],
        ["event_type", "attribute_name", "description", "entity", "meta", *fields],
        order=[{"field_name": "id", "direction": "asc"}],
    )


def write_png(directory: Path) -> str:
    """Write a one-pixel image and return its path."""
    path = directory / "pixel.png"
    path.write_bytes(PNG)
    return str(path)
