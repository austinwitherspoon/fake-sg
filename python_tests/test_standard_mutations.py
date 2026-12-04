"""Replay captured mutations and dotted-path queries on a standard-schema test server.

The schema comes from ``test_data/standard_schema.json``, a filtered export of
standard (non-custom) fields for common entity types made with
``scripts/export_test_schema.py``. The expected results come from
``capture_note_mutations``, ``capture_entity_mutations``,
``capture_task_dependency_mutations``, ``capture_dotted_queries``, and
``capture_field_type_mutations`` in the trusted reference snapshot. The last
one also needs the synthetic Asset footage and timecode fields, which are added
here because the fixture leaves out custom fields.
"""

import json
import pickle
import sqlite3
from pathlib import Path

import pytest
from shotgun_api3 import Shotgun

from scripts.capture_shotgun_queries import (
    FOOTAGE_FIELD, TIMECODE_FIELD, NoteMutationRecorder, capture_dotted_queries,
    capture_entity_mutations, capture_field_type_mutations, capture_note_mutations,
    capture_task_dependency_mutations,
)

TEST_DATA = Path(__file__).parent / "test_data"
CALLER_LOGIN = "synthetic-note-author"

INTEGER_TYPES = {"checkbox", "number", "duration", "timecode", "footage"}
REAL_TYPES = {"float", "currency", "percent"}


def metadata(value):
    """Serialize optional schema metadata the way cloned databases store it."""
    return None if value is None else json.dumps(value)


def custom_field(name: str, kind: str) -> dict:
    """Describe one editable synthetic Asset field the way the schema fixture does."""
    return {
        "name": name, "data_type": kind, "value_column": name,
        "entity_type_column": None, "entity_id_column": None,
        "official_schema": {
            "data_type": {"value": kind, "editable": False}, "editable": {"value": True, "editable": False},
            "entity_type": {"value": "Asset", "editable": False}, "name": {"value": name, "editable": True},
            "properties": {"default_value": {"value": None, "editable": False}},
        },
        "javascript_schema": {"data_type": kind, "entity_type": "Asset", "field_type": "dynamic", "name": name},
        "inferred_schema": None,
    }


def build_database(path: Path) -> None:
    """Create an empty schema database from the exported standard-field subset."""
    schema = json.loads((TEST_DATA / "standard_schema.json").read_text(encoding="utf-8"))
    schema["Asset"]["fields"] += [
        custom_field(FOOTAGE_FIELD, "footage"), custom_field(TIMECODE_FIELD, "timecode"),
    ]
    with sqlite3.connect(path) as database:
        database.executescript("""
            CREATE TABLE _fake_sg_entities (
                name TEXT PRIMARY KEY, official_schema TEXT, javascript_schema TEXT, inferred_schema TEXT
            );
            CREATE TABLE _fake_sg_display_columns (
                entity_type TEXT NOT NULL, name TEXT NOT NULL, display_column_id INTEGER,
                data_type TEXT NOT NULL, display_name TEXT, description TEXT,
                value_column TEXT, entity_type_column TEXT, entity_id_column TEXT,
                official_schema TEXT, javascript_schema TEXT, inferred_schema TEXT,
                PRIMARY KEY (entity_type, name)
            );
            CREATE TABLE _fake_sg_retired_entities (
                entity_type TEXT NOT NULL, entity_id INTEGER NOT NULL,
                PRIMARY KEY (entity_type, entity_id)
            );
            CREATE TABLE _fake_sg_site_preferences (name TEXT PRIMARY KEY, value REAL NOT NULL);
            INSERT INTO _fake_sg_site_preferences VALUES ('hours_per_day', 8), ('workday_rules_complete', 1);
            CREATE TABLE _fake_sg_global_workday_rules (
                day_of_week INTEGER NOT NULL, working INTEGER NOT NULL,
                start_date TEXT, end_date TEXT, precedence INTEGER NOT NULL
            );
            INSERT INTO _fake_sg_global_workday_rules VALUES
                (0, 0, NULL, NULL, 0), (1, 1, NULL, NULL, 0), (2, 1, NULL, NULL, 0),
                (3, 1, NULL, NULL, 0), (4, 1, NULL, NULL, 0), (5, 1, NULL, NULL, 0),
                (6, 0, NULL, NULL, 0);
        """)
        for name, entity in schema.items():
            database.execute(
                "INSERT INTO _fake_sg_entities VALUES (?, ?, ?, ?)",
                (name, metadata(entity["official_schema"]), metadata(entity["javascript_schema"]),
                 metadata(entity["inferred_schema"])),
            )
            columns = {"id": "INTEGER PRIMARY KEY"}
            for field in entity["fields"]:
                database.execute(
                    "INSERT INTO _fake_sg_display_columns (entity_type, name, data_type, value_column, "
                    "entity_type_column, entity_id_column, official_schema, javascript_schema, inferred_schema) "
                    "VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
                    (name, field["name"], field["data_type"], field["value_column"],
                     field["entity_type_column"], field["entity_id_column"],
                     metadata(field["official_schema"]), metadata(field["javascript_schema"]),
                     metadata(field["inferred_schema"])),
                )
                if field["value_column"] and field["value_column"] != "id":
                    kind = field["data_type"]
                    columns[field["value_column"]] = (
                        "INTEGER" if kind in INTEGER_TYPES else "REAL" if kind in REAL_TYPES else "TEXT"
                    )
                if field["entity_type_column"]:
                    columns[field["entity_type_column"]] = "TEXT"
                    columns[field["entity_id_column"]] = "INTEGER"
            definitions = ", ".join(f'"{column}" {kind}' for column, kind in columns.items())
            database.execute(f'CREATE TABLE "{name}" ({definitions})')
        # Distinct ID ranges per type keep placeholders unambiguous, as on a real site.
        database.execute(
            "CREATE TABLE _fake_sg_id_sequences (entity_type TEXT PRIMARY KEY, last_id INTEGER NOT NULL)"
        )
        database.executemany(
            "INSERT INTO _fake_sg_id_sequences VALUES (?, ?)",
            [(name, 10000 * (index + 1)) for index, name in enumerate(sorted(schema))],
        )
        # The field type capture links new Status records to the stock "Active" icon.
        database.execute("INSERT INTO \"Icon\" (id, name, cached_display_name) VALUES (1, 'Active', 'Active')")
        database.execute(
            'INSERT INTO "HumanUser" (id, login, name, firstname, lastname, cached_display_name, sg_status_list) '
            "VALUES (900001, ?, 'Synthetic Author', 'Synthetic', 'Author', 'Synthetic Author', 'act')",
            (CALLER_LOGIN,),
        )


@pytest.fixture(scope="module")
def snapshot():
    """Load the tracked, trusted reference snapshot."""
    with (TEST_DATA / "shotgun_queries.pkl").open("rb") as stream:
        return pickle.load(stream)


@pytest.fixture(scope="module")
def client(tmp_path_factory):
    """Start a server on the standard Note schema and connect as a known user."""
    from fake_sg import start_server

    path = tmp_path_factory.mktemp("notes") / "notes.sqlite"
    build_database(path)
    port = start_server(str(path))
    shotgun = Shotgun(
        f"http://127.0.0.1:{port}", login=CALLER_LOGIN, password="not-checked",
        convert_datetimes_to_utc=False,
    )
    yield shotgun
    shotgun.close()


def test_note_mutation_reference_cases(client, snapshot):
    """Match every captured Note and Reply mutation, fault, and follow-up read."""
    expected = snapshot["note_mutations"]
    actual = capture_note_mutations(client, [])
    assert [step["label"] for step in actual] == [step["label"] for step in expected]
    for observed, reference in zip(actual, expected):
        assert observed == reference, reference["label"]


def test_entity_mutation_reference_cases(client, snapshot):
    """Match captured smart cut, publish status, per-user, lock, display-name, and Connection rules."""
    expected = snapshot["entity_mutations"]
    actual = capture_entity_mutations(client, [])
    assert [step["label"] for step in actual] == [step["label"] for step in expected]
    for observed, reference in zip(actual, expected):
        assert observed == reference, reference["label"]


def test_task_dependency_reference_cases(client, snapshot):
    """Match captured dependency loops, types, placement, pins, violations, splits, and key order."""
    expected = snapshot["task_dependency_mutations"]
    actual = capture_task_dependency_mutations(client, [])
    assert [step["label"] for step in actual] == [step["label"] for step in expected]
    for observed, reference in zip(actual, expected):
        assert observed == reference, reference["label"]


def test_field_type_mutation_reference_cases(client, snapshot):
    """Match captured footage, timecode, color, serializable, JSONB, and password behavior."""
    expected = snapshot["field_type_mutations"]
    actual = capture_field_type_mutations(client, [], create_fields=False)
    assert [step["label"] for step in actual] == [step["label"] for step in expected]
    for observed, reference in zip(actual, expected):
        assert observed == reference, reference["label"]


def test_dotted_query_reference_cases(client, snapshot):
    """Match captured dotted filters, returned fields, and faults through every link kind."""
    expected = snapshot["dotted_queries"]
    actual = capture_dotted_queries(client, [])
    assert [step["label"] for step in actual] == [step["label"] for step in expected]
    mismatches = [reference["label"] for observed, reference in zip(actual, expected) if observed != reference]
    assert not mismatches, mismatches
    for observed, reference in zip(actual, expected):
        assert observed == reference, reference["label"]


def test_create_result_key_order(client, snapshot):
    """List the new ID, requested fields, supplied fields, and type in source order."""
    expected = next(step for step in snapshot["note_mutations"] if step["label"] == "create_key_order")
    project = client.create("Project", {"name": "note key order"})
    try:
        note = client.create(
            "Note", {"content": "ordered", "project": project}, ["sg_status_list", "type", "id", "subject"],
        )
        assert list(note.keys()) == expected["result"]
        updated = client.update("Note", note["id"], {"note_links": [project]})
        assert list(updated.keys()) == ["type", "id", "note_links"]
        assert list(updated["note_links"][0].keys()) == ["name", "type", "id"]
        found = client.find_one("Note", [["id", "is", note["id"]]], ["note_links", "project"])
        assert list(found["note_links"][0].keys()) == ["id", "name", "type"]
        assert list(found["project"].keys()) == ["id", "name", "type"]
    finally:
        client.delete("Project", project["id"])


def test_valid_entity_type_list_uses_ruby_layout(client):
    """List every API entity type in byte order with Ruby's one-per-line layout."""
    with pytest.raises(Exception) as error:
        client.update("Note", 1, {"user": {"type": "Nope", "id": 1}})
    message = str(error.value)
    header, listing = message.split("Valid entity types:\n")
    assert header.startswith("API update() invalid/missing entity hash string 'type':\n{")
    names = json.loads((TEST_DATA / "standard_schema.json").read_text(encoding="utf-8"))
    rendered = sorted(name for name, entity in names.items() if entity["official_schema"] is not None)
    assert listing == "[" + ",\n ".join(f'"{name}"' for name in rendered) + "]"


def test_note_read_state_is_per_caller(client, tmp_path):
    """Keep each caller's read state separate and treat unknown callers as unread."""
    project = client.create("Project", {"name": "note read state"})
    try:
        note = client.create("Note", {"project": project, "subject": "read state"}, ["read_by_current_user"])
        assert note["read_by_current_user"] == "read"
        anonymous = Shotgun(client.base_url, login="unknown-reader", password="x", convert_datetimes_to_utc=False)
        try:
            found = anonymous.find_one("Note", [["id", "is", note["id"]]], ["read_by_current_user"])
            assert found["read_by_current_user"] == "unread"
        finally:
            anonymous.close()
    finally:
        client.delete("Project", project["id"])


def test_recorder_hides_caller_and_site_details():
    """Replace caller details, site IDs, times, and entity lists with placeholders."""
    recorder = NoteMutationRecorder(client=None)
    recorder.tokens[("Note", 41)] = "<Note#0>"
    recorder.caller = {"type": "HumanUser", "id": 7, "name": "Private Person"}
    message = (
        'Private Person {"type" => "Note", "id" => 41} id=7 id=99 '
        "0123456789abcdef0123456789abcdef\nValid entity types:\n[\"A\",\n \"B\"]"
    )
    assert recorder.normalize(message) == (
        '<caller name> {"type" => "Note", "id" => <Note#0>} id=<caller> id=<id> '
        "<uuid>\nValid entity types:\n<entity types>"
    )
    assert recorder.normalize({"type": "HumanUser", "id": 7, "name": "Private Person"}) == "<caller>"
