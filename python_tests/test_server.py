"""Check Python server lifecycle and packaged editor metadata.

These tests use the installed PyO3 library so they verify what Python callers
and editors receive, rather than only inspecting the Rust source.
"""

import ast
import inspect
import runpy
import shutil
import socket
import sqlite3
import subprocess
import sys
from importlib.resources import files
from typing import get_type_hints
from urllib.error import HTTPError
from urllib.request import Request, urlopen
from xmlrpc.client import ProtocolError

import pytest
from shotgun_api3 import Shotgun


@pytest.fixture(scope="module")
def schema_database(tmp_path_factory):
    """Create a small valid schema database for server startup tests."""
    path = tmp_path_factory.mktemp("server-schema") / "schema.sqlite"
    database = sqlite3.connect(path)
    try:
        database.executescript("""
            CREATE TABLE _fake_sg_entities (
                name TEXT PRIMARY KEY, official_schema TEXT,
                javascript_schema TEXT, inferred_schema TEXT
            );
            CREATE TABLE _fake_sg_display_columns (
                entity_type TEXT NOT NULL, name TEXT NOT NULL, display_column_id INTEGER,
                data_type TEXT NOT NULL, display_name TEXT, description TEXT,
                value_column TEXT, entity_type_column TEXT, entity_id_column TEXT,
                official_schema TEXT, javascript_schema TEXT, inferred_schema TEXT,
                PRIMARY KEY (entity_type, name)
            );
            CREATE TABLE Project (id INTEGER PRIMARY KEY, name TEXT);
            INSERT INTO _fake_sg_entities (name, official_schema)
                VALUES ('Project', '{"name":{"value":"Project"}}');
            INSERT INTO _fake_sg_display_columns (entity_type, name, data_type, value_column)
                VALUES ('Project', 'id', 'number', 'id'),
                       ('Project', 'name', 'text', 'name');
        """)
        database.commit()
    finally:
        database.close()
    return path


@pytest.fixture(scope="module")
def server_url(schema_database) -> str:
    """Start a server for the HTTP route tests so they exercise the Python entry point."""
    from fake_sg import start_server

    return f"http://127.0.0.1:{start_server(str(schema_database))}"


@pytest.mark.parametrize(
    ("method", "path"),
    [
        ("POST", "/api3/json"),
        ("POST", "/site/api3/json"),
        ("POST", "/upload/share_thumbnail"),
        ("POST", "/upload/api_link_file"),
        ("POST", "/upload/publish_thumbnail"),
        ("POST", "/upload/upload_file"),
        ("POST", "/upload/api_get_upload_link_info"),
        ("POST", "/upload/api_get_upload_link_for_part"),
        ("POST", "/upload/api_complete_multipart_upload"),
        ("GET", "/upload/get_thumbnail_url?entity_type=Asset&entity_id=1"),
        ("GET", "/file_serve/attachment/123"),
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


def test_shotgun_client_receives_rpc_error(server_url: str) -> None:
    """Verify shotgun_api3 observes the stub's HTTP error rather than a successful response."""
    client = Shotgun(server_url, login="test", password="test", connect=False)
    try:
        with pytest.raises(ProtocolError) as error:
            client.info()
        assert error.value.errcode == 501
    finally:
        client.close()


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

port = start_server(sys.argv[1])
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
    # Normal interpreter exit must release the server's listening port.
    with socket.socket() as listener:
        listener.bind(("0.0.0.0", port))


def test_server_rejects_missing_and_invalid_databases(tmp_path, schema_database):
    """Fail before serving if the requested file or its schema is invalid."""
    from fake_sg import start_server

    with pytest.raises(TypeError):
        start_server()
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


def test_standalone_requires_a_schema_database(tmp_path):
    """Keep the CLI from serving without a valid file while retaining clone-schema help."""
    command = ["cargo", "run", "--quiet", "--bin", "fake-sg", "--"]
    missing_argument = subprocess.run(command, capture_output=True, text=True, timeout=120)
    assert missing_argument.returncode != 0
    assert "DATABASE" in missing_argument.stderr
    path = tmp_path / "missing.sqlite"
    missing_file = subprocess.run(command + [str(path)], capture_output=True, text=True, timeout=120)
    assert missing_file.returncode != 0
    assert not path.exists()
    clone_help = subprocess.run(
        command + ["clone-schema", "--help"], capture_output=True, text=True, timeout=120,
    )
    assert clone_help.returncode == 0, clone_help.stderr


def test_server_keeps_schema_after_database_is_removed(tmp_path, schema_database):
    """Ensure startup closes the file and keeps the loaded schema in memory."""
    from fake_sg import start_server

    database = tmp_path / "temporary.sqlite"
    shutil.copyfile(schema_database, database)
    port = start_server(str(database))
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
    assert [arg.arg for arg in function.args.args] == list(
        inspect.signature(start_server).parameters
    )
    stub_namespace = runpy.run_path(str(package.joinpath("__init__.pyi")))
    assert get_type_hints(stub_namespace["start_server"]) == {
        "database": str,
        "port": int | None,
        "return": int,
    }
    assert ast.unparse(function.args.defaults[0]) == "None"
    docstring = ast.get_docstring(function)
    assert docstring
    assert docstring == inspect.getdoc(start_server)
