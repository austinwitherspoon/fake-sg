"""Check Python server lifecycle and packaged editor metadata.

These tests use the installed PyO3 library so they verify what Python callers
and editors receive, rather than only inspecting the Rust source.
"""

import ast
import inspect
import runpy
import socket
import subprocess
import sys
from importlib.resources import files
from typing import get_type_hints


def test_server_starts():
    """Check startup and exit cleanup so Python sessions do not leave servers running."""
    result = subprocess.run(
        [
            sys.executable,
            "-c",
            """
from urllib.request import urlopen
from fake_sg import start_server

port = start_server()
with urlopen(f"http://127.0.0.1:{port}/", timeout=5) as response:
    assert response.status == 200
print(port)
""",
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
        "port": int | None,
        "return": int,
    }
    assert ast.unparse(function.args.defaults[0]) == "None"
    docstring = ast.get_docstring(function)
    assert docstring
    assert docstring == inspect.getdoc(start_server)
