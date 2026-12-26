# Code map

A guide to where things live in fake-sg and how a request moves through the
code. For what is supported, see `COMPATIBILITY.md`. For project rules and
development commands, see `AGENTS.md`.

## The big picture

fake-sg is one Rust crate (`fake_sg_core`) with two front doors:

- `src/main.rs`: the standalone `fake-sg` CLI (run a server, or `clone-schema`).
- `src/python.rs`: the PyO3 `fake_sg` Python module (`start_server`,
  `clone_schema`), which runs the same server on background threads.

Both build the same Axum router from `src/lib.rs::app`. The router serves three
groups of routes, and all of them share one schema, one SQLite database, and the
server options:

| Routes | Entry point | Used by |
| --- | --- | --- |
| `/api3/json` (JSON-RPC), `/upload/*`, `/file_serve/*`, `/thumbnail/*` | `src/shotgun_api.rs` | the Python `shotgun_api3` client |
| `/api/v1`, `/api/v1.1`, `/api/v2` | `src/rest_api.rs` | REST clients |
| `/page/*`, `/permissions/*`, `/preferences/*`, and other web-app pages | `src/shotgun_api/web.rs` | browser-session callers (see `UNOFFICIAL_APIS.md`) |

The real work happens in shared "operations" (`op_read`, `op_write`,
`op_summarize`, and so on, in `src/shotgun_api.rs`). JSON-RPC and REST both
call them with an `OpContext` (schema, database, caller `Claim`, origin,
options), so filters, permissions, faults, and side effects behave the same
through both APIs.

### A JSON-RPC request, step by step

1. `shotgun_api::json_rpc` parses the body and maps `method_name` to an
   `RpcMethod`.
2. `identity::authenticate_rpc` checks the script key, login/password, or
   session token, and applies `sudo_as_login`. If the credential is rejected,
   `argument_fault_or_denied` reruns the request on a scratch database copy to
   see whether a parameter fault should win, as it does on the real server.
3. `dispatch` calls the matching `op_*` function.
4. Reads go to `shotgun_api/read.rs`, writes to `shotgun_api/write.rs`, and
   other methods to their own modules (below).
5. Errors are `fault::OpError` values, rendered as Shotgun faults (JSON-RPC) or
   REST error envelopes (`rest_api/error.rs`).

### A REST request, step by step

1. `rest_api::dispatch` checks malformed JSON bodies, `OPTIONS`, `Accept`, the
   token grant (`auth/access_token`), and the info route.
2. `rest_api/bearer.rs` checks the bearer JWT and produces an
   `identity::Claim`.
3. The path is routed to `entity.rs` (reads), `write.rs` (writes),
   `query.rs` (`_summarize`, `_text_search`), `schema.rs`, `upload.rs`, or
   `site.rs`. Each translates REST parameters into the shared operations and
   wraps results with `envelope.rs`.

## Data model in SQLite

A fake-sg database is a clone made by `schema_clone` (or a hand-built test
site). It contains:

- One table per entity type, named after the type, with one or more columns per
  field (`schema.rs::columns`). Single-entity links store a type and an ID.
- Connection tables for multi-entity links. Hidden ones that the source does not
  expose are synthesized during cloning (`schema_clone/connections.rs`) and
  recorded in each field's `inferred_schema`.
- `_fake_sg_entities` and `_fake_sg_display_columns`: the schema itself, with
  the official API metadata, the web app's JavaScript metadata, and fake-sg's
  inferred metadata kept separately (`schema.rs`, `schema/field_type.rs`).
- Internal `_fake_sg_*` tables for server state. The most important:

| Table | Purpose | Owner |
| --- | --- | --- |
| `_fake_sg_retired_entities`, `_fake_sg_retirement_times` | Retired (deleted) records | `write/retire.rs` |
| `_fake_sg_id_sequences` | Next record IDs | `write.rs` |
| `_fake_sg_site_preferences` | Cloned site preferences | `preferences.rs` |
| `_fake_sg_permission_*` | Roles, rule types, rules, cloned permission-page data | `permissions.rs` |
| `_fake_sg_sessions` | Session token digests | `shotgun_api/identity.rs` |
| `_fake_sg_secrets`, `_fake_sg_rest_refresh_tokens` | REST signing keys and refresh tokens | `rest_api/secrets.rs`, `rest_api/token.rs` |
| `_fake_sg_uploads`, `_fake_sg_thumbnails`, `_fake_sg_pending_uploads` | File and thumbnail metadata, REST pending uploads | `file_storage.rs`, `rest_api/upload.rs` |
| `_fake_sg_follows`, `_fake_sg_user_subscriptions` | Follows and optional subscriptions | `follow.rs`, `subscriptions.rs` |
| `_fake_sg_user_flags`, `_fake_sg_project_accesses` | Per-caller `*_current_user` values | `user_state.rs` |
| `_fake_sg_activity_updates`, `_fake_sg_activity_links` | Activity stream | `activity.rs` |
| `_fake_sg_global_workday_rules` | Work schedule calendar | `schedule.rs` |
| `_fake_sg_page_exports` | Page export layouts | `export_page.rs`, `web.rs` |

`src/database.rs` opens the database either on disk or as an in-memory copy
(`--in-memory`). The schema is loaded once into a `SharedSchema`
(`Arc<RwLock<Schema>>`), which schema-change methods update in place.

## Top-level files

| Path | What it is |
| --- | --- |
| `README.md` | User-facing introduction, quick start, cloning, and testing |
| `COMPATIBILITY.md` | What each `shotgun_api3` method, filter, and field type supports |
| `AGENTS.md` | Project rules, layout notes, and development commands |
| `UNOFFICIAL_APIS.md` | Observed web-app endpoints (permissions, preferences, thumbnails, Page export) |
| `TEST_QUERIES.md` | Every case captured in the reference pickles |
| `FRONTEND_PLAN.md` | Planned browser UI (not built yet) |
| `Cargo.toml` | Rust crate; features `python`, `extension-module`, `stub-gen` |
| `pyproject.toml`, `uv.lock` | Maturin Python build and test dependencies |
| `_build_backend.py` | Build hook: generates the `.pyi` stub and the CLI binary before Maturin builds |
| `.github/workflows/ci.yml` | Lint, `cargo test`, and pytest on Linux, macOS, Windows |
| `.github/workflows/release.yml`, `.github/scripts/set_version.py` | Tag releases: stamp version, build wheels and CLI archives, publish |

Generated or local-only (not tracked): `target/`, `fake_sg.pyi`,
`fake_sg.data/`, local `*.sqlite` clones.

## `src/`: Rust modules

### Entry points and shared setup

| Module | Purpose |
| --- | --- |
| `lib.rs` | `app()` router, `ServerOptions`, `SharedSchema` |
| `main.rs` | CLI: `fake-sg <db>` server flags and the `clone-schema` subcommand |
| `python.rs` | PyO3 module, background server threads, `atexit` shutdown, `PYTHON_MODULE_DOC` |
| `bin/generate_stubs.rs` | Writes `fake_sg.pyi` from the Rust declarations |
| `database.rs` | On-disk or in-memory SQLite handle |
| `file_storage.rs` | Upload bytes in SQLite (64 MiB limit) or a directory |
| `credentials.rs` | Salted PBKDF2 password and script key hashing, clone-time passwords |
| `preferences.rs` | Site preferences storage, redaction, typed accessors with defaults |

### Schema and cloning

| Module | Purpose |
| --- | --- |
| `schema.rs` | In-memory `Schema`/`Entity`/`Field` and lossless SQLite save and load |
| `schema/field_type.rs` | `FieldType`: one variant per Shotgun field type, backed by the source JSON |
| `schema_clone.rs` | Copies a live site's schema (official API plus `/page/reload_schema`) into a new database |
| `schema_clone/records.rs` | Fetches and stores records for `--all-data` / `--entity-type` |
| `schema_clone/connections.rs` | Infers Connection tables for hidden multi-entity joins |
| `schema_clone/files.rs` | Optional download of attachments, thumbnails, and filmstrips |

### Permissions storage

| Module | Purpose |
| --- | --- |
| `permissions.rs` | Stored roles, rule types, and rules; permission-page responses |
| `permissions/summaries.rs` | Recomputes per-role checkbox summaries from the rules |
| `permissions/editing.rs` | Applies `POST /page/set_permissions` changes |
| `permissions/roles.rs` | Create, copy, rename, reset, and remove roles |

Enforcement of these rules on API calls is in `shotgun_api/permissions.rs`.

### `shotgun_api/`: JSON-RPC and shared operations

`shotgun_api.rs` registers the Shotgun HTTP routes, parses `RpcMethod`, holds
`OpContext`, and defines every `op_*` operation used by both APIs.

**Requests, identity, and faults**

| Module | Purpose |
| --- | --- |
| `identity.rs` | Authentication in Shotgun's order, sessions, `sudo_as_login`, `Claim`/`Caller` |
| `permissions.rs` | Resolves the caller's role and applies cloned permission rules |
| `fault.rs` | `OpError` and shared fault constructors with the source's text |
| `ruby.rs` | Ruby `pp` layout so faults echo request values exactly |

**Reading** (`read.rs` and `read/`)

| Module | Purpose |
| --- | --- |
| `read.rs` | `read`/`find` execution: entity and field lookup, multi-entity routing, paging, retired and archived handling |
| `read/validate.rs` | Request and filter validation in Shotgun's order, with its fault text |
| `read/filter.rs` | Compiles filters (all field types, relative dates, `in`/`not_in`) into SQL |
| `read/dotted.rs` | Dotted paths like `entity.Shot.sg_sequence.Sequence.code` |
| `read/sort.rs` | Shotgun text collation, null-last ordering, dotted sorts |
| `read/project.rs` | Turns stored values into returned Shotgun values |
| `computed.rs` | On-read `summary`, `calculated`, and `pivot_column` fields |
| `url_template.rs` | On-read `url_template` fields filled from their JavaScript-schema template |
| `image_source.rs` | Thumbnails shown from a query or a Task's Versions and Notes, and `image_source_entity` |
| `user_state.rs` | Per-caller `read_by_current_user`, favorites, last accessed |
| `decimal.rs` | Decimal rounding for float and currency values |
| `footage.rs` | Footage parse, format, and filter conversion |
| `json_text.rs` | `PageSetting.settings_json` JSON-in-text fields with Oj-compatible faults |

**Writing** (`write.rs` and `write/`)

| Module | Purpose |
| --- | --- |
| `write.rs` | Create/update/delete/revive/batch transactions, ID allocation, actor attribution, Task date and milestone updates |
| `write/values.rs` | Scalar value validation and conversion |
| `write/links.rs` | Multi-entity links through Connection rows |
| `write/rest_values.rs` | Converting REST's text numbers, checkboxes, and wrapped links |
| `write/reading.rs` | Read states and favorites an update sets, logged before its other events |
| `write/task_schedule.rs` | The parts of a Task write that move Tasks, in Shotgun's order |
| `write/retire.rs` | Retirement, revival, and their cascades |
| `write/booking.rs` | Booking and Contract checks |
| `write/page.rs`, `write/page_template.json` | Page creation defaults and its global PageSetting |
| `write/upload.rs` | Upload side effects on Attachments and image fields |
| `smart_cut.rs` | Shot `smart_*` cut fields |
| `dependency.rs` | TaskDependency loop checks and dependent Task rescheduling |
| `schedule.rs` | Work schedule calendars, working-day math, and calendar changes that move Tasks |
| `schedule/plan.rs` | One Task's schedule: start, due date, duration, milestone, pin, and splits, and Shotgun's rules for editing them |
| `event_log.rs` | Automatic `EventLogEntry` rows for every mutation |
| `url.rs` | Local file URL fields and LocalStorage paths |

**Other methods**

| Module | RPC methods |
| --- | --- |
| `schema_ops.rs` | `schema_read`, `schema_entity_read`, `schema_field_*` (updates SQLite and the in-memory schema together) |
| `summarize.rs` | `summarize` |
| `text_search.rs` | `text_search` (`query_display_name_cache`) |
| `follow.rs` | `follow`, `unfollow`, `followers`, `following` |
| `subscriptions.rs` | `user_subscriptions_read`/`_create` |
| `custom_entities.rs` | `custom_entity_read`/`_enable`/`_configure`/`_disable` |
| `permission_groups.rs` | `schema_permission_group_read`/`_entity_read`/`_field_read` (built by `src/permissions/groups.rs`) |
| `note_thread.rs` | `note_thread_read` (`note_thread_contents`) |
| `activity.rs` | `activity_stream_read` |
| `nav.rs` | `nav_expand`, `nav_search_*` |
| `export_page.rs` | Page CSV export |

**Files and web pages**

| Module | Purpose |
| --- | --- |
| `upload.rs` | `/upload/*` routes, attachment downloads, thumbnail and filmstrip serving |
| `web.rs` | Session-cookie web pages: permissions, preferences, schema reload, Page exports |
| `web/roles.rs` | Permission role editing pages |
| `enablement.rs` | Turns entity types on and off for `use_<plural>` preferences; default fields in `entity_defaults.json` |

### `webhooks.rs`: webhook deliveries

`src/webhooks.rs` stores webhooks and deliveries, and posts new `EventLogEntry`
rows to subscribed URLs after each request that may write.

### `rest_api/`: REST API

`rest_api.rs` holds routing for `/api/v1`, `/api/v1.1`, and `/api/v2`,
`OPTIONS` and `Accept` handling, and the info route.

| Module | Purpose |
| --- | --- |
| `bearer.rs` | Bearer token checks producing a `Claim` |
| `token.rs` | `auth/access_token` grants and refresh tokens |
| `jwt.rs`, `secrets.rs` | HS256 JWTs and their persisted signing keys |
| `error.rs` | REST error envelopes |
| `params.rs` | Rack-style query parsing and dry-validation fault trees |
| `inflect.rs` | ActiveSupport inflection for loose entity names in paths |
| `entity.rs` | Entity list, single-record, and relationship reads |
| `search.rs` | `_search` filter shapes (array and hash) |
| `envelope.rs` | Record envelopes (attributes, relationships, links) |
| `write.rs` | Create, update, delete, revive, and `_batch` |
| `query.rs` | `_summarize` and `_text_search` |
| `schema.rs` | Schema read and field create/update/delete/revive |
| `upload.rs` | File, thumbnail, filmstrip uploads and transcode metadata |
| `site.rs` | Social, navigation, preferences, schedule, subscriptions, permission groups, export, spec routes |
| `webhooks.rs` | Webhook and delivery routes |

### `thumbnail/`: source-compatible thumbnails

| Module | Purpose |
| --- | --- |
| `thumbnail.rs` | Accept or reject an upload and render the 232-pixel static thumbnail |
| `thumbnail/sniff.rs` | Detects image types from file contents |
| `thumbnail/decode.rs` | Decodes to 16-bit samples, applies EXIF orientation |
| `thumbnail/resize.rs` | ImageMagick Q16 `ResizeImage` port |
| `thumbnail/jpeg.rs` | libjpeg-compatible quality-90 JPEG writer |

## `python_tests/`: integration tests

Each module starts its own server and checks behavior over HTTP with
`shotgun_api3` or a REST client.

| File | Role |
| --- | --- |
| `conftest.py` | Loads the reference snapshots; builds the shared synthetic site (`client`) and permission callers (`permission_clients`) |
| `synthetic_site.py`, `vanilla_site.py`, `permission_catalog.py`, `web_session.py` | Shared helpers |
| `rest_reference.py` | REST replay binding and cleanup helpers |
| `test_data/shotgun_queries.pkl` | JSON-RPC reference captures from a real site |
| `test_data/shotgun_rest_queries.pkl` | REST reference captures |
| `test_data/standard_schema.json` | Standard-field schema for replay tests |
| `test_data/thumbnails/` | Expected thumbnail bytes |

Tests by area:

- Reads: `test_find.py`, `test_reading_fields.py`, `test_link_filters_and_sorting.py`, `test_presets.py`, `test_calendar_filters.py`
- Writes: `test_mutations.py`, `test_relationship_mutations.py`, `test_retirement.py`, `test_standard_mutations.py`, `test_task_scheduling.py`, `test_task_schedule_rules.py`, `test_task_rest_writes.py`, `test_task_events.py`, `test_event_log_entry.py`, `test_event_side_effects.py`, `test_event_order.py`, `test_unique_values.py`, `test_request_faults.py`, `test_link_defaults.py`
- Files: `test_files_and_images.py`, `test_thumbnail_queries.py`
- Identity and permissions: `test_authentication.py`, `test_identity_attribution.py`, `test_permissions_reads.py`, `test_permissions_writes.py`, `test_permissions_web.py`, `test_permission_queries.py`
- Other RPCs: `test_schema_endpoints.py`, `test_follow_subscriptions.py`, `test_activity_navigation_export.py`, `test_site_preferences.py`, `test_site_configuration.py`, `test_webhooks.py`
- REST: `test_rest_protocol.py`, `test_rest_reads.py`, `test_rest_uploads.py`, `test_rest_social_site.py`, `test_rest_reference.py`, `test_rest_client.py`
- Cloning and packaging: `test_schema_clone.py`, `test_server.py`, `test_shotgun_reference.py`

Rust unit tests live in `#[cfg(test)] mod tests` blocks at the bottom of each
module.

## `scripts/`: reference capture

| File | Purpose |
| --- | --- |
| `capture_shotgun_queries.py` | Seeds synthetic data on a real site and records results into the pickles (`--section`, `--api rest`) |
| `shotgun_rest_client.py` | `shotgun_api3`-shaped client over REST, used for REST captures |
| `export_test_schema.py` | Exports `standard_schema.json` from a clone |
| `capture_entity_defaults.py` | Records the default fields a site gives entity types on first enable (`entity_defaults.json`) |

## Where to look for…

| Task | Start here |
| --- | --- |
| Add or route a JSON-RPC method | `RpcMethod` and `dispatch` in `src/shotgun_api.rs` |
| Add a REST route | `rest_api::dispatch` in `src/rest_api.rs`, then the matching `rest_api/*.rs` |
| A filter operator or field type in `find` | `read/validate.rs` (faults) and `read/filter.rs` (SQL) |
| How a returned value is formatted | `read/project.rs`, `computed.rs` for computed fields, `url_template.rs` for URL templates |
| Sort order | `read/sort.rs` |
| Dotted fields and reverse links | `read/dotted.rs` |
| Writing a field value | `write/values.rs`; links in `write.rs` and `write/links.rs` |
| Delete/revive cascades | `write/retire.rs` |
| Side effects of a write | `event_log.rs`, `follow.rs`, `activity.rs`, `smart_cut.rs`, `dependency.rs`, `write/page.rs` |
| Task dates and calendars | `schedule/plan.rs`, `schedule.rs`, `dependency.rs`, `write/task_schedule.rs` |
| Authentication and sessions | `shotgun_api/identity.rs`, `credentials.rs`; REST in `rest_api/bearer.rs` and `token.rs` |
| Permission checks on API calls | `shotgun_api/permissions.rs` |
| Permission web pages | `shotgun_api/web.rs`, `web/roles.rs`, `src/permissions/` |
| Site preferences | `preferences.rs`; web page in `shotgun_api/web.rs` |
| Uploads and thumbnails | `shotgun_api/upload.rs`, `write/upload.rs`, `file_storage.rs`, `thumbnail/` |
| Fault text | `fault.rs`, `ruby.rs`; REST in `rest_api/error.rs` and `params.rs` |
| Schema storage and field metadata | `schema.rs`, `schema/field_type.rs` |
| Cloning a site | `schema_clone.rs` and `schema_clone/` |
| Server startup options | `ServerOptions` in `lib.rs`; `main.rs` and `python.rs` |
| Python API docs | `PYTHON_MODULE_DOC` and `#[pyfunction]` docs in `src/python.rs` |
| Reference behavior for a case | `TEST_QUERIES.md`, `python_tests/test_data/*.pkl` |
