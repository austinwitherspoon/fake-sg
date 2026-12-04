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
`200 OK` with the plain-text body `Server running`. The fixed HTTP routes used
by `shotgun_api3` 3.10.5 are mostly scaffolded and return `501 Not Implemented`.
The JSON-RPC `info` and `read` methods support an initial subset of
`find`/`find_one`: checkbox, number, float, currency, duration, percent,
integer timecode, list, status-list, text, single-entity, and routed
multi-entity filters and values, including polymorphic addressing and tags, plus
ID values, ordering, pagination, retired records, and archived-project exclusion. Text filter
case-insensitivity currently covers ASCII only. Image values and presence
filters are supported. Date and UTC datetime fields
support relative and calendar day, week, month, and year filters using UTC.
Datetime mutations normalize second-precision timestamps and UTC offsets.
Calendar weeks run Sunday through Saturday; nonzero offsets include that many
consecutive previous or next weeks. Relative ranges beyond 1,000 years (or the
equivalent in other units) and calendar week offsets beyond 52,000 return a fault.
Month/year arithmetic uses
SQLite's floor behavior at month ends; source behavior at these boundaries has
not yet been verified. Dotted filters support single-entity traversal and
one routed multi-entity hop; dotted returned fields support single-entity
traversal. Symmetric multi-entity links are routed in both directions; their
behavior has not yet been compared with a source site containing such a field.
Unambiguous reverse lookups of single-entity links are supported. Unsupported
read fields and filters return errors; authentication is not implemented.
Cloning can create an SQLite database containing schema and optionally
API-visible records from an existing Shotgun site, and both servers load its
schema into memory on startup. Other Shotgun API behavior and the compatibility
features below are not fully implemented yet. Basic
scalar and single-entity `create`/`update` are supported; unsupported fields
return faults. Text writes trim ASCII boundaries and store blank text as null.
Blank list and status values also clear the field; nonblank values are not trimmed.
Integer-like scalar mutations enforce the source's signed 32-bit storage bounds;
fractional durations are truncated before the bounds check.
Float and currency writes and filters round to six and two decimal places,
respectively, with half values rounded away from zero. Dynamic decimal fields
also enforce their observed source storage bounds.
Web and local-path URL values can be read, set, and cleared;
URL writes create linked Attachment records. Local paths are resolved through
cloned LocalStorage roots, with common MIME types inferred from file names.
Ordinary file uploads through `shotgun_api3.upload` are stored in SQLite and
can be downloaded while the Attachment is active. Uploaded files are limited
to 64 MiB per multipart request. Direct thumbnail and filmstrip uploads are
validated and stored. Static thumbnails are rendered as 232-pixel-wide JPEGs
with their aspect ratio preserved; filmstrips retain the uploaded image. Pixel
values may differ from Shotgun's image processing. Stored thumbnails and
filmstrips can be shared between
entities; cloned filmstrips without stored bytes cannot be shared. Cloud upload
endpoints remain unimplemented. Session tokens are server-local placeholders
that preserve a caller's claimed identity but do not authenticate users; cloned Attachment files
are not downloaded during cloning. Clearing `image` also clears
`filmstrip_image`; cloned image URLs may still refer to the source site.
Task color writes use different source
validation and normalization rules from Project, Department, and Step colors.
Entity-type fields accept source schema entity names; invalid-type faults do not
yet include the source server's ordered list of valid types.
Project tracking settings support JSON objects; SavedFilter filters support JSON
objects and arrays. Task dates and durations use the cloned site-wide workday
calendar, project and assigned-user rules (including combined project-user,
recurring, and date-bounded rules), and workday length. A day is working if any assigned user can work.
Calculations require a full-data clone. Creating, retiring, or reviving scoped
and site-wide workday rules reschedules affected tasks, including splits.
Single-day and recurring precedence-one site exceptions are checked against
the source calendar during cloning. Rules whose retired owners read as null
can still affect site-wide precedence when the effective source calendar does
not disambiguate them. Explicit split segments can be set or cleared;
clearing an existing split can also
update dates or duration. Existing splits can be moved by start date, resized
by duration, or extended and shortened by due date. Non-null split payloads
take precedence over simultaneous scheduling changes; existing milestone Tasks
ignore them.
Milestone tasks keep their dates synchronized, their duration at zero, and
clear existing splits.
Asset, Shot, Version, Task, Sequence, Episode, Playlist, Level, Cut, CutItem,
PublishedFile, Composition, Performer, MocapPass, MocapSetup, MocapTake,
MocapTakeRange, Routine, and FilesystemLocation identifiers receive source-style
defaults when omitted; those types and Note require a project. Project, Group, Tag, TaskTemplate,
Contract, and PipelineConfiguration
also receive generated identifiers. These generated identifiers keep their
display names synchronized.
Active Tag names must be unique under Unicode lowercase comparison; retired
names can be reused, but conflicting Tags cannot be revived. Active Project
names are also unique, using a case-sensitive comparison.
Empty Task content uses `-` as its display name; a Note without a subject uses
an empty display name.
Departments require a name and generate a code when omitted; their display name
follows the name rather than the generated code.
Stored checkbox
fields without a schema default start as false, and Task colors default to
`pipeline_step`. HumanUser names are derived from first and last names or split
from an explicit name, with source-style defaults for omitted components.
Unsupported name characters are replaced with hyphens. Routed
multi-entity `set`, `add`, and `remove` updates preserve
unchanged Connection rows, including symmetric links. Unambiguous single-entity
reverse links can also be updated. Task and Version `entity` and Note
`note_links` accept existing entity types outside their schema's `valid_types`.
Newly allocated record and Connection IDs are not reused after
the server removes a Connection row or rolls back a failed mutation. `delete` and `revive` retire and restore records without removing their data;
retired Connection endpoints hide their relationships until revival, but other
retirement side effects are only partially implemented. Retiring an Asset,
Shot, Sequence, Episode, Level, PublishedFile, Performer, Contract, FilesystemLocation,
PipelineConfiguration, or observed mocap entities also retires linked Tasks and
Versions. Playlist, Composition, Cut, CutItem, Group, HumanUser, Department,
Tag, Version, Booking, TimeLog, and Attachment retire linked Tasks but not
Versions. These types also retire Notes with no remaining active
links; revival restores records retired automatically by this server, not
records retired independently. Several other observed types, including Version,
Sequence, Playlist, and Department, also retire Notes with no remaining links; a retired
Task link still prevents this cascade. Retiring a Note retires its Replies.
Deleting an active Reply whose parent is missing or retired returns the
source-observed fault; reviving such a Reply is allowed.
Revival restores these automatically retired records. Contract revival requires
an active linked user, and Contract writes enforce observed date-order and
per-user overlap rules. New Bookings require start and end dates in order and
either a project or a vacation flag, but not both; existing Booking dates
cannot be cleared and adjust the opposite date when their range reverses.
Retiring a HumanUser also retires their active
Contracts and recalculates assigned Task schedules; revival restores those
automatic retirements and calendar effects. Deleting a Project
retires several observed project-owned entity types. Project revival also
restores records retired in the
same second as the Project, including independently retired records.
Automatic-retirement history is not available for records already retired in a
clone. Single-entity references to retired
records read and filter as null until those records are revived.
Created and updated timestamps are maintained for supported mutations when
present in the schema. For author fields, the server matches the claimed user
login or script name to a unique active cloned HumanUser or ApiUser; session
tokens preserve that claim, and Version `user` defaults to the matched caller.
TimeLog creation requires a project and defaults its date to the current UTC
date and its user to a matched human caller when those fields are omitted.
Login matching is ASCII case-insensitive; script-name matching is case-sensitive.
Passwords, API keys, and tokens are **not authenticated**, so these fields are
only test attribution, not proof of identity. An unknown caller leaves author
fields unset or unchanged; ambiguous matching names return a fault.
`batch` executes supported create, update, and delete operations atomically.
Direct Connection records can be retired and replaced, and reviving a retired
duplicate returns a fault. Exact fault wording is not yet implemented for all
Connection types.

The client uses `POST /api3/json` for its JSON-RPC methods (also under a
configured base URL path), plus upload, thumbnail, and attachment routes.
Cloud upload URLs and caller-provided attachment URLs are dynamic and may point
to other services; they are not fixed Shotgun routes.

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

Install Rust with Cargo and [clone a schema](#cloning-a-shotgun-schema), then run:

```sh
cargo run -- schema.sqlite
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

port = start_server("schema.sqlite")  # Choose a free port and return it.
# Or: port = start_server("schema.sqlite", port=3000)
```

Both entry points require an existing cloned SQLite database. They load and
validate its complete schema once and use it to answer supported read requests.
Missing, invalid, or
inconsistent databases fail startup without creating a new file.

The Python call returns only after the listener is bound. Each call starts a
server in a background Rust thread, listening on `0.0.0.0`. Startup failures
raise Python exceptions. Servers are shut down and their threads joined through
Python's `atexit` hooks on normal interpreter exit. Forced termination
(including `os._exit`) bypasses these hooks.

Wheel builds and editable installs automatically generate the typing stub before
building the extension. After changing Rust code, `uv sync` rebuilds it using
source-aware cache keys. To force a rebuild:

```sh
uv sync --reinstall-package fake-sg
```

## Cloning a Shotgun schema

The standalone executable creates a **new** SQLite database containing a site's
schema. It does not copy records unless requested:

```sh
# Set SHOTGUN_SERVER, SHOTGUN_LOGIN, and SHOTGUN_PASSWORD in your environment.
cargo run -- clone-schema --output schema.sqlite

# Copy all API-visible records instead.
cargo run -- clone-schema --output all.sqlite --all-data

# Copy records for selected entity types.
cargo run -- clone-schema --output selected.sqlite --entity-type Project --entity-type HumanUser
```

Alternatively, set `SHOTGUN_SCRIPT_NAME` and `SHOTGUN_API_KEY` instead of the
login and password. Options `--server`, `--login`, `--password`, `--script-name`,
and `--api-key` are also available, but environment variables avoid putting
secrets in shell history. Use one complete credential pair, not both.

The Python API provides the same operation:

```python
from fake_sg import clone_schema

clone_schema(server, "schema.sqlite", login=login, password=password)
# Or use: clone_schema(server, "schema.sqlite", script_name=name, api_key=key)
clone_schema(server, "all.sqlite", login=login, password=password, all_data=True)
clone_schema(
    server, "selected.sqlite", login=login, password=password,
    entity_types=["Project", "HumanUser"],
)
```

`--all-data` and `--entity-type` are mutually exclusive, as are `all_data=True`
and `entity_types` in Python. `entity_types` must be a nonempty list of
API-visible entity type names. Every mode retains the complete schema.
For selected data, entity references to records not copied are removed, and
exposed Connection entities between copied types are included automatically.
Only connection rows whose two endpoint records were copied are retained;
their IDs and custom fields are preserved. Selecting a Connection type alone
does not copy rows whose endpoints were not selected.

The output must not already exist. Authentication, HTTP, schema, and SQLite
errors are reported and do not leave a partial output. The account must have
access to both the official API and the undocumented JavaScript
`page/reload_schema` endpoint. A site's authentication policy, including SSO
or two-factor requirements, may prevent password or script sessions from
accessing that endpoint. HTTPS certificate verification remains enabled.
Use the site's final URL; redirects are rejected rather than forwarding
credentials or session cookies to another location.

Official `schema_read` and `schema_entity_read` are the primary definitions;
JavaScript metadata adds field IDs, hidden fields, reverse relationships,
connection entity names, and other schema properties where available. The
file contains:

- A table per reported entity type, including exposed Connection types.
  Scalar fields are columns; single-entity links use separate type and ID
  columns. Multi-entity fields are relationships rather than scalar columns.
- `_fake_sg_entities` with official and JavaScript entity metadata.
- `_fake_sg_site_preferences` with the site's `hours_per_day` setting when
  Task scheduling fields are present. Cloning such a site requires
  `preferences_read`; missing or invalid values fail the clone.
- `_fake_sg_global_workday_rules` contains site-wide calendar settings even
  for schema-only clones; project and user records are not copied unless
  requested.
- `_fake_sg_display_columns`, a synthetic DisplayColumn-like catalog holding
  field names, IDs, descriptions, physical column mappings, and each source's
  full field metadata as JSON. Relationship properties such as
  `inverse_association`, `reverse_of`, `reverse_fields`, and
  `through_join_entity_type` remain in the JavaScript JSON.
- Individual synthetic Connection tables for multi-entity relationships without
  an identifiable server Connection entity. Known reverse fields share a table,
  including polymorphic and self-referencing links. Reverse lookups of a
  single-entity field do not need a Connection table.
- When requested, active and retired records for entity types visible in the official API,
  including records in archived projects. The `_fake_sg_retired_entities` catalog
  records retired identities, including in initially empty schema-only clones.
  JavaScript-only entity types cannot be
  read through the official API.
- When copying data, Connection records read directly when available, merged with links from
  multi-entity fields using their endpoint roles. Direct IDs and custom fields
  are retained; synthesized connections use negative IDs. In all clone modes,
  database constraints prevent duplicate active endpoint pairs for each resolved
  relationship, including symmetric pairs.

The in-memory Rust schema uses a `FieldType` variant for each known field type.
Type-specific accessors expose metadata such as list choices, allowed link
types, and calculated functions. They report malformed values rather than
guessing. Official, JavaScript, and inferred JSON remain separate and unchanged
in content through SQLite round trips, including unrecognized properties and
field types; JSON whitespace and object-key order may be normalized.

Generated entities and fields are marked in the catalogs' `inferred_schema`
JSON, separate from the unchanged official and JavaScript metadata. Inferred
routing uses `through_join_entity_type` and `through_join_field`, along with
`fake_sg_source_field` and `fake_sg_target_field` naming the two connection
entity fields. The latter map to type and ID columns in the catalog. Where no
`through_join_field` was reported, a synthetic reverse collection field points
to the appropriate endpoint. Where a hidden relationship can be matched to an
existing Connection type, that table is reused and synthetic endpoint fields
are added. Ambiguous or unresolved reverse relationships produce warnings
rather than an invented routing. If reverse metadata names a type missing from
the allowed list, the inferred endpoint includes that type and emits a warning.
These are inferred structures, not claims about the site's actual internal
tables.

Computed, aggregate, and pivot fields are preserved in metadata but not
represented as stored columns; each emits a warning. Unknown scalar types
are stored as text with a warning, as are known legacy types whose storage is
not yet implemented. Structured scalar values are stored as JSON.
If a specific field causes a source read fault, the cloner warns and skips
its remaining values. Nonempty relationship payloads without unambiguous routing
abort the clone instead of discarding links. Other API faults also abort the
clone. Duplicate active directly queried connection pairs cause an error instead of
silently discarding a record. The copy is not a transactional snapshot: changes
on the source while it is being read may affect its consistency. This inferred
structure is not an exact copy of Shotgun's internal database. Relationship
maintenance and querying are implemented only for the supported cases above.

The database contains site records and can include sensitive information,
including account fields and configuration values. Store it securely and never
commit it. The cloner does not explicitly store the supplied credentials,
session token, or the JavaScript response's `permitted_projects` data.

## Editor support

The built Python library includes type hints and docstrings for code completion
and hover help in editors such as VS Code with Pylance. The public functions
include `start_server(database: str, port: int | None = None) -> int` and
`clone_schema`.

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

## Shotgun reference queries

The developer script seeds synthetic data and captures real `find()`,
`find_one()`, and representative mutation behavior for emulator comparisons. It uses the
[official filter/type matrix](https://developers.shotgridsoftware.com/python-api/reference.html#valid-operators-by-data-type).
Mutation captures include polymorphic parent retirement and revival.
Connection information is supplied by the developer; no server address or
credentials are stored in the tracked fixture.

Provide `SHOTGUN_SERVER`, `SHOTGUN_LOGIN`, and
`SHOTGUN_PASSWORD` in the environment or an ignored `.env` file. Script
authentication instead uses `SHOTGUN_SCRIPT_NAME` and `SHOTGUN_API_KEY`.
The script also accepts `--server`, `--login`, `--password`, `--script-name`,
`--api-key`, `--ca-certs`, and `--env-file`. Explicit CLI settings take
precedence; environment files never override existing environment variables.
Prefer environment-based passwords to avoid shell-history exposure.

```sh
uv run --script scripts/capture_shotgun_queries.py
uv sync
uv run pytest python_tests
```

The capture script declares its own dependencies, which uv installs as needed;
`uv sync` is only needed for the project tests.

Use only a disposable test site with schema-editing permissions. Seeding adds
11 prefixed custom Asset fields and a custom ProjectUserConnection role field,
reusing compatible fields on subsequent runs.
It never changes existing records, but schema fields are shared site-wide.
The seed creates two new Projects and 22 synthetic entities, plus generated
connection rows:

| Entities | Purpose |
| --- | --- |
| 2 Projects | Exercise memberships across different projects. |
| 6 Assets | Shared lower/equal/higher, null, empty, and retired rows across scalar types. |
| 1 Shot | Alternate link target and reverse Asset/Shot relationships. |
| 3 Tasks | Asset, Shot, and null single links for type checks and deep field hopping. |
| 4 Notes | Single/mixed/empty entity links and addressing memberships. |
| 1 Group and 3 disabled HumanUsers | Addressing and varied project memberships without active user seats. |
| 2 Tags | Single, multiple, and absent tag memberships on the existing Assets. |

A tiny synthetic thumbnail on one Asset tests image presence without recording
server-generated image URLs. Field values are shared across operator tests to
avoid creating a new record for every query. Addressing and tag fields may be
reported as `multi_entity` by newer schemas; that distinction is recorded.

Each run creates a new synthetic project and captures its queries immediately.
Mutation cases use separate synthetic records in the secondary project, which
are retired after capture. They include reverse updates, direct Connection
uniqueness and revival, and dependent-retirement observations.
There is no intermediate seed file; replay inputs are included in the pickle.
Capture replaces the tracked `python_tests/test_data/shotgun_queries.pkl` only
after a successful run. Use `--output` to choose another destination and
`--project-name` to name the project. At the end, the script prints each
query's filters, result count or fault, and elapsed time without its full results.

The pickle contains:

- Capture and per-query UTC timestamps, elapsed seconds, and API/server versions.
- Exact method and arguments: entity, filters, fields, order, limits, pagination,
  retirement/archive flags, and filter presets.
- Raw return values, including Python datetimes and entity IDs, or explicit
  query faults and intentional client-side filter validation errors with their
  exact messages. Authentication and transport failures abort the capture.
- The complete documented operator matrix, unsupported/undocumented types,
  schema bindings, and seed operations needed to reconstruct the test dataset.

The operator matrix exercises documented valid pairs, alongside intentionally
invalid fields, operators, values, list items, and filter structures. Password,
serializable, summary, and URL filtering are explicitly unsupported; image
operators accept only `None`.
Observed doc/server disagreements remain fault records, not empty results.
The suite also exercises nested AND/OR, ordering, pagination, defaults,
retirement, deep links, and reverse relationships.
Connection queries cover both relationship directions, multi-entity dotted
filters, direct ProjectUserConnection and AssetShotConnection queries, dotted
connection fields, and custom connection metadata. The replay operations include
lookups for generated connection IDs before updating their metadata.

Future emulator tests must replay the seed, remap entity IDs, and control the
clock at each query's timestamp for relative-date filters. Do not compare timings
as result equality. Pickles can execute code: load only this project's trusted
fixture, never an untrusted downloaded pickle.
