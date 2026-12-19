"""Replay the captured record-creation events against fake-sg.

``capture_create_event_mutations`` records the attribute-change events
Shotgun logs as records are created: their order (initial defaults, the
identifier, status lists, other defaults, request fields, then derived Task
schedule fields and Playlist lock details), the empty status lists it logs,
old values such as ``False`` for a requested checkbox, and the events of
locking and unlocking a Playlist. This test runs the same capture on a fresh
fake-sg server as a HumanUser administrator and compares every step.
"""

from __future__ import annotations

import fake_sg
from shotgun_api3 import Shotgun

from scripts.capture_shotgun_queries import capture_create_event_mutations


def test_create_event_reference_cases(snapshot):
    """Match every captured creation event sequence on the bundled empty site."""
    with fake_sg.start_server(in_memory=True) as server:
        admin = server.sg()
        role = admin.find_one("PermissionRuleSet", [["entity_type", "is", "HumanUser"], ["code", "is", "Admin"]])
        admin.create("HumanUser", {
            "login": "event-capture", "firstname": "Event", "lastname": "Capture",
            "email": "event-capture@example.com", "permission_rule_set": role,
        })
        client = Shotgun(server.url, login="event-capture", password="not-checked")
        actual = capture_create_event_mutations(client, [])
    expected = snapshot["create_event_mutations"]
    assert [step["label"] for step in actual] == [step["label"] for step in expected]
    for observed, reference in zip(actual, expected):
        assert {key: observed.get(key) for key in ("outcome", "result", "message")} == {
            key: reference.get(key) for key in ("outcome", "result", "message")
        }, reference["label"]
