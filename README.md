# fake-sg

A better mockgun: a SQLite-backed test server for Shotgun / ShotGrid / Flow
Production Tracking (FlowPT), written in Rust.

The goal is 100% API compatibility with real Shotgun servers, so the Python
`shotgun_api3` client can talk to fake-sg instead of a production server. This
means implementing the server-side routes and behavior the client expects,
not replacing the Python client.

## Current status

This project currently provides only an Axum web server. `GET /` returns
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

## Development checks

```sh
cargo fmt --check
cargo test
cargo clippy --all-targets -- -D warnings
```
