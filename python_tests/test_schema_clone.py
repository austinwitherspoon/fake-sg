"""Exercise schema cloning through both public interfaces using a fake Shotgun site."""

import json
import os
import sqlite3
import subprocess
import threading
from contextlib import closing
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlsplit
from urllib.request import urlopen

import pytest
from web_session import web_open


def api_field(data_type, name=None):
    """Make an official field definition with the same wrapped values as schema_read."""
    return {
        "data_type": {"value": data_type},
        "name": {"value": name or data_type},
        "description": {"value": "Official description"},
        "properties": {"valid_types": {"value": ["Project"]}},
    }


@pytest.fixture
def shotgun_site():
    """Run a local API and JavaScript schema endpoint without needing real credentials."""
    official = {
        "Project": {
            "id": api_field("number"),
            "name": api_field("text", "Project Name"),
            "users": api_field("multi_entity"),
            "step_0": api_field("pivot_column"),
            "sg_custom": api_field("text"),
        },
        "HumanUser": {"projects": api_field("multi_entity")},
        "Task": {"entity": api_field("entity"), "entity__id": api_field("number")},
        "ProjectUserConnection": {
            "project": api_field("entity"),
            "user": api_field("entity"),
            "sg_role": api_field("text"),
        },
        'Weird"Entity': {'field"name': api_field("text")},
    }
    javascript = {
        "Project": {
            "users": {
                "id": 101,
                "data_type": "multi_entity",
                "inverse_association": "HumanUser.projects",
                "through_join_entity_type": "ProjectUserConnection",
                "through_join_field": "project",
            },
            "step_0": {
                "id": 102,
                "data_type": "pivot_column",
                "query": {"entity_type": "Task"},
            },
            "sg_custom": {"id": 103, "data_type": "text", "field_type": "dynamic"},
        },
        "HumanUser": {
            "projects": {
                "id": 104,
                "data_type": "multi_entity",
                "inverse_association": "Project.users",
                "through_join_entity_type": "ProjectUserConnection",
            }
        },
        "Task": {
            "entity": {
                "id": 105,
                "data_type": "entity",
                "inverse_association": ["Asset.tasks", "Shot.tasks"],
                "reverse_fields": {"Asset": "tasks", "Shot": "tasks"},
            }
        },
        "ProjectUserConnection": {
            "project": {
                "data_type": "entity", "inverse_association": "Project.users",
                "allowed_entity_types": ["Project"],
            },
            "user": {
                "data_type": "entity", "inverse_association": "HumanUser.projects",
                "allowed_entity_types": ["HumanUser"],
            },
        },
        "HiddenEntity": {
            "hidden": {
                "id": 106,
                "data_type": "text",
                "reverse_of": {"entity_type_name": "Task", "name": "entity"},
            },
            "future": {"id": 107, "data_type": "future_type"},
        },
    }
    requests = []
    state = {
        "mode": "success", "official": official, "javascript": javascript,
        "records": {}, "page_size": 5000, "downloads": {}, "rest_metadata": False,
    }

    class Handler(BaseHTTPRequestHandler):
        """Return synthetic schemas and record requests to check wire compatibility."""

        def log_message(self, format, *args):
            """Keep request logging quiet so credentials cannot appear in test output."""

        def respond(self, value, status=200):
            """Send a JSON response with a known length for the HTTP client."""
            data = json.dumps(value).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def respond_document(self, body, content_type, status=200):
            """Send a REST document with its requested media type."""
            data = body.encode()
            self.send_response(status)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def do_POST(self):
            """Implement schema, token, and paginated data reads with representative faults."""
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            requests.append((self.path, body))
            if state["mode"] == "fault":
                self.respond({
                    "exception": True,
                    "error_code": 102,
                    "message": "Authentication failed for tester using secret",
                })
            elif body["method_name"] == "schema_read":
                if state["mode"] == "bad-schema":
                    result = {"Broken": {"bad": {}}}
                elif state["mode"] == "empty-schema":
                    result = {}
                else:
                    result = official
                self.respond({"results": result})
            elif body["method_name"] == "schema_entity_read":
                self.respond({
                    "results": {entity: {"name": {"value": entity}} for entity in official}
                })
            elif body["method_name"] == "get_session_token":
                self.respond({"session_id": "test-token", "user_id": 1})
            elif body["method_name"] == "preferences_read":
                self.respond({"hours_per_day": state.get("hours_per_day", 8.0)})
            elif body["method_name"] == "work_schedule_read":
                date = body["params"][1]["start_date"]
                self.respond({"results": {
                    date: state["work_schedule"][date]
                } if date in state["work_schedule"] else {}})
            elif body["method_name"] == "read":
                if state["mode"] == "read-fault":
                    self.respond({"exception": True, "error_code": 103, "message": "Read denied"})
                    return
                params = body["params"][1]
                if params["type"] in state.get("denied_entities", set()):
                    self.respond({
                        "exception": True,
                        "error_code": 104,
                        "message": (
                            f"API read() CRUD ERROR #1: Entity of type {params['type']} "
                            "can not be accessed by this user. Rule: API Admin -- "
                            f"PermissionRule 23679: DENY see_entity FOR entity_type => {params['type']}"
                        ),
                    })
                    return
                if state["mode"] == "event-log-fault" and params["type"] == "EventLogEntry":
                    self.respond({"exception": True, "error_code": 103, "message": "Read denied"})
                    return
                if state["mode"] == "dynamic-fault" and "sg_custom" in params["return_fields"]:
                    self.respond({
                        "exception": True, "error_code": 104,
                        "message": "API read() CRUD ERROR #10: Read failed",
                    })
                    return
                if state["mode"] == "dynamic-fault-rows" and "sg_custom" in params["return_fields"]:
                    conditions = params.get("filters", {}).get("conditions", [])
                    requested_ids = []
                    for condition in conditions:
                        if condition.get("path") != "id":
                            continue
                        relation = condition.get("relation")
                        values = condition.get("values", [])
                        if relation == "is" and values:
                            requested_ids.extend([values[0]])
                        elif relation == "in":
                            requested_ids.extend(values)
                    fault_rows = set(state.get("fault_rows", []))
                    if not requested_ids or any(row_id in fault_rows for row_id in requested_ids):
                        self.respond({
                            "exception": True,
                            "error_code": 104,
                            "message": "API read() CRUD ERROR #10: Read failed",
                        })
                        return
                page = params["paging"]["current_page"]
                size = min(state["page_size"], params["paging"]["entities_per_page"])
                rows = state["records"].get((params["type"], params["return_only"]), [])
                start = (page - 1) * size
                self.respond({"results": {
                    "entities": rows[start:start + size],
                    "paging_info": {
                        "current_page": page if rows else 0, "entities_per_page": size,
                        "page_count": (len(rows) + size - 1) // size,
                        "entity_count": len(rows),
                    },
                }})
            else:
                self.respond({}, 404)

        def do_GET(self):
            """Supply relationship metadata while retaining unrelated site data separately."""
            requests.append((self.path, self.headers.get("Cookie")))
            path = urlsplit(self.path).path
            if path in {"/site/spec.json", "/site/spec.yaml", "/site/api/v1.1/"}:
                if not state["rest_metadata"]:
                    self.respond({}, 404)
                    return
                origin = f"http://{self.headers['Host']}"
                documents = {
                    "/site/spec.json": (
                        json.dumps({"servers": [{"url": f"{origin}/site/api/v1.1"}]}),
                        "application/json",
                    ),
                    "/site/spec.yaml": (
                        f"servers:\n  - url: {origin}/site/api/v1.1\n",
                        "text/yaml",
                    ),
                    "/site/api/v1.1/": (json.dumps({"api_version": "1.1"}), "application/json"),
                }
                document, content_type = documents[path]
                self.respond_document(document, content_type)
            elif path in state["downloads"]:
                body, content_type = state["downloads"][path]
                self.send_response(200)
                self.send_header("Content-Type", content_type)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
            elif "/permissions/data/" in self.path:
                kind = self.path.rsplit("/", 1)[-1]
                data = state.get("permission_data", {}).get(kind)
                self.respond(data or {}, 200 if data is not None else 403)
            elif "/permissions/fields_data/" in self.path:
                kind = urlsplit(self.path).path.rsplit("/", 1)[-1]
                data = state.get("permission_fields", {}).get(kind)
                self.respond(data or {}, 200 if data is not None else 403)
            elif state["mode"] == "js-error":
                self.respond({}, 403)
            else:
                self.respond({
                    "schema": {
                        "entity_types": {entity: {"name": entity} for entity in javascript},
                        "entity_fields": javascript,
                    },
                    "permitted_projects": [{"name": "must not be copied"}],
                })

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever)
    thread.start()
    try:
        yield f"http://127.0.0.1:{server.server_port}/site", requests, state
    finally:
        server.shutdown()
        thread.join()
        server.server_close()


@pytest.mark.parametrize("all_data", [False, True])
def test_clone_captures_task_workday_preference(shotgun_site, tmp_path, all_data):
    """Persist the source workday length for both schema-only and data clones."""
    import fake_sg

    server, requests, state = shotgun_site
    state["official"]["Task"].update({
        "start_date": api_field("date"),
        "due_date": api_field("date"),
        "duration": api_field("duration"),
    })
    state["official"]["WorkDayRule"] = {
        "day_of_week": api_field("number"), "working": api_field("checkbox"),
        "start_date": api_field("date"), "end_date": api_field("date"),
        "precedence": api_field("number"),
        "project": api_field("entity"), "user": api_field("entity"),
    }
    state["records"][("WorkDayRule", "active")] = [{
        "type": "WorkDayRule", "id": 1, "day_of_week": 1, "working": True,
        "start_date": None, "end_date": None, "precedence": 10,
        "project": None, "user": None,
    }]
    state["hours_per_day"] = 7.5
    output = tmp_path / "workday.sqlite"
    fake_sg.clone_schema(server, str(output), login="tester", password="secret", all_data=all_data)
    with sqlite3.connect(output) as database:
        assert database.execute(
            "SELECT value FROM _fake_sg_site_preferences WHERE name = 'hours_per_day'"
        ).fetchone() == (7.5,)
        assert database.execute(
            "SELECT value FROM _fake_sg_site_preferences WHERE name = 'workday_rules_complete'"
        ).fetchone() == (float(all_data),)
        assert database.execute(
            "SELECT day_of_week, working, start_date, end_date, precedence "
            "FROM _fake_sg_global_workday_rules"
        ).fetchall() == [(1, 1, None, None, 10)]
        if not all_data:
            assert database.execute('SELECT COUNT(*) FROM "WorkDayRule"').fetchone() == (0,)
    preference_calls = [
        body for _, body in requests
        if isinstance(body, dict) and body.get("method_name") == "preferences_read"
    ]
    assert len(preference_calls) == 1
    assert preference_calls[0]["params"][1] == {"prefs": []}
    calendar_calls = [
        body["params"][1] for _, body in requests
        if isinstance(body, dict) and body.get("method_name") == "read"
        and body["params"][1]["type"] == "WorkDayRule"
        and body["params"][1]["filters"]["conditions"]
    ]
    assert len(calendar_calls) == 1
    assert calendar_calls[0]["filters"]["conditions"] == [
        {"path": "project", "relation": "is", "values": [None]},
        {"path": "user", "relation": "is", "values": [None]},
    ]


def test_clone_excludes_single_day_rules_from_retired_owners(shotgun_site, tmp_path):
    """Keep actual studio exceptions while excluding rules whose retired owners read as null."""
    import fake_sg

    server, requests, state = shotgun_site
    state["official"]["Task"].update({
        "start_date": api_field("date"), "due_date": api_field("date"),
        "duration": api_field("duration"),
    })
    state["official"]["WorkDayRule"] = {
        "day_of_week": api_field("number"), "working": api_field("checkbox"),
        "start_date": api_field("date"), "end_date": api_field("date"),
        "precedence": api_field("number"), "project": api_field("entity"),
        "user": api_field("entity"),
    }
    state["records"][("WorkDayRule", "active")] = [
        {"type": "WorkDayRule", "id": 1, "day_of_week": 1, "working": True,
         "start_date": None, "end_date": None, "precedence": 0},
        {"type": "WorkDayRule", "id": 2, "day_of_week": 4, "working": False,
         "start_date": "2026-12-10", "end_date": "2026-12-10", "precedence": 1},
        {"type": "WorkDayRule", "id": 3, "day_of_week": 5, "working": False,
         "start_date": "2026-12-11", "end_date": "2026-12-11", "precedence": 1},
        {"type": "WorkDayRule", "id": 4, "day_of_week": 5, "working": True,
         "start_date": "2026-12-11", "end_date": "2026-12-11", "precedence": 1},
    ]
    state["work_schedule"] = {
        "2026-12-10": {"reason": "STUDIO_WORK_WEEK", "working": True},
        "2026-12-11": {"reason": "STUDIO_EXCEPTION", "working": False},
    }
    output = tmp_path / "calendar.sqlite"
    fake_sg.clone_schema(server, str(output), login="tester", password="secret")
    with sqlite3.connect(output) as database:
        assert database.execute(
            "SELECT day_of_week, working, start_date, end_date, precedence "
            "FROM _fake_sg_global_workday_rules ORDER BY day_of_week"
        ).fetchall() == [
            (1, 1, None, None, 0), (5, 0, "2026-12-11", "2026-12-11", 1),
        ]
    calls = [
        body["params"][1] for _, body in requests
        if isinstance(body, dict) and body.get("method_name") == "work_schedule_read"
    ]
    assert {call["start_date"] for call in calls} == {"2026-12-10", "2026-12-11"}


def test_clone_skips_event_log_for_null_owner_workday_rules(shotgun_site, tmp_path):
    """Verify null-owner workday rules via work_schedule_read without reading EventLogEntry."""
    import fake_sg

    server, requests, state = shotgun_site
    state["official"]["Task"].update({
        "start_date": api_field("date"), "due_date": api_field("date"),
        "duration": api_field("duration"),
    })
    state["official"]["WorkDayRule"] = {
        "day_of_week": api_field("number"), "working": api_field("checkbox"),
        "start_date": api_field("date"), "end_date": api_field("date"),
        "precedence": api_field("number"), "project": api_field("entity"),
        "user": api_field("entity"),
    }
    state["records"][("WorkDayRule", "active")] = [
        {"type": "WorkDayRule", "id": 1, "day_of_week": 1, "working": True,
         "start_date": None, "end_date": None, "precedence": 0},
        {"type": "WorkDayRule", "id": 2, "day_of_week": 5, "working": False,
         "start_date": "2026-12-11", "end_date": "2026-12-11", "precedence": 1},
        {"type": "WorkDayRule", "id": 3, "day_of_week": 5, "working": True,
         "start_date": "2026-12-11", "end_date": "2026-12-11", "precedence": 1},
        {"type": "WorkDayRule", "id": 4, "day_of_week": 3, "working": False,
         "start_date": "2026-12-09", "end_date": "2026-12-09", "precedence": 1},
    ]
    # The source calendar can't classify 2026-12-09, so rule 4 keeps the ambiguous fallback.
    state["work_schedule"] = {
        "2026-12-09": {"reason": 0, "working": False},
        "2026-12-11": {"reason": "STUDIO_EXCEPTION", "working": False},
    }
    output = tmp_path / "calendar.sqlite"
    fake_sg.clone_schema(server, str(output), login="tester", password="secret")
    with sqlite3.connect(output) as database:
        assert database.execute(
            "SELECT day_of_week, working, start_date, end_date, precedence "
            "FROM _fake_sg_global_workday_rules ORDER BY day_of_week"
        ).fetchall() == [
            (1, 1, None, None, 0),
            (3, 0, "2026-12-09", "2026-12-09", 1),
            (5, 0, "2026-12-11", "2026-12-11", 1),
        ]
    event_reads = [
        body["params"][1] for _, body in requests
        if isinstance(body, dict) and body.get("method_name") == "read"
        and body["params"][1]["type"] == "EventLogEntry"
    ]
    assert event_reads == []
    calls = {
        body["params"][1]["start_date"] for _, body in requests
        if isinstance(body, dict) and body.get("method_name") == "work_schedule_read"
    }
    assert calls == {"2026-12-09", "2026-12-11"}


def test_clone_rejects_missing_effective_calendar_date(shotgun_site, tmp_path):
    """Do not publish a clone when the source omits an exception's effective date."""
    import fake_sg

    server, _, state = shotgun_site
    state["official"]["Task"].update({
        "start_date": api_field("date"), "due_date": api_field("date"),
        "duration": api_field("duration"),
    })
    state["official"]["WorkDayRule"] = {
        "day_of_week": api_field("number"), "working": api_field("checkbox"),
        "start_date": api_field("date"), "end_date": api_field("date"),
        "precedence": api_field("number"), "project": api_field("entity"),
        "user": api_field("entity"),
    }
    state["records"][("WorkDayRule", "active")] = [{
        "type": "WorkDayRule", "id": 1, "day_of_week": 4, "working": False,
        "start_date": "2026-12-10", "end_date": "2026-12-10", "precedence": 1,
    }]
    state["work_schedule"] = {}
    output = tmp_path / "calendar.sqlite"
    with pytest.raises(RuntimeError, match="missing a requested date"):
        fake_sg.clone_schema(server, str(output), login="tester", password="secret")
    assert not output.exists()


def test_clone_checks_recurring_exceptions_against_source_calendar(shotgun_site, tmp_path):
    """Exclude disproved hidden-owner rules and retain genuine or ambiguous recurring rules."""
    import fake_sg

    server, requests, state = shotgun_site
    state["official"]["Task"].update({
        "start_date": api_field("date"), "due_date": api_field("date"),
        "duration": api_field("duration"),
    })
    state["official"]["WorkDayRule"] = {
        "day_of_week": api_field("number"), "working": api_field("checkbox"),
        "start_date": api_field("date"), "end_date": api_field("date"),
        "precedence": api_field("number"), "project": api_field("entity"),
        "user": api_field("entity"),
    }
    definitions = [
        (3, False, None, None, 1),
        (3, False, "2031-02-01", "2031-03-01", 1),
        (4, False, "2031-02-01", None, 1),
        (5, False, None, "1999-12-31", 1),
        (3, False, "2031-02-06", "2031-02-07", 1),
        (0, True, None, None, 0),
        (2, False, None, None, 2),
        (1, False, "2031-02-01", "2031-03-01", 1),
    ]
    state["records"][("WorkDayRule", "active")] = [
        {"type": "WorkDayRule", "id": index, "day_of_week": day, "working": working,
         "start_date": start, "end_date": end, "precedence": precedence}
        for index, (day, working, start, end, precedence) in enumerate(definitions, 1)
    ]
    state["work_schedule"] = {
        "2000-01-05": {"reason": "STUDIO_WORK_WEEK", "working": True},
        "2031-02-05": {"reason": "STUDIO_WORK_WEEK", "working": True},
        "2031-02-06": {"reason": "STUDIO_EXCEPTION", "working": False},
        "1999-12-31": {"reason": "STUDIO_EXCEPTION", "working": True},
        "2031-02-03": {"reason": 0, "working": True},
    }
    output = tmp_path / "recurring-calendar.sqlite"
    fake_sg.clone_schema(server, str(output), login="tester", password="secret")
    with sqlite3.connect(output) as database:
        actual = set(database.execute(
            "SELECT day_of_week, working, start_date, end_date, precedence "
            "FROM _fake_sg_global_workday_rules"
        ).fetchall())
    assert actual == set(definitions[2:])
    calls = [
        body["params"][1] for _, body in requests
        if isinstance(body, dict) and body.get("method_name") == "work_schedule_read"
    ]
    assert {call["start_date"] for call in calls} == set(state["work_schedule"])


def test_clone_preserves_global_workday_rule_descriptions(shotgun_site, tmp_path):
    """Store global rule descriptions and use them to disambiguate single-day exceptions."""
    import fake_sg

    server, _, state = shotgun_site
    state["official"]["Task"].update({
        "start_date": api_field("date"), "due_date": api_field("date"),
        "duration": api_field("duration"),
    })
    state["official"]["WorkDayRule"] = {
        "day_of_week": api_field("number"), "working": api_field("checkbox"),
        "start_date": api_field("date"), "end_date": api_field("date"),
        "precedence": api_field("number"), "description": api_field("text"),
        "project": api_field("entity"), "user": api_field("entity"),
    }
    state["records"][("WorkDayRule", "active")] = [
        {"type": "WorkDayRule", "id": 1, "day_of_week": 3, "working": False,
         "start_date": "2026-12-09", "end_date": "2026-12-09", "precedence": 1,
         "description": "Studio Holiday"},
        {"type": "WorkDayRule", "id": 2, "day_of_week": 3, "working": False,
         "start_date": "2026-12-09", "end_date": "2026-12-09", "precedence": 1,
         "description": "Retired User Holiday"},
    ]
    state["work_schedule"] = {
        "2026-12-09": {
            "reason": "STUDIO_EXCEPTION", "working": False, "description": "Studio Holiday",
        },
    }
    output = tmp_path / "described-calendar.sqlite"
    fake_sg.clone_schema(server, str(output), login="tester", password="secret")
    with sqlite3.connect(output) as database:
        rows = database.execute(
            "SELECT day_of_week, working, start_date, end_date, precedence, description "
            "FROM _fake_sg_global_workday_rules"
        ).fetchall()
    assert rows == [(3, 0, "2026-12-09", "2026-12-09", 1, "Studio Holiday")]


def test_clone_rejects_invalid_task_workday_preference(shotgun_site, tmp_path):
    """Do not publish a clone whose scheduling preference is missing or invalid."""
    import fake_sg

    server, _, state = shotgun_site
    state["official"]["Task"].update({
        "start_date": api_field("date"),
        "due_date": api_field("date"),
        "duration": api_field("duration"),
    })
    state["hours_per_day"] = 0
    output = tmp_path / "invalid-workday.sqlite"
    with pytest.raises(RuntimeError, match="invalid hours_per_day"):
        fake_sg.clone_schema(server, str(output), login="tester", password="secret")
    assert not output.exists()


def test_clone_rejects_invalid_global_workday_rule(shotgun_site, tmp_path):
    """Do not publish calendar settings with missing or malformed rule values."""
    import fake_sg

    server, _, state = shotgun_site
    state["official"]["Task"].update({
        "start_date": api_field("date"),
        "due_date": api_field("date"),
        "duration": api_field("duration"),
    })
    state["official"]["WorkDayRule"] = {"working": api_field("checkbox")}
    state["records"][("WorkDayRule", "active")] = [{
        "type": "WorkDayRule", "id": 1, "day_of_week": 9, "working": True,
        "start_date": None, "end_date": None, "precedence": 10,
    }]
    output = tmp_path / "invalid-rule.sqlite"
    with pytest.raises(RuntimeError, match="invalid day_of_week"):
        fake_sg.clone_schema(server, str(output), login="tester", password="secret")
    assert not output.exists()


def test_clone_schema_from_fake_server(shotgun_site, tmp_path):
    """Clone a fake server and preserve both source schemas, including hidden fields."""
    import fake_sg

    source, _, _ = shotgun_site
    first = tmp_path / "first.sqlite"
    second = tmp_path / "second.sqlite"
    fake_sg.clone_schema(source, str(first), login="tester", password="secret")
    port = fake_sg.start_server(str(first))
    fake_sg.clone_schema(
        f"http://127.0.0.1:{port}/site", str(second), login="tester", password="secret",
    )
    with sqlite3.connect(first) as original, sqlite3.connect(second) as cloned:
        for table, names in [
            ("_fake_sg_entities", "name"),
            ("_fake_sg_display_columns", "entity_type, name"),
        ]:
            query = (
                f"SELECT {names}, official_schema, javascript_schema FROM {table} "
                "WHERE official_schema IS NOT NULL OR javascript_schema IS NOT NULL "
                f"ORDER BY {names}"
            )
            assert original.execute(query).fetchall() == cloned.execute(query).fetchall()


def test_clone_permissions_and_expose_them_for_a_second_clone(shotgun_site, tmp_path):
    """Keep raw roles and templates available to a second fake-sg clone."""
    import fake_sg

    source, requests, state = shotgun_site
    state["official"]["Asset"] = {"description": api_field("text", "Description")}
    state["official"]["PermissionRuleSet"] = {"id": api_field("number")}

    def visible_rules(first_id, see_description):
        """Rules that make Asset visible and updatable, and Asset.description visible or not."""
        return [
            {"rule_type": "see_entity", "rules": [{"id": first_id, "allow": True, "parameter_1": "Asset"}]},
            {"rule_type": "see_field", "rules": [{"id": first_id + 1, "allow": see_description,
                                                  "parameter_1": "Asset", "parameter_2": "description"}]},
            {"rule_type": "update_field", "rules": [{"id": first_id + 2, "allow": True, "parameter_1": "Asset"}]},
        ]

    payloads = {
        kind: {
            "permission_rule_sets": {
                f"synthetic_{kind}": {
                    "set_id": index,
                    "code": f"synthetic_{kind}",
                    "rule_groups": [{
                        "rule_type": "future_rule",
                        "parameter_names": ["entity_type"],
                        "rules": [{"id": index + 10, "allow": False, "parameter_1": "Asset",
                                   "retrieve_value": None, "future_property": [1, 2]}],
                    }, *visible_rules(index + 20, see_description=False)],
                },
            },
            "reset_to_default": [{"set_id": index + 100, "code": f"synthetic_default_{kind}",
                                  "rule_groups": visible_rules(index + 30, see_description=True)}],
            "future_section": {"untouched": True},
        }
        for index, kind in enumerate(("HumanUser", "ApiUser"), start=1)
    }
    state["permission_data"] = payloads
    fields = {
        kind: {
            f"synthetic_{kind}": {"Asset": [
                {"field_id": 217, "name": "description", "display_name": "Description", "see": False, "update": True},
            ]},
            f"synthetic_default_{kind}": {"Asset": [
                {"field_id": 217, "name": "description", "display_name": "Description", "see": True, "update": True},
            ]},
        }
        for kind in ("HumanUser", "ApiUser")
    }
    state["permission_fields"] = fields
    first = tmp_path / "roles.sqlite"
    second = tmp_path / "roles-again.sqlite"
    fake_sg.clone_schema(source, str(first), login="tester", password="secret")
    port = fake_sg.start_server(str(first))
    fake_sg.clone_schema(
        f"http://127.0.0.1:{port}/site", str(second), login="tester", password="secret",
    )
    from shotgun_api3 import Shotgun

    def viewer(served):
        """Return a client whose session opens the server's permission pages."""
        return Shotgun(f"http://127.0.0.1:{served}", login="tester", password="secret")

    # Standard role and rule keys are always served, as the source always sends them.
    normalized = json.loads(json.dumps(payloads))
    for catalog in normalized.values():
        for role in [*catalog["permission_rule_sets"].values(), *catalog["reset_to_default"]]:
            for key in ("display_name", "description", "parent_set_id"):
                role.setdefault(key, None)
            for group in role["rule_groups"]:
                for rule in group["rules"]:
                    for key in ("parameter_1", "parameter_2", "parameter_3", "parameter_4", "retrieve_value"):
                        rule.setdefault(key, None)
    second_port = fake_sg.start_server(str(second))
    for path, served in ((first, port), (second, second_port)):
        catalogs = {}
        for kind in payloads:
            with web_open(f"http://127.0.0.1:{served}/permissions/data/{kind}", viewer(served)) as response:
                catalogs[kind] = json.load(response)
        assert catalogs == normalized
        with sqlite3.connect(path) as database:
            field_rows = database.execute(
                "SELECT entity_type, payload FROM _fake_sg_permission_fields ORDER BY entity_type"
            ).fetchall()
        assert {kind: json.loads(payload) for kind, payload in field_rows} == fields
    permission_calls = [(path, cookie) for path, cookie in requests if "/permissions/data/" in path]
    assert len(permission_calls) == 2
    assert all(cookie == "_session_id=test-token" for _, cookie in permission_calls)
    field_calls = [(path, cookie) for path, cookie in requests if "/permissions/fields_data/" in path]
    assert len(field_calls) == 2
    assert all(cookie == "_session_id=test-token" for _, cookie in field_calls)
    assert all(len(parse_qs(urlsplit(path).query)["rs_ids[]"]) == 2 for path, _ in field_calls)
    with web_open(f"http://127.0.0.1:{port}/site/permissions/fields_data/HumanUser?rs_ids%5B%5D=101", viewer(port)) as response:
        assert json.load(response) == {"synthetic_default_HumanUser": fields["HumanUser"]["synthetic_default_HumanUser"]}
    with web_open(f"http://127.0.0.1:{port}/permissions/fields_data/HumanUser?rs_ids%5B%5D=999999999", viewer(port)) as response:
        assert json.load(response) == {}


def test_clone_warns_when_permission_data_is_inaccessible(shotgun_site, tmp_path, capfd):
    """Report inaccessible role data without storing a partial permissions catalog."""
    import fake_sg

    source, _, state = shotgun_site
    state["official"]["PermissionRuleSet"] = {"id": api_field("number")}
    output = tmp_path / "no-roles.sqlite"
    fake_sg.clone_schema(source, str(output), login="tester", password="secret")
    assert "Could not clone site permission data" in capfd.readouterr().err
    with sqlite3.connect(output) as database:
        assert not database.execute(
            "SELECT 1 FROM sqlite_master WHERE name='_fake_sg_permission_data'"
        ).fetchone()


def test_clone_warns_when_field_permission_data_is_inaccessible(shotgun_site, tmp_path, capfd):
    """Keep role rules but report an unavailable field-summary endpoint."""
    import fake_sg

    source, _, state = shotgun_site
    state["official"]["PermissionRuleSet"] = {"id": api_field("number")}
    state["permission_data"] = {
        kind: {"permission_rule_sets": {
            "synthetic": {"set_id": index, "code": "synthetic", "rule_groups": []},
        }, "reset_to_default": []}
        for index, kind in enumerate(("HumanUser", "ApiUser"), start=1)
    }
    output = tmp_path / "roles-without-fields.sqlite"
    fake_sg.clone_schema(source, str(output), login="tester", password="secret")
    assert "Could not clone field permission summaries" in capfd.readouterr().err
    with sqlite3.connect(output) as database:
        assert database.execute(
            "SELECT count(*) FROM _fake_sg_permission_roles",
        ).fetchone()[0] == 2
        assert not database.execute(
            "SELECT 1 FROM sqlite_master WHERE name='_fake_sg_permission_fields'",
        ).fetchone()


@pytest.mark.parametrize(
    "entity_types",
    [["HumanUser", "ApiUser", "PermissionRuleSet"], ["HumanUser", "ApiUser"]],
    ids=["roles-selected", "roles-implied"],
)
def test_clone_callers_and_roles_from_fake_server(shotgun_site, tmp_path, entity_types):
    """Reclone human and script callers, their roles, and retired roles from a fake-sg server.

    The source assigns users to active roles and to read-only default
    templates, and has a retired role. Every link and retired record must
    survive both clones while the fake source enforces the caller's role.
    Cloning the permission catalogs copies PermissionRuleSet records even when
    they are not selected, so role links are not cleared as uncopied.
    """
    import fake_sg

    source, _, state = shotgun_site
    role_link = api_field("entity")
    role_link["properties"]["valid_types"]["value"] = ["PermissionRuleSet"]
    state["official"]["HumanUser"].update({
        "id": api_field("number"), "login": api_field("text"), "permission_rule_set": role_link,
    })
    state["official"]["ApiUser"] = {
        "id": api_field("number"), "firstname": api_field("text"), "permission_rule_set": role_link,
    }
    state["official"]["PermissionRuleSet"] = {
        "id": api_field("number"), "code": api_field("text"),
        "cached_display_name": api_field("text"),
    }

    def role(set_id, code, first_rule):
        """Build a role that can see every entity and field."""
        return {
            "set_id": set_id, "code": code, "display_name": code.title(),
            "rule_groups": [
                {"rule_type": "see_entity", "rules": [{"id": first_rule, "allow": True, "parameter_1": None}]},
                {"rule_type": "see_field", "rules": [
                    {"id": first_rule + 1, "allow": True, "parameter_1": None, "parameter_2": None},
                ]},
            ],
        }

    state["permission_data"] = {
        "HumanUser": {
            "permission_rule_sets": {"synthetic_admin": role(41, "synthetic_admin", 1)},
            "reset_to_default": [role(43, "synthetic_default", 5)],
        },
        "ApiUser": {"permission_rule_sets": {"synthetic_script": role(42, "synthetic_script", 3)},
                    "reset_to_default": []},
    }
    state["records"][("PermissionRuleSet", "active")] = [
        {"type": "PermissionRuleSet", "id": set_id, "code": code, "cached_display_name": code}
        for set_id, code in ((41, "synthetic_admin"), (42, "synthetic_script"), (43, "synthetic_default"))
    ]
    state["records"][("PermissionRuleSet", "retired")] = [
        {"type": "PermissionRuleSet", "id": 44, "code": "retired_role", "cached_display_name": "Retired"},
    ]

    def link(set_id):
        """Link a caller to one synthetic role."""
        return {"type": "PermissionRuleSet", "id": set_id}

    state["records"][("HumanUser", "active")] = [
        {"type": "HumanUser", "id": 51, "login": "tester", "projects": [], "permission_rule_set": link(41)},
        {"type": "HumanUser", "id": 52, "login": "templated", "projects": [], "permission_rule_set": link(43)},
    ]
    state["records"][("HumanUser", "retired")] = [
        {"type": "HumanUser", "id": 53, "login": "gone", "projects": [], "permission_rule_set": link(41)},
    ]
    state["records"][("ApiUser", "active")] = [
        {"type": "ApiUser", "id": 61, "firstname": "pipeline", "permission_rule_set": link(42)},
    ]
    first, second = tmp_path / "callers.sqlite", tmp_path / "callers-again.sqlite"
    options = {
        "login": "tester", "password": "secret",
        "entity_types": entity_types,
        "include_retired": True,
    }
    fake_sg.clone_schema(source, str(first), **options)
    port = fake_sg.start_server(str(first))
    fake_sg.clone_schema(f"http://127.0.0.1:{port}", str(second), **options)
    for path in (first, second):
        with sqlite3.connect(path) as database:
            links = {}
            for kind in ("HumanUser", "ApiUser"):
                columns = database.execute(
                    "SELECT entity_type_column, entity_id_column FROM _fake_sg_display_columns "
                    "WHERE entity_type=? AND name='permission_rule_set'", (kind,),
                ).fetchone()
                links.update({
                    (kind, row[0]): (row[1], row[2])
                    for row in database.execute(f'SELECT id, "{columns[0]}", "{columns[1]}" FROM "{kind}"')
                })
            assert links == {
                ("HumanUser", 51): ("PermissionRuleSet", 41),
                ("HumanUser", 52): ("PermissionRuleSet", 43),
                ("HumanUser", 53): ("PermissionRuleSet", 41),
                ("ApiUser", 61): ("PermissionRuleSet", 42),
            }
            retired = database.execute(
                "SELECT entity_type, entity_id FROM _fake_sg_retired_entities "
                "WHERE entity_type IN ('HumanUser', 'PermissionRuleSet') ORDER BY 1, 2"
            ).fetchall()
            assert retired == [("HumanUser", 53), ("PermissionRuleSet", 44)]
    # A user assigned to a default template acts with that template's rules.
    from shotgun_api3 import Shotgun

    templated = Shotgun(f"http://127.0.0.1:{port}", login="templated", password="unchecked")
    assert templated.find_one("HumanUser", [["id", "is", 52]])["id"] == 52


def test_clone_account_passwords_allow_authenticated_logins(shotgun_site, tmp_path, capfd):
    """Store hashed replacement passwords for cloned users and scripts, which otherwise have none."""
    import fake_sg
    from shotgun_api3 import Shotgun
    from shotgun_api3.shotgun import AuthenticationFault

    source, _, state = shotgun_site
    state["official"]["HumanUser"].update({
        "id": api_field("number"), "login": api_field("text"), "password_proxy": api_field("password"),
        "sg_status_list": api_field("status_list"),
    })
    state["official"]["ApiUser"] = {
        "id": api_field("number"), "firstname": api_field("text"), "salted_password": api_field("text"),
    }
    state["records"][("HumanUser", "active")] = [
        {"type": "HumanUser", "id": login_id, "login": login, "projects": [],
         "password_proxy": "*******", "sg_status_list": "act"}
        for login_id, login in ((51, "alice"), (52, "bob"))
    ]
    state["records"][("ApiUser", "active")] = [
        {"type": "ApiUser", "id": 61, "firstname": "pipeline", "salted_password": "*******"},
    ]
    output = tmp_path / "passwords.sqlite"
    fake_sg.clone_schema(
        source, str(output), login="tester", password="secret", entity_types=["HumanUser", "ApiUser"],
        account_passwords={"*": "shared-pw", "ALICE": "alice-pw", "nobody": "unused"},
    )
    assert 'account password for "nobody" matched no copied HumanUser or ApiUser' in capfd.readouterr().err
    with sqlite3.connect(output) as database:
        stored = dict(database.execute("SELECT login, password_proxy FROM HumanUser"))
        key = database.execute("SELECT salted_password FROM ApiUser").fetchone()[0]
    assert all(value.startswith("pbkdf2-sha256$") for value in [*stored.values(), key])
    assert "alice-pw" not in stored["alice"]
    url = f"http://127.0.0.1:{fake_sg.start_server(str(output), authentication=True)}"
    for settings, user in (
        ({"login": "alice", "password": "alice-pw"}, ("HumanUser", 51)),
        ({"login": "bob", "password": "shared-pw"}, ("HumanUser", 52)),
        ({"script_name": "pipeline", "api_key": "shared-pw"}, ("ApiUser", 61)),
    ):
        client = Shotgun(url, **settings)
        assert client.find_one(user[0], [["id", "is", user[1]]])["id"] == user[1]
    with pytest.raises(AuthenticationFault, match="Can't authenticate user 'alice'."):
        Shotgun(url, login="alice", password="shared-pw").find_one("HumanUser", [])
    plain = tmp_path / "no-passwords.sqlite"
    fake_sg.clone_schema(source, str(plain), login="tester", password="secret", entity_types=["HumanUser"])
    plain_url = f"http://127.0.0.1:{fake_sg.start_server(str(plain), authentication=True)}"
    with pytest.raises(AuthenticationFault, match="Can't authenticate user 'alice'."):
        Shotgun(plain_url, login="alice", password="*******").find_one("HumanUser", [])
    with pytest.raises(ValueError, match="account passwords must not be empty"):
        fake_sg.clone_schema(
            source, str(tmp_path / "empty.sqlite"), login="tester", password="secret", all_data=True,
            account_passwords={"alice": ""},
        )


def test_clone_assigned_projects_from_fake_server(shotgun_site, tmp_path):
    """Reclone assigned projects and their caller relationship through fake-sg."""
    import fake_sg
    from shotgun_api3 import Shotgun

    source, _, state = shotgun_site
    role_link = api_field("entity")
    role_link["properties"]["valid_types"]["value"] = ["PermissionRuleSet"]
    state["official"]["HumanUser"].update({
        "id": api_field("number"), "login": api_field("text"), "permission_rule_set": role_link,
        "cached_display_name": api_field("text"),
    })
    state["official"]["Project"]["cached_display_name"] = api_field("text")
    state["official"]["Project"]["users"]["properties"]["valid_types"]["value"] = ["HumanUser"]
    state["official"]["ProjectUserConnection"]["user"]["properties"]["valid_types"]["value"] = ["HumanUser"]
    state["official"]["PermissionRuleSet"] = {
        "id": api_field("number"), "code": api_field("text"), "cached_display_name": api_field("text"),
    }
    role = {
        "set_id": 41, "code": "synthetic_restricted", "display_name": "Synthetic Restricted",
        "rule_groups": [
            {"rule_type": "see_entity", "rules": [{"id": 1, "allow": True, "parameter_1": None}]},
            {"rule_type": "see_field", "rules": [
                {"id": 2, "allow": True, "parameter_1": None, "parameter_2": None},
            ]},
            {"rule_type": "see_assigned_projects_only", "rules": [
                {"id": 3, "allow": True, "parameter_1": None},
            ]},
        ],
    }
    state["permission_data"] = {
        "HumanUser": {"permission_rule_sets": {"synthetic_restricted": role}, "reset_to_default": []},
        "ApiUser": {"permission_rule_sets": {}, "reset_to_default": []},
    }
    project = {"type": "Project", "id": 61, "name": "Synthetic assigned", "cached_display_name": "Synthetic assigned"}
    other = {"type": "Project", "id": 62, "name": "Synthetic unassigned", "cached_display_name": "Synthetic unassigned"}
    user = {"type": "HumanUser", "id": 51, "login": "tester", "cached_display_name": "Synthetic user"}
    state["records"][("PermissionRuleSet", "active")] = [{
        "type": "PermissionRuleSet", "id": 41, "code": "synthetic_restricted", "cached_display_name": "Synthetic Restricted",
    }]
    state["records"][("HumanUser", "active")] = [{
        **user, "projects": [project],
        "permission_rule_set": {"type": "PermissionRuleSet", "id": 41},
    }]
    state["records"][("Project", "active")] = [
        {**project, "users": [user], "sg_custom": None},
        {**other, "users": [], "sg_custom": None},
    ]
    state["records"][("ProjectUserConnection", "active")] = [{
        "type": "ProjectUserConnection", "id": 71, "project": project, "user": user, "sg_role": None,
    }]
    first, second = tmp_path / "scoped.sqlite", tmp_path / "scoped-again.sqlite"
    options = {
        "login": "tester", "password": "secret",
        "entity_types": ["HumanUser", "PermissionRuleSet", "Project"],
    }
    fake_sg.clone_schema(source, str(first), **options)
    source_port = fake_sg.start_server(str(first))
    fake_sg.clone_schema(f"http://127.0.0.1:{source_port}", str(second), **options)
    client = Shotgun(f"http://127.0.0.1:{fake_sg.start_server(str(second))}", login="tester", password="secret")
    try:
        assert [row["id"] for row in client.find("Project", [], ["name"])] == [61]
        assert [row["id"] for row in client.find_one("HumanUser", [["id", "is", 51]], ["projects"])["projects"]] == [61]
    finally:
        client.close()


def test_clone_selected_records_from_fake_server(shotgun_site, tmp_path):
    """Clone selected records as well as schema through a running fake server."""
    import fake_sg

    source, _, state = shotgun_site
    state["records"][("Project", "active")] = [{
        "type": "Project", "id": 11, "name": "Synthetic project",
        "sg_custom": "Synthetic value", "users": [],
    }]
    first = tmp_path / "first-data.sqlite"
    second = tmp_path / "second-data.sqlite"
    fake_sg.clone_schema(source, str(first), login="tester", password="secret", entity_types=["Project"])
    port = fake_sg.start_server(str(first))
    fake_sg.clone_schema(
        f"http://127.0.0.1:{port}", str(second), login="tester", password="secret",
        entity_types=["Project"],
    )
    with sqlite3.connect(second) as database:
        assert database.execute('SELECT id, name, sg_custom FROM "Project"').fetchall() == [
            (11, "Synthetic project", "Synthetic value"),
        ]


def test_python_clone_preserves_schema_and_relationships(shotgun_site, tmp_path, capfd):
    """Verify metadata, relationships, silent computed fields, and empty entity tables."""
    import fake_sg

    server, requests, state = shotgun_site
    state["records"][("Project", "active")] = [{
        "type": "Project", "id": 11, "name": "not copied", "sg_custom": None, "users": [],
    }]
    output = tmp_path / "schema.sqlite"
    fake_sg.clone_schema(server, str(output), login="tester", password="secret")
    assert [entry[0] for entry in requests] == [
        "/site/api3/json",
        "/site/api3/json",
        "/site/api3/json",
        "/site/page/reload_schema",
        "/site/spec.json",
        "/site/spec.yaml",
        "/site/api/v1.1/",
        "/site/api3/json",
        "/site/preferences/get_prefs",
        "/site/api3/json",
    ]
    assert requests[0][1]["params"] == [{"user_login": "tester", "user_password": "secret"}]
    assert requests[3][1] == "_session_id=test-token"
    warnings = capfd.readouterr().err
    assert "Project.step_0" not in warnings
    assert "HiddenEntity.future has unknown type future_type" in warnings
    with sqlite3.connect(output) as db:
        db.row_factory = sqlite3.Row
        columns = db.execute(
            "SELECT * FROM _fake_sg_display_columns WHERE entity_type='Project' AND name='users'"
        ).fetchone()
        assert columns["display_column_id"] == 101
        assert columns["description"] == "Official description"
        relationship = json.loads(columns["javascript_schema"])
        assert relationship["inverse_association"] == "HumanUser.projects"
        assert relationship["through_join_entity_type"] == "ProjectUserConnection"
        hidden = db.execute(
            "SELECT data_type FROM _fake_sg_display_columns "
            "WHERE entity_type='HiddenEntity' AND name='hidden'"
        ).fetchone()
        assert hidden["data_type"] == "text"
        task = db.execute(
            "SELECT entity_type_column,entity_id_column,javascript_schema "
            "FROM _fake_sg_display_columns WHERE entity_type='Task' AND name='entity'"
        ).fetchone()
        assert task["entity_type_column"] == "entity__type"
        assert task["entity_id_column"] != "entity__id"
        assert json.loads(task["javascript_schema"])["reverse_fields"]["Shot"] == "tasks"
        project_columns = {row["name"] for row in db.execute('PRAGMA table_info("Project")')}
        assert "sg_custom" in project_columns
        assert "step_0" not in project_columns
        hidden_columns = {
            row["name"]: row["type"] for row in db.execute('PRAGMA table_info("HiddenEntity")')
        }
        assert hidden_columns["future"] == "TEXT"
        assert db.execute('SELECT count(*) FROM "ProjectUserConnection"').fetchone()[0] == 0
        assert db.execute('SELECT count(*) FROM "Project"').fetchone()[0] == 0
        assert db.execute('SELECT "field""name" FROM "Weird""Entity"').fetchall() == []
    assert b"must not be copied" not in output.read_bytes()
    assert b"test-token" not in output.read_bytes()
    assert b"secret" not in output.read_bytes()


def test_clone_fetches_and_serves_rest_metadata(shotgun_site, tmp_path):
    """Persist public REST metadata and rewrite cloned specs for the local server."""
    from urllib.request import urlopen

    import fake_sg

    server, _requests, state = shotgun_site
    state["rest_metadata"] = True
    output = tmp_path / "rest-metadata.sqlite"
    fake_sg.clone_schema(server, str(output), login="tester", password="secret")
    with sqlite3.connect(output) as database:
        rows = database.execute(
            "SELECT path, content_type, body, source_origin FROM _fake_sg_rest_metadata ORDER BY path"
        ).fetchall()
    assert [row[0] for row in rows] == ["api/v1.1/", "spec.json", "spec.yaml"]
    assert rows[0][2] == '{"api_version": "1.1"}'

    port = fake_sg.start_server(str(output))
    origin = f"http://127.0.0.1:{port}"
    with urlopen(f"{origin}/api/v1.1/spec.json") as response:
        document = json.loads(response.read())
    assert document["servers"][0]["url"] == f"{origin}/site/api/v1.1"
    with urlopen(f"{origin}/api/v1.1/spec.yaml") as response:
        yaml = response.read().decode()
    assert f"{origin}/site/api/v1.1" in yaml
    assert rows[0][3] not in yaml


def test_clone_merges_connection_records_and_paginates(shotgun_site, tmp_path):
    """Keep source IDs and metadata while deduplicating links from both directions."""
    import fake_sg

    server, requests, state = shotgun_site
    state["page_size"] = 1
    def project(id):
        """Create a Project reference for the sample connections."""
        return {"type": "Project", "id": id}

    user = {"type": "HumanUser", "id": 22}
    state["records"] = {
        ("Project", "active"): [
            {**project(11), "name": "First", "sg_custom": "x", "users": [user, user]},
            {**project(12), "name": "Second", "sg_custom": None, "users": [user]},
        ],
        ("Project", "retired"): [
            {**project(13), "name": "Retired", "sg_custom": None, "users": []},
        ],
        ("HumanUser", "active"): [
            {**user, "projects": [project(11), project(12)]},
        ],
        ("ProjectUserConnection", "active"): [
            {"type": "ProjectUserConnection", "id": 33, "project": project(11),
             "user": user, "sg_role": "Lead"},
        ],
    }
    output = tmp_path / "data.sqlite"
    fake_sg.clone_schema(
        server, str(output), login="tester", password="secret", all_data=True, include_retired=True,
    )
    with sqlite3.connect(output) as db:
        assert db.execute('SELECT id, name FROM "Project" ORDER BY id').fetchall() == [
            (11, "First"), (12, "Second"), (13, "Retired"),
        ]
        assert db.execute(
            "SELECT entity_type, entity_id FROM _fake_sg_retired_entities"
        ).fetchall() == [("Project", 13)]
        assert db.execute(
            'SELECT id, project__id, user__id, sg_role FROM "ProjectUserConnection" '
            'ORDER BY project__id'
        ).fetchall() == [(33, 11, 22, "Lead"), (-1, 12, 22, None)]
        with pytest.raises(sqlite3.IntegrityError):
            db.execute(
                'INSERT INTO "ProjectUserConnection" '
                '(id, project__type, project__id, user__type, user__id) '
                "VALUES (99, 'Project', 11, 'HumanUser', 22)"
            )
    reads = [body["params"][1] for _, body in requests if isinstance(body, dict)
             and body.get("method_name") == "read"]
    assert {r["paging"]["entities_per_page"] for r in reads} == {5000}
    assert [r["paging"]["current_page"] for r in reads
            if r["type"] == "Project" and r["return_only"] == "active"] == [1, 2]


@pytest.mark.parametrize("include_users", [False, True])
def test_selected_types_filter_references_and_include_connections(
    shotgun_site, tmp_path, include_users
):
    """Keep only copied endpoints, automatically preserving matching connection metadata."""
    import fake_sg

    server, requests, state = shotgun_site
    state["official"]["Project"].update({
        "owner": api_field("entity"), "related": api_field("entity"),
    })
    state["official"]["ProjectUserConnection"]["reviewer"] = api_field("entity")
    project = {"type": "Project", "id": 11}
    missing_project = {"type": "Project", "id": 99}
    user = {"type": "HumanUser", "id": 22}
    missing_user = {"type": "HumanUser", "id": 23}
    state["records"] = {
        ("Project", "active"): [{
            **project, "name": "First", "sg_custom": None,
            "owner": user, "related": missing_project, "users": [user, missing_user],
        }],
        ("HumanUser", "active"): [{**user, "projects": [project, missing_project]}],
        ("ProjectUserConnection", "active"): [
            {"type": "ProjectUserConnection", "id": 33, "project": project,
             "user": user, "sg_role": "Lead", "reviewer": {"type": "Task", "id": 9}},
            {"type": "ProjectUserConnection", "id": 34, "project": project,
             "user": missing_user, "sg_role": "Not copied", "reviewer": None},
        ],
    }
    output = tmp_path / "selected.sqlite"
    selected = ["Project", "HumanUser"] if include_users else ["Project"]
    fake_sg.clone_schema(
        server, str(output), login="tester", password="secret", entity_types=selected,
    )
    with sqlite3.connect(output) as db:
        owner = ("HumanUser", 22) if include_users else (None, None)
        assert db.execute(
            'SELECT owner__type, owner__id, related__type, related__id FROM "Project"'
        ).fetchone() == (*owner, None, None)
        rows = db.execute(
            'SELECT id, project__id, user__id, sg_role, reviewer__type, reviewer__id '
            'FROM "ProjectUserConnection"'
        ).fetchall()
        assert rows == ([(33, 11, 22, "Lead", None, None)] if include_users else [])
        assert db.execute('SELECT count(*) FROM "HumanUser"').fetchone()[0] == int(include_users)
        assert db.execute('SELECT count(*) FROM "Task"').fetchone()[0] == 0
    reads = {
        body["params"][1]["type"] for _, body in requests
        if isinstance(body, dict) and body.get("method_name") == "read"
    }
    assert reads == ({"Project", "HumanUser", "ProjectUserConnection"}
                     if include_users else {"Project"})


def test_selected_hidden_connection_excludes_uncopied_targets(shotgun_site, tmp_path):
    """Build hidden polymorphic connections only for target records actually copied."""
    import fake_sg

    server, _, state = shotgun_site
    state["official"]["Project"]["addressings"] = api_field("multi_entity")
    state["official"]["Group"] = {}
    state["javascript"]["Project"]["addressings"] = {
        "data_type": "multi_entity", "allowed_entity_types": ["HumanUser", "Group"],
    }
    user = {"type": "HumanUser", "id": 22}
    group = {"type": "Group", "id": 23}
    state["records"] = {
        ("Project", "active"): [{
            "type": "Project", "id": 11, "name": "P", "sg_custom": None,
            "users": [], "addressings": [user, group],
        }],
        ("HumanUser", "active"): [{**user, "projects": []}],
        ("Group", "active"): [group],
    }
    output = tmp_path / "hidden.sqlite"
    fake_sg.clone_schema(
        server, str(output), login="tester", password="secret",
        entity_types=["Project", "HumanUser"],
    )
    with sqlite3.connect(output) as db:
        assert db.execute(
            'SELECT _fake_sg_source__id, _fake_sg_target__type, _fake_sg_target__id '
            'FROM "FakeSg_Project_addressings_Connection"'
        ).fetchall() == [(11, "HumanUser", 22)]
        assert db.execute('SELECT count(*) FROM "Group"').fetchone()[0] == 0


def test_selecting_connection_alone_does_not_copy_orphans(shotgun_site, tmp_path):
    """A selected connection cannot retain links when neither endpoint was selected."""
    import fake_sg

    server, _, state = shotgun_site
    state["records"] = {
        ("ProjectUserConnection", "active"): [{
            "type": "ProjectUserConnection", "id": 33,
            "project": {"type": "Project", "id": 11},
            "user": {"type": "HumanUser", "id": 22}, "sg_role": "Lead",
        }],
    }
    output = tmp_path / "connection.sqlite"
    fake_sg.clone_schema(
        server, str(output), login="tester", password="secret",
        entity_types=["ProjectUserConnection"],
    )
    with sqlite3.connect(output) as db:
        assert db.execute('SELECT count(*) FROM "ProjectUserConnection"').fetchone()[0] == 0


def test_selected_connection_is_copied_without_multi_field_payloads(shotgun_site, tmp_path):
    """Include directly visible connection metadata even if multi-fields return no links."""
    import fake_sg

    server, _, state = shotgun_site
    project = {"type": "Project", "id": 11}
    user = {"type": "HumanUser", "id": 22}
    state["records"] = {
        ("Project", "active"): [{**project, "name": "P", "sg_custom": None, "users": []}],
        ("HumanUser", "active"): [{**user, "projects": []}],
        ("ProjectUserConnection", "active"): [{
            "type": "ProjectUserConnection", "id": 33, "project": project,
            "user": user, "sg_role": "Lead",
        }],
    }
    output = tmp_path / "direct.sqlite"
    fake_sg.clone_schema(
        server, str(output), login="tester", password="secret",
        entity_types=["Project", "HumanUser"],
    )
    with sqlite3.connect(output) as db:
        assert db.execute(
            'SELECT id, sg_role FROM "ProjectUserConnection"'
        ).fetchall() == [(33, "Lead")]


def test_selected_clone_filters_legacy_multilink_values(shotgun_site, tmp_path):
    """Remove excluded entity links from legacy JSON-backed multi-link fields."""
    import fake_sg

    server, _, state = shotgun_site
    state["official"]["Project"]["legacy"] = api_field("addressing")
    state["official"]["Group"] = {}
    user = {"type": "HumanUser", "id": 22, "name": "Included"}
    group = {"type": "Group", "id": 23, "name": "Excluded"}
    state["records"] = {
        ("Project", "active"): [{
            "type": "Project", "id": 11, "name": "P", "sg_custom": None,
            "users": [], "legacy": [user, group],
        }],
        ("HumanUser", "active"): [{**user, "projects": []}],
        ("Group", "active"): [group],
    }
    output = tmp_path / "legacy.sqlite"
    fake_sg.clone_schema(
        server, str(output), login="tester", password="secret",
        entity_types=["Project", "HumanUser"],
    )
    with sqlite3.connect(output) as db:
        assert json.loads(db.execute('SELECT legacy FROM "Project"').fetchone()[0]) == [user]


def test_selected_clone_ignores_unresolved_links_to_excluded_types(shotgun_site, tmp_path):
    """Do not reject an unresolved relationship when all of its targets are excluded."""
    import fake_sg

    server, _, state = shotgun_site
    state["official"]["Project"]["mystery"] = api_field("multi_entity")
    state["javascript"]["Project"]["mystery"] = {
        "data_type": "multi_entity", "allowed_entity_types": None,
        "through_join_entity_type": "UnknownJoin",
    }
    state["records"] = {
        ("Project", "active"): [{
            "type": "Project", "id": 1, "name": "P", "sg_custom": None, "users": [],
            "mystery": [{"type": "Asset", "id": 2}],
        }],
    }
    output = tmp_path / "selected.sqlite"
    fake_sg.clone_schema(
        server, str(output), login="tester", password="secret", entity_types=["Project"],
    )
    with sqlite3.connect(output) as db:
        assert db.execute('SELECT id FROM "Project"').fetchall() == [(1,)]


def test_read_failure_leaves_no_database(shotgun_site, tmp_path):
    """A failed data read must not publish the already-created schema."""
    import fake_sg

    server, _, state = shotgun_site
    state["mode"] = "read-fault"
    output = tmp_path / "data.sqlite"
    with pytest.raises(RuntimeError, match="Read denied"):
        fake_sg.clone_schema(server, str(output), login="tester", password="secret", all_data=True)
    assert not output.exists()


def test_duplicate_direct_connections_abort_without_data_loss(shotgun_site, tmp_path):
    """Do not silently discard source records when direct endpoint pairs conflict."""
    import fake_sg

    server, _, state = shotgun_site
    pair = {
        "type": "ProjectUserConnection", "project": {"type": "Project", "id": 1},
        "user": {"type": "HumanUser", "id": 2}, "sg_role": "Lead",
    }
    state["records"] = {
        ("ProjectUserConnection", "active"): [{**pair, "id": 1}, {**pair, "id": 2}],
    }
    output = tmp_path / "duplicate.sqlite"
    with pytest.raises(RuntimeError, match="multiple connection records have the same endpoints"):
        fake_sg.clone_schema(server, str(output), login="tester", password="secret", all_data=True)
    assert not output.exists()


def test_clone_preserves_retired_and_active_duplicate_connections(shotgun_site, tmp_path):
    """Clone a retired connection alongside its active replacement without merging them."""
    import fake_sg

    server, _, state = shotgun_site
    pair = {
        "type": "ProjectUserConnection",
        "project": {"type": "Project", "id": 11},
        "user": {"type": "HumanUser", "id": 22},
        "sg_role": "Lead",
    }
    state["records"] = {
        ("ProjectUserConnection", "active"): [{**pair, "id": 1}],
        ("ProjectUserConnection", "retired"): [{**pair, "id": 2}],
    }
    output = tmp_path / "retired-duplicate.sqlite"
    fake_sg.clone_schema(
        server, str(output), login="tester", password="secret", all_data=True, include_retired=True,
    )
    with sqlite3.connect(output) as db:
        assert db.execute('SELECT id FROM "ProjectUserConnection" ORDER BY id').fetchall() == [(1,), (2,)]
        assert db.execute(
            "SELECT entity_id FROM _fake_sg_retired_entities WHERE entity_type = 'ProjectUserConnection'"
        ).fetchall() == [(2,)]


def test_duplicate_active_non_unique_connections_are_preserved(shotgun_site, tmp_path):
    """Clone duplicate active rows on connection tables without a unique index."""
    import fake_sg

    server, _, state = shotgun_site
    state["official"]["HumanUser"]["app_welcomes"] = api_field("multi_entity")
    state["official"]["HumanUser"]["app_welcomes"]["properties"]["valid_types"]["value"] = ["AppWelcome"]
    state["official"]["AppWelcomeUserConnection"] = {
        "app_welcome": api_field("entity"),
        "user": api_field("entity"),
    }
    state["official"]["AppWelcomeUserConnection"]["app_welcome"]["properties"]["valid_types"]["value"] = ["AppWelcome"]
    state["official"]["AppWelcomeUserConnection"]["user"]["properties"]["valid_types"]["value"] = ["HumanUser"]
    state["javascript"]["HumanUser"]["app_welcomes"] = {
        "id": 108,
        "data_type": "multi_entity",
        "through_join_entity_type": "AppWelcomeUserConnection",
        "through_join_field": "user",
    }
    state["javascript"]["AppWelcomeUserConnection"] = {
        "app_welcome": {"data_type": "entity", "allowed_entity_types": ["AppWelcome"]},
        "user": {
            "data_type": "entity",
            "inverse_association": "HumanUser.app_welcomes",
            "allowed_entity_types": ["HumanUser"],
        },
    }
    pair = {
        "type": "AppWelcomeUserConnection",
        "app_welcome": {"type": "AppWelcome", "id": 8},
        "user": {"type": "HumanUser", "id": 295},
    }
    state["records"] = {
        ("HumanUser", "active"): [{
            "type": "HumanUser",
            "id": 295,
            "projects": [],
            "app_welcomes": [
                {"type": "AppWelcome", "id": 8},
                {"type": "AppWelcome", "id": 8},
            ],
        }],
        ("AppWelcomeUserConnection", "active"): [{**pair, "id": 320}, {**pair, "id": 321}],
    }
    output = tmp_path / "non-unique-duplicate.sqlite"
    fake_sg.clone_schema(server, str(output), login="tester", password="secret", all_data=True)
    with sqlite3.connect(output) as db:
        assert db.execute(
            'SELECT id FROM "AppWelcomeUserConnection" ORDER BY id'
        ).fetchall() == [(320,), (321,)]


def test_unresolved_relationship_aborts_without_losing_links(shotgun_site, tmp_path):
    """Reject a nonempty relationship when its connection endpoints are unknown."""
    import fake_sg

    server, _, state = shotgun_site
    state["official"]["Project"]["mystery"] = api_field("multi_entity")
    state["javascript"]["Project"]["mystery"] = {
        "data_type": "multi_entity", "allowed_entity_types": None,
        "through_join_entity_type": "UnknownJoin",
    }
    state["records"] = {
        ("Project", "active"): [{
            "type": "Project", "id": 1, "name": "P", "sg_custom": None, "users": [],
            "mystery": [{"type": "Asset", "id": 2}],
        }],
    }
    output = tmp_path / "unresolved.sqlite"
    with pytest.raises(RuntimeError, match=r"no unambiguous connection routing: Project\.mystery"):
        fake_sg.clone_schema(server, str(output), login="tester", password="secret", all_data=True)
    assert not output.exists()


def test_unresolved_single_reverse_field_does_not_abort_all_data_clone(shotgun_site, tmp_path, capfd):
    """Allow an all-data clone when a reverse_of field's forward entity is disabled."""
    import fake_sg

    server, _, state = shotgun_site
    state["official"]["Project"]["sg_disabled_children"] = api_field("multi_entity")
    state["javascript"]["Project"]["sg_disabled_children"] = {
        "data_type": "multi_entity",
        "allowed_entity_types": ["DisabledEntity"],
        "reverse_of": {"entity_type_name": "DisabledEntity", "name": "sg_project"},
    }
    state["records"] = {
        ("Project", "active"): [{
            "type": "Project", "id": 1, "name": "P", "sg_custom": None, "users": [],
            "sg_disabled_children": [{"type": "DisabledEntity", "id": 42}],
        }],
    }
    output = tmp_path / "disabled-reverse.sqlite"
    fake_sg.clone_schema(server, str(output), login="tester", password="secret", all_data=True)
    assert "Project.sg_disabled_children has an unresolved reverse field" in capfd.readouterr().err
    with sqlite3.connect(output) as db:
        assert db.execute('SELECT id, name FROM "Project"').fetchall() == [(1, "P")]


def test_clone_preserves_scalar_and_entity_values(shotgun_site, tmp_path):
    """Keep JSON, dates, booleans, nulls, and polymorphic entity references."""
    import fake_sg

    server, _, state = shotgun_site
    state["official"]["Task"].update({
        "when": api_field("date"), "enabled": api_field("checkbox"),
        "settings": api_field("serializable"),
    })
    state["records"] = {
        ("Task", "active"): [{
            "type": "Task", "id": 5, "entity": {"type": "Asset", "id": 9},
            "entity__id": 73, "when": "2025-01-02", "enabled": True,
            "settings": {"items": [1, None]},
        }],
    }
    output = tmp_path / "values.sqlite"
    fake_sg.clone_schema(server, str(output), login="tester", password="secret", all_data=True)
    with sqlite3.connect(output) as db:
        ref_column = db.execute(
            "SELECT entity_id_column FROM _fake_sg_display_columns "
            "WHERE entity_type='Task' AND name='entity'"
        ).fetchone()[0]
        row = db.execute(
            f'SELECT entity__type, "{ref_column}", entity__id, "when", enabled, settings '
            'FROM "Task"'
        ).fetchone()
        assert row[:5] == ("Asset", 9, 73, "2025-01-02", 1)
        assert json.loads(row[5]) == {"items": [1, None]}


def test_unreadable_dynamic_field_warns_and_other_fields_are_copied(
    shotgun_site, tmp_path, capfd
):
    """Isolate a source-side field fault without hiding the record or other values."""
    import fake_sg

    server, _, state = shotgun_site
    state["mode"] = "dynamic-fault"
    state["records"] = {
        ("Project", "active"): [
            {"type": "Project", "id": 1, "name": "Copied", "users": []},
        ],
    }
    output = tmp_path / "data.sqlite"
    fake_sg.clone_schema(server, str(output), login="tester", password="secret", all_data=True)
    assert (
        "Project.sg_custom errored out while reading on the source shotgun server for 1 rows; "
        "these values were skipped."
    ) in capfd.readouterr().err
    with sqlite3.connect(output) as db:
        assert db.execute('SELECT name, sg_custom FROM "Project"').fetchall() == [
            ("Copied", None),
        ]


def test_row_specific_read_fault_warns_with_count_and_keeps_nonbroken_values(
    shotgun_site, tmp_path, capfd
):
    """Keep healthy row values when only some rows fail a field read."""
    import fake_sg

    server, _, state = shotgun_site
    state["mode"] = "dynamic-fault-rows"
    state["fault_rows"] = [1]
    state["records"] = {
        ("Project", "active"): [
            {"type": "Project", "id": 1, "name": "Broken", "sg_custom": "secret", "users": []},
            {"type": "Project", "id": 2, "name": "Healthy", "sg_custom": "copied", "users": []},
        ],
    }
    output = tmp_path / "row-fault.sqlite"
    fake_sg.clone_schema(server, str(output), login="tester", password="secret", all_data=True)
    stderr = capfd.readouterr().err
    assert (
        "Project.sg_custom errored out while reading on the source shotgun server for 1 rows; "
        "these values were skipped."
    ) in stderr
    assert "Project.sg_custom failed for row id 1" not in stderr
    with sqlite3.connect(output) as db:
        assert db.execute('SELECT id, name, sg_custom FROM "Project" ORDER BY id').fetchall() == [
            (1, "Broken", None),
            (2, "Healthy", "copied"),
        ]


def test_omitted_field_warns_once_and_other_fields_are_copied(
    shotgun_site, tmp_path, capfd
):
    """Warn once and leave NULL when the source server omits a requested field."""
    import fake_sg

    server, _, state = shotgun_site
    state["records"] = {
        ("Project", "active"): [
            {"type": "Project", "id": 1, "name": "First", "users": []},
            {"type": "Project", "id": 2, "name": "Second", "users": []},
        ],
    }
    output = tmp_path / "omitted.sqlite"
    fake_sg.clone_schema(server, str(output), login="tester", password="secret", all_data=True)
    stderr = capfd.readouterr().err
    assert stderr.count("Project.sg_custom was omitted by the source server") == 1
    with sqlite3.connect(output) as db:
        assert db.execute('SELECT name, sg_custom FROM "Project" ORDER BY id').fetchall() == [
            ("First", None),
            ("Second", None),
        ]


def test_hidden_shared_join_preserves_distinct_sources(shotgun_site, tmp_path):
    """Copy links into a hidden join when multiple source types share one target type."""
    import fake_sg

    server, _, state = shotgun_site
    state["official"]["Project"]["tags"] = api_field("multi_entity")
    state["official"]["Asset"] = {"tags": api_field("multi_entity")}
    for entity in ("Project", "Asset"):
        state["javascript"].setdefault(entity, {})["tags"] = {
            "data_type": "multi_entity", "allowed_entity_types": ["Tag"],
            "through_join_entity_type": "Tagging", "through_join_field": "taggings",
        }
    state["javascript"]["Tagging"] = {
        "created_by": {"data_type": "entity"},
        "updated_by": {"data_type": "entity"},
    }
    tag = {"type": "Tag", "id": 7}
    state["records"] = {
        ("Project", "active"): [
            {"type": "Project", "id": 1, "name": "P", "sg_custom": None,
             "users": [], "tags": [tag, tag]},
        ],
        ("Asset", "active"): [{"type": "Asset", "id": 1, "tags": [tag]}],
    }
    output = tmp_path / "data.sqlite"
    fake_sg.clone_schema(server, str(output), login="tester", password="secret", all_data=True)
    with sqlite3.connect(output) as db:
        assert db.execute(
            'SELECT _fake_sg_source__type, _fake_sg_source__id, '
            '_fake_sg_target__type, _fake_sg_target__id FROM "Tagging" '
            'ORDER BY _fake_sg_source__type'
        ).fetchall() == [("Asset", 1, "Tag", 7), ("Project", 1, "Tag", 7)]


def test_symmetric_self_links_are_merged(shotgun_site, tmp_path):
    """Keep only one connection when the same self-relation is returned from both ends."""
    import fake_sg

    server, _, state = shotgun_site
    state["official"]["Asset"] = {"siblings": api_field("multi_entity")}
    state["javascript"]["Asset"] = {
        "siblings": {
            "data_type": "multi_entity", "allowed_entity_types": ["Asset"],
            "inverse_association": "Asset.siblings",
        },
    }
    state["records"] = {
        ("Asset", "active"): [
            {"type": "Asset", "id": 1, "siblings": [{"type": "Asset", "id": 2}]},
            {"type": "Asset", "id": 2, "siblings": [{"type": "Asset", "id": 1}]},
        ],
    }
    output = tmp_path / "data.sqlite"
    fake_sg.clone_schema(server, str(output), login="tester", password="secret", entity_types=["Asset"])
    with sqlite3.connect(output) as db:
        assert db.execute(
            'SELECT _fake_sg_source__id, _fake_sg_target__id '
            'FROM "FakeSg_Asset_siblings_Connection"'
        ).fetchall() == [(1, 2)]
        with pytest.raises(sqlite3.IntegrityError):
            db.execute(
                'INSERT INTO "FakeSg_Asset_siblings_Connection" '
                '(_fake_sg_source__type, _fake_sg_source__id, '
                '_fake_sg_target__type, _fake_sg_target__id) '
                "VALUES ('Asset', 2, 'Asset', 1)"
            )


def test_hidden_connections_have_individual_tables_and_routing(shotgun_site, tmp_path, capfd):
    """Keep hidden links, inverse pairs, polymorphic links, and single reverses distinct."""
    import fake_sg

    server, _, state = shotgun_site
    official = state["official"]
    javascript = state["javascript"]
    official["Project"].update({
        "widgets": api_field("multi_entity"),
        "addressings": api_field("multi_entity"),
        "siblings": api_field("multi_entity"),
        "tasks": api_field("multi_entity"),
        "refs": api_field("multi_entity"),
        "dynamic": api_field("multi_entity"),
        'weird"refs': api_field("multi_entity"),
    })
    official["Asset"] = {"refs": api_field("multi_entity")}
    official["Widget"] = {"projects": api_field("multi_entity")}
    official["Reference"] = {"links": api_field("multi_entity")}
    official["Task"]["project"] = api_field("entity")
    # An existing entity must not be overwritten by a generated connection.
    official["FakeSg_Project_addressings_Connection"] = {"id": api_field("number")}
    javascript["Project"].update({
        "widgets": {
            "data_type": "multi_entity", "allowed_entity_types": ["Widget"],
            "inverse_association": "Widget.projects",
        },
        "addressings": {
            "data_type": "multi_entity", "allowed_entity_types": ["Group", "HumanUser"],
        },
        "siblings": {"data_type": "multi_entity", "allowed_entity_types": ["Project"]},
        "tasks": {
            "data_type": "multi_entity", "allowed_entity_types": ["Task"],
            "inverse_association": "Task.project",
            "reverse_of": {"entity_type_name": "Task", "name": "project"},
        },
        "refs": {
            "data_type": "multi_entity", "allowed_entity_types": ["Reference"],
            "through_join_entity_type": "HiddenJoin", "through_join_field": "links",
        },
        "dynamic": {"data_type": "multi_entity", "query": {"entity_type": "Task"}},
        'weird"refs': {"data_type": "multi_entity", "allowed_entity_types": ["Widget"]},
    })
    javascript["Asset"] = {"refs": {
        "data_type": "multi_entity", "allowed_entity_types": ["Reference"],
        "through_join_entity_type": "HiddenJoin", "through_join_field": "links",
    }}
    javascript["Widget"] = {"projects": {
        "data_type": "multi_entity", "allowed_entity_types": ["Project"],
        "reverse_of": {"entity_type_name": "Project", "name": "widgets"},
    }}
    javascript["Reference"] = {"links": {
        "data_type": "multi_entity", "allowed_entity_types": ["Project"],
        "inverse_association": "Asset.refs",
    }}
    javascript["Task"]["project"] = {
        "data_type": "entity", "allowed_entity_types": ["Project"],
        "inverse_association": "Project.tasks",
    }
    javascript["HiddenJoin"] = {"metadata": {"data_type": "text"}}
    output = tmp_path / "connections.sqlite"
    fake_sg.clone_schema(server, str(output), login="tester", password="secret")
    assert "reverse field on Asset not listed among its allowed types" in capfd.readouterr().err

    with sqlite3.connect(output) as db:
        db.row_factory = sqlite3.Row

        def field(entity, name):
            """Load source and inferred metadata for one field."""
            row = db.execute(
                "SELECT * FROM _fake_sg_display_columns WHERE entity_type=? AND name=?",
                (entity, name),
            ).fetchone()
            return row, json.loads(row["inferred_schema"]) if row["inferred_schema"] else None

        project, forward = field("Project", "widgets")
        _, reverse = field("Widget", "projects")
        assert json.loads(project["javascript_schema"]) == javascript["Project"]["widgets"]
        join = forward["through_join_entity_type"]
        assert reverse["through_join_entity_type"] == join
        assert forward["fake_sg_source_field"] == reverse["fake_sg_target_field"]
        assert forward["fake_sg_target_field"] == reverse["fake_sg_source_field"]
        source = field(join, forward["fake_sg_source_field"])[0]
        target = field(join, forward["fake_sg_target_field"])[0]
        assert source["entity_type_column"]
        assert target["entity_id_column"]
        backlink = field("Project", forward["through_join_field"])[1]
        assert backlink["reverse_of"] == {
            "entity_type_name": join, "name": forward["fake_sg_source_field"],
        }
        assert db.execute('SELECT count(*) FROM "' + join + '"').fetchone()[0] == 0
        columns = [
            source["entity_type_column"], source["entity_id_column"],
            target["entity_type_column"], target["entity_id_column"],
        ]
        quoted_columns = ", ".join('"' + column.replace('"', '""') + '"' for column in columns)
        db.execute(
            'INSERT INTO "' + join + '" (' + quoted_columns + ') VALUES (?, ?, ?, ?)',
            ("Project", 10, "Widget", 20),
        )
        reverse_source = field(join, reverse["fake_sg_source_field"])[0]
        reverse_target = field(join, reverse["fake_sg_target_field"])[0]
        result = db.execute(
            'SELECT "' + reverse_target["entity_id_column"] + '" FROM "' + join
            + '" WHERE "' + reverse_source["entity_id_column"] + '" = ?',
            (20,),
        ).fetchone()
        assert result[0] == 10

        _, polymorphic = field("Project", "addressings")
        address_join = polymorphic["through_join_entity_type"]
        assert address_join != "FakeSg_Project_addressings_Connection"
        target = field(address_join, polymorphic["fake_sg_target_field"])[1]
        assert set(target["allowed_entity_types"]) == {"Group", "HumanUser"}
        _, self_link = field("Project", "siblings")
        assert self_link["through_join_entity_type"] not in (join, address_join)
        _, quoted = field("Project", 'weird"refs')
        quoted_join = quoted["through_join_entity_type"]
        assert db.execute(
            "SELECT count(*) FROM " + '"' + quoted_join.replace('"', '""') + '"'
        ).fetchone()[0] == 0
        assert field("Project", "tasks")[1] is None
        assert field("Project", "dynamic")[1] is None

        _, inferred = field("Reference", "links")
        _, known = field("Project", "refs")
        assert inferred["through_join_entity_type"] == "HiddenJoin"
        assert known["through_join_entity_type"] == "HiddenJoin"
        assert inferred["fake_sg_source_field"] == known["fake_sg_target_field"]
        assert field("Asset", "refs")[1]["fake_sg_source_field"] == known["fake_sg_source_field"]
        endpoint = field("HiddenJoin", known["fake_sg_source_field"])[1]
        assert set(endpoint["allowed_entity_types"]) == {"Project", "Asset"}
        assert field("HiddenJoin", "metadata")[0]["javascript_schema"] is not None
        assert db.execute(
            "SELECT count(*) FROM sqlite_master WHERE name='_fake_sg_links'"
        ).fetchone()[0] == 0


def test_ambiguous_relationships_warn_without_inventing_routes(shotgun_site, tmp_path, capfd):
    """Keep contradictory or unresolvable reverse metadata from becoming fake joins."""
    import fake_sg

    server, _, state = shotgun_site
    for entity, references in {
        "First": ["Second.links", "Third.links"],
        "Second": ["First.links", "Third.links"],
        "Third": ["First.links", "Second.links"],
    }.items():
        state["official"][entity] = {"links": api_field("multi_entity")}
        state["javascript"][entity] = {"links": {
            "data_type": "multi_entity",
            "inverse_association": references,
        }}
    state["javascript"]["Mystery"] = {"links": {
        "data_type": "multi_entity",
        "reverse_of": {"entity_type_name": "Missing", "name": "link"},
    }}
    output = tmp_path / "ambiguous.sqlite"
    fake_sg.clone_schema(server, str(output), login="tester", password="secret")
    warnings = capfd.readouterr().err
    assert "conflicting reverse relationships" in warnings
    assert "Mystery.links has an unresolved reverse field" in warnings
    with sqlite3.connect(output) as db:
        rows = db.execute(
            "SELECT entity_type, inferred_schema FROM _fake_sg_display_columns "
            "WHERE entity_type IN ('First', 'Second', 'Third', 'Mystery')"
        ).fetchall()
        assert len(rows) == 4
        assert all(inferred is None for _, inferred in rows)


@pytest.mark.parametrize(
    ("flags", "expected_reads", "expected_projects"),
    [
        ([], set(), 0),
        (["--all-data"], {"Project", "HumanUser", "Task", "ProjectUserConnection", 'Weird"Entity'}, 1),
        (["--entity-type", "Project", "--entity-type", "HumanUser"],
         {"Project", "HumanUser", "ProjectUserConnection"}, 1),
    ],
)
def test_cli_clone_supports_data_modes(
    shotgun_site, tmp_path, flags, expected_reads, expected_projects
):
    """Check CLI data modes, repeated selections, and script credential handling."""
    server, requests, state = shotgun_site
    state["records"][("Project", "active")] = [{
        "type": "Project", "id": 1, "name": "P", "sg_custom": None, "users": [],
    }]
    output = tmp_path / "cli.sqlite"
    env = os.environ.copy()
    for key in (
        "SHOTGUN_SERVER", "SHOTGUN_LOGIN", "SHOTGUN_PASSWORD",
        "SHOTGUN_SCRIPT_NAME", "SHOTGUN_API_KEY", "SHOTGUN_SUDO_AS_LOGIN",
    ):
        env.pop(key, None)
    result = subprocess.run(
        [
            "cargo", "run", "--quiet", "--bin", "fake-sg", "--", "clone-schema",
            "--server", server, "--output", str(output),
            "--script-name", "test-script", "--api-key", "test-key",
            *flags,
        ],
        cwd=Path(__file__).resolve().parents[1],
        env=env,
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert result.returncode == 0, result.stderr
    assert requests[0][1]["params"] == [{"script_name": "test-script", "script_key": "test-key"}]
    reads = {
        body["params"][1]["type"] for _, body in requests
        if isinstance(body, dict) and body.get("method_name") == "read"
    }
    assert reads == expected_reads
    with sqlite3.connect(output) as db:
        assert db.execute("SELECT count(*) FROM _fake_sg_display_columns").fetchone()[0] > 0
        assert db.execute('SELECT count(*) FROM "Project"').fetchone()[0] == expected_projects


def test_cli_clone_progress_and_verbose_output(shotgun_site, tmp_path):
    """Check CLI progress updates, table percentages, and `--verbose` find/row details."""
    server, _, state = shotgun_site
    state["page_size"] = 1
    state["records"][("Project", "active")] = [
        {"type": "Project", "id": 1, "name": "Alpha", "sg_custom": None, "users": []},
        {"type": "Project", "id": 2, "name": "Beta", "sg_custom": None, "users": []},
    ]
    state["records"][("Project", "retired")] = [
        {"type": "Project", "id": 3, "name": "Old", "sg_custom": None, "users": []},
    ]
    env = os.environ.copy()
    for key in (
        "SHOTGUN_SERVER", "SHOTGUN_LOGIN", "SHOTGUN_PASSWORD",
        "SHOTGUN_SCRIPT_NAME", "SHOTGUN_API_KEY", "SHOTGUN_SUDO_AS_LOGIN",
    ):
        env.pop(key, None)

    def run_cli(output_name, extra_flags):
        """Invoke the standalone CLI clone-schema command and return its completed process."""
        output = tmp_path / output_name
        return subprocess.run(
            [
                "cargo", "run", "--quiet", "--bin", "fake-sg", "--", "clone-schema",
                "--server", server, "--output", str(output),
                "--script-name", "test-script", "--api-key", "test-key",
                "--all-data",
                *extra_flags,
            ],
            cwd=Path(__file__).resolve().parents[1],
            env=env,
            capture_output=True,
            text=True,
            timeout=120,
        )

    default_result = run_cli("default.sqlite", [])
    assert default_result.returncode == 0, default_result.stderr
    assert "Reading schema..." in default_result.stdout
    assert "Reading REST metadata..." in default_result.stdout
    assert "Reading site preferences..." in default_result.stdout
    assert "Writing schema (" in default_result.stdout
    assert "[  0%] Copying HumanUser (1/5)..." in default_result.stdout
    assert "[ 20%] Copying Project (2/5)..." in default_result.stdout
    assert "[100%] Copied 5 tables." in default_result.stdout
    assert "sg.find(" not in default_result.stdout
    assert "Copied Project:" not in default_result.stdout

    verbose_result = run_cli("verbose.sqlite", ["--verbose"])
    assert verbose_result.returncode == 0, verbose_result.stderr
    assert "Reading schema..." in verbose_result.stdout
    assert "Writing schema (" in verbose_result.stdout
    assert "[ 20%] Copying Project (2/5)..." in verbose_result.stdout
    assert 'sg.find("Project", retired_only=False, page=1,' in verbose_result.stdout
    assert 'sg.find("Project", retired_only=False, page=2,' in verbose_result.stdout
    assert "retired_only=True" not in verbose_result.stdout
    assert "Copied Project: 2 rows" in verbose_result.stdout
    assert "Copied HumanUser: 0 rows" in verbose_result.stdout
    assert "[100%] Copied 5 tables." in verbose_result.stdout
    with sqlite3.connect(tmp_path / "verbose.sqlite") as database:
        assert database.execute('SELECT id FROM "Project" ORDER BY id').fetchall() == [(1,), (2,)]
        assert database.execute("SELECT count(*) FROM _fake_sg_retired_entities").fetchone() == (0,)

    retired_result = run_cli("retired.sqlite", ["--verbose", "--include-retired"])
    assert retired_result.returncode == 0, retired_result.stderr
    assert 'sg.find("Project", retired_only=True, page=1,' in retired_result.stdout
    assert "Copied Project: 3 rows (2 active, 1 retired)" in retired_result.stdout
    with sqlite3.connect(tmp_path / "retired.sqlite") as database:
        assert database.execute('SELECT id FROM "Project" ORDER BY id').fetchall() == [
            (1,), (2,), (3,),
        ]
        assert database.execute(
            "SELECT entity_type, entity_id FROM _fake_sg_retired_entities"
        ).fetchall() == [("Project", 3)]


def test_cli_verbose_shows_each_failed_row_warning(shotgun_site, tmp_path):
    """Print per-row field fault warnings only in verbose CLI mode."""
    server, _, state = shotgun_site
    state["mode"] = "dynamic-fault-rows"
    state["fault_rows"] = [1]
    state["records"] = {
        ("Project", "active"): [
            {"type": "Project", "id": 1, "name": "Broken", "sg_custom": "secret", "users": []},
            {"type": "Project", "id": 2, "name": "Healthy", "sg_custom": "copied", "users": []},
        ],
    }
    env = os.environ.copy()
    for key in (
        "SHOTGUN_SERVER", "SHOTGUN_LOGIN", "SHOTGUN_PASSWORD",
        "SHOTGUN_SCRIPT_NAME", "SHOTGUN_API_KEY", "SHOTGUN_SUDO_AS_LOGIN",
    ):
        env.pop(key, None)

    def run_cli(output_name, extra_flags):
        """Invoke clone-schema with script credentials and selected flags."""
        output = tmp_path / output_name
        return subprocess.run(
            [
                "cargo", "run", "--quiet", "--bin", "fake-sg", "--", "clone-schema",
                "--server", server, "--output", str(output),
                "--script-name", "test-script", "--api-key", "test-key",
                "--all-data",
                *extra_flags,
            ],
            cwd=Path(__file__).resolve().parents[1],
            env=env,
            capture_output=True,
            text=True,
            timeout=120,
        )

    default_result = run_cli("row-default.sqlite", [])
    assert default_result.returncode == 0, default_result.stderr
    assert (
        "Project.sg_custom errored out while reading on the source shotgun server for 1 rows; "
        "these values were skipped."
    ) in default_result.stderr
    assert "Project.sg_custom failed for row id 1" not in default_result.stdout
    assert "Project.sg_custom failed for row id 1" not in default_result.stderr

    verbose_result = run_cli("row-verbose.sqlite", ["--verbose"])
    assert verbose_result.returncode == 0, verbose_result.stderr
    assert (
        "Warning: Project.sg_custom failed for row id 1 on active page 1; value could not be copied. Source error:"
    ) in verbose_result.stdout
    assert "API read() CRUD ERROR #10" in verbose_result.stdout
    assert (
        "Project.sg_custom errored out while reading on the source shotgun server for 1 rows; "
        "these values were skipped."
    ) in verbose_result.stderr


def test_cli_clone_sudo_as_login(shotgun_site, tmp_path):
    """Check `--sudo-as-login` sends `sudo_as_login` in auth params and rejects empty values."""
    server, requests, _ = shotgun_site
    env = os.environ.copy()
    for key in (
        "SHOTGUN_SERVER", "SHOTGUN_LOGIN", "SHOTGUN_PASSWORD",
        "SHOTGUN_SCRIPT_NAME", "SHOTGUN_API_KEY", "SHOTGUN_SUDO_AS_LOGIN",
    ):
        env.pop(key, None)

    output = tmp_path / "sudo.sqlite"
    result = subprocess.run(
        [
            "cargo", "run", "--quiet", "--bin", "fake-sg", "--", "clone-schema",
            "--server", server, "--output", str(output),
            "--script-name", "test-script", "--api-key", "test-key",
            "--sudo-as-login", "alice",
        ],
        cwd=Path(__file__).resolve().parents[1],
        env=env,
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert result.returncode == 0, result.stderr
    assert requests[0][1]["params"] == [{
        "script_name": "test-script",
        "script_key": "test-key",
        "sudo_as_login": "alice",
    }]

    empty_result = subprocess.run(
        [
            "cargo", "run", "--quiet", "--bin", "fake-sg", "--", "clone-schema",
            "--server", server, "--output", str(tmp_path / "empty.sqlite"),
            "--script-name", "test-script", "--api-key", "test-key",
            "--sudo-as-login", "",
        ],
        cwd=Path(__file__).resolve().parents[1],
        env=env,
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert empty_result.returncode != 0
    assert "sudo_as_login must not be empty" in empty_result.stderr


def test_cli_clone_warns_and_continues_on_entity_permission_error(shotgun_site, tmp_path):
    """Warn on console and keep cloning remaining tables when an entity read is denied."""
    server, _, state = shotgun_site
    state["denied_entities"] = {"Task"}
    state["records"][("Project", "active")] = [
        {"type": "Project", "id": 1, "name": "Alpha", "sg_custom": None, "users": []},
    ]
    env = os.environ.copy()
    for key in (
        "SHOTGUN_SERVER", "SHOTGUN_LOGIN", "SHOTGUN_PASSWORD",
        "SHOTGUN_SCRIPT_NAME", "SHOTGUN_API_KEY", "SHOTGUN_SUDO_AS_LOGIN",
    ):
        env.pop(key, None)

    output = tmp_path / "partial_perms.sqlite"
    result = subprocess.run(
        [
            "cargo", "run", "--quiet", "--bin", "fake-sg", "--", "clone-schema",
            "--server", server, "--output", str(output),
            "--script-name", "test-script", "--api-key", "test-key",
            "--all-data",
        ],
        cwd=Path(__file__).resolve().parents[1],
        env=env,
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert result.returncode == 0, result.stderr
    assert result.stderr.count("Task could not be read due to permissions") == 1
    assert "DENY see_entity FOR entity_type => Task" in result.stderr
    with sqlite3.connect(output) as db:
        assert db.execute('SELECT count(*) FROM "Project"').fetchone()[0] == 1
        assert db.execute('SELECT count(*) FROM "Task"').fetchone()[0] == 0


def test_cli_clone_default_excluded_entities_and_all_data_for_real(shotgun_site, tmp_path):
    """Exclude EventLogEntry, Page, PageHit, and PageSetting from `--all-data` unless requested."""
    server, requests, state = shotgun_site
    state["official"]["EventLogEntry"] = {"event_type": api_field("text")}
    state["official"]["Page"] = {"name": api_field("text")}
    state["official"]["PageHit"] = {"url": api_field("text")}
    state["official"]["PageSetting"] = {"name": api_field("text")}
    state["records"][("Project", "active")] = [
        {"type": "Project", "id": 1, "name": "Alpha", "sg_custom": None, "users": []},
    ]
    state["records"][("EventLogEntry", "active")] = [
        {"type": "EventLogEntry", "id": 10, "event_type": "Shotgun_Project_New"},
    ]
    state["records"][("Page", "active")] = [
        {"type": "Page", "id": 15, "name": "Shots"},
    ]
    state["records"][("PageHit", "active")] = [
        {"type": "PageHit", "id": 20, "url": "/page/1"},
    ]
    state["records"][("PageSetting", "active")] = [
        {"type": "PageSetting", "id": 25, "name": "Default"},
    ]
    env = os.environ.copy()
    for key in (
        "SHOTGUN_SERVER", "SHOTGUN_LOGIN", "SHOTGUN_PASSWORD",
        "SHOTGUN_SCRIPT_NAME", "SHOTGUN_API_KEY", "SHOTGUN_SUDO_AS_LOGIN",
    ):
        env.pop(key, None)

    excluded = {"EventLogEntry", "Page", "PageHit", "PageSetting"}

    all_data_output = tmp_path / "all_data.sqlite"
    all_data_result = subprocess.run(
        [
            "cargo", "run", "--quiet", "--bin", "fake-sg", "--", "clone-schema",
            "--server", server, "--output", str(all_data_output),
            "--script-name", "test-script", "--api-key", "test-key",
            "--all-data",
        ],
        cwd=Path(__file__).resolve().parents[1],
        env=env,
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert all_data_result.returncode == 0, all_data_result.stderr
    all_data_reads = {
        body["params"][1]["type"] for _, body in requests
        if isinstance(body, dict) and body.get("method_name") == "read"
    }
    assert all_data_reads.isdisjoint(excluded)
    with sqlite3.connect(all_data_output) as db:
        assert db.execute('SELECT count(*) FROM "Project"').fetchone()[0] == 1
        for entity_type in excluded:
            assert db.execute(f'SELECT count(*) FROM "{entity_type}"').fetchone()[0] == 0

    requests.clear()
    explicit_output = tmp_path / "explicit_events.sqlite"
    explicit_result = subprocess.run(
        [
            "cargo", "run", "--quiet", "--bin", "fake-sg", "--", "clone-schema",
            "--server", server, "--output", str(explicit_output),
            "--script-name", "test-script", "--api-key", "test-key",
            "--entity-type", "EventLogEntry",
            "--entity-type", "Page",
            "--entity-type", "PageHit",
            "--entity-type", "PageSetting",
        ],
        cwd=Path(__file__).resolve().parents[1],
        env=env,
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert explicit_result.returncode == 0, explicit_result.stderr
    explicit_reads = {
        body["params"][1]["type"] for _, body in requests
        if isinstance(body, dict) and body.get("method_name") == "read"
    }
    assert explicit_reads == excluded
    with sqlite3.connect(explicit_output) as db:
        assert db.execute('SELECT id, event_type FROM "EventLogEntry"').fetchall() == [
            (10, "Shotgun_Project_New"),
        ]
        assert db.execute('SELECT id, name FROM "Page"').fetchall() == [(15, "Shots")]
        assert db.execute('SELECT id, url FROM "PageHit"').fetchall() == [(20, "/page/1")]
        assert db.execute('SELECT id, name FROM "PageSetting"').fetchall() == [(25, "Default")]

    requests.clear()
    for_real_output = tmp_path / "all_data_for_real.sqlite"
    for_real_result = subprocess.run(
        [
            "cargo", "run", "--quiet", "--bin", "fake-sg", "--", "clone-schema",
            "--server", server, "--output", str(for_real_output),
            "--script-name", "test-script", "--api-key", "test-key",
            "--all-data-for-real",
        ],
        cwd=Path(__file__).resolve().parents[1],
        env=env,
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert for_real_result.returncode == 0, for_real_result.stderr
    for_real_reads = {
        body["params"][1]["type"] for _, body in requests
        if isinstance(body, dict) and body.get("method_name") == "read"
    }
    assert excluded.issubset(for_real_reads)
    assert "Project" in for_real_reads
    with sqlite3.connect(for_real_output) as db:
        assert db.execute('SELECT count(*) FROM "Project"').fetchone()[0] == 1
        for entity_type in excluded:
            assert db.execute(f'SELECT count(*) FROM "{entity_type}"').fetchone()[0] == 1


def test_cli_clone_skip_entity_type_adds_to_default_exclusions(shotgun_site, tmp_path):
    """Skip extra entity types alongside default exclusions with `--all-data --skip-entity-type`."""
    server, requests, state = shotgun_site
    state["official"]["EventLogEntry"] = {"event_type": api_field("text")}
    state["official"]["Task"] = {"content": api_field("text")}
    state["records"][("Project", "active")] = [
        {"type": "Project", "id": 1, "name": "Alpha", "sg_custom": None, "users": []},
    ]
    state["records"][("HumanUser", "active")] = [
        {"type": "HumanUser", "id": 2, "projects": []},
    ]
    state["records"][("Task", "active")] = [
        {"type": "Task", "id": 3, "content": "Animate"},
    ]
    state["records"][("EventLogEntry", "active")] = [
        {"type": "EventLogEntry", "id": 10, "event_type": "Shotgun_Project_New"},
    ]
    env = os.environ.copy()
    for key in (
        "SHOTGUN_SERVER",
        "SHOTGUN_LOGIN",
        "SHOTGUN_PASSWORD",
        "SHOTGUN_SCRIPT_NAME",
        "SHOTGUN_API_KEY",
        "SHOTGUN_SUDO_AS_LOGIN",
    ):
        env.pop(key, None)

    output = tmp_path / "skipped.sqlite"
    result = subprocess.run(
        [
            "cargo",
            "run",
            "--quiet",
            "--bin",
            "fake-sg",
            "--",
            "clone-schema",
            "--server",
            server,
            "--output",
            str(output),
            "--script-name",
            "test-script",
            "--api-key",
            "test-key",
            "--all-data",
            "--skip-entity-type",
            "Task",
            "--skip-entity-type",
            "HumanUser",
        ],
        cwd=Path(__file__).resolve().parents[1],
        env=env,
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert result.returncode == 0, result.stderr
    reads = {
        body["params"][1]["type"]
        for _, body in requests
        if isinstance(body, dict) and body.get("method_name") == "read"
    }
    assert "Project" in reads
    assert reads.isdisjoint({"EventLogEntry", "Task", "HumanUser"})
    with sqlite3.connect(output) as db:
        assert db.execute('SELECT count(*) FROM "Project"').fetchone()[0] == 1
        assert db.execute('SELECT count(*) FROM "Task"').fetchone()[0] == 0
        assert db.execute('SELECT count(*) FROM "HumanUser"').fetchone()[0] == 0
        assert db.execute('SELECT count(*) FROM "EventLogEntry"').fetchone()[0] == 0

    conflict_result = subprocess.run(
        [
            "cargo",
            "run",
            "--quiet",
            "--bin",
            "fake-sg",
            "--",
            "clone-schema",
            "--server",
            server,
            "--output",
            str(tmp_path / "conflict.sqlite"),
            "--script-name",
            "test-script",
            "--api-key",
            "test-key",
            "--all-data-for-real",
            "--skip-entity-type",
            "Task",
        ],
        cwd=Path(__file__).resolve().parents[1],
        env=env,
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert conflict_result.returncode != 0


def test_cli_clone_always_clones_status_entity(shotgun_site, tmp_path):
    """Always copy Status records across schema-only, selected-type, and all-data clones."""
    server, requests, state = shotgun_site
    state["official"]["Status"] = {
        "code": api_field("text"),
        "name": api_field("text"),
    }
    state["records"][("Status", "active")] = [
        {"type": "Status", "id": 1, "code": "ip", "name": "In Progress"},
        {"type": "Status", "id": 2, "code": "fin", "name": "Final"},
    ]
    state["records"][("Project", "active")] = [
        {"type": "Project", "id": 10, "name": "Alpha", "sg_custom": None, "users": []},
    ]
    env = os.environ.copy()
    for key in (
        "SHOTGUN_SERVER", "SHOTGUN_LOGIN", "SHOTGUN_PASSWORD",
        "SHOTGUN_SCRIPT_NAME", "SHOTGUN_API_KEY", "SHOTGUN_SUDO_AS_LOGIN",
    ):
        env.pop(key, None)

    for label, flags, expected_projects in [
        ("schema_only", [], 0),
        ("selected", ["--entity-type", "Project"], 1),
        ("all_data", ["--all-data"], 1),
    ]:
        requests.clear()
        output = tmp_path / f"{label}.sqlite"
        result = subprocess.run(
            [
                "cargo", "run", "--quiet", "--bin", "fake-sg", "--", "clone-schema",
                "--server", server, "--output", str(output),
                "--script-name", "test-script", "--api-key", "test-key",
                *flags,
            ],
            cwd=Path(__file__).resolve().parents[1],
            env=env,
            capture_output=True,
            text=True,
            timeout=120,
        )
        assert result.returncode == 0, result.stderr
        with sqlite3.connect(output) as db:
            assert db.execute('SELECT id, code, name FROM "Status" ORDER BY id').fetchall() == [
                (1, "ip", "In Progress"),
                (2, "fin", "Final"),
            ]
            assert db.execute('SELECT count(*) FROM "Project"').fetchone()[0] == expected_projects


def test_cli_clone_prompts_before_overwriting_output_file(shotgun_site, tmp_path):
    """Prompt for overwrite when output exists and allow bypass with `-y`."""
    server, _, state = shotgun_site
    state["records"] = {
        ("Project", "active"): [
            {"type": "Project", "id": 1, "name": "Copied", "sg_custom": None, "users": []},
        ],
    }
    env = os.environ.copy()
    for key in (
        "SHOTGUN_SERVER", "SHOTGUN_LOGIN", "SHOTGUN_PASSWORD",
        "SHOTGUN_SCRIPT_NAME", "SHOTGUN_API_KEY", "SHOTGUN_SUDO_AS_LOGIN",
    ):
        env.pop(key, None)

    output = tmp_path / "existing.sqlite"
    output.write_text("do not overwrite")

    decline_result = subprocess.run(
        [
            "cargo", "run", "--quiet", "--bin", "fake-sg", "--", "clone-schema",
            "--server", server, "--output", str(output),
            "--script-name", "test-script", "--api-key", "test-key",
            "--all-data",
        ],
        cwd=Path(__file__).resolve().parents[1],
        env=env,
        input="n\n",
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert decline_result.returncode == 0, decline_result.stderr
    assert "Overwrite? [y/N]:" in decline_result.stdout
    assert "Canceled: existing output file was not overwritten." in decline_result.stderr
    assert output.read_text() == "do not overwrite"

    accept_result = subprocess.run(
        [
            "cargo", "run", "--quiet", "--bin", "fake-sg", "--", "clone-schema",
            "--server", server, "--output", str(output),
            "--script-name", "test-script", "--api-key", "test-key",
            "--all-data",
        ],
        cwd=Path(__file__).resolve().parents[1],
        env=env,
        input="y\n",
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert accept_result.returncode == 0, accept_result.stderr
    assert "Overwrite? [y/N]:" in accept_result.stdout
    with closing(sqlite3.connect(output)) as db:
        assert db.execute('SELECT id FROM "Project"').fetchall() == [(1,)]

    # Close the check's connection first: Windows can't replace an open database file.
    output.write_text("overwrite without prompt")
    yes_result = subprocess.run(
        [
            "cargo", "run", "--quiet", "--bin", "fake-sg", "--", "clone-schema",
            "--server", server, "--output", str(output),
            "--script-name", "test-script", "--api-key", "test-key",
            "--all-data", "-y",
        ],
        cwd=Path(__file__).resolve().parents[1],
        env=env,
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert yes_result.returncode == 0, yes_result.stderr
    assert "Overwrite? [y/N]:" not in yes_result.stdout
    with closing(sqlite3.connect(output)) as db:
        assert db.execute('SELECT id FROM "Project"').fetchall() == [(1,)]


@pytest.mark.parametrize("storage_mode", ["sqlite", "directory"])
def test_clone_downloads_attachments_images_and_filmstrips(
    shotgun_site, tmp_path, storage_mode
):
    """Clone synthetic files, preserve their bytes, and rewrite the copied URLs."""
    import fake_sg

    server, requests, state = shotgun_site
    state["official"]["Asset"] = {
        "image": api_field("image"),
        "filmstrip_image": api_field("image"),
    }
    state["official"]["Attachment"] = {"this_file": api_field("serializable")}
    origin = f"{urlsplit(server).scheme}://{urlsplit(server).netloc}"
    attachment_bytes = b"synthetic attachment"
    image_bytes = b"synthetic thumbnail"
    filmstrip_bytes = b"synthetic filmstrip"
    state["records"][("Attachment", "active")] = [{
        "type": "Attachment",
        "id": 5,
        "this_file": {
            "link_type": "upload",
            "name": "sample.txt",
            "url": f"{origin}/file_serve/attachment/5",
        },
    }]
    state["records"][("Asset", "active")] = [{
        "type": "Asset",
        "id": 2,
        "image": f"{origin}/thumbnail/api_image/11?signature=synthetic",
        "filmstrip_image": f"{origin}/thumbnail/filmstrip/Asset/2?thumbnail_id=12",
    }]
    state["downloads"] = {
        "/site/file_serve/attachment/5": (attachment_bytes, "text/plain"),
        "/thumbnail/api_image/11": (image_bytes, "image/jpeg"),
        "/thumbnail/filmstrip/Asset/2": (filmstrip_bytes, "image/jpeg"),
    }

    output = tmp_path / "with-files.sqlite"
    options = {"download_files": True}
    directory = tmp_path / "uploads"
    if storage_mode == "directory":
        options = {"file_storage": str(directory)}
    fake_sg.clone_schema(
        server, str(output), login="tester", password="secret", all_data=True, **options,
    )

    with sqlite3.connect(output) as db:
        file_value = json.loads(db.execute(
            'SELECT this_file FROM "Attachment" WHERE id = 5'
        ).fetchone()[0])
        assert file_value["url"] == "/_fake_sg/upload/5"
        assert db.execute('SELECT image FROM "Asset" WHERE id = 2').fetchone()[0] == (
            "/_fake_sg/thumbnail/api_image/11"
        )
        assert db.execute('SELECT filmstrip_image FROM "Asset" WHERE id = 2').fetchone()[0] == (
            "/_fake_sg/thumbnail/filmstrip/Asset/2"
        )

        if storage_mode == "sqlite":
            assert db.execute(
                "SELECT content_type, contents FROM _fake_sg_uploads WHERE attachment_id = 5"
            ).fetchone() == ("text/plain", attachment_bytes)
            assert db.execute(
                "SELECT id, content_type, contents FROM _fake_sg_thumbnails ORDER BY id"
            ).fetchall() == [
                (11, "image/jpeg", image_bytes),
                (12, "image/jpeg", filmstrip_bytes),
            ]
        else:
            assert (directory / "attachments" / "5").read_bytes() == attachment_bytes
            assert (directory / "thumbnails" / "11").read_bytes() == image_bytes
            assert (directory / "thumbnails" / "12").read_bytes() == filmstrip_bytes
            assert db.execute(
                "SELECT contents FROM _fake_sg_uploads WHERE attachment_id = 5"
            ).fetchone()[0] == b""

    download_requests = [
        (path, cookie) for path, cookie in requests
        if isinstance(path, str) and any(
            part in path for part in ("file_serve", "api_image", "filmstrip")
        )
    ]
    assert len(download_requests) == 3
    assert all(cookie == "_session_id=test-token" for path, cookie in download_requests
               if "file_serve" in path or "filmstrip" in path)
    assert next(cookie for path, cookie in download_requests if "api_image" in path) is None


@pytest.mark.parametrize("mode", ["fault", "js-error", "bad-schema", "empty-schema"])
def test_clone_failures_leave_no_database(shotgun_site, tmp_path, mode):
    """Ensure API and JavaScript authentication failures cannot look like successful clones."""
    import fake_sg

    server, _, state = shotgun_site
    state["mode"] = mode
    output = tmp_path / "failed.sqlite"
    with pytest.raises(RuntimeError, match="fault|HTTP 403|no data type|empty schema") as error:
        fake_sg.clone_schema(server, str(output), login="tester", password="secret")
    if mode == "fault":
        assert "Authentication failed" in str(error.value)
        assert "tester" not in str(error.value)
        assert "secret" not in str(error.value)
    assert not output.exists()
    assert list(tmp_path.iterdir()) == []


def test_invalid_credentials_and_existing_file_are_rejected(shotgun_site, tmp_path):
    """Protect an existing file and reject incomplete or mixed credential pairs."""
    import fake_sg

    server, requests, _ = shotgun_site
    output = tmp_path / "existing.sqlite"
    output.write_bytes(b"keep")
    with pytest.raises(ValueError):
        fake_sg.clone_schema(server, str(output), login="tester")
    with pytest.raises(ValueError):
        fake_sg.clone_schema(
            server, str(output), login="tester", password="secret",
            script_name="mixed", api_key="key",
        )
    with pytest.raises(RuntimeError, match="already exists"):
        fake_sg.clone_schema(server, str(output), login="tester", password="secret")
    assert output.read_bytes() == b"keep"
    assert requests == []


def test_invalid_data_selection_is_rejected(shotgun_site, tmp_path):
    """Reject conflicting, empty, and unavailable selections without publishing output."""
    import fake_sg

    server, requests, _ = shotgun_site
    output = tmp_path / "invalid.sqlite"
    for options in (
        {"all_data": True, "entity_types": ["Project"]},
        {"entity_types": []},
        {"entity_types": [""]},
    ):
        with pytest.raises(ValueError):
            fake_sg.clone_schema(server, str(output), login="tester", password="secret", **options)
    assert requests == []
    for entity in ("NotAType", "HiddenEntity"):
        with pytest.raises(RuntimeError, match="not available through the official API"):
            fake_sg.clone_schema(
                server, str(output), login="tester", password="secret", entity_types=[entity],
            )
        assert not output.exists()
    assert not any(isinstance(body, dict) and body.get("method_name") == "read"
                   for _, body in requests)


def test_clone_has_generated_editor_metadata():
    """Keep the native Python signature and documentation aligned with its generated stub."""
    import ast
    import inspect
    from importlib.resources import files

    import fake_sg

    stub = ast.parse(files("fake_sg").joinpath("__init__.pyi").read_text(encoding="utf-8"))
    function = next(
        node for node in stub.body
        if isinstance(node, ast.FunctionDef) and node.name == "clone_schema"
    )
    signature = inspect.signature(fake_sg.clone_schema)
    assert [arg.arg for arg in function.args.args + function.args.kwonlyargs] == list(signature.parameters)
    assert ast.get_docstring(function) == inspect.getdoc(fake_sg.clone_schema)


def test_clone_records_retirement_times_from_event_log(shotgun_site, tmp_path, capfd):
    """Store each retired record's latest logged retirement second for Project revival."""
    import fake_sg

    server, requests, state = shotgun_site
    state["records"] = {
        ("Project", "active"): [{"type": "Project", "id": 11, "name": "Active", "sg_custom": None, "users": []}],
        ("Project", "retired"): [
            {"type": "Project", "id": 12, "name": "Retired", "sg_custom": None, "users": []},
            {"type": "Project", "id": 13, "name": "Unlogged", "sg_custom": None, "users": []},
        ],
    }

    def retirement(event_id, kind, entity_id, date):
        """Build a retirement event the way the source event log returns it."""
        return {
            "type": "EventLogEntry", "id": event_id, "event_type": f"Shotgun_{kind}_Retirement",
            "meta": {
                "type": "entity_retirement", "entity_type": kind, "entity_id": entity_id,
                "id": entity_id, "class_name": kind, "display_name": "x", "retirement_date": date,
            },
        }

    state["records"][("EventLogEntry", "active")] = [
        # Project 12 was retired, revived, and retired again; the latest event wins.
        retirement(1, "Project", 12, "2026-01-01 00:00:00 UTC"),
        retirement(3, "Project", 12, "2026-12-05 16:32:10 UTC"),
        # An active record and an attribute change are ignored.
        retirement(2, "Project", 11, "2026-02-01 00:00:00 UTC"),
        {"type": "EventLogEntry", "id": 4, "event_type": "Shotgun_Project_Change",
         "meta": {"type": "attribute_change", "entity_type": "Project", "entity_id": 13,
                  "attribute_name": "retirement_date", "new_value": "2026-03-01 00:00:00 UTC"}},
    ]
    output = tmp_path / "retirement-times.sqlite"
    fake_sg.clone_schema(
        server, str(output), login="tester", password="secret", all_data=True, include_retired=True,
    )
    with sqlite3.connect(output) as database:
        assert database.execute(
            "SELECT entity_type, entity_id, retired_at FROM _fake_sg_retirement_times"
        ).fetchall() == [("Project", 12, 1796488330)]
    event_reads = [
        body["params"][1] for _, body in requests
        if isinstance(body, dict) and body.get("method_name") == "read"
        and body["params"][1]["type"] == "EventLogEntry"
    ]
    assert [read["filters"]["conditions"] for read in event_reads] == [[
        {"path": "event_type", "relation": "in", "values": ["Shotgun_Project_Retirement"]},
    ]]

    state["mode"] = "event-log-fault"
    output = tmp_path / "unreadable-event-log.sqlite"
    capfd.readouterr()
    fake_sg.clone_schema(
        server, str(output), login="tester", password="secret", all_data=True, include_retired=True,
    )
    assert "EventLogEntry could not be read" in capfd.readouterr().err
    with sqlite3.connect(output) as database:
        assert database.execute("SELECT count(*) FROM _fake_sg_retired_entities").fetchone() == (2,)
        assert database.execute("SELECT count(*) FROM _fake_sg_retirement_times").fetchone() == (0,)


def test_reviving_cloned_project_restores_records_retired_with_it(shotgun_site, tmp_path):
    """Restore Project records retired in the Project's second before the clone, like Shotgun.

    Records retired in that second come back whether or not the Project's
    retirement caused it; one retired a second earlier, or with no logged
    retirement, stays retired.
    """
    import fake_sg
    from shotgun_api3 import Shotgun

    server, _, state = shotgun_site
    state["official"]["Asset"] = {"code": api_field("text"), "project": api_field("entity")}
    state["javascript"]["Asset"] = {
        "project": {"data_type": "entity", "allowed_entity_types": ["Project"]},
    }
    project = {"type": "Project", "id": 12}

    def asset(asset_id):
        """Build a retired Asset of the retired Project."""
        return {"type": "Asset", "id": asset_id, "code": f"asset {asset_id}", "project": project}

    def retirement(event_id, kind, entity_id, date):
        """Build a retirement event the way the source event log returns it."""
        return {
            "type": "EventLogEntry", "id": event_id, "event_type": f"Shotgun_{kind}_Retirement",
            "meta": {"type": "entity_retirement", "entity_type": kind, "entity_id": entity_id,
                     "retirement_date": date},
        }

    state["records"] = {
        ("Project", "retired"): [{**project, "name": "Retired", "sg_custom": None, "users": []}],
        ("Asset", "retired"): [asset(21), asset(22), asset(23)],
        ("EventLogEntry", "active"): [
            retirement(1, "Asset", 22, "2026-12-05 16:32:09 UTC"),
            retirement(2, "Asset", 21, "2026-12-05 16:32:10 UTC"),
            retirement(3, "Project", 12, "2026-12-05 16:32:10 UTC"),
        ],
    }
    output = tmp_path / "project-revival.sqlite"
    fake_sg.clone_schema(
        server, str(output), login="tester", password="secret", all_data=True, include_retired=True,
    )
    port = fake_sg.start_server(str(output))
    clone = Shotgun(f"http://127.0.0.1:{port}", script_name="tester", api_key="secret")
    try:
        assert clone.revive("Project", 12) is True
        active = clone.find("Asset", [], ["id"], include_archived_projects=True)
        assert [row["id"] for row in active] == [21]
    finally:
        clone.close()
