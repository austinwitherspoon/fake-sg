"""Replay the captured server-computed field scenarios against fake-sg.

Some fields look like ordinary stored fields but are worked out or rewritten
by the server: open Notes, sibling Tasks, Project dates from Phases, Version
approval stamps, and others listed in ``MAGIC_FIELDS.md``.
``capture_magic_field_mutations`` records each family in its own scenario.
This module runs the same scenarios on fresh fake-sg servers and compares
every step with the reference.
"""

import re

import pytest

import fake_sg
from scripts.capture_shotgun_queries import MAGIC_FIELD_SCENARIOS, set_site_preference


def ignore_line_breaks(value):
    """Collapse whitespace in text, because faults wrap by the length of real IDs."""
    if isinstance(value, str):
        return re.sub(r"\s+", " ", value)
    if isinstance(value, dict):
        return {key: ignore_line_breaks(item) for key, item in value.items()}
    if isinstance(value, (list, tuple)):
        return type(value)(ignore_line_breaks(item) for item in value)
    return value


@pytest.mark.parametrize("scenario", MAGIC_FIELD_SCENARIOS, ids=lambda scenario: scenario.__name__)
def test_magic_field_reference_cases(snapshot, scenario):
    """Match every captured step of one scenario, run as a signed-in administrator."""
    prefix = scenario.__name__.removeprefix("magic_") + "."
    expected = [step for step in snapshot["magic_field_mutations"] if step["label"].startswith(prefix)]
    assert expected
    with fake_sg.start_server(in_memory=True) as server:
        client = server.sg()
        role = client.find_one("PermissionRuleSet", [["code", "is", "admin"], ["entity_type", "is", "HumanUser"]])
        # The high ID keeps the caller's placeholder apart from the scenario's records.
        client.create("HumanUser", {
            "id": 100000, "login": client.config.user_login, "firstname": "Fake", "lastname": "Admin",
            "email": "admin@example.invalid", "permission_rule_set": role,
        })
        for preference in ("use_tickets", "use_deliveries", "use_contracts"):
            set_site_preference(client, preference, "yes")
        with server.db() as database:
            database.execute("INSERT INTO Icon (id) VALUES (1)")
        actual = scenario(client)
    assert [step["label"] for step in actual] == [step["label"] for step in expected]
    for observed, reference in zip(actual, expected):
        for part in ("outcome", "result", "message"):
            assert ignore_line_breaks(observed.get(part)) == ignore_line_breaks(reference.get(part)), reference["label"]


def test_phases_stay_off_without_project_timeline():
    """Hide Phases and ``Project.phases`` until the Project Timeline preference is on."""
    with fake_sg.start_server(in_memory=True) as server:
        client = server.sg()
        assert "Phase" not in client.schema_entity_read()
        assert "phases" not in client.schema_field_read("Project")
