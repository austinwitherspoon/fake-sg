"""Exercise schema cloning through both public interfaces using a fake Shotgun site."""

import json
import os
from pathlib import Path
import sqlite3
import subprocess
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest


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
    state = {"mode": "success", "official": official, "javascript": javascript}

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

        def do_POST(self):
            """Implement the three RPC calls and a representative authentication fault."""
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
            else:
                self.respond({}, 404)

        def do_GET(self):
            """Supply relationship metadata while retaining unrelated site data separately."""
            requests.append((self.path, self.headers.get("Cookie")))
            if state["mode"] == "js-error":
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


def test_python_clone_preserves_schema_and_relationships(shotgun_site, tmp_path, capfd):
    """Verify metadata, relationships, computed warnings, and empty entity tables."""
    import fake_sg

    server, requests, _ = shotgun_site
    output = tmp_path / "schema.sqlite"
    fake_sg.clone_schema(server, str(output), login="tester", password="secret")
    assert [entry[0] for entry in requests] == [
        "/site/api3/json", "/site/api3/json", "/site/api3/json", "/site/page/reload_schema",
    ]
    assert requests[0][1]["params"] == [{"user_login": "tester", "user_password": "secret"}]
    assert requests[-1][1] == "_session_id=test-token"
    warnings = capfd.readouterr().err
    assert "Project.step_0 is computed" in warnings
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
        assert db.execute('SELECT "field""name" FROM "Weird""Entity"').fetchall() == []
        assert b"must not be copied" not in output.read_bytes()
        assert b"test-token" not in output.read_bytes()
        assert b"secret" not in output.read_bytes()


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


def test_cli_clone_supports_script_credentials(shotgun_site, tmp_path):
    """Check the executable sends script credentials and writes the same SQLite format."""
    server, requests, _ = shotgun_site
    output = tmp_path / "cli.sqlite"
    env = os.environ.copy()
    for key in (
        "SHOTGUN_SERVER", "SHOTGUN_LOGIN", "SHOTGUN_PASSWORD",
        "SHOTGUN_SCRIPT_NAME", "SHOTGUN_API_KEY",
    ):
        env.pop(key, None)
    result = subprocess.run(
        [
            "cargo", "run", "--quiet", "--bin", "fake-sg", "--", "clone-schema",
            "--server", server, "--output", str(output),
            "--script-name", "test-script", "--api-key", "test-key",
        ],
        cwd=Path(__file__).resolve().parents[1],
        env=env,
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert result.returncode == 0, result.stderr
    assert requests[0][1]["params"] == [{"script_name": "test-script", "script_key": "test-key"}]
    with sqlite3.connect(output) as db:
        assert db.execute("SELECT count(*) FROM _fake_sg_display_columns").fetchone()[0] > 0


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
