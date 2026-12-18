"""Integration tests for automatic EventLogEntry generation in fake-sg.

Verifies that create, update, delete, revive, batch (including rollback),
multi-entity and reverse links, per-user reading/favorite state, password
changes, task dependency rescheduling, work schedule updates, schema changes,
uploads, and session_uuid propagation produce Shotgun-compatible EventLogEntry
records matching the live reference server.
"""

from __future__ import annotations

import json
import sqlite3
import struct
import uuid
import zlib
from pathlib import Path

import fake_sg
import pytest
from shotgun_api3 import Fault, Shotgun

from python_tests.test_standard_mutations import build_database

EVENT_FIELDS = [
    "id",
    "event_type",
    "attribute_name",
    "entity",
    "project",
    "user",
    "session_uuid",
    "description",
    "meta",
    "created_at",
]

def make_png_1x1() -> bytes:
    """Build a valid 1x1 RGB PNG byte sequence with accurate chunk CRCs."""
    def chunk(kind: bytes, data: bytes) -> bytes:
        crc = zlib.crc32(kind + data) & 0xFFFFFFFF
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", crc)

    ihdr = struct.pack(">IIBBBBB", 1, 1, 8, 2, 0, 0, 0)
    idat = zlib.compress(b"\x00\xff\x00\x00")
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", idat) + chunk(b"IEND", b"")


PNG_1X1 = make_png_1x1()


def add_event_log_entry_schema(db_path: Path) -> None:
    """Add the standard EventLogEntry entity metadata and SQLite table to a test database."""
    all_types = [
        "ApiUser",
        "Asset",
        "AssetShotConnection",
        "Attachment",
        "HumanUser",
        "Note",
        "NoteLink",
        "Playlist",
        "Project",
        "ProjectUserConnection",
        "Reply",
        "Shot",
        "Tag",
        "Task",
        "TaskDependency",
        "Version",
        "WorkDayRule",
    ]
    official_entity = json.dumps({"name": {"editable": False, "value": "Event Log Entry"}})
    js_entity = json.dumps({"retireable": False})
    fields = [
        ("id", "number", "id", None, None, "Id", None),
        ("event_type", "text", "event_type", None, None, "Event Type", None),
        ("attribute_name", "text", "attribute_name", None, None, "Attribute Name", None),
        ("created_at", "date_time", "created_at", None, None, "Date Created", None),
        ("description", "text", "description", None, None, "Event Summary", None),
        ("entity", "entity", None, "entity__type", "entity__id", "Link", all_types),
        ("project", "entity", None, "project__type", "project__id", "Project", ["Project"]),
        ("user", "entity", None, "user__type", "user__id", "Who", ["HumanUser", "ApiUser"]),
        ("session_uuid", "uuid", "session_uuid", None, None, "Session UUID", None),
        ("meta", "serializable", "meta", None, None, "Meta Data", None),
    ]
    with sqlite3.connect(db_path) as conn:
        conn.execute(
            "INSERT INTO _fake_sg_entities (name, official_schema, javascript_schema, inferred_schema, "
            "javascript_position) VALUES (?, ?, ?, NULL, (SELECT count(*) FROM _fake_sg_entities))",
            ("EventLogEntry", official_entity, js_entity),
        )
        for name, dt, val_col, type_col, id_col, label, valid_types in fields:
            props: dict = {}
            if valid_types is not None:
                props["valid_types"] = {"editable": False, "value": valid_types}
            official_field = json.dumps(
                {
                    "data_type": {"editable": False, "value": dt},
                    "editable": {"editable": False, "value": False},
                    "name": {"editable": False, "value": label},
                    "properties": props,
                }
            )
            conn.execute(
                "INSERT INTO _fake_sg_display_columns "
                "(entity_type, name, data_type, value_column, entity_type_column, entity_id_column, "
                "official_schema, javascript_schema, inferred_schema) "
                "VALUES (?, ?, ?, ?, ?, ?, ?, NULL, NULL)",
                ("EventLogEntry", name, dt, val_col, type_col, id_col, official_field),
            )
        conn.execute(
            'CREATE TABLE "EventLogEntry" ('
            '"id" INTEGER PRIMARY KEY, '
            '"event_type" TEXT, '
            '"attribute_name" TEXT, '
            '"created_at" TEXT, '
            '"description" TEXT, '
            '"entity__type" TEXT, '
            '"entity__id" INTEGER, '
            '"project__type" TEXT, '
            '"project__id" INTEGER, '
            '"user__type" TEXT, '
            '"user__id" INTEGER, '
            '"session_uuid" TEXT, '
            '"meta" TEXT)'
        )
        # Add minimal ApiUser table if not already in standard_schema.json, or ensure
        # generate_event_log_entries exists on ApiUser.
        has_api_user = conn.execute(
            "SELECT 1 FROM _fake_sg_entities WHERE name = 'ApiUser'"
        ).fetchone()
        if not has_api_user:
            conn.execute(
                "INSERT INTO _fake_sg_entities (name, official_schema, javascript_schema, inferred_schema, "
                "javascript_position) VALUES (?, ?, ?, NULL, (SELECT count(*) FROM _fake_sg_entities))",
                (
                    "ApiUser",
                    json.dumps({"name": {"editable": False, "value": "Script"}}),
                    json.dumps({"retireable": True}),
                ),
            )
            for col_name, dt, label in [
                ("id", "number", "Id"),
                ("firstname", "text", "Script Name"),
                ("lastname", "text", "Version"),
                ("cached_display_name", "text", "Name"),
                ("generate_event_log_entries", "checkbox", "Generate Events"),
            ]:
                conn.execute(
                    "INSERT INTO _fake_sg_display_columns "
                    "(entity_type, name, data_type, value_column, entity_type_column, entity_id_column, "
                    "official_schema, javascript_schema, inferred_schema) "
                    "VALUES (?, ?, ?, ?, NULL, NULL, ?, NULL, NULL)",
                    (
                        "ApiUser",
                        col_name,
                        dt,
                        col_name,
                        json.dumps(
                            {
                                "data_type": {"editable": False, "value": dt},
                                "editable": {"editable": False, "value": col_name not in ("id", "cached_display_name")},
                                "name": {"editable": False, "value": label},
                                "properties": {},
                            }
                        ),
                    ),
                )
            conn.execute(
                'CREATE TABLE "ApiUser" ('
                '"id" INTEGER PRIMARY KEY, '
                '"firstname" TEXT, '
                '"lastname" TEXT, '
                '"cached_display_name" TEXT, '
                '"generate_event_log_entries" INTEGER)'
            )
        elif not conn.execute(
            "SELECT 1 FROM _fake_sg_display_columns "
            "WHERE entity_type = 'ApiUser' AND name = 'generate_event_log_entries'"
        ).fetchone():
            conn.execute(
                "INSERT INTO _fake_sg_display_columns "
                "(entity_type, name, data_type, value_column, entity_type_column, entity_id_column, "
                "official_schema, javascript_schema, inferred_schema) "
                "VALUES ('ApiUser', 'generate_event_log_entries', 'checkbox', 'generate_event_log_entries', "
                "NULL, NULL, ?, NULL, NULL)",
                (
                    json.dumps(
                        {
                            "data_type": {"editable": False, "value": "checkbox"},
                            "editable": {"editable": False, "value": True},
                            "name": {"editable": False, "value": "Generate Events"},
                            "properties": {},
                        }
                    ),
                ),
            )
            conn.execute(
                'ALTER TABLE "ApiUser" ADD COLUMN "generate_event_log_entries" INTEGER'
            )
        conn.commit()


def last_event_id(sg: Shotgun) -> int:
    """Return the highest EventLogEntry ID currently in the server, or 0 if empty."""
    row = sg.find_one(
        "EventLogEntry",
        [],
        ["id"],
        order=[{"field_name": "id", "direction": "desc"}],
    )
    return row["id"] if row else 0


def events_since(sg: Shotgun, after_id: int) -> list[dict]:
    """Return all EventLogEntry records created after ``after_id`` in ascending ID order."""
    return sg.find(
        "EventLogEntry",
        [["id", "greater_than", after_id]],
        EVENT_FIELDS,
        order=[{"field_name": "id", "direction": "asc"}],
    )


@pytest.fixture()
def env(tmp_path: Path):
    """Start a fresh fake-sg server with EventLogEntry enabled and a logged-in HumanUser."""
    db_path = tmp_path / "events.sqlite"
    build_database(db_path, skip=frozenset({"EventLogEntry"}))
    add_event_log_entry_schema(db_path)
    port = fake_sg.start_server(str(db_path)).port
    base_url = f"http://127.0.0.1:{port}"
    setup_sg = Shotgun(base_url, script_name="setup", api_key="key")
    caller = setup_sg.create(
        "HumanUser",
        {
            "login": "tester",
            "name": "Test User",
            "email": "tester@example.com",
            "sg_status_list": "act",
        },
    )
    api_user = setup_sg.create(
        "ApiUser",
        {"firstname": "bot_script", "lastname": "1.0"},
    )
    sg = Shotgun(base_url, login="tester", password="secret")
    script_sg = Shotgun(base_url, script_name="bot_script", api_key="key")
    return sg, script_sg, caller, api_user


def test_create_update_noop_and_session_uuid(env):
    """Verify create, scalar update, no-op update, actor attribution, and session_uuid."""
    sg, script_sg, caller, api_user = env
    sid = str(uuid.uuid4())
    sg.set_session_uuid(sid)
    mark = last_event_id(sg)

    proj = sg.create("Project", {"name": "EventProj"})
    proj_evts = events_since(sg, mark)
    assert any(e["event_type"] == "Shotgun_Project_New" for e in proj_evts)
    for e in proj_evts:
        assert e["session_uuid"] == sid
        assert e["user"]["type"] == "HumanUser"
        assert e["user"]["id"] == caller["id"]
        assert e["project"] is None
        assert e["created_at"] is not None

    sg.set_session_uuid(None)
    mark = last_event_id(sg)
    asset = sg.create(
        "Asset",
        {
            "project": proj,
            "code": "Hero",
            "description": "initial",
            "sg_status_list": "wtg",
        },
    )
    evts = events_since(sg, mark)
    assert evts[0]["event_type"] == "Shotgun_Asset_New"
    assert evts[0]["attribute_name"] is None
    assert evts[0]["entity"]["id"] == asset["id"]
    assert evts[0]["project"]["id"] == proj["id"]
    assert evts[0]["session_uuid"] is None
    assert evts[0]["meta"] == {
        "type": "new_entity",
        "entity_type": "Asset",
        "entity_id": asset["id"],
    }

    change_by_attr = {
        e["attribute_name"]: e for e in evts[1:] if e["event_type"] == "Shotgun_Asset_Change"
    }
    assert "code" in change_by_attr
    assert "description" in change_by_attr
    assert "sg_status_list" in change_by_attr
    assert "project" not in change_by_attr
    assert change_by_attr["code"]["meta"]["in_create"] is True
    assert change_by_attr["code"]["meta"]["old_value"] is None
    assert change_by_attr["code"]["meta"]["new_value"] == "Hero"
    assert change_by_attr["description"]["meta"]["field_data_type"] == "text"

    # Update scalar fields with script_sg to verify ApiUser attribution.
    mark = last_event_id(sg)
    script_sg.update("Asset", asset["id"], {"description": "updated", "sg_status_list": "ip"})
    upd_evts = events_since(sg, mark)
    assert len(upd_evts) == 2
    by_attr = {e["attribute_name"]: e for e in upd_evts}
    assert by_attr["description"]["user"]["type"] == "ApiUser"
    assert by_attr["description"]["user"]["id"] == api_user["id"]
    assert by_attr["description"]["meta"]["old_value"] == "initial"
    assert by_attr["description"]["meta"]["new_value"] == "updated"
    assert "in_create" not in by_attr["description"]["meta"]
    assert by_attr["sg_status_list"]["meta"]["old_value"] == "wtg"
    assert by_attr["sg_status_list"]["meta"]["new_value"] == "ip"

    # No-op update produces 0 events.
    mark = last_event_id(sg)
    sg.update("Asset", asset["id"], {"description": "updated"})
    assert events_since(sg, mark) == []


def test_single_entity_and_multi_entity_reverse_events(env):
    """Verify single-entity and multi-entity link updates emit connection and reverse events."""
    sg, _script_sg, _caller, _api_user = env
    proj = sg.create("Project", {"name": "LinksProj"})
    asset1 = sg.create("Asset", {"project": proj, "code": "A1"})
    asset2 = sg.create("Asset", {"project": proj, "code": "A2"})
    shot = sg.create("Shot", {"project": proj, "code": "SH010"})

    # Multi-entity set emits connection New, primary Change, and reverse Change.
    mark = last_event_id(sg)
    sg.update("Shot", shot["id"], {"assets": [asset1]})
    evts = events_since(sg, mark)
    types = [e["event_type"] for e in evts]
    assert "Shotgun_AssetShotConnection_New" in types
    shot_chg = next(e for e in evts if e["event_type"] == "Shotgun_Shot_Change" and e["attribute_name"] == "assets")
    assert [x["id"] for x in shot_chg["meta"]["added"]] == [asset1["id"]]
    assert shot_chg["meta"]["removed"] == []
    assert shot_chg["meta"]["field_data_type"] == "multi_entity"
    asset_chg = next(e for e in evts if e["event_type"] == "Shotgun_Asset_Change" and e["attribute_name"] == "shots")
    assert [x["id"] for x in asset_chg["meta"]["added"]] == [shot["id"]]
    assert asset_chg["meta"]["actual_attribute_changed"] == "Shot.assets"
    assert asset_chg["meta"]["original_event_log_entry_id"] == shot_chg["id"]

    # Multi-entity add & remove.
    mark = last_event_id(sg)
    sg.update("Shot", shot["id"], {"assets": [asset2]}, multi_entity_update_modes={"assets": "add"})
    add_evts = events_since(sg, mark)
    shot_add = next(e for e in add_evts if e["event_type"] == "Shotgun_Shot_Change")
    assert [x["id"] for x in shot_add["meta"]["added"]] == [asset2["id"]]
    assert shot_add["meta"]["removed"] == []

    mark = last_event_id(sg)
    sg.update("Shot", shot["id"], {"assets": [asset1]}, multi_entity_update_modes={"assets": "remove"})
    rem_evts = events_since(sg, mark)
    shot_rem = next(e for e in rem_evts if e["event_type"] == "Shotgun_Shot_Change")
    assert shot_rem["meta"]["added"] == []
    assert [x["id"] for x in shot_rem["meta"]["removed"]] == [asset1["id"]]
    asset_rem = next(e for e in rem_evts if e["event_type"] == "Shotgun_Asset_Change")
    assert [x["id"] for x in asset_rem["meta"]["removed"]] == [shot["id"]]
    assert asset_rem["meta"]["original_event_log_entry_id"] == shot_rem["id"]

    # Single-entity link change emits primary + reverse remove + reverse add.
    task = sg.create("Task", {"project": proj, "content": "Anim", "entity": shot})
    mark = last_event_id(sg)
    sg.update("Task", task["id"], {"entity": asset1})
    link_evts = events_since(sg, mark)
    task_chg = next(e for e in link_evts if e["event_type"] == "Shotgun_Task_Change" and e["attribute_name"] == "entity")
    assert task_chg["meta"]["old_value"]["type"] == "Shot"
    assert task_chg["meta"]["old_value"]["id"] == shot["id"]
    assert task_chg["meta"]["new_value"]["type"] == "Asset"
    assert task_chg["meta"]["new_value"]["id"] == asset1["id"]
    rev_shot = next(e for e in link_evts if e["event_type"] == "Shotgun_Shot_Change" and e["attribute_name"] == "tasks")
    assert [x["id"] for x in rev_shot["meta"]["removed"]] == [task["id"]]
    assert rev_shot["meta"]["actual_attribute_changed"] == "Task.entity"
    assert rev_shot["meta"]["original_event_log_entry_id"] == task_chg["id"]
    rev_asset = next(e for e in link_evts if e["event_type"] == "Shotgun_Asset_Change" and e["attribute_name"] == "tasks")
    assert [x["id"] for x in rev_asset["meta"]["added"]] == [task["id"]]
    assert rev_asset["meta"]["actual_attribute_changed"] == "Task.entity"
    assert rev_asset["meta"]["original_event_log_entry_id"] == task_chg["id"]

    # Tags update emits tags change (and tag_list when present in schema).
    tag = sg.create("Tag", {"name": "hero"})
    mark = last_event_id(sg)
    sg.update("Asset", asset1["id"], {"tags": [tag]})
    tag_evts = events_since(sg, mark)
    attrs = [e["attribute_name"] for e in tag_evts if e["event_type"] == "Shotgun_Asset_Change"]
    assert "tags" in attrs
    if "tag_list" in sg.schema_field_read("Asset"):
        assert "tag_list" in attrs


def test_delete_revive_cascade_and_retired_entity_visibility(env):
    """Verify delete and revive emit retirement_date + Retirement/Revival events and hide retired links."""
    sg, _script_sg, _caller, _api_user = env
    proj = sg.create("Project", {"name": "RetireProj"})
    asset = sg.create("Asset", {"project": proj, "code": "ToRetire"})
    shot = sg.create("Shot", {"project": proj, "code": "SH_RET", "assets": [asset]})

    mark = last_event_id(sg)
    assert sg.delete("Asset", asset["id"]) is True
    del_evts = events_since(sg, mark)
    types = [e["event_type"] for e in del_evts]
    assert "Shotgun_AssetShotConnection_Retirement" in types
    assert "Shotgun_Asset_Change" in types
    assert "Shotgun_Asset_Retirement" in types

    ret_evt = next(e for e in del_evts if e["event_type"] == "Shotgun_Asset_Retirement")
    assert ret_evt["meta"]["type"] == "entity_retirement"
    assert ret_evt["meta"]["class_name"] == "Asset"
    assert ret_evt["meta"]["entity_id"] == asset["id"]
    assert ret_evt["meta"]["display_name"] == "ToRetire"
    assert ret_evt["meta"]["retirement_date"].endswith(" UTC")
    # While retired, EventLogEntry.entity is hidden as None.
    assert ret_evt["entity"] is None

    # Deleting an already-retired entity emits 0 events.
    mark = last_event_id(sg)
    assert sg.delete("Asset", asset["id"]) is False
    assert events_since(sg, mark) == []

    # Reviving emits retirement_date change + Revival, and restores entity link on prior events.
    mark = last_event_id(sg)
    assert sg.revive("Asset", asset["id"]) is True
    rev_evts = events_since(sg, mark)
    rev_types = [e["event_type"] for e in rev_evts]
    assert "Shotgun_Asset_Revival" in rev_types
    rev_evt = next(e for e in rev_evts if e["event_type"] == "Shotgun_Asset_Revival")
    assert rev_evt["meta"]["type"] == "entity_revival"
    assert rev_evt["meta"]["entity_id"] == asset["id"]
    assert rev_evt["entity"]["id"] == asset["id"]

    # Refetching the earlier retirement event now resolves its entity link.
    refetched = sg.find_one("EventLogEntry", [["id", "is", ret_evt["id"]]], EVENT_FIELDS)
    assert refetched["entity"]["id"] == asset["id"]
    assert refetched["entity"]["type"] == "Asset"

    # Reviving an active entity emits 0 events.
    mark = last_event_id(sg)
    assert sg.revive("Asset", asset["id"]) is False
    assert events_since(sg, mark) == []
    assert shot["id"] > 0


def retirement_events(sg: Shotgun, after_id: int) -> list[tuple[str, int]]:
    """Return ``(event_type, entity_id)`` for retirement-related events after ``after_id``."""
    return [
        (e["event_type"], e["meta"]["entity_id"])
        for e in events_since(sg, after_id)
        if e["meta"].get("type") in ("entity_retirement", "entity_revival")
        or e["meta"].get("attribute_name") == "retirement_date"
    ]


def test_cascade_revival_logs_revival_only_for_records_revived_in_their_own_right(env):
    """Match which cascaded revivals get a Revival event, as observed on the reference server.

    Every restored record logs its cleared retirement date. Only the revived
    record, records a Project revival restores, and Notes whose links are
    active again also log ``Shotgun_{Type}_Revival``; Replies, an entity's
    Tasks and Versions, TaskDependencies, and Connections don't.
    """
    sg, _script_sg, _caller, _api_user = env
    proj = sg.create("Project", {"name": "CascadeRevival"})
    note = sg.create("Note", {"project": proj, "subject": "n", "content": "n"})
    reply = sg.create("Reply", {"entity": note, "content": "r"})
    sg.delete("Note", note["id"])
    mark = last_event_id(sg)
    sg.revive("Note", note["id"])
    assert retirement_events(sg, mark) == [
        ("Shotgun_Reply_Change", reply["id"]),
        ("Shotgun_Note_Change", note["id"]),
        ("Shotgun_Note_Revival", note["id"]),
    ]

    asset = sg.create("Asset", {"project": proj, "code": "a"})
    task = sg.create("Task", {"project": proj, "content": "t", "entity": asset})
    version = sg.create("Version", {"project": proj, "code": "v", "entity": asset})
    linked = sg.create("Note", {"project": proj, "subject": "l", "content": "l", "note_links": [asset]})
    sg.create("Shot", {"project": proj, "code": "s", "assets": [asset]})
    sg.delete("Asset", asset["id"])
    mark = last_event_id(sg)
    sg.revive("Asset", asset["id"])
    revivals = {event for event, _ in retirement_events(sg, mark) if event.endswith("_Revival")}
    assert revivals == {"Shotgun_Note_Revival", "Shotgun_Asset_Revival"}
    changed = {(event, entity_id) for event, entity_id in retirement_events(sg, mark)}
    assert {("Shotgun_Task_Change", task["id"]), ("Shotgun_Version_Change", version["id"]),
            ("Shotgun_Note_Change", linked["id"])} <= changed

    upstream = sg.create("Task", {"project": proj, "content": "up"})
    downstream = sg.create("Task", {"project": proj, "content": "down", "upstream_tasks": [upstream]})
    dependency = sg.find_one("TaskDependency", [["task", "is", downstream]], ["id"])
    sg.delete("Task", upstream["id"])
    mark = last_event_id(sg)
    sg.revive("Task", upstream["id"])
    assert retirement_events(sg, mark) == [
        ("Shotgun_TaskDependency_Change", dependency["id"]),
        ("Shotgun_Task_Change", upstream["id"]),
        ("Shotgun_Task_Revival", upstream["id"]),
    ]


def test_project_retirement_date_change_is_logged_before_its_records(env):
    """Log Project connections first, project-owned records next, and the final event last."""
    sg, _script_sg, caller, _api_user = env
    proj = sg.create("Project", {"name": "ProjectOrder"})
    sg.update("Project", proj["id"], {"users": [caller]})
    project_user_connection = sg.find_one(
        "ProjectUserConnection",
        [["project", "is", proj], ["user", "is", caller]],
        ["id"],
    )
    asset = sg.create("Asset", {"project": proj, "code": "a"})
    note = sg.create("Note", {"project": proj, "subject": "n", "content": "n"})
    reply = sg.create("Reply", {"entity": note, "content": "r"})
    mark = last_event_id(sg)
    sg.delete("Project", proj["id"])
    retired = retirement_events(sg, mark)
    assert retired[0] == (
        "Shotgun_ProjectUserConnection_Change",
        project_user_connection["id"],
    )
    assert retired[1] == (
        "Shotgun_ProjectUserConnection_Retirement",
        project_user_connection["id"],
    )
    assert retired[2] == ("Shotgun_Project_Change", proj["id"])
    assert retired[-1] == ("Shotgun_Project_Retirement", proj["id"])
    assert ("Shotgun_Asset_Retirement", asset["id"]) in retired
    mark = last_event_id(sg)
    sg.revive("Project", proj["id"])
    revived = retirement_events(sg, mark)
    assert revived[0] == (
        "Shotgun_ProjectUserConnection_Change",
        project_user_connection["id"],
    )
    assert revived[1] == ("Shotgun_Project_Change", proj["id"])
    assert revived[-1] == ("Shotgun_Project_Revival", proj["id"])
    assert sorted(revived[2:-1]) == sorted([
        ("Shotgun_Asset_Change", asset["id"]), ("Shotgun_Asset_Revival", asset["id"]),
        ("Shotgun_Note_Change", note["id"]), ("Shotgun_Note_Revival", note["id"]),
        ("Shotgun_Reply_Change", reply["id"]),
    ])
    change = next(e for e in events_since(sg, mark) if e["event_type"] == "Shotgun_Asset_Change")
    assert change["meta"]["old_value"].endswith(" UTC")


def test_cascaded_connection_events_change_both_endpoint_fields(env):
    """Log connection retirement and revival changes on the connected endpoints."""
    sg, _script_sg, _caller, _api_user = env
    proj = sg.create("Project", {"name": "ConnectionCascade"})
    asset = sg.create("Asset", {"project": proj, "code": "a"})
    shot = sg.create("Shot", {"project": proj, "code": "s", "assets": [asset]})
    connection = sg.find_one(
        "AssetShotConnection",
        [["asset", "is", asset], ["shot", "is", shot]],
        ["id"],
    )

    mark = last_event_id(sg)
    sg.delete("Asset", asset["id"])
    deleted = events_since(sg, mark)
    join_change = next(
        event
        for event in deleted
        if event["event_type"] == "Shotgun_AssetShotConnection_Change"
        and event["attribute_name"] == "retirement_date"
    )
    endpoint_changes = [
        event
        for event in deleted
        if event["meta"].get("actual_attribute_changed")
        == "AssetShotConnection.retirement_date"
    ]
    assert [
        (event["meta"]["entity_type"], event["attribute_name"])
        for event in endpoint_changes
    ] == [("Asset", "shots"), ("Shot", "assets")]
    assert all(
        event["meta"]["original_event_log_entry_id"] == join_change["id"]
        for event in endpoint_changes
    )
    assert [item["id"] for item in endpoint_changes[0]["meta"]["removed"]] == [
        shot["id"]
    ]
    assert [item["id"] for item in endpoint_changes[1]["meta"]["removed"]] == [
        asset["id"]
    ]
    assert next(
        index
        for index, event in enumerate(deleted)
        if event["event_type"] == "Shotgun_AssetShotConnection_Retirement"
        and event["meta"]["entity_id"] == connection["id"]
    ) > max(deleted.index(event) for event in endpoint_changes)

    mark = last_event_id(sg)
    sg.revive("Asset", asset["id"])
    revived = events_since(sg, mark)
    join_change = next(
        event
        for event in revived
        if event["event_type"] == "Shotgun_AssetShotConnection_Change"
        and event["attribute_name"] == "retirement_date"
    )
    endpoint_change = next(
        event
        for event in revived
        if event["meta"].get("actual_attribute_changed")
        == "AssetShotConnection.retirement_date"
    )
    assert endpoint_change["entity"]["type"] == "Shot"
    assert endpoint_change["meta"]["added"] == []
    assert endpoint_change["meta"]["removed"] == []
    assert endpoint_change["meta"]["original_event_log_entry_id"] == join_change["id"]
    assert f'added "{asset["code"]}".' in endpoint_change["description"]

    upstream = sg.create("Task", {"project": proj, "content": "upstream"})
    downstream = sg.create(
        "Task",
        {"project": proj, "content": "downstream", "upstream_tasks": [upstream]},
    )
    dependency = sg.find_one(
        "TaskDependency",
        [["task", "is", downstream], ["dependent_task", "is", upstream]],
        ["id"],
    )
    mark = last_event_id(sg)
    sg.delete("Task", upstream["id"])
    deleted = events_since(sg, mark)
    dependency_change = next(
        event
        for event in deleted
        if event["event_type"] == "Shotgun_TaskDependency_Change"
        and event["attribute_name"] == "retirement_date"
    )
    task_fields = [
        event
        for event in deleted
        if event["meta"].get("actual_attribute_changed")
        == "TaskDependency.retirement_date"
    ]
    assert [
        (event["meta"]["entity_id"], event["attribute_name"]) for event in task_fields
    ] == [
        (downstream["id"], "upstream_tasks"),
        (upstream["id"], "downstream_tasks"),
    ]
    assert all(
        event["meta"]["original_event_log_entry_id"] == dependency_change["id"]
        for event in task_fields
    )
    assert [item["id"] for item in task_fields[0]["meta"]["removed"]] == [
        upstream["id"]
    ]
    assert [item["id"] for item in task_fields[1]["meta"]["removed"]] == [
        downstream["id"]
    ]
    assert any(
        event["event_type"] == "Shotgun_TaskDependency_Retirement"
        and event["meta"]["entity_id"] == dependency["id"]
        for event in deleted
    )

    mark = last_event_id(sg)
    sg.revive("Task", upstream["id"])
    revived = events_since(sg, mark)
    restored_field = next(
        event
        for event in revived
        if event["meta"].get("actual_attribute_changed")
        == "TaskDependency.retirement_date"
    )
    assert restored_field["meta"]["entity_id"] == downstream["id"]
    assert restored_field["attribute_name"] == "upstream_tasks"
    assert restored_field["meta"]["added"] == []
    assert restored_field["meta"]["removed"] == []
    assert f'added "{upstream["content"]}".' in restored_field["description"]


def test_note_link_events_and_asset_cascade_order(env):
    """Log NoteLink creation and its nested Note/Reply effects before link retirement."""
    sg, _script_sg, _caller, _api_user = env
    proj = sg.create("Project", {"name": "NoteLinkCascade"})
    asset = sg.create("Asset", {"project": proj, "code": "a"})

    mark = last_event_id(sg)
    note = sg.create(
        "Note",
        {"project": proj, "subject": "linked", "content": "body", "note_links": [asset]},
    )
    created = events_since(sg, mark)
    create_types = [event["event_type"] for event in created]
    assert create_types.index("Shotgun_Note_New") < create_types.index("Shotgun_NoteLink_New")
    assert create_types.index("Shotgun_NoteLink_New") < create_types.index("Shotgun_Note_Change")
    assert not any(
        event["event_type"] == "Shotgun_Asset_Change"
        and event["attribute_name"] == "notes"
        for event in created
    )
    sg.create("Reply", {"entity": note, "content": "reply"})

    mark = last_event_id(sg)
    sg.delete("Asset", asset["id"])
    retirement_order = [event for event, _entity_id in retirement_events(sg, mark)]
    expected = [
        "Shotgun_NoteLink_Change",
        "Shotgun_Reply_Change",
        "Shotgun_Reply_Retirement",
        "Shotgun_Note_Change",
        "Shotgun_Note_Retirement",
        "Shotgun_NoteLink_Retirement",
        "Shotgun_Asset_Change",
        "Shotgun_Asset_Retirement",
    ]
    positions = [retirement_order.index(event) for event in expected]
    assert positions == sorted(positions)


def test_batch_commit_and_rollback(env):
    """Verify batch emits events in order on commit and rolls them all back on fault."""
    sg, _script_sg, _caller, _api_user = env
    proj = sg.create("Project", {"name": "BatchProj"})
    existing = sg.create("Asset", {"project": proj, "code": "Existing"})
    to_delete = sg.create("Asset", {"project": proj, "code": "ToDelete"})

    mark = last_event_id(sg)
    sg.batch(
        [
            {"request_type": "create", "entity_type": "Asset", "data": {"project": proj, "code": "BatchNew"}},
            {"request_type": "update", "entity_type": "Asset", "entity_id": existing["id"], "data": {"description": "batched"}},
            {"request_type": "delete", "entity_type": "Asset", "entity_id": to_delete["id"]},
        ]
    )
    evts = events_since(sg, mark)
    types = [e["event_type"] for e in evts]
    assert "Shotgun_Asset_New" in types
    assert "Shotgun_Asset_Change" in types
    assert "Shotgun_Asset_Retirement" in types
    assert types.index("Shotgun_Asset_New") < types.index("Shotgun_Asset_Retirement")

    # Failed batch must roll back all EventLogEntry rows from earlier sub-requests.
    mark = last_event_id(sg)
    with pytest.raises(Fault):
        sg.batch(
            [
                {"request_type": "create", "entity_type": "Asset", "data": {"project": proj, "code": "RolledBack"}},
                {"request_type": "update", "entity_type": "Asset", "entity_id": 99999999, "data": {"description": "boom"}},
            ]
        )
    assert events_since(sg, mark) == []


def test_reading_state_favorite_and_password_events(env):
    """Verify Shotgun_Reading_Change, current_user_favorite, and Shotgun_User_PasswordChange."""
    sg, _script_sg, caller, _api_user = env
    proj = sg.create("Project", {"name": "StateProj"})
    note = sg.create("Note", {"project": proj, "subject": "Hello", "content": "Body"})

    # Note read_by_current_user: creator starts as 'read', toggling to 'unread' then 'read'.
    mark = last_event_id(sg)
    sg.update("Note", note["id"], {"read_by_current_user": "unread"})
    evts = events_since(sg, mark)
    assert [e["event_type"] for e in evts] == ["Shotgun_Reading_Change", "Shotgun_Note_Change"]
    assert evts[0]["attribute_name"] == "read_by_current_user"
    assert evts[0]["meta"] == {
        "type": "attribute_change",
        "attribute_name": "read_by_current_user",
        "old_value": None,
        "new_value": "unread",
    }
    assert evts[1]["meta"]["old_value"] == "read"
    assert evts[1]["meta"]["new_value"] == "unread"

    mark = last_event_id(sg)
    sg.update("Note", note["id"], {"read_by_current_user": "read"})
    evts = events_since(sg, mark)
    assert [e["event_type"] for e in evts] == ["Shotgun_Reading_Change", "Shotgun_Note_Change"]
    assert evts[0]["meta"]["new_value"] == "read"

    # Version viewed_by_current_user.
    ver = sg.create("Version", {"project": proj, "code": "V001"})
    mark = last_event_id(sg)
    sg.update("Version", ver["id"], {"viewed_by_current_user": "unread"})
    ver_evts = events_since(sg, mark)
    assert [e["event_type"] for e in ver_evts] == ["Shotgun_Reading_Change", "Shotgun_Version_Change"]

    # Project current_user_favorite: True logs an event, False logs 0 events.
    mark = last_event_id(sg)
    sg.update("Project", proj["id"], {"current_user_favorite": True})
    fav_evts = events_since(sg, mark)
    assert len(fav_evts) == 1
    assert fav_evts[0]["event_type"] == "Shotgun_Project_Change"
    assert fav_evts[0]["attribute_name"] == "current_user_favorite"
    assert fav_evts[0]["meta"]["old_value"] is False
    assert fav_evts[0]["meta"]["new_value"] is True

    mark = last_event_id(sg)
    sg.update("Project", proj["id"], {"current_user_favorite": False})
    assert events_since(sg, mark) == []

    # HumanUser password_proxy logs Shotgun_User_PasswordChange without leaking the password.
    user = sg.create("HumanUser", {"login": "pwuser", "name": "PW User", "email": "pw@example.com"})
    mark = last_event_id(sg)
    sg.update("HumanUser", user["id"], {"password_proxy": "SuperSecret123!"})
    pw_evts = events_since(sg, mark)
    assert len(pw_evts) == 1
    assert pw_evts[0]["event_type"] == "Shotgun_User_PasswordChange"
    assert pw_evts[0]["description"] == "pwuser changed password"
    assert pw_evts[0]["meta"]["user_id"] == user["id"]
    assert pw_evts[0]["meta"]["user_type"] == "HumanUser"
    assert pw_evts[0]["user"]["id"] == caller["id"]
    assert "SuperSecret123!" not in json.dumps(pw_evts[0], default=str)


def test_task_dependency_rescheduling_and_work_schedule_events(env):
    """Verify dependency rescheduling and work_schedule_update emit Task and WorkDayRule events."""
    sg, _script_sg, _caller, _api_user = env
    proj = sg.create("Project", {"name": "SchedProj"})
    t1 = sg.create(
        "Task",
        {"project": proj, "content": "Upstream", "start_date": "2026-12-07", "due_date": "2026-12-09"},
    )
    t2 = sg.create(
        "Task",
        {"project": proj, "content": "Downstream", "start_date": "2026-12-07", "due_date": "2026-12-08"},
    )

    mark = last_event_id(sg)
    sg.create("TaskDependency", {"task": t2, "dependent_task": t1, "offset_days": 0})
    dep_evts = events_since(sg, mark)
    assert any(e["event_type"] == "Shotgun_TaskDependency_New" for e in dep_evts)
    t2_resched = [
        e for e in dep_evts
        if e["event_type"] == "Shotgun_Task_Change"
        and e["entity"]
        and e["entity"]["id"] == t2["id"]
        and e["attribute_name"] in ("start_date", "due_date")
    ]
    assert len(t2_resched) >= 2

    # Updating upstream due_date cascades and logs changes on downstream task.
    mark = last_event_id(sg)
    sg.update("Task", t1["id"], {"due_date": "2026-12-11"})
    casc_evts = events_since(sg, mark)
    t1_changes = [e["attribute_name"] for e in casc_evts if e["entity"] and e["entity"]["id"] == t1["id"]]
    t2_changes = [e["attribute_name"] for e in casc_evts if e["entity"] and e["entity"]["id"] == t2["id"]]
    assert "due_date" in t1_changes
    assert "start_date" in t2_changes
    assert "due_date" in t2_changes

    # work_schedule_update logs WorkDayRule creation & attribute changes.
    mark = last_event_id(sg)
    sg.work_schedule_update("2026-12-25", False, description="Holiday", project=proj)
    ws_evts = events_since(sg, mark)
    assert any(e["event_type"] == "Shotgun_WorkDayRule_New" for e in ws_evts)
    assert any(
        e["event_type"] == "Shotgun_WorkDayRule_Change" and e["attribute_name"] == "description"
        for e in ws_evts
    )


def test_dependency_moves_log_inventory_date(env):
    """Log inventory_date changes from dependency placement, as observed on a real site.

    The reference logged ``inventory_date`` when a dependency placed a Task,
    when an upstream move shifted it, and when an upstream move changed only
    the placement of a pinned Task, each time before the dates it moved.
    """
    sg, _script_sg, _caller, _api_user = env
    proj = sg.create("Project", {"name": "InventoryProj"})
    upstream = sg.create("Task", {
        "project": proj, "content": "Upstream", "start_date": "2035-06-04", "due_date": "2035-06-05",
    })
    downstream = sg.create("Task", {"project": proj, "content": "Downstream", "duration": 960,
                                    "upstream_tasks": [upstream]})
    sg.update("Task", upstream["id"], {"due_date": "2035-06-07"})
    sg.update("Task", downstream["id"], {"pinned": True})
    sg.update("Task", upstream["id"], {"due_date": "2035-06-11"})
    changes = [
        (event["attribute_name"], event["meta"]["old_value"], event["meta"]["new_value"])
        for event in sg.find("EventLogEntry", [["entity", "is", downstream]], ["attribute_name", "meta"],
                             order=[{"field_name": "id", "direction": "asc"}])
        if event["attribute_name"] == "inventory_date"
    ]
    assert changes == [
        ("inventory_date", None, "2035-06-06"),
        ("inventory_date", "2035-06-06", "2035-06-08"),
        ("inventory_date", "2035-06-08", "2035-06-12"),
    ]


def test_schema_field_and_upload_and_noop_rpc_events(env, tmp_path: Path):
    """Verify schema field changes, file/thumbnail uploads, and non-logging RPCs."""
    sg, _script_sg, caller, _api_user = env
    proj = sg.create("Project", {"name": "SchemaUploadProj"})
    shot = sg.create("Shot", {"project": proj, "code": "SH_UP"})

    # schema_field_create / update / delete emit DisplayColumn events.
    mark = last_event_id(sg)
    field_name = sg.schema_field_create("Asset", "text", "Evt Custom")
    create_evts = events_since(sg, mark)
    assert len(create_evts) == 1
    assert create_evts[0]["event_type"] == "Shotgun_DisplayColumn_New"
    assert create_evts[0]["meta"]["entity_type"] == "DisplayColumn"
    dc_id = create_evts[0]["meta"]["entity_id"]

    mark = last_event_id(sg)
    sg.schema_field_update("Asset", field_name, {"description": "custom desc"})
    upd_evts = events_since(sg, mark)
    assert len(upd_evts) == 1
    assert upd_evts[0]["event_type"] == "Shotgun_DisplayColumn_Change"
    assert upd_evts[0]["attribute_name"] == "description"
    assert upd_evts[0]["meta"]["entity_id"] == dc_id
    assert upd_evts[0]["meta"]["new_value"] == "custom desc"

    mark = last_event_id(sg)
    sg.schema_field_delete("Asset", field_name)
    del_evts = events_since(sg, mark)
    assert [e["event_type"] for e in del_evts] == [
        "Shotgun_DisplayColumn_Change",
        "Shotgun_DisplayColumn_Retirement",
    ]
    assert del_evts[0]["attribute_name"] == "retirement_date"
    assert del_evts[1]["meta"]["entity_id"] == dc_id
    assert del_evts[1]["meta"]["display_name"] == field_name

    # Upload file & thumbnail.
    txt_path = tmp_path / "hello.txt"
    txt_path.write_bytes(b"hello attachment")
    png_path = tmp_path / "thumb.png"
    png_path.write_bytes(PNG_1X1)

    mark = last_event_id(sg)
    att_id = sg.upload("Shot", shot["id"], str(txt_path))
    up_evts = events_since(sg, mark)
    assert any(
        e["event_type"] == "Shotgun_Attachment_New" and e["meta"]["entity_id"] == att_id
        for e in up_evts
    )

    asset = sg.create("Asset", {"project": proj, "code": "AS_UP"})
    mark = last_event_id(sg)
    thumb_id = sg.upload_thumbnail("Asset", asset["id"], str(png_path))
    thumb_evts = events_since(sg, mark)
    assert len(thumb_evts) == 1
    assert thumb_evts[0]["event_type"] == "Shotgun_Asset_Change"
    assert thumb_evts[0]["attribute_name"] == "image"
    assert thumb_evts[0]["meta"]["field_data_type"] == "image"
    assert thumb_evts[0]["meta"]["is_transient"] is False
    assert thumb_evts[0]["meta"]["new_value"] == thumb_id

    # follow, unfollow, and get_session_token produce 0 events (matching reference server).
    mark = last_event_id(sg)
    sg.follow(caller, shot)
    sg.unfollow(caller, shot)
    sg.get_session_token()
    assert events_since(sg, mark) == []


def test_api_user_generate_event_log_entries_toggle(env):
    """Verify ApiUser.generate_event_log_entries defaults to True and suppresses events when False."""
    sg, script_sg, _caller, api_user = env
    proj = sg.create("Project", {"name": "ScriptToggleProj"})

    # Newly created ApiUser defaults generate_event_log_entries to True.
    fetched = sg.find_one("ApiUser", [["id", "is", api_user["id"]]], ["generate_event_log_entries"])
    assert fetched["generate_event_log_entries"] is True

    # With generate_event_log_entries=False, script mutations produce 0 events.
    sg.update("ApiUser", api_user["id"], {"generate_event_log_entries": False})
    mark = last_event_id(sg)
    silent_asset = script_sg.create("Asset", {"project": proj, "code": "SilentAsset"})
    script_sg.update("Asset", silent_asset["id"], {"description": "quiet update"})
    script_sg.delete("Asset", silent_asset["id"])
    script_sg.revive("Asset", silent_asset["id"])
    silent_field = script_sg.schema_field_create("Asset", "text", "Silent Field")
    script_sg.schema_field_delete("Asset", silent_field)
    assert events_since(sg, mark) == []

    # HumanUser mutations still generate events while the script has events disabled.
    mark = last_event_id(sg)
    sg.update("Asset", silent_asset["id"], {"description": "human update"})
    human_evts = events_since(sg, mark)
    assert len(human_evts) == 1
    assert human_evts[0]["event_type"] == "Shotgun_Asset_Change"

    # Re-enabling generate_event_log_entries=True resumes event generation for the script.
    sg.update("ApiUser", api_user["id"], {"generate_event_log_entries": True})
    mark = last_event_id(sg)
    script_sg.update("Asset", silent_asset["id"], {"description": "loud update"})
    loud_evts = events_since(sg, mark)
    assert len(loud_evts) == 1
    assert loud_evts[0]["user"]["type"] == "ApiUser"
    assert loud_evts[0]["user"]["id"] == api_user["id"]
