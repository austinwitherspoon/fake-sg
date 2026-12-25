"""Check Python server lifecycle and packaged editor metadata.

These tests use the installed PyO3 library so they verify what Python callers
and editors receive, rather than only inspecting the Rust source.
"""

import ast
import inspect
import json
import shutil
import socket
import sqlite3
import subprocess
import sys
from importlib.resources import files
from urllib.error import HTTPError
from urllib.request import Request, urlopen

import pytest
from shotgun_api3 import Shotgun
from shotgun_api3.shotgun import AuthenticationFault, Fault


@pytest.fixture(scope="module")
def schema_database(tmp_path_factory):
    """Create a small valid schema database for server startup tests."""
    path = tmp_path_factory.mktemp("server-schema") / "schema.sqlite"
    database = sqlite3.connect(path)
    try:
        database.executescript("""
            CREATE TABLE _fake_sg_entities (
                name TEXT PRIMARY KEY, official_schema TEXT,
                javascript_schema TEXT, inferred_schema TEXT,
                javascript_position INTEGER UNIQUE
            );
            CREATE TABLE _fake_sg_display_columns (
                entity_type TEXT NOT NULL, name TEXT NOT NULL, display_column_id INTEGER,
                data_type TEXT NOT NULL, display_name TEXT, description TEXT,
                value_column TEXT, entity_type_column TEXT, entity_id_column TEXT,
                official_schema TEXT, javascript_schema TEXT, inferred_schema TEXT,
                PRIMARY KEY (entity_type, name)
            );
            CREATE TABLE Project (id INTEGER PRIMARY KEY, name TEXT, image TEXT);
            INSERT INTO _fake_sg_entities (name, official_schema)
                VALUES ('Project', '{"name":{"value":"Project"}}');
            INSERT INTO _fake_sg_display_columns (entity_type, name, data_type, value_column)
                VALUES ('Project', 'id', 'number', 'id'),
                       ('Project', 'name', 'text', 'name'),
                       ('Project', 'image', 'image', 'image');
            INSERT INTO Project (id, name, image)
                VALUES (1, 'Thumbnail test', '/thumbnail/api_image/42'),
                       (2, 'No thumbnail', NULL);
        """)
        database.commit()
    finally:
        database.close()
    return path


@pytest.fixture(scope="module")
def server_url(schema_database) -> str:
    """Start a server for the HTTP route tests so they exercise the Python entry point."""
    from fake_sg import start_server

    return start_server(str(schema_database)).url


@pytest.mark.parametrize(
    ("method", "path"),
    [
        ("POST", "/api3/json"),
        ("POST", "/site/api3/json"),
        ("POST", "/upload/api_link_file"),
        ("POST", "/upload/api_get_upload_link_info"),
        ("POST", "/upload/api_get_upload_link_for_part"),
        ("POST", "/upload/api_complete_multipart_upload"),
    ],
)
def test_shotgun_routes_return_not_implemented(
    server_url: str, method: str, path: str,
) -> None:
    """Ensure every client endpoint exists and fails explicitly instead of returning 404."""
    request = Request(server_url + path, method=method)
    with pytest.raises(HTTPError) as error:
        urlopen(request, timeout=5)
    assert error.value.code == 501
    assert error.value.read() == b"Shotgun API endpoint is not implemented"


@pytest.mark.parametrize(
    ("method", "path", "status"),
    [
        ("GET", "/api3/json", 405),
        ("GET", "/site/api3/json", 405),
        ("GET", "/upload/upload_file", 405),
        ("GET", "/upload/get_thumbnail_url", 405),
        ("PUT", "/upload/get_thumbnail_url", 405),
        ("HEAD", "/upload/get_thumbnail_url", 405),
        ("POST", "/file_serve/attachment/123", 405),
        ("POST", "/site/not-api3/json", 404),
        ("GET", "/unknown", 404),
    ],
)
def test_shotgun_routes_reject_wrong_methods_and_unknown_paths(
    server_url: str, method: str, path: str, status: int,
) -> None:
    """Keep incorrect methods and unknown paths distinct from the stubbed endpoints."""
    request = Request(server_url + path, method=method)
    with pytest.raises(HTTPError) as error:
        urlopen(request, timeout=5)
    assert error.value.code == status
    if path == "/upload/get_thumbnail_url":
        if method == "HEAD":
            assert error.value.read() == b""
        else:
            assert error.value.read() == f"Method '{method}' is not allowed.".encode()


@pytest.mark.parametrize(
    ("params", "expected"),
    [
        (
            "entity_type=Project&entity_id=1",
            b"1\n/files/thumbnail/api_image/42\n",
        ),
        ("entity_type=Project&entity_id=2", b"0\n1\n\n\n"),
        (
            "entity_type=Project&entity_id=abc",
            b"0\nentity with entity_id 0 and of entity_type Project not found\n\n",
        ),
        (
            "entity_type=Nope&entity_id=1",
            b"0\nentity_type Nope is not a valid class\n",
        ),
    ],
)
def test_legacy_thumbnail_url_accepts_query_and_form_params(
    server_url: str, params: str, expected: bytes,
) -> None:
    """Return the legacy thumbnail ID or its observed empty/error response."""
    credentials = "&user_login=test&user_password=test"
    query_request = Request(
        f"{server_url}/upload/get_thumbnail_url?{params}{credentials}",
        method="POST",
    )
    with urlopen(query_request, timeout=5) as response:
        assert response.status == 200
        assert response.headers["Content-Type"] == "text/html; charset=utf-8"
        assert response.read() == expected

    form_request = Request(
        f"{server_url}/upload/get_thumbnail_url",
        data=(params + credentials).encode(),
        headers={"Content-Type": "application/x-www-form-urlencoded"},
        method="POST",
    )
    with urlopen(form_request, timeout=5) as response:
        assert response.read() == expected


def test_shotgun_client_receives_rpc_error(server_url: str) -> None:
    """Keep unknown RPC methods distinct from supported API methods."""
    client = Shotgun(server_url, login="test", password="test", connect=False)
    try:
        with pytest.raises(Fault) as error:
            client._call_rpc("unimplemented_method", {})
        assert str(error.value) == (
            "Uncaught exception! undefined method 'unimplemented_method' for an instance of API3Handler"
        )
    finally:
        client.close()


def test_rest_info_and_unknown_route(server_url: str) -> None:
    """Expose REST info and generic faults on the same Python server port."""
    for prefix in ("api/v1", "api/v1.1"):
        request = Request(f"{server_url}/{prefix}/", headers={"Accept": "application/json"})
        with urlopen(request, timeout=5) as response:
            assert response.headers["Content-Type"] == "application/json; charset=utf-8"
            assert json.load(response)["data"]["api_version"] == "1.1"
        request = Request(f"{server_url}/{prefix}/not-a-route", headers={"Accept": "application/json"})
        with pytest.raises(HTTPError) as error:
            urlopen(request, timeout=5)
        assert error.value.code == 404
        fault = json.load(error.value)["errors"][0]
        assert fault["title"] == "Not Found" and fault["code"] == 103


def test_rest_malformed_json_precedes_authentication(server_url: str) -> None:
    """Reject malformed JSON with the middleware's reference fault before auth."""
    request = Request(
        f"{server_url}/api/v1.1/entity/assets",
        data=b"{",
        headers={"Accept": "application/json", "Content-Type": "application/json"},
    )
    with pytest.raises(HTTPError) as error:
        urlopen(request, timeout=5)
    assert error.value.code == 400
    assert error.value.headers["Content-Type"] == "application/json"
    assert json.load(error.value) == {"errors": [{
        "id": None, "status": 400, "code": 103, "title": "Invalid JSON body",
        "source": {"body": "Hash/Object not terminated (after ) at line 1, column 1 "},
        "detail": None, "meta": None,
    }]}


@pytest.mark.parametrize(("method", "path"), [
    ("POST", "entity/assets/_search"),
    ("PUT", "entity/assets/1"),
    ("GET", "schema/assets/fields"),
    ("GET", "preferences"),
])
def test_rest_routes_require_bearer(server_url: str, method: str, path: str) -> None:
    """Require a bearer token before validating requests to recognized routes."""
    request = Request(f"{server_url}/api/v1.1/{path}", method=method, headers={"Accept": "application/json"})
    with pytest.raises(HTTPError) as error:
        urlopen(request, timeout=5)
    assert error.value.code == 401
    fault = json.load(error.value)["errors"][0]
    assert fault["title"] == "Unauthorized" and fault["code"] == 102


def test_server_starts(schema_database):
    """Check startup and exit cleanup so Python sessions do not leave servers running."""
    result = subprocess.run(
        [
            sys.executable,
            "-c",
            """
from urllib.request import urlopen
from fake_sg import start_server
import sys

port = start_server(sys.argv[1]).port
with urlopen(f"http://127.0.0.1:{port}/", timeout=5) as response:
    assert response.status == 200
print(port)
""",
            str(schema_database),
        ],
        capture_output=True,
        text=True,
        timeout=15,
    )
    assert result.returncode == 0, result.stderr
    assert not result.stderr, result.stderr
    port = int(result.stdout.strip())
    assert 0 < port <= 65535
    # Normal interpreter exit must release the server's listening port. POSIX
    # systems refuse the bind while the closed request connection is in
    # TIME_WAIT unless SO_REUSEADDR is set; it still fails if anything listens.
    # Windows' SO_REUSEADDR would allow binding over a live listener, so skip it.
    with socket.socket() as listener:
        if sys.platform != "win32":
            listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        listener.bind(("0.0.0.0", port))


def test_server_rejects_missing_and_invalid_databases(tmp_path, schema_database):
    """Fail before serving if the requested file or its schema is invalid."""
    from fake_sg import start_server

    missing = tmp_path / "missing.sqlite"
    with pytest.raises(RuntimeError):
        start_server(str(missing))
    assert not missing.exists()
    invalid = tmp_path / "invalid.sqlite"
    invalid.write_bytes(b"not a database")
    with pytest.raises(RuntimeError):
        start_server(str(invalid))
    corrupt = tmp_path / "corrupt.sqlite"
    shutil.copyfile(schema_database, corrupt)
    with sqlite3.connect(corrupt) as database:
        database.execute("ALTER TABLE Project RENAME COLUMN name TO changed_name")
    with pytest.raises(RuntimeError, match="does not match schema metadata"):
        start_server(str(corrupt))


def test_standalone_rejects_a_missing_schema_database(tmp_path):
    """Keep the CLI from serving a named file that does not exist while retaining clone-schema help."""
    command = ["cargo", "run", "--quiet", "--bin", "fake-sg", "--"]
    path = tmp_path / "missing.sqlite"
    missing_file = subprocess.run(command + [str(path)], capture_output=True, text=True, timeout=120)
    assert missing_file.returncode != 0
    assert not path.exists()
    clone_help = subprocess.run(
        command + ["clone-schema", "--help"], capture_output=True, text=True, timeout=120,
    )
    assert clone_help.returncode == 0, clone_help.stderr


def test_server_without_database_uses_empty_default_site(capfd):
    """Serve the bundled empty site, in memory, when no database is given."""
    from fake_sg import start_server

    port = start_server(authentication=True).port
    assert "No database provided, using an empty default server." in capfd.readouterr().err
    url = f"http://127.0.0.1:{port}"
    client = Shotgun(url, script_name="fake-sg", api_key="secret")
    try:
        assert client.find("Project", []) == []
        assert client.find("HumanUser", []) == []
        assert client.find("ApiUser", [], ["firstname"]) == [
            {"type": "ApiUser", "id": 1, "firstname": "fake-sg"}
        ]
        assert client.find("Status", [])
        client.create("Project", {"name": "Only In Memory"})
    finally:
        client.close()
    with pytest.raises(AuthenticationFault):
        Shotgun(url, script_name="fake-sg", api_key="wrong").find("Project", [])

    fresh_port = start_server().port
    fresh = Shotgun(f"http://127.0.0.1:{fresh_port}", script_name="fake-sg", api_key="secret")
    try:
        assert fresh.find("Project", []) == []
    finally:
        fresh.close()


def test_standalone_without_database_uses_empty_default_site():
    """Start the CLI with no database argument and report the bundled empty site."""
    command = ["cargo", "run", "--quiet", "--bin", "fake-sg", "--"]
    subprocess.run(command + ["--help"], capture_output=True, timeout=600, check=True)
    process = subprocess.Popen(
        command, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True
    )
    try:
        first_line = process.stderr.readline()
    finally:
        process.kill()
        process.communicate()
    assert first_line.strip() == "No database provided, using an empty default server."


def test_server_keeps_schema_after_database_is_removed(tmp_path, schema_database):
    """Ensure startup closes the file and keeps the loaded schema in memory."""
    from fake_sg import start_server

    database = tmp_path / "temporary.sqlite"
    shutil.copyfile(schema_database, database)
    port = start_server(str(database)).port
    database.unlink()
    with urlopen(f"http://127.0.0.1:{port}/", timeout=5) as response:
        assert response.read() == b"Server running"


def test_server_reports_port_binding_errors(schema_database):
    """Keep listener failures as OS errors after adding schema loading."""
    from fake_sg import start_server

    with socket.socket() as listener:
        listener.bind(("0.0.0.0", 0))
        listener.listen()
        with pytest.raises(OSError):
            start_server(str(schema_database), port=listener.getsockname()[1])


def test_python_api_has_editor_metadata() -> None:
    """Check installed types and docs so editors can describe the native Python API."""
    import fake_sg
    from fake_sg import start_server

    package = files("fake_sg")
    assert package.joinpath("py.typed").is_file()
    stub = ast.parse(package.joinpath("__init__.pyi").read_text(encoding="utf-8"))
    module_docstring = ast.get_docstring(stub)
    assert module_docstring
    assert module_docstring == inspect.getdoc(fake_sg)
    function = next(
        node
        for node in stub.body
        if isinstance(node, ast.FunctionDef) and node.name == "start_server"
    )
    assert [arg.arg for arg in function.args.args + function.args.kwonlyargs] == list(
        inspect.signature(start_server).parameters
    )
    # Stubs may define classes in any order, so compare annotations as text
    # instead of executing the stub.
    annotations = {
        arg.arg: ast.unparse(arg.annotation)
        for arg in function.args.args + function.args.kwonlyargs
    }
    annotations["return"] = ast.unparse(function.returns)
    assert annotations == {
        "database": "typing.Optional[builtins.str]",
        "port": "typing.Optional[builtins.int]",
        "authentication": "builtins.bool",
        "file_storage": "typing.Optional[builtins.str]",
        "user_subscriptions": "builtins.bool",
        "in_memory": "builtins.bool",
        "create_with_ids": "builtins.bool",
        "return": "ServerInfo",
    }
    assert any(isinstance(node, ast.ClassDef) and node.name == "ServerInfo" for node in stub.body)
    assert ast.unparse(function.args.defaults[0]) == "None"
    docstring = ast.get_docstring(function)
    assert docstring
    assert docstring == inspect.getdoc(start_server)


def test_in_memory_server_does_not_modify_database_file(tmp_path, schema_database):
    """Verify in_memory=True isolates mutations from the on-disk file and other servers."""
    from fake_sg import start_server

    database = tmp_path / "shared.sqlite"
    shutil.copyfile(schema_database, database)
    original_bytes = database.read_bytes()

    port_one = start_server(str(database), in_memory=True).port
    port_two = start_server(str(database), in_memory=True).port

    client_one = Shotgun(f"http://127.0.0.1:{port_one}", script_name="test", api_key="test")
    client_two = Shotgun(f"http://127.0.0.1:{port_two}", script_name="test", api_key="test")
    try:
        created = client_one.create("Project", {"name": "Ephemeral Project"})
        client_one.update("Project", 1, {"name": "Renamed In Memory"})

        projects_one = client_one.find("Project", [], ["name"], order=[{"field_name": "id", "direction": "asc"}])
        assert [row["name"] for row in projects_one] == [
            "Renamed In Memory",
            "No thumbnail",
            "Ephemeral Project",
        ]
        assert created["id"] == projects_one[2]["id"]

        # A second in-memory server from the same file must still see the untouched initial state.
        projects_two = client_two.find("Project", [], ["name"], order=[{"field_name": "id", "direction": "asc"}])
        assert [row["name"] for row in projects_two] == [
            "Thumbnail test",
            "No thumbnail",
        ]

        # The on-disk file must remain completely untouched, and deleting it must not affect the server.
        assert database.read_bytes() == original_bytes
        database.unlink()
        after_unlink = client_one.create("Project", {"name": "Created After Unlink"})
        assert client_one.find_one("Project", [["id", "is", after_unlink["id"]]], ["name"]) == {
            "type": "Project",
            "id": after_unlink["id"],
            "name": "Created After Unlink",
        }
    finally:
        client_one.close()
        client_two.close()


def test_default_server_writes_mutations_to_database_file(tmp_path, schema_database):
    """Confirm the default mode persists mutations to the on-disk SQLite file."""
    from fake_sg import start_server

    database = tmp_path / "persistent.sqlite"
    shutil.copyfile(schema_database, database)

    port = start_server(str(database)).port
    client = Shotgun(f"http://127.0.0.1:{port}", script_name="test", api_key="test")
    try:
        created = client.create("Project", {"name": "Persisted Project"})
    finally:
        client.close()

    with sqlite3.connect(database) as conn:
        row = conn.execute("SELECT name FROM Project WHERE id = ?", (created["id"],)).fetchone()
    assert row == ("Persisted Project",)


def test_standalone_help_documents_in_memory_flag():
    """Ensure the standalone CLI exposes the --in-memory flag."""
    result = subprocess.run(
        ["cargo", "run", "--quiet", "--bin", "fake-sg", "--", "--help"],
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert result.returncode == 0, result.stderr
    assert "--in-memory" in result.stdout
