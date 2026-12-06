"""Replay the reference site's permission observations against fake-sg.

``capture_permission_queries`` copies a role through the web permission pages,
edits its rules, and records how reads, writes, and faults change for human and
script callers. This test runs the same capture against a standard-schema
server whose ``admin`` and ``api_admin`` roles allow everything, like the
reference site's, and compares it with the trusted snapshot.
"""

import pickle
import sqlite3
from pathlib import Path

import pytest
from shotgun_api3 import Shotgun

from permission_catalog import write_permission_catalog
from scripts.capture_shotgun_queries import capture_permission_queries
from test_standard_mutations import CALLER_LOGIN, build_database, without_requests

TEST_DATA = Path(__file__).parent / "test_data"
ENTITY_RULES = ("see_entity", "see_field", "create_entity", "retire_entity", "update_field")
EMPTY_RULES = (
    "see_entity_condition", "update_field_condition", "retire_entity_condition",
    "see_assigned_projects_only", "see_tasks_with_no_project", "see_notes_with_no_project",
)
GLOBAL_RULES = ("set_permissions", "admin_ui_access", "sudo")


@pytest.fixture(scope="module")
def snapshot():
    """Load the tracked, trusted reference snapshot."""
    with (TEST_DATA / "shotgun_queries.pkl").open("rb") as stream:
        return pickle.load(stream)


def template(set_id: int, code: str, first_rule: int) -> dict:
    """Build an allow-everything role like the reference's admin templates."""
    groups = [
        {"rule_type": rule_type, "rules": [{
            "id": first_rule + index, "allow": True,
            "parameter_1": None, "parameter_2": None, "parameter_3": None,
        }]}
        for index, rule_type in enumerate(ENTITY_RULES + GLOBAL_RULES)
    ]
    groups += [{"rule_type": rule_type, "rules": []} for rule_type in EMPTY_RULES]
    return {"set_id": set_id, "code": code, "display_name": code.title(), "rule_groups": groups}


def build_permission_database(path: Path) -> None:
    """Create a standard-schema database with admin roles and PermissionRuleSet records."""
    build_database(path)
    with sqlite3.connect(path) as database:
        database.executescript("""
            CREATE TABLE PermissionRuleSet (
                id INTEGER PRIMARY KEY, code TEXT, display_name TEXT, cached_display_name TEXT,
                entity_type TEXT, description TEXT, parent_set__type TEXT, parent_set__id INTEGER
            );
            INSERT INTO _fake_sg_entities (name, official_schema) VALUES ('PermissionRuleSet', '{}');
            INSERT INTO _fake_sg_display_columns
                (entity_type, name, data_type, value_column, entity_type_column, entity_id_column)
                VALUES ('PermissionRuleSet', 'code', 'text', 'code', NULL, NULL),
                       ('PermissionRuleSet', 'display_name', 'text', 'display_name', NULL, NULL),
                       ('PermissionRuleSet', 'cached_display_name', 'text', 'cached_display_name', NULL, NULL),
                       ('PermissionRuleSet', 'entity_type', 'text', 'entity_type', NULL, NULL),
                       ('PermissionRuleSet', 'description', 'text', 'description', NULL, NULL),
                       ('PermissionRuleSet', 'parent_set', 'entity', NULL,
                        'parent_set__type', 'parent_set__id');
            INSERT INTO PermissionRuleSet (id, code, display_name, cached_display_name, entity_type)
                VALUES (1, 'admin', 'Admin', 'Admin', 'HumanUser'),
                       (2, 'api_admin', 'Api_Admin', 'Api_Admin', 'ApiUser');
        """)
        for kind, role in (("HumanUser", template(1, "admin", 100)), ("ApiUser", template(2, "api_admin", 200))):
            write_permission_catalog(database, kind, {
                "permission_rule_sets": {role["code"]: role}, "reset_to_default": [],
            })
        database.execute(
            "UPDATE HumanUser SET permission_rule_set__type = 'PermissionRuleSet', permission_rule_set__id = 1"
        )


def test_permission_reference_cases(tmp_path, snapshot):
    """Match every captured permission read, write, and fault for human and script callers."""
    import fake_sg

    path = tmp_path / "permissions.sqlite"
    build_permission_database(path)
    url = f"http://127.0.0.1:{fake_sg.start_server(str(path))}"
    client = Shotgun(url, login=CALLER_LOGIN, password="anything", convert_datetimes_to_utc=False)
    expected = snapshot["permission_queries"]
    actual = capture_permission_queries(client, [])
    assert [step["label"] for step in actual] == [step["label"] for step in expected]
    for observed, reference in zip(without_requests(actual), without_requests(expected)):
        assert observed == reference, reference["label"]
