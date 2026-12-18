"""Integration tests for schema read and schema change Shotgun RPC endpoints.

Tests ``schema_entity_read``, ``schema_read``, ``schema_field_read``,
``schema_field_create``, ``schema_field_update``, and ``schema_field_delete``
through ``shotgun_api3``, verifying SQLite schema changes, metadata persistence
across server restarts, reverse-field and Connection lifecycle, per-project
visibility, site preferences, and Shotgun fault text.
"""

import json
import sqlite3
from pathlib import Path
from urllib.parse import urlencode
from urllib.request import Request, urlopen

import pytest
from shotgun_api3 import Fault, Shotgun, ShotgunError

from web_session import web_open

from fake_sg import start_server
from python_tests.test_standard_mutations import build_database


@pytest.fixture
def schema_server(tmp_path: Path):
    """Start a fresh fake-sg server backed by a mutable standard-schema database."""
    db_path = tmp_path / "schema_ops.sqlite"
    build_database(db_path)
    with sqlite3.connect(db_path) as conn:
        conn.execute(
            'INSERT INTO "Project" (id, name, archived) VALUES (1, \'Alpha\', 0)'
        )
        conn.execute(
            'INSERT INTO "Status" (id, code, name) VALUES (1, \'wtg\', \'Waiting to Start\')'
        )
        conn.execute(
            'INSERT INTO "Status" (id, code, name) VALUES (2, \'ip\', \'In Progress\')'
        )
        conn.execute(
            'INSERT INTO "Status" (id, code, name) VALUES (3, \'fin\', \'Final\')'
        )
    port = start_server(str(db_path)).port
    url = f"http://127.0.0.1:{port}"
    client = Shotgun(url, login="tester", password="secret", connect=False)
    try:
        yield client, db_path, url
    finally:
        client.close()


def test_schema_read_methods(schema_server) -> None:
    """Read entity, full, and per-field schemas and verify Shotgun faults."""
    sg, _, _ = schema_server

    entities = sg.schema_entity_read()
    assert "Asset" in entities
    assert "Shot" in entities
    assert entities["Asset"]["name"]["value"] == "Asset"
    assert entities["Asset"]["visible"]["value"] is True

    all_schema = sg.schema_read()
    assert set(all_schema.keys()) == set(entities.keys())
    assert "code" in all_schema["Asset"]

    asset_fields = sg.schema_field_read("Asset")
    assert asset_fields == all_schema["Asset"]

    code_field = sg.schema_field_read("Asset", "code")
    assert code_field == {"code": asset_fields["code"]}

    # Invalid project_entity is ignored gracefully, matching Shotgun.
    assert sg.schema_entity_read({"type": "Project", "id": 99999}) == entities
    assert sg.schema_read({"type": "Project", "id": 99999}) == all_schema
    assert sg.schema_field_read("Asset", "code", {"type": "Project", "id": 99999}) == code_field

    with pytest.raises(Fault, match=r"API schema_field_read\(\) invalid/missing string entity 'type'"):
        sg.schema_field_read("NotAnEntity")

    with pytest.raises(Fault, match=r"API schema_field_read\(\) Asset\.missing_xyz doesn't exist:"):
        sg.schema_field_read("Asset", "missing_xyz")

    # Deprecated client-side methods raise ShotgunError without hitting the server.
    with pytest.raises(ShotgunError, match="Deprecated: use schema_entity_read"):
        sg.entity_types()
    with pytest.raises(ShotgunError, match="Deprecated: use schema_field_read"):
        sg.schema("Asset")


def test_reload_schema_tracks_live_relationship_changes(schema_server) -> None:
    """Expose updated JavaScript relationship metadata to subsequent clones."""
    sg, _, url = schema_server
    before = set(sg.schema_field_read("Shot"))
    field = sg.schema_field_create("Asset", "entity", "Primary Shot", {"valid_types": ["Shot"]})
    reverse = (set(sg.schema_field_read("Shot")) - before).pop()

    def javascript_fields():
        """Read the current JavaScript field metadata from the clone endpoint."""
        with web_open(f"{url}/page/reload_schema", sg, timeout=5) as response:
            return json.load(response)["schema"]["entity_fields"]

    assert javascript_fields()["Shot"][reverse]["reverse_of"]["name"] == field
    assert sg.schema_field_delete("Asset", field)
    assert reverse not in javascript_fields().get("Shot", {})


def test_schema_field_create_scalar_types_and_live_crud(schema_server) -> None:
    """Create custom scalar fields, verify SQLite columns, and read/write records using them."""
    sg, db_path, _ = schema_server

    text_fn = sg.schema_field_create(
        "Asset",
        "text",
        "Complexity Level!",
        {"description": "Asset complexity", "custom_metadata": "meta1", "summary_default": "count", "unique": True},
    )
    assert text_fn == "sg_complexity_level_"
    # Duplicate display names receive _1, _2 suffixes.
    assert sg.schema_field_create("Asset", "text", "Complexity Level!") == "sg_complexity_level__1"
    assert sg.schema_field_create("Asset", "text", "Complexity Level!") == "sg_complexity_level__2"

    num_fn = sg.schema_field_create("Asset", "number", "LOD Count", {"summary_default": "sum"})
    flt_fn = sg.schema_field_create("Asset", "float", "Weight", {})
    cb_fn = sg.schema_field_create("Asset", "checkbox", "Hero Flag", {"default_value": False})
    list_fn = sg.schema_field_create(
        "Asset", "list", "Tier", {"valid_values": ["Low", "Med", "High"], "default_value": "Med"}
    )
    st_fn = sg.schema_field_create(
        "Asset", "status_list", "Review Status", {"valid_values": ["wtg", "ip"], "default_value": "wtg"}
    )
    url_fn = sg.schema_field_create("Asset", "url", "Docs Link", {"open_in_new_window": False})
    calc_fn = sg.schema_field_create(
        "Asset", "calculated", "Double LOD", {"calculated_function": "1 + 1", "renderer": "number"}
    )

    # Verify schema_field_read reflects every created field and its properties.
    text_meta = sg.schema_field_read("Asset", text_fn)[text_fn]
    assert text_meta["name"]["value"] == "Complexity Level!"
    assert text_meta["description"]["value"] == "Asset complexity"
    assert text_meta["custom_metadata"]["value"] == "meta1"
    assert text_meta["unique"] == {"value": True, "editable": False}
    assert text_meta["properties"]["summary_default"]["value"] == "count"

    cb_meta = sg.schema_field_read("Asset", cb_fn)[cb_fn]
    assert cb_meta["properties"]["default_value"] == {"value": False, "editable": True}

    list_meta = sg.schema_field_read("Asset", list_fn)[list_fn]
    assert list_meta["properties"]["valid_values"]["value"] == ["Low", "Med", "High"]
    assert list_meta["properties"]["default_value"]["value"] == "Med"

    st_meta = sg.schema_field_read("Asset", st_fn)[st_fn]
    assert st_meta["properties"]["display_values"]["value"] == {
        "wtg": "Waiting to Start",
        "ip": "In Progress",
    }

    url_meta = sg.schema_field_read("Asset", url_fn)[url_fn]
    assert url_meta["properties"]["open_in_new_window"] == {"value": False, "editable": True}

    calc_meta = sg.schema_field_read("Asset", calc_fn)[calc_fn]
    assert calc_meta["properties"]["calculated_function"]["value"] == "1 + 1"
    assert calc_meta["properties"]["renderer"]["value"] == "float"

    # Write and read records using the newly created fields.
    created = sg.create(
        "Asset",
        {
            "project": {"type": "Project", "id": 1},
            "code": "hero_asset",
            text_fn: "high",
            num_fn: 3,
            flt_fn: 12.5,
            cb_fn: True,
            list_fn: "High",
            st_fn: "ip",
        },
    )
    fetched = sg.find_one(
        "Asset",
        [["id", "is", created["id"]]],
        [text_fn, num_fn, flt_fn, cb_fn, list_fn, st_fn],
    )
    assert fetched[text_fn] == "high"
    assert fetched[num_fn] == 3
    assert fetched[flt_fn] == 12.5
    assert fetched[cb_fn] is True
    assert fetched[list_fn] == "High"
    assert fetched[st_fn] == "ip"

    # Restarting a server against the same SQLite database must pass Schema::load validation.
    port2 = start_server(str(db_path)).port
    sg2 = Shotgun(f"http://127.0.0.1:{port2}", login="tester", password="secret", connect=False)
    try:
        assert sg2.schema_field_read("Asset", text_fn)[text_fn] == text_meta
        assert sg2.find_one("Asset", [["id", "is", created["id"]]], [text_fn])[text_fn] == "high"
    finally:
        sg2.close()


def test_schema_field_create_entity_and_multi_entity_relationships(schema_server) -> None:
    """Create entity and multi_entity fields, verify reverse fields/connections, and test CRUD + delete."""
    sg, db_path, _ = schema_server

    shot_before = set(sg.schema_field_read("Shot").keys())
    e_fn = sg.schema_field_create("Asset", "entity", "Primary Shot", {"valid_types": ["Shot"]})
    assert e_fn == "sg_primary_shot"
    shot_added = set(sg.schema_field_read("Shot").keys()) - shot_before
    assert len(shot_added) == 1
    rev_single = next(iter(shot_added))

    me_fn = sg.schema_field_create("Asset", "multi_entity", "Related Shots", {"valid_types": ["Shot"]})
    assert me_fn == "sg_related_shots"
    conn_name = f"Asset_{me_fn}_Connection"
    assert conn_name in sg.schema_entity_read()
    rev_multi = f"asset_{me_fn}_assets"
    assert rev_multi in sg.schema_field_read("Shot")

    # Create records and link them through both the new entity and multi_entity fields.
    shot = sg.create("Shot", {"project": {"type": "Project", "id": 1}, "code": "sh010"})
    asset = sg.create(
        "Asset",
        {
            "project": {"type": "Project", "id": 1},
            "code": "chair",
            e_fn: {"type": "Shot", "id": shot["id"]},
            me_fn: [{"type": "Shot", "id": shot["id"]}],
        },
    )
    shot_read = sg.find_one("Shot", [["id", "is", shot["id"]]], [rev_single, rev_multi])
    assert [r["id"] for r in shot_read[rev_single]] == [asset["id"]]
    assert [r["id"] for r in shot_read[rev_multi]] == [asset["id"]]

    # Expanding valid_types on entity field adds reverse field on Sequence; removing Shot drops Shot's reverse.
    seq_before = set(sg.schema_field_read("Sequence").keys())
    assert sg.schema_field_update("Asset", e_fn, {"valid_types": ["Shot", "Sequence"]}) is True
    seq_added = set(sg.schema_field_read("Sequence").keys()) - seq_before
    assert len(seq_added) == 1
    assert sg.schema_field_update("Asset", e_fn, {"valid_types": ["Sequence"]}) is True
    assert rev_single not in sg.schema_field_read("Shot")

    # Deleting both custom fields cleans up reverse fields, connection table, and physical columns.
    assert sg.schema_field_delete("Asset", e_fn) is True
    assert e_fn not in sg.schema_field_read("Asset")
    assert set(sg.schema_field_read("Sequence").keys()) == seq_before

    assert sg.schema_field_delete("Asset", me_fn) is True
    assert me_fn not in sg.schema_field_read("Asset")
    assert rev_multi not in sg.schema_field_read("Shot")
    assert conn_name not in sg.schema_entity_read()

    # Recreating a deleted field name raises Shotgun's retired-field fault.
    with pytest.raises(Fault, match=r"there is a retired field with the same field_name: sg_primary_shot"):
        sg.schema_field_create("Asset", "entity", "Primary Shot", {"valid_types": ["Shot"]})

    # Database remains valid for Schema::load after drops.
    port2 = start_server(str(db_path)).port
    sg2 = Shotgun(f"http://127.0.0.1:{port2}", login="tester", password="secret", connect=False)
    try:
        assert e_fn not in sg2.schema_field_read("Asset")
        assert conn_name not in sg2.schema_entity_read()
    finally:
        sg2.close()


def test_schema_field_update_and_project_visibility(schema_server) -> None:
    """Update field metadata, per-project visibility, and verify validation faults."""
    sg, _, _ = schema_server

    num_fn = sg.schema_field_create("Asset", "number", "Priority", {"description": "old"})
    assert sg.schema_field_update(
        "Asset",
        num_fn,
        {"name": "Priority Rank", "description": "new desc", "custom_metadata": "k=v", "summary_default": "average"},
    ) is True
    meta = sg.schema_field_read("Asset", num_fn)[num_fn]
    assert meta["name"]["value"] == "Priority Rank"
    assert meta["description"]["value"] == "new desc"
    assert meta["custom_metadata"]["value"] == "k=v"
    assert meta["properties"]["summary_default"]["value"] == "average"

    # Project visibility requires a project and only applies to custom fields.
    with pytest.raises(Fault, match=r"The 'visible' property requires a project to be updated"):
        sg.schema_field_update("Asset", num_fn, {"visible": False})
    with pytest.raises(Fault, match=r"The 'visible' property can only be edited for user-defined fields"):
        sg.schema_field_update("Asset", "code", {"visible": False}, project_entity={"type": "Project", "id": 1})

    proj = {"type": "Project", "id": 1}
    assert sg.schema_field_update("Asset", num_fn, {"visible": False}, project_entity=proj) is True
    assert sg.schema_field_read("Asset", num_fn, proj)[num_fn]["visible"]["value"] is False
    assert sg.schema_read(proj)["Asset"][num_fn]["visible"]["value"] is False
    assert sg.schema_field_read("Asset", num_fn)[num_fn]["visible"]["value"] is True

    # List valid_values + default_value updates.
    list_fn = sg.schema_field_create("Asset", "list", "Stage", {"valid_values": ["A", "B"]})
    assert sg.schema_field_update("Asset", list_fn, {"valid_values": ["A", "B", "C"], "default_value": "C"}) is True
    assert sg.schema_field_read("Asset", list_fn)[list_fn]["properties"]["default_value"]["value"] == "C"
    assert sg.schema_field_update("Asset", list_fn, {"default_value": None}) is True
    assert sg.schema_field_read("Asset", list_fn)[list_fn]["properties"]["default_value"]["value"] is None
    with pytest.raises(Fault, match=r"'default_value' not in valid_values"):
        sg.schema_field_update("Asset", list_fn, {"default_value": "Z"})

    # Faults for invalid updates and deletes.
    with pytest.raises(Fault, match=r"can't create/update with no 'properties'"):
        sg.schema_field_update("Asset", num_fn, {})
    with pytest.raises(Fault, match=r"does not support updating 'unique'"):
        sg.schema_field_update("Asset", "code", {"unique": True})
    with pytest.raises(Fault, match=r"invalid property 'data_type'"):
        sg.schema_field_update("Asset", num_fn, {"data_type": "text"})
    with pytest.raises(Fault, match=r"Can't retire permanent field Asset\.code"):
        sg.schema_field_delete("Asset", "code")
    with pytest.raises(Fault, match=r"API schema_field_delete\(\) Asset\.no_such doesn't exist:"):
        sg.schema_field_delete("Asset", "no_such")


def test_schema_create_validation_faults(schema_server) -> None:
    """Verify schema_field_create rejects invalid data types, properties, and values like Shotgun."""
    sg, _, _ = schema_server

    with pytest.raises(Fault, match=r"can't create 'color' data type\.  Valid data types:"):
        sg.schema_field_create("Asset", "color", "Bad Color")
    with pytest.raises(Fault, match=r"Only true or false allowed in checkbox"):
        sg.schema_field_create("Asset", "checkbox", "No Default Cb")
    with pytest.raises(Fault, match=r"missing required 'properties' \[\"valid_values\"\]"):
        sg.schema_field_create("Asset", "list", "Empty List")
    with pytest.raises(Fault, match=r"missing required 'properties' \[\"valid_types\"\]"):
        sg.schema_field_create("Asset", "entity", "Empty Ent")
    with pytest.raises(Fault, match=r"'valid_types' value expected Array with one element"):
        sg.schema_field_create("Asset", "multi_entity", "Two Types", {"valid_types": ["Shot", "Sequence"]})
    with pytest.raises(Fault, match=r"invalid/missing 'name' value string"):
        sg.schema_field_create("Asset", "text", "   ")
    with pytest.raises(Fault, match=r"invalid/missing 'summary_default' value string"):
        sg.schema_field_create("Asset", "text", "Bad Summ", {"summary_default": "sum"})
    with pytest.raises(Fault, match=r"default value is read-only for all data types except"):
        sg.schema_field_create("Asset", "number", "Num Def", {"default_value": 5})
    with pytest.raises(Fault, match=r"invalid/missing 'status_list' string"):
        sg.schema_field_create("Asset", "status_list", "Bad St", {"valid_values": ["nope"]})


def test_schema_respects_site_preferences(tmp_path: Path) -> None:
    """Verify use_<entity>s and display_name_<entity> site preferences affect schema reads."""
    db_path = tmp_path / "prefs_schema.sqlite"
    build_database(db_path)
    with sqlite3.connect(db_path) as conn:
        conn.executescript("""
            CREATE TABLE _fake_sg_site_preferences_data (key TEXT PRIMARY KEY, entry_json TEXT NOT NULL);
            CREATE TABLE _fake_sg_site_preferences_meta (key TEXT PRIMARY KEY, value_json TEXT NOT NULL);
            INSERT INTO _fake_sg_site_preferences_data VALUES
                ('use_shots', '{"value": "yes", "default_value": "yes", "options": ["yes", "no"]}'),
                ('display_name_asset', '{"value": "Prop", "default_value": "Asset", "options": "text"}');
            INSERT INTO _fake_sg_site_preferences_meta VALUES
                ('sorted_keys', '["use_shots", "display_name_asset"]'),
                ('ld_online', 'false'),
                ('ld_prefs', '[]');
        """)
    port = start_server(str(db_path)).port
    url = f"http://127.0.0.1:{port}"
    sg = Shotgun(url, login="tester", password="secret", connect=False)
    try:
        entities = sg.schema_entity_read()
        assert entities["Asset"]["name"]["value"] == "Prop"
        assert "Shot" in entities

        # Disable Shot via /preferences/update_prefs and verify it disappears from schema reads.
        body = urlencode({"pref_type": "site", "use_shots": "no"}).encode()
        req = Request(f"{url}/preferences/update_prefs", data=body, method="POST")
        with web_open(req, sg, timeout=5) as resp:
            assert resp.status == 200

        assert "Shot" not in sg.schema_entity_read()
        assert "Shot" not in sg.schema_read()
        with pytest.raises(Fault, match=r"invalid/missing string entity 'type'"):
            sg.schema_field_read("Shot")
    finally:
        sg.close()


def test_created_percent_field_accepts_values(schema_server) -> None:
    """Write a percent field stored in a REAL column, as created fields and clones store it.

    The mutation event log once read these columns as integers and failed.
    """
    sg, _, _ = schema_server
    field = sg.schema_field_create("Asset", "percent", "Progress")
    project = {"type": "Project", "id": 1}
    asset = sg.create("Asset", {"code": "percent", "project": project, field: 50})
    assert asset[field] == 50
    assert sg.update("Asset", asset["id"], {field: 75})[field] == 75
    assert sg.find_one("Asset", [["id", "is", asset["id"]]], [field])[field] == 75
