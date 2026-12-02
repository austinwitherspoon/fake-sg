# fake-sg

A better mockgun: a SQLite-backed test server for Shotgun / ShotGrid / Flow
Production Tracking (FlowPT), written in Rust.

The goal is 100% API compatibility with real Shotgun servers, so the Python
`shotgun_api3` client can talk to fake-sg instead of a production server. This
means implementing the server-side routes and behavior the client expects,
not replacing the Python client.

## Current status

This project currently provides an Axum web server, available as a standalone
binary or a PyO3 Python extension. `GET /` returns
`200 OK` with the plain-text body `Server running`. Shotgun API routes,
SQLite persistence, and the compatibility features below are not implemented
yet.

## Why not mockgun?

The existing Python mockgun has limitations that make realistic integration
tests difficult:

- Deep dotted field hopping, such as `entity.Shot.project.Project.code`,
  does not work consistently.
- Dates return Python `datetime` objects instead of date strings.
- Many methods are not implemented.
- Reverse fields are not kept in sync: updating a Project's `users` field
  does not update the corresponding User's `projects` field.
- State lives in an in-memory Python object rather than a shared web server.

## Planned compatibility and benefits

fake-sg aims to fix all of these problems with a proper database structure,
including Connection entities that maintain relationships and reverse fields.
Updating a Project's `users` should therefore also be reflected in each
affected User's `projects`.

A comprehensive test suite will verify all possible variations of filtering
behavior, including every data type, deep field hopping, and reverse fields.
API methods and date serialization will be tested against real-server
behavior.

Because fake-sg runs as a proper web server, containers can share a test
session's server and data. For example, a frontend Playwright test can query
fake-sg and see records created by the backend server container, rather than
each process having its own isolated in-memory mock.

## Running locally

Install Rust with Cargo, then run:

```sh
cargo run
```

Open <http://localhost:3000/> to see `Server running`. The server listens on
`0.0.0.0:3000`, allowing access from other hosts or containers when networking
and port mappings permit it. This is a development/test server; do not expose
it to untrusted networks.

The standalone executable is named `fake-sg`. The internal Rust library is
named `fake_sg_core` to avoid Windows debug-symbol filename collisions; the
Python extension is still imported as `fake_sg`.

## Running from Python

Install Rust and [uv](https://docs.astral.sh/uv/), then build the extension and
create the test environment:

```sh
uv sync
```

There is no separate Python implementation or package directory: Maturin
builds the PyO3 extension directly from Rust.

```python
from fake_sg import start_server

port = start_server()  # Choose a free port and return it.
# Or: port = start_server(port=3000)
```

The call returns only after the listener is bound. Each call starts a server
in a background Rust thread, listening on `0.0.0.0`. Startup failures raise
Python exceptions. Servers are shut down and their threads joined through
Python's `atexit` hooks on normal interpreter exit. Forced termination
(including `os._exit`) bypasses these hooks.

Wheel builds and editable installs automatically generate the typing stub before
building the extension. After changing Rust code, `uv sync` rebuilds it using
source-aware cache keys. To force a rebuild:

```sh
uv sync --reinstall-package fake-sg
```

### Editor support

The built Python library includes type hints and docstrings for code completion
and hover help in editors such as VS Code with Pylance. The public signature is
`start_server(port: int | None = None) -> int`.

PyO3 exposes the Rust doc comments at runtime, including through
`help(fake_sg.start_server)`. `help(fake_sg)` provides separate Python-facing
module documentation with usage instructions. Maturin packages the generated
root `fake_sg.pyi` stub as `fake_sg/__init__.pyi` and adds the `py.typed` marker
for type checkers.

Rust function declarations and doc comments are the source of truth for Python
types and function documentation. The `PYTHON_MODULE_DOC` constant in
`src/python.rs` holds the separate Python module usage documentation, shared
by PyO3 and the stub generator.
`pyo3-stub-gen` generates the stub from these sources through `_build_backend.py`
before Maturin builds the library. The stub is ignored by version control;
do not edit or check it in. Source distributions include the build backend so
installing them generates the stub too.

Select the project's uv environment (`.venv`) in your editor so it can find
the installed extension and its typing information.

## Development checks

```sh
cargo fmt --check
cargo test
cargo clippy --all-targets -- -D warnings
uv run pytest python_tests
```

The Python smoke test starts a server in a separate Python session, checks
that it responds over HTTP, and verifies that normal session exit releases
its listening port.
