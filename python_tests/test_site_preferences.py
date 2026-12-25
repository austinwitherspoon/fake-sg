"""Comprehensive unit and integration tests for site preferences.

Covers preference storage, sanitization during cloning, HTTP endpoints
(`/preferences/get_prefs`, `/preferences/update_prefs`), JSON-RPC
`preferences_read`, and every API behavior impacted by site preference changes.
"""

from __future__ import annotations

import http.server
import json
import sqlite3
import threading
from pathlib import Path
from typing import Any
from urllib.error import HTTPError
from urllib.parse import urlencode
from urllib.request import Request, urlopen

import pytest
from shotgun_api3 import Fault, Shotgun

from web_session import web_open


def _load_standard_schema() -> dict[str, Any]:
    """Load the tracked standard schema fixture used as a base for test databases.

    ``EventLogEntry`` is left out; tests that need event logs add their own.
    """
    path = Path(__file__).parent / "test_data" / "standard_schema.json"
    schema = json.loads(path.read_text(encoding="utf-8"))
    schema.pop("EventLogEntry", None)
    return schema


def _build_preferences_db(db_path: Path) -> None:
    """Create a self-contained SQLite database with standard entities, a footage field,
    workday scheduling tables, and full site preferences metadata.
    """
    standard = _load_standard_schema()
    # Add a custom footage field on Shot for footage preference testing.
    standard["Shot"]["fields"].append(
        {
            "name": "sg_footage",
            "data_type": "footage",
            "display_name": "Footage",
            "description": "Test footage field",
            "value_column": "sg_footage",
            "entity_type_column": None,
            "entity_id_column": None,
            "official_schema": {
                "data_type": {"value": "footage"},
                "editable": {"value": True},
                "name": {"value": "Footage"},
                "properties": {"default_value": {"value": None}},
            },
            "javascript_schema": {
                "data_type": "footage",
                "editable": True,
                "column_name": "sg_footage",
            },
            "inferred_schema": None,
        }
    )
    if "PermissionRuleSet" not in standard:
        standard["PermissionRuleSet"] = {
            "official_schema": {"name": {"value": "Permission Rule Set"}},
            "javascript_schema": None,
            "inferred_schema": None,
            "fields": [
                {"name": "id", "data_type": "number", "value_column": "id", "entity_type_column": None, "entity_id_column": None, "official_schema": {"data_type": {"value": "number"}, "editable": {"value": False}}, "javascript_schema": None, "inferred_schema": None},
                {"name": "code", "data_type": "text", "value_column": "code", "entity_type_column": None, "entity_id_column": None, "official_schema": {"data_type": {"value": "text"}, "editable": {"value": False}}, "javascript_schema": None, "inferred_schema": None},
                {"name": "display_name", "data_type": "text", "value_column": "display_name", "entity_type_column": None, "entity_id_column": None, "official_schema": {"data_type": {"value": "text"}, "editable": {"value": False}}, "javascript_schema": None, "inferred_schema": None},
                {"name": "entity_type", "data_type": "text", "value_column": "entity_type", "entity_type_column": None, "entity_id_column": None, "official_schema": {"data_type": {"value": "text"}, "editable": {"value": False}}, "javascript_schema": None, "inferred_schema": None},
                {"name": "cached_display_name", "data_type": "text", "value_column": "cached_display_name", "entity_type_column": None, "entity_id_column": None, "official_schema": {"data_type": {"value": "text"}, "editable": {"value": False}}, "javascript_schema": None, "inferred_schema": None},
            ],
        }
    if "ApiUser" not in standard:
        standard["ApiUser"] = {
            "official_schema": {"name": {"value": "Script"}},
            "javascript_schema": None,
            "inferred_schema": None,
            "fields": [
                {"name": "id", "data_type": "number", "value_column": "id", "entity_type_column": None, "entity_id_column": None, "official_schema": {"data_type": {"value": "number"}, "editable": {"value": False}}, "javascript_schema": None, "inferred_schema": None},
                {"name": "firstname", "data_type": "text", "value_column": "firstname", "entity_type_column": None, "entity_id_column": None, "official_schema": {"data_type": {"value": "text"}, "editable": {"value": True}}, "javascript_schema": None, "inferred_schema": None},
                {"name": "cached_display_name", "data_type": "text", "value_column": "cached_display_name", "entity_type_column": None, "entity_id_column": None, "official_schema": {"data_type": {"value": "text"}, "editable": {"value": False}}, "javascript_schema": None, "inferred_schema": None},
                {"name": "permission_rule_set", "data_type": "entity", "value_column": None, "entity_type_column": "permission_rule_set_type", "entity_id_column": "permission_rule_set_id", "official_schema": {"data_type": {"value": "entity"}, "editable": {"value": True}, "properties": {"valid_types": {"value": ["PermissionRuleSet"]}}}, "javascript_schema": None, "inferred_schema": None},
            ],
        }
    if "Step" not in standard:
        standard["Step"] = {
            "official_schema": {"name": {"value": "Pipeline Step"}},
            "javascript_schema": None,
            "inferred_schema": None,
            "fields": [
                {"name": "id", "data_type": "number", "value_column": "id", "entity_type_column": None, "entity_id_column": None, "official_schema": {"data_type": {"value": "number"}, "editable": {"value": False}}, "javascript_schema": None, "inferred_schema": None},
                {"name": "code", "data_type": "text", "value_column": "code", "entity_type_column": None, "entity_id_column": None, "official_schema": {"data_type": {"value": "text"}, "editable": {"value": True}}, "javascript_schema": None, "inferred_schema": None},
                {"name": "entity_type", "data_type": "entity_type", "value_column": "entity_type", "entity_type_column": None, "entity_id_column": None, "official_schema": {"data_type": {"value": "entity_type"}, "editable": {"value": True}}, "javascript_schema": None, "inferred_schema": None},
                {"name": "cached_display_name", "data_type": "text", "value_column": "cached_display_name", "entity_type_column": None, "entity_id_column": None, "official_schema": {"data_type": {"value": "text"}, "editable": {"value": False}}, "javascript_schema": None, "inferred_schema": None},
            ],
        }
    if "WorkDayRule" not in standard:
        standard["WorkDayRule"] = {
            "official_schema": {"name": {"value": "Work Day Rule"}},
            "javascript_schema": None,
            "inferred_schema": None,
            "fields": [
                {"name": "id", "data_type": "number", "value_column": "id", "entity_type_column": None, "entity_id_column": None, "official_schema": {"data_type": {"value": "number"}, "editable": {"value": False}}, "javascript_schema": None, "inferred_schema": None},
                {"name": "day_of_week", "data_type": "number", "value_column": "day_of_week", "entity_type_column": None, "entity_id_column": None, "official_schema": {"data_type": {"value": "number"}, "editable": {"value": True}}, "javascript_schema": None, "inferred_schema": None},
                {"name": "working", "data_type": "checkbox", "value_column": "working", "entity_type_column": None, "entity_id_column": None, "official_schema": {"data_type": {"value": "checkbox"}, "editable": {"value": True}}, "javascript_schema": None, "inferred_schema": None},
                {"name": "start_date", "data_type": "date", "value_column": "start_date", "entity_type_column": None, "entity_id_column": None, "official_schema": {"data_type": {"value": "date"}, "editable": {"value": True}}, "javascript_schema": None, "inferred_schema": None},
                {"name": "end_date", "data_type": "date", "value_column": "end_date", "entity_type_column": None, "entity_id_column": None, "official_schema": {"data_type": {"value": "date"}, "editable": {"value": True}}, "javascript_schema": None, "inferred_schema": None},
                {"name": "precedence", "data_type": "number", "value_column": "precedence", "entity_type_column": None, "entity_id_column": None, "official_schema": {"data_type": {"value": "number"}, "editable": {"value": True}}, "javascript_schema": None, "inferred_schema": None},
                {"name": "description", "data_type": "text", "value_column": "description", "entity_type_column": None, "entity_id_column": None, "official_schema": {"data_type": {"value": "text"}, "editable": {"value": True}}, "javascript_schema": None, "inferred_schema": None},
                {"name": "cached_display_name", "data_type": "text", "value_column": "cached_display_name", "entity_type_column": None, "entity_id_column": None, "official_schema": {"data_type": {"value": "text"}, "editable": {"value": False}}, "javascript_schema": None, "inferred_schema": None},
                {"name": "project", "data_type": "entity", "value_column": None, "entity_type_column": "project_type", "entity_id_column": "project_id", "official_schema": {"data_type": {"value": "entity"}, "editable": {"value": True}, "properties": {"valid_types": {"value": ["Project"]}}}, "javascript_schema": None, "inferred_schema": None},
                {"name": "user", "data_type": "entity", "value_column": None, "entity_type_column": "user_type", "entity_id_column": "user_id", "official_schema": {"data_type": {"value": "entity"}, "editable": {"value": True}, "properties": {"valid_types": {"value": ["HumanUser"]}}}, "javascript_schema": None, "inferred_schema": None},
            ],
        }

    conn = sqlite3.connect(db_path)
    try:
        conn.executescript(
            """
            CREATE TABLE _fake_sg_entities (
                name TEXT PRIMARY KEY,
                official_schema TEXT,
                javascript_schema TEXT,
                inferred_schema TEXT,
                javascript_position INTEGER UNIQUE
            );
            CREATE TABLE _fake_sg_display_columns (
                entity_type TEXT NOT NULL,
                name TEXT NOT NULL,
                display_column_id INTEGER,
                data_type TEXT NOT NULL,
                display_name TEXT,
                description TEXT,
                value_column TEXT,
                entity_type_column TEXT,
                entity_id_column TEXT,
                official_schema TEXT,
                javascript_schema TEXT,
                inferred_schema TEXT,
                PRIMARY KEY (entity_type, name)
            );
            CREATE TABLE _fake_sg_retired_entities (
                entity_type TEXT NOT NULL,
                entity_id INTEGER NOT NULL,
                retired_by_type TEXT,
                retired_by_id INTEGER,
                retired_at TEXT,
                PRIMARY KEY (entity_type, entity_id)
            );
            CREATE TABLE _fake_sg_site_preferences (
                name TEXT PRIMARY KEY,
                value REAL NOT NULL
            );
            CREATE TABLE _fake_sg_global_workday_rules (
                day_of_week INTEGER NOT NULL,
                working INTEGER NOT NULL,
                start_date TEXT,
                end_date TEXT,
                precedence INTEGER NOT NULL,
                description TEXT
            );
            CREATE TABLE _fake_sg_site_preferences_data (
                key TEXT PRIMARY KEY,
                entry_json TEXT NOT NULL
            );
            CREATE TABLE _fake_sg_site_preferences_meta (
                key TEXT PRIMARY KEY,
                value_json TEXT NOT NULL
            );
            """
        )

        # Populate standard entities & columns.
        for entity_name, entity_def in standard.items():
            conn.execute(
                "INSERT INTO _fake_sg_entities (name, official_schema, javascript_schema, inferred_schema, "
                "javascript_position) VALUES (?, ?, ?, ?, (SELECT count(*) FROM _fake_sg_entities))",
                (
                    entity_name,
                    json.dumps(entity_def.get("official_schema"))
                    if entity_def.get("official_schema") is not None
                    else None,
                    json.dumps(entity_def.get("javascript_schema"))
                    if entity_def.get("javascript_schema") is not None
                    else None,
                    json.dumps(entity_def.get("inferred_schema"))
                    if entity_def.get("inferred_schema") is not None
                    else None,
                ),
            )
            col_defs = ['"id" INTEGER PRIMARY KEY']
            seen_cols = {"id"}
            for fdef in entity_def.get("fields", []):
                field_name = fdef["name"]
                val_col = fdef.get("value_column")
                et_col = fdef.get("entity_type_column")
                eid_col = fdef.get("entity_id_column")
                dtype = fdef["data_type"]
                conn.execute(
                    "INSERT INTO _fake_sg_display_columns "
                    "(entity_type, name, display_column_id, data_type, display_name, description, "
                    " value_column, entity_type_column, entity_id_column, "
                    " official_schema, javascript_schema, inferred_schema) "
                    "VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                    (
                        entity_name,
                        field_name,
                        fdef.get("display_column_id"),
                        dtype,
                        fdef.get("display_name"),
                        fdef.get("description"),
                        val_col,
                        et_col,
                        eid_col,
                        json.dumps(fdef.get("official_schema"))
                        if fdef.get("official_schema") is not None
                        else None,
                        json.dumps(fdef.get("javascript_schema"))
                        if fdef.get("javascript_schema") is not None
                        else None,
                        json.dumps(fdef.get("inferred_schema"))
                        if fdef.get("inferred_schema") is not None
                        else None,
                    ),
                )
                if val_col and val_col.lower() not in seen_cols:
                    seen_cols.add(val_col.lower())
                    affinity = (
                        "INTEGER"
                        if dtype in ("number", "checkbox", "duration", "footage")
                        else "REAL"
                        if dtype in ("float", "percent", "currency")
                        else "TEXT"
                    )
                    col_defs.append(f'"{val_col}" {affinity}')
                if et_col and et_col.lower() not in seen_cols:
                    seen_cols.add(et_col.lower())
                    col_defs.append(f'"{et_col}" TEXT')
                if eid_col and eid_col.lower() not in seen_cols:
                    seen_cols.add(eid_col.lower())
                    col_defs.append(f'"{eid_col}" INTEGER')
            conn.execute(f'CREATE TABLE "{entity_name}" ({", ".join(col_defs)})')

        # Seed PermissionRuleSet rows for default role tests.
        if "PermissionRuleSet" in standard:
            conn.execute(
                'INSERT INTO "PermissionRuleSet" (id, code, display_name, entity_type, cached_display_name) '
                "VALUES (6, 'api_admin', 'API Admin', 'ApiUser', 'API Admin'), "
                "       (8, 'artist', 'Artist', 'HumanUser', 'Artist'), "
                "       (9, 'manager', 'Manager', 'HumanUser', 'Manager')"
            )

        # Seed global Mon-Fri working calendar (Sunday=0, Saturday=6 non-working) and hours_per_day=8.
        conn.execute(
            "INSERT INTO _fake_sg_site_preferences (name, value) VALUES ('hours_per_day', 8.0)"
        )
        for dow in range(7):
            working = 0 if dow in (0, 6) else 1
            conn.execute(
                "INSERT INTO _fake_sg_global_workday_rules "
                "(day_of_week, working, start_date, end_date, precedence, description) "
                "VALUES (?, ?, NULL, NULL, 0, NULL)",
                (dow, working),
            )

        # Seed full site preferences.
        prefs = {
            "hours_per_day": {"value": 8.0, "default_value": 10.0, "options": "float", "display_name": "Hours in a Work Day", "description": None},
            "api_max_entities_per_page": {"value": 5000, "default_value": 5000, "options": "number", "display_name": "Max Entities Per Page", "description": None},
            "format_footage_fields": {"value": "10-05", "default_value": "10-05", "options": ["10-05", "10-5", "10+5", "10+05", "10'5&quot;", "10.3125", "165"], "display_name": "Format Footage", "description": None},
            "frames_per_foot": {"value": 16, "default_value": 16, "options": "number", "display_name": "Frames per Foot", "description": None},
            "enable_tag_list_translation": {"value": "yes", "default_value": "yes", "options": ["yes", "no"], "display_name": "Enable Tag List Translation", "description": None},
            "enable_strong_and_multi_entity_filtering": {"value": "no", "default_value": "no", "options": ["yes", "no"], "display_name": "Strong AND Multi-Entity Filtering", "description": None},
            "field_to_recalculate_on_task_schedule_changes": {"value": "due_date", "default_value": "due_date", "options": [{"value": "due_date", "display": "fields.Task.due_date"}, {"value": "duration", "display": "fields.Task.duration"}], "display_name": "Recalculate Field", "description": None},
            "enable_task_splits_with_zero_duration": {"value": "no", "default_value": "no", "options": ["yes", "no"], "display_name": "Zero Duration Splits", "description": None},
            "enforce_type_validation_polymorphic_multi_entities_fields": {"value": "no", "default_value": "no", "options": ["yes", "no"], "display_name": "Polymorphic Type Validation", "description": None},
            "enable_projects_checks_on_entity_field_updates": {"value": "no", "default_value": "no", "options": ["yes", "no"], "display_name": "Project Checks", "description": None},
            "bookings_link_people_to_projects": {"value": "yes", "default_value": "yes", "options": ["yes", "no"], "display_name": "Bookings Link People", "description": None},
            "generate_events_on_join_model_deletion": {"value": "no", "default_value": "no", "options": ["yes", "no"], "display_name": "Generate Events On Join Model Deletion", "description": None},
            "enable_ssl_urls": {"value": "no", "default_value": "no", "options": ["yes", "no"], "display_name": "Enable SSL URLs", "description": None},
            "media_expiration": {"value": 15, "default_value": 15, "options": "number", "display_name": "Media Expiration", "description": None},
            "user_default_permission_rule_set_id": {"value": 8, "default_value": -1, "options": "number", "display_name": "Default User Role", "description": None},
            "script_default_permission_rule_set_id": {"value": 6, "default_value": -1, "options": "number", "display_name": "Default Script Role", "description": None},
            "support_local_storage": {"value": "yes", "default_value": "no", "options": ["yes", "no"], "display_name": "Support Local Storage", "description": None},
            "timecode_framerate": {"value": 23.976, "default_value": 24.0, "options": "float", "display_name": "Timecode Framerate", "description": None},
            "language": {"value": "en", "default_value": "en", "options": "text", "display_name": "Language", "description": None},
            "use_assets": {"value": "yes", "default_value": "yes", "options": ["yes", "no"], "display_name": "Use Assets", "description": None},
            "api_visible_whitelisted_prefs": {
                "value": "hours_per_day,format_footage_fields,support_local_storage",
                "default_value": "hours_per_day,format_footage_fields,support_local_storage",
                "options": "textarea",
                "display_name": "Visible Prefs",
                "description": None,
            },
            "api_hidden_whitelisted_prefs": {
                "value": "timecode_framerate,language",
                "default_value": "timecode_framerate,language",
                "options": "textarea",
                "display_name": "Hidden Prefs",
                "description": None,
            },
        }
        sorted_keys = sorted(prefs.keys())
        for key, entry in prefs.items():
            conn.execute(
                "INSERT INTO _fake_sg_site_preferences_data (key, entry_json) VALUES (?, ?)",
                (key, json.dumps(entry)),
            )
        conn.execute(
            "INSERT INTO _fake_sg_site_preferences_meta (key, value_json) VALUES "
            "('sorted_keys', ?), ('ld_online', 'false'), ('ld_prefs', '[]')",
            (json.dumps(sorted_keys),),
        )
        conn.commit()
    finally:
        conn.close()


def _web_client(server_url: str) -> Shotgun:
    """Return a client whose session cookie opens fake-sg's web pages."""
    return Shotgun(server_url, script_name="test", api_key="key")


def _get_prefs(server_url: str, method: str = "GET") -> dict[str, Any]:
    """Fetch `/preferences/get_prefs` from a running fake-sg server."""
    req = Request(f"{server_url}/preferences/get_prefs", method=method)
    with web_open(req, _web_client(server_url)) as resp:
        assert resp.status == 200
        return json.loads(resp.read().decode("utf-8"))


def _update_prefs(server_url: str, **kwargs: Any) -> tuple[int, str]:
    """Submit a `POST /preferences/update_prefs` form request to fake-sg."""
    data = {"pref_type": "site"}
    data.update({k: str(v) for k, v in kwargs.items()})
    body = urlencode(data).encode("utf-8")
    req = Request(
        f"{server_url}/preferences/update_prefs",
        data=body,
        headers={"Content-Type": "application/x-www-form-urlencoded"},
        method="POST",
    )
    with web_open(req, _web_client(server_url)) as resp:
        return resp.status, resp.read().decode("utf-8")


@pytest.fixture()
def pref_env(tmp_path: Path):
    """Start an isolated fake-sg server with a fresh standard + preferences database."""
    from fake_sg import start_server

    db_path = tmp_path / "prefs.sqlite"
    _build_preferences_db(db_path)
    port = start_server(str(db_path)).port
    url = f"http://127.0.0.1:{port}"
    sg = Shotgun(url, script_name="test", api_key="key")
    return url, sg


def test_http_get_and_update_prefs_and_preferences_read(pref_env) -> None:
    """Verify `/preferences/get_prefs`, `/preferences/update_prefs`, and JSON-RPC `preferences_read`."""
    url, sg = pref_env

    # GET and POST /preferences/get_prefs return the same structure.
    data_get = _get_prefs(url, "GET")
    data_post = _get_prefs(url, "POST")
    assert data_get == data_post
    assert data_get["ld_online"] is False
    assert data_get["ld_prefs"] == []
    assert set(data_get["sorted_keys"]) == set(data_get["prefs"].keys())
    assert data_get["prefs"]["api_max_entities_per_page"]["value"] == 5000

    # Omitting pref_type returns HTTP 500 like the real server.
    bad_req = Request(
        f"{url}/preferences/update_prefs",
        data=urlencode({"api_max_entities_per_page": "100"}).encode("utf-8"),
        headers={"Content-Type": "application/x-www-form-urlencoded"},
        method="POST",
    )
    with pytest.raises(HTTPError) as exc_info:
        web_open(bad_req, sg)
    assert exc_info.value.code == 500

    # Valid update returns 200 " ", coerces numbers/floats, ignores unknown keys.
    status, body = _update_prefs(
        url,
        api_max_entities_per_page=250,
        hours_per_day=7.5,
        support_local_storage="no",
        unknown_pref_ignored="abc",
    )
    assert status == 200
    assert body == " "

    after = _get_prefs(url)
    assert after["prefs"]["api_max_entities_per_page"]["value"] == 250
    assert after["prefs"]["hours_per_day"]["value"] == 7.5
    assert after["prefs"]["support_local_storage"]["value"] == "no"
    assert "unknown_pref_ignored" not in after["prefs"]

    # preferences_read([]) returns only api_visible_whitelisted_prefs with yes/no as bools.
    visible = sg.preferences_read()
    assert visible == {
        "hours_per_day": 7.5,
        "format_footage_fields": "10-05",
        "support_local_storage": False,
    }

    # preferences_read(named) returns visible + hidden whitelisted, omits non-whitelisted/unknown.
    named = sg.preferences_read(
        ["timecode_framerate", "language", "api_max_entities_per_page", "does_not_exist"]
    )
    assert named == {"timecode_framerate": 23.976, "language": "en"}

    # Missing prefs faults with Shotgun's exact message.
    auth = {"script_name": "test", "script_key": "key"}
    rpc_req = Request(
        f"{url}/api3/json",
        data=json.dumps({"method_name": "preferences_read", "params": [auth, {}]}).encode("utf-8"),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    with urlopen(rpc_req) as resp:
        payload = json.loads(resp.read().decode("utf-8"))
    assert payload["exception"] is True
    assert payload["message"] == "API preferences_read() 'prefs' must be an array."


def test_api_max_entities_per_page(pref_env) -> None:
    """Enforce `api_max_entities_per_page` dynamically when changed."""
    url, sg = pref_env
    for i in range(3):
        sg.create("Project", {"name": f"MaxPageProj_{i}"})

    def _read_page(page_size: int) -> dict[str, Any]:
        return sg._call_rpc(
            "read",
            {
                "type": "Project",
                "return_fields": ["id"],
                "filters": {"logical_operator": "and", "conditions": []},
                "return_only": "active",
                "paging": {"entities_per_page": page_size, "current_page": 1},
            },
        )

    # Default 5000 rejects 5001 with Shotgun's exact fault format.
    with pytest.raises(Fault) as exc_info:
        _read_page(5001)
    assert "API read() 'paging' 'entities_per_page' > 5000 (maximum):" in str(exc_info.value)

    # Lowering to 2 rejects 3 and allows 2.
    _update_prefs(url, api_max_entities_per_page=2)
    with pytest.raises(Fault) as exc_info:
        _read_page(3)
    assert "API read() 'paging' 'entities_per_page' > 2 (maximum):" in str(exc_info.value)
    assert len(_read_page(2)["entities"]) == 2

    # Raising back to 10 allows 3.
    _update_prefs(url, api_max_entities_per_page=10)
    assert len(_read_page(10)["entities"]) == 3


def test_footage_formatting_parsing_and_filtering(pref_env) -> None:
    """Verify `format_footage_fields` and `frames_per_foot` across reads, writes, and filters."""
    url, sg = pref_env
    proj = sg.create("Project", {"name": "FootageProj"})
    shot = sg.create("Shot", {"code": "SH010", "project": proj, "sg_footage": 165})
    assert shot["sg_footage"] == "10-05"

    # All 7 format options on 165 frames (fpf=16).
    expected_formats = {
        "10-05": "10-05",
        "10-5": "10-5",
        "10+05": "10+05",
        "10+5": "10+5",
        '10\'5"': '10\'5"',
        "10.3125": "10.3125",
        "165": 165,
        "10'5&quot;": 165,
    }
    for fmt, expected in expected_formats.items():
        _update_prefs(url, format_footage_fields=fmt)
        found = sg.find_one("Shot", [["id", "is", shot["id"]]], ["sg_footage"])
        assert found["sg_footage"] == expected, f"Mismatch for format {fmt!r}"

    # Negative frame counts use Euclidean divmod like Ruby.
    _update_prefs(url, format_footage_fields="10-05", frames_per_foot=16)
    for frames, expected in [(0, "0-00"), (5, "0-05"), (16, "1-00"), (-5, "-1-11"), (-165, "-11-11")]:
        updated = sg.update("Shot", shot["id"], {"sg_footage": frames})
        assert updated["sg_footage"] == expected

    # All input write forms parse into 165 frames -> "10-05".
    for raw_input in [165, "10-05", "10-5", "10+05", "10+5", '10\'5"', "10.3125", "165"]:
        updated = sg.update("Shot", shot["id"], {"sg_footage": raw_input})
        assert updated["sg_footage"] == "10-05", f"Failed parsing {raw_input!r}"

    # Float input multiplies by frames_per_foot; invalid string coerces to 0; empty/None clears.
    assert sg.update("Shot", shot["id"], {"sg_footage": 10.5})["sg_footage"] == "10-08"
    assert sg.update("Shot", shot["id"], {"sg_footage": "not_footage"})["sg_footage"] == "0-00"
    assert sg.update("Shot", shot["id"], {"sg_footage": ""})["sg_footage"] is None
    assert sg.update("Shot", shot["id"], {"sg_footage": None})["sg_footage"] is None

    # Changing frames_per_foot immediately changes formatting and parsing.
    _update_prefs(url, frames_per_foot=20, format_footage_fields="10-05")
    assert sg.update("Shot", shot["id"], {"sg_footage": 165})["sg_footage"] == "8-05"
    assert sg.update("Shot", shot["id"], {"sg_footage": "8-05"})["sg_footage"] == "8-05"

    # Filtering compares integer frame counts; formatted strings do not match.
    assert len(sg.find("Shot", [["id", "is", shot["id"]], ["sg_footage", "is", 165]])) == 1
    assert len(sg.find("Shot", [["id", "is", shot["id"]], ["sg_footage", "is", "8-05"]])) == 0
    assert len(sg.find("Shot", [["id", "is", shot["id"]], ["sg_footage", "greater_than", 100]])) == 1
    assert len(sg.find("Shot", [["id", "is", shot["id"]], ["sg_footage", "between", [100, 200]]])) == 1


def test_enable_tag_list_translation(pref_env) -> None:
    """Verify `tag_list` reads, filters, and writes with `enable_tag_list_translation` on and off."""
    url, sg = pref_env
    proj = sg.create("Project", {"name": "TagProj"})
    tag = sg.create("Tag", {"name": "hero"})
    shot = sg.create("Shot", {"code": "SH_TAG", "project": proj, "tags": [tag]})

    # ON (default): tag_list returns names; requesting both tags and tag_list returns only tag_list.
    res_both = sg.find_one("Shot", [["id", "is", shot["id"]]], ["tags", "tag_list"])
    assert res_both == {"type": "Shot", "id": shot["id"], "tag_list": ["hero"]}

    # Names find the active Tags they name, in any case; unknown names are dropped.
    mine = ["id", "is", shot["id"]]
    for relation, value, found in (
        ("is", "hero", 1), ("is", " HERO ", 1), ("is_not", "hero", 0), ("in", ["hero", "nope"], 1),
        ("not_in", ["hero"], 0),
    ):
        assert len(sg.find("Shot", [mine, ["tag_list", relation, value]])) == found, (relation, value)
        summary = sg.summarize("Shot", [mine, ["tag_list", relation, value]], [{"field": "id", "type": "count"}])
        assert summary["summaries"]["id"] == found, (relation, value)
    with pytest.raises(Fault) as exc_info:
        sg.find("Shot", [["tag_list", "is", "nope"]])
    assert str(exc_info.value) == "API read() 'is' 'relation' expects a 1-element array:\n[]"
    with pytest.raises(Fault, match="Name List must be a string or array of strings"):
        sg.find("Shot", [["tag_list", "in", ["hero", None]]])
    assert sg.find("Shot", [["id", "is", shot["id"]], ["tag_list", "is", None]]) == []
    assert len(sg.find("Shot", [["id", "is", shot["id"]], ["tag_list", "name_is", "hero"]])) == 1

    # Passing a Tag dict to tag_list filter faults like Shotgun.
    with pytest.raises(Fault) as exc_info:
        sg.find("Shot", [["tag_list", "is", tag]])
    assert "Name List must be a string or array of strings" in str(exc_info.value)

    # Updating tag_list with string names creates missing tags and links them.
    sg.update("Shot", shot["id"], {"tag_list": ["hero", "fx"]})
    after_write = sg.find_one("Shot", [["id", "is", shot["id"]]], ["tag_list"])
    assert set(after_write["tag_list"]) == {"hero", "fx"}

    # OFF: tag_list is omitted from return fields and faults in filters and writes.
    _update_prefs(url, enable_tag_list_translation="no")
    res_off = sg.find_one("Shot", [["id", "is", shot["id"]]], ["tags", "tag_list"])
    assert "tag_list" not in res_off
    assert len(res_off["tags"]) == 2

    with pytest.raises(Fault) as exc_info:
        sg.find("Shot", [["tag_list", "is", "hero"]])
    assert "Shot.tag_list doesn't exist" in str(exc_info.value)

    with pytest.raises(Fault) as exc_info:
        sg.update("Shot", shot["id"], {"tag_list": ["hero"]})
    assert "Shot.tag_list doesn't exist" in str(exc_info.value)


def test_enable_strong_and_multi_entity_filtering(pref_env) -> None:
    """Verify sibling dotted multi-entity AND conditions with strong AND filtering off vs on."""
    url, sg = pref_env
    proj = sg.create("Project", {"name": "StrongAndProj"})
    asset_a_ip = sg.create("Asset", {"code": "Hero", "sg_status_list": "ip", "project": proj})
    asset_b_fin = sg.create("Asset", {"code": "Prop", "sg_status_list": "fin", "project": proj})
    asset_c_both = sg.create("Asset", {"code": "Hero", "sg_status_list": "fin", "project": proj})

    shot_split = sg.create(
        "Shot", {"code": "SH_SPLIT", "project": proj, "assets": [asset_a_ip, asset_b_fin]}
    )
    shot_same = sg.create(
        "Shot", {"code": "SH_SAME", "project": proj, "assets": [asset_c_both]}
    )

    filters = [
        ["project", "is", proj],
        ["assets.Asset.code", "is", "Hero"],
        ["assets.Asset.sg_status_list", "is", "fin"],
    ]

    # OFF (default): matches both shots (different assets satisfy each condition on shot_split).
    weak_ids = {r["id"] for r in sg.find("Shot", filters, ["id"])}
    assert weak_ids == {shot_split["id"], shot_same["id"]}

    # ON: matches only shot_same (same Asset satisfies both code="Hero" and status="fin").
    _update_prefs(url, enable_strong_and_multi_entity_filtering="yes")
    strong_ids = {r["id"] for r in sg.find("Shot", filters, ["id"])}
    assert strong_ids == {shot_same["id"]}


def test_field_to_recalculate_on_task_schedule_changes(pref_env) -> None:
    """Verify `work_schedule_update` without `recalculate_field` follows site preference."""
    url, sg = pref_env
    proj = sg.create("Project", {"name": "SchedPrefProj"})
    # Mon 2026-06-01 to Wed 2026-06-03 = 3 working days = 1440 minutes (8h/day).
    task = sg.create(
        "Task",
        {
            "content": "T1",
            "project": proj,
            "start_date": "2026-06-01",
            "due_date": "2026-06-03",
        },
        return_fields=["id", "duration", "due_date"],
    )
    assert task["duration"] == 1440

    # Default (due_date): marking Tue 2026-06-02 non-working pushes due_date to Thu 2026-06-04.
    sg.work_schedule_update("2026-06-02", working=False, project=proj)
    t1 = sg.find_one("Task", [["id", "is", task["id"]]], ["due_date", "duration"])
    assert t1["due_date"] == "2026-06-04"
    assert t1["duration"] == 1440

    # Switch preference to duration: marking Wed 2026-06-03 non-working shortens duration instead!
    _update_prefs(url, field_to_recalculate_on_task_schedule_changes="duration")
    sg.work_schedule_update("2026-06-03", working=False, project=proj)
    t2 = sg.find_one("Task", [["id", "is", task["id"]]], ["due_date", "duration"])
    assert t2["due_date"] == "2026-06-04"
    assert t2["duration"] == 960


def test_enable_task_splits_with_zero_duration(pref_env) -> None:
    """Verify 0-working-day split segments follow `enable_task_splits_with_zero_duration`."""
    url, sg = pref_env
    proj = sg.create("Project", {"name": "SplitZeroProj"})
    task = sg.create("Task", {"content": "SplitT", "project": proj})
    # Segment 1: Mon-Tue (2 working days); Segment 2: Sat-Sun (0 working days).
    zero_splits = [
        {"start": "2026-06-01", "end": "2026-06-02"},
        {"start": "2026-06-06", "end": "2026-06-07"},
    ]

    # OFF (default): faults with 0 working days error.
    with pytest.raises(Fault) as exc_info:
        sg.update("Task", task["id"], {"splits": zero_splits})
    assert "The split date segment 2 has 0 working days" in str(exc_info.value)

    # ON: accepted with 0 working days on segment 2.
    _update_prefs(url, enable_task_splits_with_zero_duration="yes")
    sg.update("Task", task["id"], {"splits": zero_splits})
    t_saved = sg.find_one("Task", [["id", "is", task["id"]]], ["duration", "split_durations"])
    assert t_saved["duration"] == 960
    assert t_saved["split_durations"] == [2, 3, 0]

    # Turning back OFF causes subsequent split writes to fail again.
    _update_prefs(url, enable_task_splits_with_zero_duration="no")
    with pytest.raises(Fault) as exc_info:
        sg.update("Task", task["id"], {"splits": zero_splits})
    assert "The split date segment 2 has 0 working days" in str(exc_info.value)


def test_enforce_type_validation_polymorphic_multi_entities_fields(pref_env) -> None:
    """Verify polymorphic multi-entity type checks when preference is off vs on."""
    url, sg = pref_env
    proj = sg.create("Project", {"name": "PolyProj"})
    step = sg.create("Step", {"code": "Anim", "entity_type": "Shot"})
    shot = sg.create("Shot", {"code": "SH_POLY", "project": proj})

    # OFF (default): Step (outside Note.note_links valid_types) is accepted.
    note = sg.create("Note", {"subject": "PolyNote", "project": proj, "note_links": [step]})
    assert note["note_links"][0]["type"] == "Step"

    # ON: creating or adding Step faults with Invalid entity type: Step.
    _update_prefs(url, enforce_type_validation_polymorphic_multi_entities_fields="yes")
    with pytest.raises(Fault) as exc_info:
        sg.create("Note", {"subject": "PolyNote2", "project": proj, "note_links": [step]})
    assert "Invalid entity type: Step" in str(exc_info.value)

    # Keeping an already-linked Step unchanged does not fault; adding a new invalid one does.
    sg.update("Note", note["id"], {"note_links": [step, shot]})
    note2 = sg.create("Note", {"subject": "PolyNote3", "project": proj, "note_links": [shot]})
    with pytest.raises(Fault) as exc_info:
        sg.update("Note", note2["id"], {"note_links": [step]})
    assert "Invalid entity type: Step" in str(exc_info.value)


def test_enable_projects_checks_on_entity_field_updates(pref_env) -> None:
    """Verify cross-project link rejection on single-entity and multi-entity fields."""
    url, sg = pref_env
    p1 = sg.create("Project", {"name": "CrossP1"})
    p2 = sg.create("Project", {"name": "CrossP2"})
    shot1 = sg.create("Shot", {"code": "S1", "project": p1})
    shot2 = sg.create("Shot", {"code": "S2", "project": p2})
    asset1 = sg.create("Asset", {"code": "A1", "project": p1})
    asset2 = sg.create("Asset", {"code": "A2", "project": p2})

    # OFF (default): cross-project links are allowed.
    t_ok = sg.create("Task", {"content": "CrossOK", "project": p1, "entity": shot2})
    assert t_ok["entity"]["id"] == shot2["id"]
    sg.update("Shot", shot1["id"], {"assets": [asset2]})

    # ON: cross-project single-entity and multi-entity links fault with Value is not legal.
    _update_prefs(url, enable_projects_checks_on_entity_field_updates="yes")
    with pytest.raises(Fault) as exc_info:
        sg.create("Task", {"content": "CrossFail", "project": p1, "entity": shot2})
    assert "Value is not legal." in str(exc_info.value)

    t_same = sg.create("Task", {"content": "SameOK", "project": p1, "entity": shot1})
    with pytest.raises(Fault) as exc_info:
        sg.update("Task", t_same["id"], {"entity": shot2})
    assert "Value is not legal." in str(exc_info.value)

    shot1_clean = sg.create("Shot", {"code": "S1_CLEAN", "project": p1})
    with pytest.raises(Fault) as exc_info:
        sg.update("Shot", shot1_clean["id"], {"assets": [asset2]})
    assert "Value is not legal." in str(exc_info.value)

    # Same-project multi-entity link still succeeds.
    sg.update("Shot", shot1_clean["id"], {"assets": [asset1]})


def test_bookings_link_people_to_projects(pref_env) -> None:
    """Verify Booking create/update links and unlinks HumanUser.projects based on preference."""
    url, sg = pref_env
    p1 = sg.create("Project", {"name": "BookP1"})
    p2 = sg.create("Project", {"name": "BookP2"})
    p3 = sg.create("Project", {"name": "BookP3"})
    user = sg.create("HumanUser", {"login": "book_user", "firstname": "Book", "lastname": "User"})

    # ON (default): creating a Booking adds project to HumanUser.projects.
    b1 = sg.create(
        "Booking",
        {"user": user, "project": p1, "start_date": "2026-06-01", "end_date": "2026-06-02"},
    )
    u1 = sg.find_one("HumanUser", [["id", "is", user["id"]]], ["projects"])
    assert [p["id"] for p in u1["projects"]] == [p1["id"]]

    # Updating Booking from p1 to p2 adds p2 and removes p1 (no other booking in p1).
    sg.update("Booking", b1["id"], {"project": p2})
    u2 = sg.find_one("HumanUser", [["id", "is", user["id"]]], ["projects"])
    assert [p["id"] for p in u2["projects"]] == [p2["id"]]

    # OFF: creating a Booking in p3 does not link p3 to the user.
    _update_prefs(url, bookings_link_people_to_projects="no")
    sg.create(
        "Booking",
        {"user": user, "project": p3, "start_date": "2026-06-03", "end_date": "2026-06-04"},
    )
    u3 = sg.find_one("HumanUser", [["id", "is", user["id"]]], ["projects"])
    assert [p["id"] for p in u3["projects"]] == [p2["id"]]


def test_default_permission_rule_set_ids(pref_env) -> None:
    """Verify new HumanUser and ApiUser records receive default roles from preferences."""
    url, sg = pref_env

    # Default preferences (8 for HumanUser, 6 for ApiUser).
    u1 = sg.create(
        "HumanUser",
        {"login": "role_u1", "firstname": "Role", "lastname": "One"},
        return_fields=["id", "permission_rule_set"],
    )
    assert u1["permission_rule_set"]["id"] == 8

    s1 = sg.create(
        "ApiUser",
        {"firstname": "role_script_1"},
        return_fields=["id", "permission_rule_set"],
    )
    assert s1["permission_rule_set"]["id"] == 6

    # Changing user_default_permission_rule_set_id to 9 assigns Manager.
    _update_prefs(url, user_default_permission_rule_set_id=9)
    u2 = sg.create(
        "HumanUser",
        {"login": "role_u2", "firstname": "Role", "lastname": "Two"},
        return_fields=["id", "permission_rule_set"],
    )
    assert u2["permission_rule_set"]["id"] == 9

    # Explicit permission_rule_set overrides the default when editable (ApiUser).
    s2 = sg.create(
        "ApiUser",
        {
            "firstname": "role_script_2",
            "permission_rule_set": {"type": "PermissionRuleSet", "id": 8},
        },
        return_fields=["id", "permission_rule_set"],
    )
    assert s2["permission_rule_set"]["id"] == 8

    # Setting default to -1 leaves permission_rule_set unset.
    _update_prefs(url, user_default_permission_rule_set_id=-1)
    u4 = sg.create(
        "HumanUser",
        {"login": "role_u4", "firstname": "Role", "lastname": "Four"},
        return_fields=["id", "permission_rule_set"],
    )
    assert u4["permission_rule_set"] is None


def test_use_entity_preference_disables_entity(pref_env) -> None:
    """Verify disabling an entity via `use_<plural>=no` rejects reads and writes."""
    url, sg = pref_env
    proj = sg.create("Project", {"name": "UseEntProj"})
    sg.create("Asset", {"code": "A_ENABLED", "project": proj})

    _update_prefs(url, use_assets="no")
    with pytest.raises(Fault) as exc_info:
        sg.find("Asset", [], ["id"])
    assert "invalid/missing string entity 'type'" in str(exc_info.value)

    with pytest.raises(Fault) as exc_info:
        sg.create("Asset", {"code": "A_DISABLED", "project": proj})
    assert "invalid/missing string entity 'type'" in str(exc_info.value)

    _update_prefs(url, use_assets="yes")
    assert len(sg.find("Asset", [], ["id"])) == 1


def test_clone_schema_keeps_only_allowlisted_preferences(tmp_path: Path) -> None:
    """Verify cloning keeps only the preferences fake-sg uses from
    `/preferences/get_prefs`, dropping credentials, certificates, and other settings.
    """
    from fake_sg import clone_schema, start_server

    mock_get_prefs = {
        "sorted_keys": [
            "api_max_entities_per_page",
            "email_notifications_sender",
            "email_smtp_password",
            "jwt_secret_key",
            "license",
            "saml_certificate",
            "support_local_storage",
        ],
        "prefs": {
            "api_max_entities_per_page": {"value": 1234, "default_value": 5000, "options": "number"},
            "email_notifications_sender": {"value": "alerts@secret-studio.com", "default_value": "noreply@shotgun.com", "options": "text"},
            "email_smtp_password": {"value": "s3cr3t-smtp-pw", "default_value": "", "options": "text"},
            "jwt_secret_key": {"value": "top-secret-jwt", "default_value": "", "options": "text"},
            "license": {"value": "SERIAL-KEY-9999-XXXX", "default_value": "", "options": "textarea"},
            "saml_certificate": {"value": ["-----BEGIN CERTIFICATE-----SECRET"], "default_value": [], "options": "certificate"},
            "support_local_storage": {"value": "yes", "default_value": "no", "options": ["yes", "no"]},
        },
        "ld_online": False,
        "ld_prefs": [],
    }

    class MockShotgunHandler(http.server.BaseHTTPRequestHandler):
        """Serve minimal Shotgun schema + `/preferences/get_prefs` endpoints for clone testing."""

        def log_message(self, format: str, *args: Any) -> None:
            """Silence HTTP request logs during pytest runs."""

        def do_GET(self) -> None:
            """Serve `/page/reload_schema` and `/preferences/get_prefs`."""
            if self.path.startswith("/page/reload_schema"):
                payload = {
                    "schema": {
                        "entity_types": {"Project": {"display_name": "Project"}},
                        "entity_fields": {
                            "Project": {
                                "id": {"data_type": "number"},
                                "name": {"data_type": "text"},
                            }
                        },
                    }
                }
            elif self.path.startswith("/preferences/get_prefs"):
                payload = mock_get_prefs
            else:
                self.send_response(404)
                self.end_headers()
                return
            body = json.dumps(payload).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_POST(self) -> None:
            """Serve JSON-RPC schema and session calls."""
            length = int(self.headers.get("Content-Length", "0"))
            req = json.loads(self.rfile.read(length).decode("utf-8"))
            method = req.get("method_name")
            if method == "schema_read":
                payload = {"results": {"Project": {"id": {"data_type": {"value": "number"}, "editable": {"value": False}}, "name": {"data_type": {"value": "text"}, "editable": {"value": True}}}}}
            elif method == "schema_entity_read":
                payload = {"results": {"Project": {"name": {"value": "Project"}}}}
            elif method == "get_session_token":
                payload = {"session_id": "mock-session-123"}
            else:
                payload = {"results": {}}
            body = json.dumps(payload).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), MockShotgunHandler)
    port = server.server_address[1]
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        out_db = tmp_path / "cloned.sqlite"
        clone_schema(f"http://127.0.0.1:{port}", str(out_db), login="admin", password="pw")
    finally:
        server.shutdown()
        server.server_close()

    # Start fake-sg on the cloned DB and inspect `/preferences/get_prefs`.
    fake_port = start_server(str(out_db)).port
    cloned_prefs = _get_prefs(f"http://127.0.0.1:{fake_port}")["prefs"]
    assert cloned_prefs["api_max_entities_per_page"]["value"] == 1234
    assert cloned_prefs["support_local_storage"]["value"] == "yes"
    for dropped in ["license", "jwt_secret_key", "email_smtp_password", "email_notifications_sender", "saml_certificate"]:
        assert dropped not in cloned_prefs

    # Verify raw SQLite bytes contain none of the secret strings.
    raw_bytes = out_db.read_bytes()
    for secret in [b"SERIAL-KEY-9999", b"top-secret-jwt", b"s3cr3t-smtp-pw", b"secret-studio.com", b"BEGIN CERTIFICATE"]:
        assert secret not in raw_bytes


def test_generate_events_on_join_model_deletion(tmp_path: Path) -> None:
    """`generate_events_on_join_model_deletion` emits Connection change, reverse, and retirement
    EventLogEntries when removing links on exposed Connection entities, while leaving internal
    joins (like Shot.tags) unchanged.
    """
    from fake_sg import start_server
    from python_tests.test_event_log_entry import add_event_log_entry_schema

    db_path = tmp_path / "join_del_prefs.sqlite"
    _build_preferences_db(db_path)
    add_event_log_entry_schema(db_path)

    port = start_server(str(db_path)).port
    url = f"http://127.0.0.1:{port}"
    sg = Shotgun(url, script_name="prefs_test", api_key="secret")

    proj = sg.create("Project", {"name": "JoinDelProj"})
    asset = sg.create("Asset", {"code": "JoinDelAsset", "project": proj})
    shot = sg.create("Shot", {"code": "JoinDelShot", "project": proj})
    tag = sg.create("Tag", {"name": "JoinDelTag"})

    def latest_id() -> int:
        row = sg.find_one("EventLogEntry", [], ["id"], order=[{"field_name": "id", "direction": "desc"}])
        return row["id"] if row else 0

    def events_after(after_id: int) -> list[dict[str, Any]]:
        return sg.find(
            "EventLogEntry",
            [["id", "greater_than", after_id]],
            ["id", "event_type", "attribute_name", "description", "entity", "project", "meta"],
            order=[{"field_name": "id", "direction": "asc"}],
        )

    # Default ("no"): removing Shot.assets emits only Shot.assets and Asset.shots changes.
    sg.update("Shot", shot["id"], {"assets": [asset], "tags": [tag]})
    after = latest_id()
    sg.update("Shot", shot["id"], {"assets": []})
    evts_off = events_after(after)
    assert [(e["event_type"], e["attribute_name"]) for e in evts_off] == [
        ("Shotgun_Shot_Change", "assets"),
        ("Shotgun_Asset_Change", "shots"),
    ]

    # Enabled ("yes"): removing Shot.assets emits AssetShotConnection retirement_date change,
    # reverse Asset.shots and Shot.assets changes referencing AssetShotConnection.retirement_date,
    # AssetShotConnection_Retirement, followed by the normal Shot.assets and Asset.shots changes.
    _update_prefs(url, generate_events_on_join_model_deletion="yes")
    sg.update("Shot", shot["id"], {"assets": [asset]})
    conn = sg.find_one("AssetShotConnection", [["asset", "is", asset], ["shot", "is", shot]], ["id"])
    assert conn is not None

    after = latest_id()
    sg.update("Shot", shot["id"], {"assets": []})
    evts_on = events_after(after)
    assert [(e["event_type"], e["attribute_name"]) for e in evts_on] == [
        ("Shotgun_AssetShotConnection_Change", "retirement_date"),
        ("Shotgun_Asset_Change", "shots"),
        ("Shotgun_Shot_Change", "assets"),
        ("Shotgun_AssetShotConnection_Retirement", None),
        ("Shotgun_Shot_Change", "assets"),
        ("Shotgun_Asset_Change", "shots"),
    ]
    conn_change = evts_on[0]
    assert conn_change["entity"] is None
    assert conn_change["project"]["id"] == proj["id"]
    assert conn_change["meta"]["entity_type"] == "AssetShotConnection"
    assert conn_change["meta"]["entity_id"] == conn["id"]
    assert conn_change["meta"]["old_value"] is None
    assert conn_change["meta"]["new_value"].endswith(" UTC")

    assert evts_on[1]["meta"]["actual_attribute_changed"] == "AssetShotConnection.retirement_date"
    assert evts_on[1]["meta"]["original_event_log_entry_id"] == conn_change["id"]
    assert evts_on[2]["meta"]["actual_attribute_changed"] == "AssetShotConnection.retirement_date"
    assert evts_on[2]["meta"]["original_event_log_entry_id"] == conn_change["id"]

    conn_retire = evts_on[3]
    assert conn_retire["entity"] is None
    assert conn_retire["project"] is None
    assert conn_retire["meta"]["type"] == "entity_retirement"
    assert conn_retire["meta"]["class_name"] == "AssetShotConnection"
    assert conn_retire["meta"]["entity_id"] == conn["id"]
    assert conn_retire["meta"]["retirement_date"] == conn_change["meta"]["new_value"]

    # Non-exposed join (Shot.tags) does not emit join-model retirement events even when enabled.
    after = latest_id()
    sg.update("Shot", shot["id"], {"tags": []})
    tag_evts = events_after(after)
    assert ("Shotgun_Shot_Change", "tags") in [
        (e["event_type"], e["attribute_name"]) for e in tag_evts
    ]
    assert not any("Retirement" in e["event_type"] for e in tag_evts)
    assert not any("Tagging" in e["event_type"] for e in tag_evts)


def test_has_feature_preferences_dynamic_toggle(tmp_path: Path) -> None:
    """Toggling `has_tasks`, `has_notes`, `has_versions`, and `has_publishes` via
    `/preferences/update_prefs` updates `schema_read` and `schema_field_read` immediately.
    """
    from fake_sg import start_server

    db_path = tmp_path / "has_prefs.sqlite"
    _build_preferences_db(db_path)

    conn = sqlite3.connect(db_path)
    try:
        # Ensure Shot has step_0, sg_versions, sg_published_files and PublishedFile exists.
        conn.execute(
            "INSERT OR IGNORE INTO _fake_sg_entities (name, official_schema, javascript_schema, inferred_schema, javascript_position) "
            "VALUES ('PublishedFile', ?, NULL, NULL, 999)",
            (json.dumps({"name": {"value": "Published File"}}),),
        )
        conn.execute(
            'CREATE TABLE IF NOT EXISTS "PublishedFile" ("id" INTEGER PRIMARY KEY, "entity_type" TEXT, "entity_id" INTEGER)'
        )
        conn.execute(
            "INSERT OR IGNORE INTO _fake_sg_display_columns "
            "(entity_type, name, data_type, value_column, entity_type_column, entity_id_column, official_schema) "
            "VALUES ('PublishedFile', 'entity', 'entity', NULL, 'entity_type', 'entity_id', ?)",
            (
                json.dumps(
                    {
                        "data_type": {"value": "entity"},
                        "editable": {"value": True},
                        "name": {"value": "Link"},
                        "properties": {"valid_types": {"value": ["Asset", "Shot"]}},
                        "visible": {"value": True},
                    }
                ),
            ),
        )
        for pref_key, val in [
            ("has_tasks", "Asset,Shot"),
            ("has_notes", "Asset,Shot,Sequence"),
            ("has_versions", "Asset,Shot"),
            ("has_publishes", "Asset,Shot"),
        ]:
            conn.execute(
                "INSERT OR REPLACE INTO _fake_sg_site_preferences_data (key, entry_json) VALUES (?, ?)",
                (
                    pref_key,
                    json.dumps(
                        {
                            "value": val,
                            "default_value": val,
                            "options": "text",
                            "display_name": pref_key,
                            "description": None,
                        }
                    ),
                ),
            )
        conn.commit()
    finally:
        conn.close()

    port = start_server(str(db_path)).port
    url = f"http://127.0.0.1:{port}"
    sg = Shotgun(url, script_name="prefs_test", api_key="secret")

    # Initially Shot has tasks/task_template/step_0, notes/open_notes/open_notes_count,
    # sg_versions, sg_published_files; Sequence only has notes.
    shot_fields = sg.schema_field_read("Shot")
    for fname in ("tasks", "task_template", "step_0", "notes", "open_notes", "open_notes_count", "sg_versions", "sg_published_files"):
        assert fname in shot_fields

    # Remove Shot from has_tasks and add Sequence to has_tasks.
    _update_prefs(url, has_tasks="Asset,Sequence")
    shot_fields = sg.schema_field_read("Shot")
    for fname in ("tasks", "task_template", "step_0"):
        assert fname not in shot_fields
    with pytest.raises(Fault, match=r"Shot\.tasks doesn't exist"):
        sg.schema_field_read("Shot", "tasks")
    seq_fields = sg.schema_field_read("Sequence")
    for fname in ("tasks", "task_template", "step_0"):
        assert fname in seq_fields
    assert sg.schema_field_read("Task", "entity")["entity"]["properties"]["valid_types"]["value"] == ["Asset", "Sequence"]
    # Built-in non-has_tasks fields like Note.tasks remain intact.
    assert "tasks" in sg.schema_field_read("Note")

    # Remove Shot from has_notes.
    _update_prefs(url, has_notes="Asset,Sequence")
    shot_fields = sg.schema_field_read("Shot")
    for fname in ("notes", "open_notes", "open_notes_count"):
        assert fname not in shot_fields
    assert sg.schema_field_read("Note", "note_links")["note_links"]["properties"]["valid_types"]["value"] == ["Asset", "Sequence"]
    # Built-in Task.notes remains intact.
    assert "notes" in sg.schema_field_read("Task")

    # Toggle has_versions and has_publishes.
    _update_prefs(url, has_versions="Asset,Sequence", has_publishes="Asset,Sequence")
    full_schema = sg.schema_read()
    assert "sg_versions" not in full_schema["Shot"]
    assert "sg_published_files" not in full_schema["Shot"]
    assert "sg_versions" in full_schema["Sequence"]
    assert "sg_published_files" in full_schema["Sequence"]
    assert full_schema["Version"]["entity"]["properties"]["valid_types"]["value"] == ["Asset", "Sequence"]
    assert full_schema["PublishedFile"]["entity"]["properties"]["valid_types"]["value"] == ["Asset", "Sequence"]


def test_enable_ssl_urls_and_media_expiration(tmp_path: Path) -> None:
    """`enable_ssl_urls` switches returned attachment and thumbnail URLs between `http://`
    and `https://`, and `media_expiration` controls signed thumbnail URL expiry and validation.
    """
    import time
    from urllib.parse import parse_qs, urlsplit

    from fake_sg import start_server
    from python_tests.test_event_log_entry import PNG_1X1

    db_path = tmp_path / "ssl_media.sqlite"
    _build_preferences_db(db_path)
    conn = sqlite3.connect(db_path)
    try:
        cols = {row[1] for row in conn.execute('PRAGMA table_info("Shot")').fetchall()}
        if "image" not in cols:
            conn.execute('ALTER TABLE "Shot" ADD COLUMN "image" TEXT')
        conn.execute(
            "UPDATE _fake_sg_display_columns SET value_column = 'image' "
            "WHERE entity_type = 'Shot' AND name = 'image'"
        )
        conn.commit()
    finally:
        conn.close()

    port = start_server(str(db_path)).port
    url = f"http://127.0.0.1:{port}"
    sg = Shotgun(url, script_name="prefs_test", api_key="secret")

    proj = sg.create("Project", {"name": "SslMediaProj"})
    shot = sg.create("Shot", {"code": "SslMediaShot", "project": proj})

    txt_path = tmp_path / "hello.txt"
    txt_path.write_text("hello world", encoding="utf-8")
    png_path = tmp_path / "tiny.png"
    png_path.write_bytes(PNG_1X1)

    att_id = sg.upload("Shot", shot["id"], str(txt_path))
    sg.upload_thumbnail("Shot", shot["id"], str(png_path))

    # Default: enable_ssl_urls=no, media_expiration=15 (minutes).
    now = int(time.time())
    att = sg.find_one("Attachment", [["id", "is", att_id]], ["this_file"])
    sh = sg.find_one("Shot", [["id", "is", shot["id"]]], ["image"])
    assert att["this_file"]["url"].startswith("http://")
    assert sh["image"].startswith("http://")

    parsed = urlsplit(sh["image"])
    qs = parse_qs(parsed.query)
    assert "AccessKeyId" in qs
    assert "Expires" in qs
    assert "Signature" in qs
    exp_15 = int(qs["Expires"][0])
    assert now + 15 * 60 - 10 <= exp_15 <= now + 15 * 60 + 10

    # Valid signed URL downloads the thumbnail JPEG.
    with urlopen(sh["image"]) as resp:
        assert resp.status == 200
        assert resp.read().startswith(b"\xff\xd8")

    # Unsigned, tampered, and expired thumbnail URLs return Shotgun's exact 403 errors.
    base_thumb_url = sh["image"].split("?")[0]
    for bad_url, expected_body in [
        (base_thumb_url, "Forbidden"),
        (sh["image"].rsplit("Signature=", 1)[0] + "Signature=invalid", "Signature did not match"),
        (
            f"{base_thumb_url}?AccessKeyId={qs['AccessKeyId'][0]}&Expires=1000000000&Signature={qs['Signature'][0]}",
            "Url Expired",
        ),
    ]:
        with pytest.raises(HTTPError) as exc_info:
            urlopen(bad_url)
        assert exc_info.value.code == 403
        assert exc_info.value.read().decode("utf-8") == expected_body

    # Updating media_expiration to 60 increases Expires by ~45 minutes.
    _update_prefs(url, media_expiration="60")
    sh_60 = sg.find_one("Shot", [["id", "is", shot["id"]]], ["image"])
    exp_60 = int(parse_qs(urlsplit(sh_60["image"]).query)["Expires"][0])
    assert 44 * 60 <= exp_60 - exp_15 <= 46 * 60

    # Enabling enable_ssl_urls switches returned URLs to https://.
    _update_prefs(url, enable_ssl_urls="yes")
    att_ssl = sg.find_one("Attachment", [["id", "is", att_id]], ["this_file"])
    sh_ssl = sg.find_one("Shot", [["id", "is", shot["id"]]], ["image"])
    assert att_ssl["this_file"]["url"].startswith("https://")
    assert sh_ssl["image"].startswith("https://")

    # Disabling enable_ssl_urls switches back to http://.
    _update_prefs(url, enable_ssl_urls="no")
    att_http = sg.find_one("Attachment", [["id", "is", att_id]], ["this_file"])
    assert att_http["this_file"]["url"].startswith("http://")


def _rpc_status(url: str, method: str, params: dict[str, Any] | None = None) -> tuple[int, Any]:
    """Send one raw JSON-RPC request and return its HTTP status and decoded body."""
    auth = {"script_name": "test", "script_key": "key"}
    body = {"method_name": method, "params": [auth, params] if params is not None else [auth]}
    request = Request(
        f"{url}/api3/json",
        data=json.dumps(body).encode("utf-8"),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    try:
        with urlopen(request) as response:
            return response.status, json.loads(response.read().decode("utf-8"))
    except HTTPError as error:
        return error.code, None


def test_malformed_stored_preferences_are_reported(pref_env, tmp_path: Path) -> None:
    """Report undecodable preference storage instead of serving Shotgun defaults.

    A malformed `api_max_entities_per_page` entry once made `info()` report the
    5000 default. Every preference consumer now fails with HTTP 500, writes
    leave the database untouched, and repairing the entry restores the stored value.
    """
    url, sg = pref_env
    db_path = tmp_path / "prefs.sqlite"
    project = sg.create("Project", {"name": "PrefsErrorProj"})
    # Cache the web session now: issuing one later would call the failing info().
    sg.get_session_token()

    with sqlite3.connect(db_path) as conn:
        conn.execute(
            "UPDATE _fake_sg_site_preferences_data SET entry_json = ? "
            "WHERE key = 'api_max_entities_per_page'",
            ('{"value": 7, "options": "number"',),
        )
    find = {
        "type": "Project",
        "return_fields": ["name"],
        "filters": {"logical_operator": "and", "conditions": []},
        "return_only": "active",
        "paging": {"entities_per_page": 10, "current_page": 1},
    }
    assert _rpc_status(url, "info")[0] == 500
    assert _rpc_status(url, "preferences_read", {"prefs": []})[0] == 500
    assert _rpc_status(url, "read", find)[0] == 500
    create = {"type": "Project", "fields": [{"field_name": "name", "value": "NotCreated"}]}
    assert _rpc_status(url, "create", create)[0] == 500
    update = {
        "type": "Project",
        "id": project["id"],
        "fields": [{"field_name": "name", "value": "NotRenamed"}],
    }
    assert _rpc_status(url, "update", update)[0] == 500
    get_prefs = Request(f"{url}/preferences/get_prefs")
    update_prefs = Request(
        f"{url}/preferences/update_prefs",
        data=urlencode({"pref_type": "site", "api_max_entities_per_page": "9"}).encode(),
        headers={"Content-Type": "application/x-www-form-urlencoded"},
        method="POST",
    )
    for request in (get_prefs, update_prefs):
        with pytest.raises(HTTPError) as web_error:
            web_open(request, sg)
        assert web_error.value.code == 500
    with sqlite3.connect(db_path) as conn:
        assert conn.execute(
            "SELECT entry_json FROM _fake_sg_site_preferences_data "
            "WHERE key = 'api_max_entities_per_page'"
        ).fetchone() == ('{"value": 7, "options": "number"',)

    with sqlite3.connect(db_path) as conn:
        conn.execute(
            "UPDATE _fake_sg_site_preferences_data SET entry_json = ? "
            "WHERE key = 'api_max_entities_per_page'",
            ('{"value": 7, "options": "number"}',),
        )
    status, info = _rpc_status(url, "info")
    assert status == 200
    assert info["api_max_entities_per_page"] == 7
    with sqlite3.connect(db_path) as conn:
        assert conn.execute("SELECT name FROM Project").fetchall() == [("PrefsErrorProj",)]


def test_absent_preference_tables_use_defaults(tmp_path: Path) -> None:
    """Serve Shotgun defaults when a database has no full or legacy preference tables."""
    from fake_sg import start_server

    db_path = tmp_path / "no_prefs.sqlite"
    _build_preferences_db(db_path)
    with sqlite3.connect(db_path) as conn:
        conn.executescript(
            "DROP TABLE _fake_sg_site_preferences_data;"
            "DROP TABLE _fake_sg_site_preferences_meta;"
            "DROP TABLE _fake_sg_site_preferences;"
        )
    url = start_server(str(db_path)).url
    status, info = _rpc_status(url, "info")
    assert status == 200
    assert info["api_max_entities_per_page"] == 5000
    sg = Shotgun(url, script_name="test", api_key="key")
    project = sg.create("Project", {"name": "DefaultsProj"})
    shot = sg.create("Shot", {"code": "SH010", "project": project, "sg_footage": 165})
    assert shot["sg_footage"] == "10-05"
    assert sg.preferences_read() == {}


def _add_disabled_custom_types(db_path: Path, *entity_types: str) -> None:
    """Add never-enabled custom entity types the way a clone stores them.

    Each type gets JavaScript naming metadata, an ``id``-only table, no field
    rows, and a ``use_<plural>`` preference set to ``"no"``.
    """
    conn = sqlite3.connect(db_path)
    try:
        for entity_type in entity_types:
            prefix, number = entity_type[:-2], entity_type[-2:]
            words = {
                "CustomEntity": "Custom Entity",
                "CustomNonProjectEntity": "Custom Non Project Entity",
                "CustomThreadedEntity": "Custom Threaded Entity",
            }[prefix]
            singular = words.lower().replace(" ", "_") + number
            javascript = {
                "name": entity_type,
                "name_underscored": singular,
                "name_pluralized_underscored": f"{singular}s",
                "display_name": f"{words}{number}",
                "enabled": False,
                "fields_sorted_by_display_name": [],
            }
            conn.execute(
                "INSERT INTO _fake_sg_entities (name, official_schema, javascript_schema, "
                "inferred_schema, javascript_position) "
                "VALUES (?, NULL, ?, NULL, (SELECT count(*) FROM _fake_sg_entities))",
                (entity_type, json.dumps(javascript)),
            )
            conn.execute(f'CREATE TABLE "{entity_type}" ("id" INTEGER PRIMARY KEY)')
            entry = {
                "value": "no", "default_value": "no", "options": ["yes", "no"],
                "display_name": f"Use {words}{number}", "description": None,
            }
            conn.execute(
                "INSERT INTO _fake_sg_site_preferences_data (key, entry_json) VALUES (?, ?)",
                (f"use_{singular}s", json.dumps(entry)),
            )
        conn.commit()
    finally:
        conn.close()


@pytest.fixture()
def enablement_env(tmp_path: Path):
    """Start a server whose site has disabled, never-enabled custom entity types."""
    from fake_sg import start_server

    db_path = tmp_path / "enable.sqlite"
    _build_preferences_db(db_path)
    _add_disabled_custom_types(
        db_path, "CustomEntity01", "CustomNonProjectEntity01", "CustomThreadedEntity01"
    )
    port = start_server(str(db_path)).port
    url = f"http://127.0.0.1:{port}"
    return url, Shotgun(url, script_name="test", api_key="key"), db_path


def test_enabling_custom_entity_creates_default_fields(enablement_env) -> None:
    """Enabling a never-used custom type gives it the reference's default fields.

    The new fields are stored in SQLite, accept writes and filters, and survive
    a server restart.
    """
    from fake_sg import start_server

    url, sg, db_path = enablement_env
    assert "CustomEntity01" not in sg.schema_entity_read()

    status, _ = _update_prefs(url, use_custom_entity01s="yes")
    assert status == 200
    assert sg.schema_entity_read()["CustomEntity01"]["name"]["value"] == "Custom Entity01"
    fields = sg.schema_field_read("CustomEntity01")
    assert {"code", "description", "project", "sg_status_list", "tags", "created_at"} <= set(fields)
    assert fields["project"]["properties"]["valid_types"]["value"] == ["Project"]
    assert fields["code"]["name"]["value"] == "Custom Entity01 Name"

    project = sg.create("Project", {"name": "Enablement"})
    record = sg.create("CustomEntity01", {"code": "first", "project": project, "description": "d"})
    found = sg.find("CustomEntity01", [["code", "is", "first"]], ["code", "description", "project"])
    assert [(row["id"], row["description"], row["project"]["id"]) for row in found] == [
        (record["id"], "d", project["id"])
    ]

    restarted = Shotgun(start_server(str(db_path)).url, script_name="test", api_key="key")
    assert restarted.find_one("CustomEntity01", [["id", "is", record["id"]]], ["code"])["code"] == "first"


def test_disabling_entity_hides_it_and_keeps_records(enablement_env) -> None:
    """Disabling a type hides it and its dependent fields; re-enabling restores both.

    Records stay in SQLite while the type is off, and the HumanUser email
    preference fields that threaded types add keep their values.
    """
    url, sg, db_path = enablement_env
    _update_prefs(url, use_custom_threaded_entity01s="yes")
    project = sg.create("Project", {"name": "Threads"})
    user = sg.create("HumanUser", {"firstname": "Pat"})
    record = sg.create(
        "CustomThreadedEntity01",
        {"code": "thread", "project": project, "sg_contents": "hello"},
    )
    assert "email_custom_threaded_entity01s" in sg.schema_field_read("HumanUser")
    sg.update("HumanUser", user["id"], {"email_custom_threaded_entity01s": True})

    _update_prefs(url, use_custom_threaded_entity01s="no")
    assert "CustomThreadedEntity01" not in sg.schema_entity_read()
    with pytest.raises(Fault, match="invalid/missing string entity 'type'"):
        sg.find("CustomThreadedEntity01", [], ["code"])
    assert "email_custom_threaded_entity01s" not in sg.schema_field_read("HumanUser")
    conn = sqlite3.connect(db_path)
    try:
        assert conn.execute('SELECT count(*) FROM "CustomThreadedEntity01"').fetchone()[0] == 1
    finally:
        conn.close()

    _update_prefs(url, use_custom_threaded_entity01s="yes")
    found = sg.find("CustomThreadedEntity01", [], ["code", "sg_contents", "project"])
    assert [(row["id"], row["code"], row["sg_contents"]) for row in found] == [
        (record["id"], "thread", "hello")
    ]
    restored = sg.find_one("HumanUser", [["id", "is", user["id"]]], ["email_custom_threaded_entity01s"])
    assert restored["email_custom_threaded_entity01s"] is True


def test_enabled_custom_types_generate_names(enablement_env) -> None:
    """Custom types name records like the reference once enabled.

    A create without ``code`` gets ``New <display name> <id>``, the code is
    copied into ``cached_display_name`` (link names), and clearing it faults.
    Custom non-project types get the generated code but keep no cached name.
    """
    url, sg, _ = enablement_env
    _update_prefs(url, use_custom_entity01s="yes", use_custom_non_project_entity01s="yes")
    project = sg.create("Project", {"name": "Names"})

    unnamed = sg.create("CustomEntity01", {"project": project}, ["code", "cached_display_name"])
    expected = f"New Custom Entity01 {unnamed['id']}"
    assert (unnamed["code"], unnamed["cached_display_name"]) == (expected, expected)
    named = sg.create("CustomEntity01", {"project": project, "code": "first"})
    sg.update("CustomEntity01", named["id"], {"code": "renamed"})
    found = sg.find_one("CustomEntity01", [["id", "is", named["id"]]], ["cached_display_name"])
    assert found["cached_display_name"] == "renamed"
    for empty in ("", None):
        with pytest.raises(Fault, match=r"Cannot set identifier field to empty\. \(CustomEntity01\)"):
            sg.update("CustomEntity01", named["id"], {"code": empty})

    plain = sg.create("CustomNonProjectEntity01", {"description": "d"}, ["code", "cached_display_name"])
    assert plain["code"] == f"New Custom Non Project Entity01 {plain['id']}"
    assert plain["cached_display_name"] is None
    with pytest.raises(Fault, match="Cannot set identifier field to empty"):
        sg.update("CustomNonProjectEntity01", plain["id"], {"code": ""})


def test_links_to_unnamed_records_have_empty_names(enablement_env) -> None:
    """Links to a record with a null cached display name are named ``""``.

    The reference names a ``Task.entity`` link to a custom non-project record
    this way, while summarize still groups it under an empty name and a null
    value.
    """
    url, sg, _ = enablement_env
    _update_prefs(url, use_custom_non_project_entity01s="yes")
    project = sg.create("Project", {"name": "Unnamed links"})
    record = sg.create("CustomNonProjectEntity01", {"code": "plain"})
    task = sg.create(
        "Task",
        {"project": project, "content": "linked", "entity": {"type": "CustomNonProjectEntity01", "id": record["id"]}},
        ["entity"],
    )
    expected = {"type": "CustomNonProjectEntity01", "id": record["id"], "name": ""}
    assert task["entity"] == expected
    assert sg.find_one("Task", [["id", "is", task["id"]]], ["entity"])["entity"] == expected
    grouped = sg.summarize(
        "Task", [["id", "is", task["id"]]], [{"field": "id", "type": "count"}],
        grouping=[{"field": "entity", "type": "exact", "direction": "asc"}],
    )
    assert [(group["group_name"], group["group_value"]) for group in grouped["groups"]] == [("", None)]
