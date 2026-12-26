# Project information

fake-sg aims to be a better mockgun: a SQLite-backed web test server that is
100% API compatible with real Shotgun / ShotGrid / Flow Production Tracking
servers through the existing Python `shotgun_api3` client.

Planned behavior includes correct date serialization, full API method support,
deep dotted field filtering, and reverse fields maintained through Connection
entities. Tests should eventually cover all filtering variations and data types.
The web server lets backend containers and frontend tests share test data.

Currently, the Axum server, Python startup API, and site cloning are implemented.
`GET /` returns `Server running`; most Shotgun HTTP routes remain stubs, while
JSON-RPC includes implemented Note threads, activity streams, navigation, Page
CSV export, and project-access tracking. File uploads and downloads, thumbnail
serving, and the legacy `/upload/get_thumbnail_url` route are implemented. The
JSON-RPC info and read methods provide an initial subset of find/find_one:
checkbox, number, float, currency, duration, percent, timecode, footage, list,
status-list, text, color, uuid, single-entity, and routed multi-entity filters and values,
ID values, ordering, pagination, retired records, and archived-project exclusion. Text filters
and sorts use Unicode lowercase comparisons. `read/validate.rs` checks requests and filters
in Shotgun's order with its fault text, including strict link `in`/`not_in`
reference checks. Sorts ignore unknown fields, put nulls last, and follow
single-entity dotted paths; multi-entity sorts are not implemented. Image fields
always store the record's own upload; reads follow the field's `render_method`
(`src/shotgun_api/image_source.rs`): `use_image_query` shows the first record the
saved JavaScript `query` finds (newest Version by `entity` when none is saved),
falling back to the own upload only when it finds none, and Tasks'
`use_latest_version_or_note` shows the newest Version or Note with an image, then
the own upload, then the entity's own upload. `image_source_entity` names the
source and ignores filters; `image` filters, write results, and REST downloads use
the own upload. Serializable, UUID, and
password values can be returned (passwords always read as `*******`). Footage is
stored as a frame count and formatted with the default `10-05` preference and 16
frames per foot. Date and UTC datetime fields also support relative and calendar
day, week, month, and year filters in UTC. Calendar weeks start Sunday, and
nonzero offsets include that many consecutive previous or next weeks. Relative
ranges have a 1,000-year equivalent limit; calendar week offsets are limited to
52,000. Month/year
relative arithmetic uses SQLite floor behavior, not yet verified at source
month-end boundaries.
Dotted filters support any mix of single-entity and routed multi-entity hops
and end at scalar, image, color, or link fields; dotted returned fields support
single-entity traversal and omit paths through multi-entity links, as Shotgun
does. `src/shotgun_api/read/dotted.rs` resolves dotted paths. Unambiguous
single-entity reverse lookups and symmetric multi-entity links can be read and
filtered; symmetric links are not yet verified against a real site that has one.
`url_template` fields are computed on read from the JavaScript schema's
`url_template_template` (`src/shotgun_api/url_template.rs`): tokens print
values as PostgreSQL text, HTML-escaped, and any token that isn't a plain
value field nulls the result. They are read-only, unfilterable, unsortable,
and not summarizable. Calculated fields are evaluated on read
(`src/shotgun_api/computed.rs`): formulas are type-checked first, and a parse
failure or refused type (a checkbox, status, or link in `CONCAT`, a dotted
path other than one single-entity hop to a stored field) nulls the field for
every record; `CONCAT` prints number fields as grouped integers, literals and
arithmetic with six decimals, currency with two, percents with `%`, and
durations in days; setting a formula re-infers its renderer from the result
type. Grouping on any field the JavaScript schema marks
`no_grouping` faults, and REST `_batch` rejects read-only fields up front.
Unsupported reads return faults.
Task `time_logs_sum`, `time_vs_est`, and `time_percent_of_est` are stored and
recalculated as TimeLogs and estimates change, with Shotgun's events
(`src/shotgun_api/time_log.rs`); clones store `time_logs_sum` although its
JavaScript schema gives it a query.
Fields the server works out or rewrites without the schema saying so are listed
in `MAGIC_FIELDS.md` and implemented: `open_notes`, `sibling_tasks`, `step_N`
pivot filters, Project dates from Phases, counts, Page hits, and Ticket time
totals are computed on read (`src/shotgun_api/derived.rs`); Version approval,
`path_cache_storage`, Playlist shares, and Ticket and Delivery names are set on
write (`write/stamps.rs`). Phases (`write/phase.rs`) exist only while the
`project_timeline_app_active` preference is `yes`, and taking one off
`Project.phases` destroys it, after its events are logged. Uploads to `Version.sg_uploaded_movie` set the
thumbnail and transcoding status, but nothing is transcoded.
Uploads, URL field writes, and Playlist shares log the reference's events:
`write/upload.rs` fills an uploaded Attachment field by field (the REST order
differs), `event_log/urls.rs` describes URL values in event `meta`, and
`event_log/shares.rs` logs `CRS_PlaylistShare_Create`. `event_log::quietly` runs
a write whose events the source leaves out.
Setting an entity's `task_template` copies the template's Tasks and
dependencies onto it, and setting it again refreshes them, as on the reference
server (`write/task_template.rs`).
Basic scalar (including footage, password, serializable, color, and the
create-only `Note.meta` JSONB field), single-entity, routed multi-entity,
symmetric, and unambiguous single-entity reverse create/update are implemented, as are delete/revive
retirement and Shotgun's retirement cascades.
Batch create/update/delete uses one transaction and supports the same mutation fields.
`PageSetting.settings_json` is text holding a JSON document: writes take JSON
strings with the source's Oj parse faults, reads decode it, `update` returns
compact JSON text, and filters on it are ignored (`src/shotgun_api/json_text.rs`).
Creating a Page applies the source's defaults and copies the type's "Default
Layouts" List tree (or the generic `write/page_template.json`) into a global
PageSetting, scoped to the Page's Project (`write/page.rs`). `text_search`
links Pages to their Project or `Global` plus folder and searches only
`reports`, `project`, and `global_report` Pages.
TaskDependency loop checks and live dependency rescheduling, including pinning,
`dependency_violation`, and calendar changes that re-place dependent Tasks and
move everything downstream, follow the real server (`src/shotgun_api/dependency.rs`).
Task `inventory_date` holds the start a Task's dependencies give it (kept while
pinned, unchanged by edits that keep the start unless they change assignees, and
logged as a Task change), TaskDependency `task_id` and
`dependent_task_id` mirror its links, and dependency moves reach downstream
Tasks the caller cannot see or edit.
Task scheduling and `work_schedule_read`/`work_schedule_update` use the cloned
site-wide calendar in `_fake_sg_global_workday_rules` plus whatever project and
user `WorkDayRule` records the database holds, with no completeness check: a
clone that skips `WorkDayRule` is the admin's to track. Without a cloned
calendar they use a new site's defaults (Monday-Friday working, 8-hour days
unless `hours_per_day` is set), and the first site-wide rule change creates the
table from that week (`src/shotgun_api/schedule.rs`). `schedule/plan.rs` holds
the rules for one Task's dates, duration, milestone, pin, and splits, and
`write/task_schedule.rs` applies a Task write's moves in Shotgun's order. REST
sets schedule fields in the request's order and takes text for numbers and
checkboxes (`write/rest_values.rs`). Every calendar, assignee, and person change
recalculates the site's `field_to_recalculate_on_task_schedule_changes`
(`RecalculateMode::site_default`), unless `work_schedule_update` names a field.
Followers move only when an upstream due date, duration, or milestone flag
changes. A Task's own fields give up looking for a working day after 112 days;
dependencies and splits never do, so on the reference server never link or
split the Tasks of a person who has no working days: it hangs.
Clones record the source's JavaScript entity order (`javascript_position`),
which Shotgun uses when it lists valid entity types in `entity_type` write faults.
Shotgun's field `editable` property depends on the caller's role, so clones
store whether anyone could edit each field (`src/schema/editable.rs`: not
JavaScript `read_only`/`create_only`, not computed, and not one of a few listed
fields without JavaScript metadata), and writes fault `is read only` only on
that stored value. `schema_read`, `schema_field_read`, and REST schema reads
narrow it to the caller's role with `permissions::field_updatable`, which the
field permission summaries share: `fundamental: "read-write"` fields are always
updatable, otherwise a `$BLANK$` `update_field` rule decides when there is one,
and else the most specific value-free rule.
`info()` returns the source's keys with values describing fake-sg. Requests
need a script key, login/password, or session credential in Shotgun's order.
Authentication is off by default (any password works, and a claimed caller with
no user record skips permission checks: `Claim::checked_if` marks it and
`write::initialize_actor` creates `temp._fake_sg_unchecked_caller`); `authentication=True` /
`--authentication` checks salted PBKDF2 hashes in `HumanUser.password_proxy` and
`ApiUser.salted_password` (`src/credentials.rs`). Sessions are stored as token
digests in `_fake_sg_sessions` and expire per `session_expiry`
(`src/shotgun_api/identity.rs`). Clones have no passwords unless
`--account-password` / `account_passwords` supplies them. `sudo_as_login` switches
to the target HumanUser (`identity::sudo`). A rejected credential loses to
parameter faults: `json_rpc` reruns the request without a caller on a scratch
database copy to find them. Do not describe
planned features as already implemented.

## Shotgun relationship behavior

- Single-entity fields store a reference to one entity, potentially from several
  allowed entity types. Their multi-entity reverse fields dynamically find
  records referencing that entity; a polymorphic field may have reverse fields
  on several entity types.
- Multi-entity to multi-entity relationships are represented by Connection
  entities linking both sides. Updating either side is reflected on the other.
  Most such fields target one entity type, though fields such as addressings can
  be polymorphic. Both sides can also have the same entity type.
- Connection entities can have custom metadata fields and can be queried
  directly when exposed. Assume the intermediate connection exists even when
  the server does not expose it for a particular relationship.
- Filtering through a multi-entity field can match when any linked entity
  satisfies the dotted-field condition. Record observed server behavior rather
  than assuming every dotted path or operator is supported.

## Layout and entry points

- `src/lib.rs`: shared Axum routes.
- `src/rest_api.rs` and `src/rest_api/`: REST version routing, info,
  preflight, generic unknown-route responses, bearer authentication producing
  `identity::Claim` (with active/inactive/retired checks when authentication is
  enabled), shared `OpContext` execution routing through the same per-caller
  permission checks as JSON-RPC, and token grants using persistent JWT and
  upload signing keys in `_fake_sg_secrets` plus single-use refresh-token
  digests in `_fake_sg_rest_refresh_tokens`. `_fake_sg_secrets` holds the
  site-wide JWT and upload HMAC keys. `error.rs`
  defines the structured REST error fields instead of deriving response
  details from formatted messages. Malformed
  `application/json` bodies are checked before routing and authentication.
  Many recognized REST routes check bearer tokens before parameter validation;
  entity create, update, and batch routes also check empty bodies, explicit
  Content-Type values, and the top-level JSON type, and query routes
  (`_search`, `_summarize`, `_text_search`) require the exact api3 media
  types after checking their bodies. Reads are implemented over the shared
  `read` engine: `GET /entity/{entity}` lists with simple `filter[...]`,
  `POST /entity/{entity}/_search` with array or nested hash filters, single
  records, relationship fields, and image/url file fields (`alt=original`
  and `alt=thumbnail` stream stored bytes; images keep only their rendered
  JPEG, which the reference serves only as the thumbnail). `inflect.rs`
  resolves entity paths like ActiveSupport, `params.rs` parses Rack queries
  and builds dry-validation fault trees, `search.rs` checks `_search` filter
  shapes, `envelope.rs` builds record envelopes and Rails `to_query` links in
  the source's field order (recorded by clones), and `entity.rs` runs the
  routes. REST reads use `read::ReadStyle::Rest`, which converts string
  filter values for number, float, currency, duration, and checkbox fields as
  the reference does and reports dotted fields that could not follow their
  links in `statuses` (`no_bubble_source`, or `blocked_entity` for a retired
  first link target). Entity write endpoints (`POST /entity/{e}`,
  `PUT /entity/{e}/{id}`, `DELETE /entity/{e}/{id}`, revive, and
  `POST /entity/_batch`) are implemented in `src/rest_api/write.rs`,
  `_summarize` and `_text_search` in `src/rest_api/query.rs`, schema read,
  create, update, delete, and field revive endpoints in `src/rest_api/schema.rs`,
  and file/thumbnail/filmstrip uploads, multipart rejections, pending upload
  storage (`_fake_sg_pending_uploads`), and `POST /transcode/attachment_metadata/{id}`
  in `src/rest_api/upload.rs`; social, hierarchy, preference, schedule,
  subscription, export, and cloned-spec routes are in `src/rest_api/site.rs`.
  Other REST data endpoints remain unimplemented; see `TODO.md` and
  `REST_API_PLAN.md`. `python_tests/test_rest_protocol.py` replays the
  captured `rest_protocol` cases that do not need record reads,
  `python_tests/test_rest_reads.py` replays the captured read cases, and
  `python_tests/test_rest_uploads.py` replays the captured upload and transcode cases.
  `webhooks.rs` serves the webhook endpoints over `src/webhooks.rs`.
  `python_tests/test_rest_social_site.py` checks the social, navigation, and
  site routes; `python_tests/test_schema_clone.py` checks cloned REST metadata.
  The normalized REST fixture is
  `python_tests/test_data/shotgun_rest_queries.pkl`; replay binding and cleanup
  helpers live in the plain module `python_tests/rest_reference.py`. Capture
  REST sections with `uv run --script scripts/capture_shotgun_queries.py
  --api rest`, select one with `--section <name>`, use `--slow` to wait for
  token expiry, and use `--custom-entities` only for the custom-path section.
- `src/shotgun_api.rs` and `src/shotgun_api/`: Shotgun HTTP endpoints. `activity.rs` records and reads activity streams,
  `note_thread.rs` reads Note conversations, `nav.rs` implements project
  navigation, and `export_page.rs` exports configured Page layouts.
  `src/shotgun_api/ruby.rs` ports Ruby's `pp` layout so faults
  echo request values exactly like the source server, `smart_cut.rs` keeps Shot
  smart cut fields consistent, and `user_state.rs` stores per-caller fields
  such as `read_by_current_user` and `current_user_favorite`.
- `src/shotgun_api/read.rs`: read request parsing and query execution.
  `read/filter.rs` compiles filters to SQL, `read/project.rs` decodes returned
  values, `read/sort.rs` orders results with Shotgun's text collation,
  `read/dotted.rs` resolves dotted paths, `read/validate.rs` checks requests, and
  `read/tag_names.rs` first rewrites JSON-RPC `tag_list` filters to `tags`.
  `derived.rs` computes fields that look stored but aren't,
  `url_template.rs` fills `url_template` fields from their template, and
  `image_source.rs` works out query-driven thumbnails and `image_source_entity`.
- `src/shotgun_api/write.rs`: mutation transactions, CRUD, and batch ordering.
  `write/values.rs` validates and converts scalar values, `write/links.rs`
  maintains routed multi-entity links, `write/retire.rs` handles retirement,
  revival, and their cascades, `write/booking.rs` validates Booking and
  Contract writes, `write/task_template.rs` copies a TaskTemplate's Tasks
  and dependencies onto an entity when its `task_template` is set (and
  refreshes them when it is set again), `write/phase.rs` keeps Phase dates
  valid, `write/stamps.rs` fills fields the server sets beside others,
  `write/reading.rs` applies the read states an update sets, and
  `write/upload.rs` stores uploads and thumbnails.
- `src/shotgun_api/enablement.rs`: turns entity types on and off when
  `update_prefs` changes a `use_<plural>` preference. Enabling a never-used
  type adds the default fields bundled in `src/shotgun_api/entity_defaults.json`
  (captured by `scripts/capture_entity_defaults.py`); disabling moves fields
  that link only to the type into `Schema::disabled_fields`, which keeps their
  columns and catalog rows, and `Schema::save_changes` persists the changes.
- `src/webhooks.rs`: webhook storage and delivery. Its `watch` middleware runs
  after every request that may write and sends the new `EventLogEntry` rows.
  It follows Autodesk's documentation, because the reference has no webhooks.
- `src/shotgun_api/custom_entities.rs`, `src/shotgun_api/permission_groups.rs`,
  and `src/permissions/groups.rs`: the `custom_entity_*` and
  `schema_permission_*` methods of `shotgun_api3` 3.11. They need server 8.91,
  so `info()` and REST report 8.91.0; the reference is 8.87 and lacks them.
- `src/shotgun_api/web.rs`: session-cookie web pages (permissions, preferences,
  schema, and Page export configuration) documented in `UNOFFICIAL_APIS.md`;
  `web/roles.rs` serves the role create, rename, reset, retire, and rule
  deletion pages.
- `src/shotgun_api/upload.rs` and `src/file_storage.rs`: upload and file-serving
  routes, thumbnail handling, and SQLite or directory-backed file bytes.
- `src/thumbnail/`: source-compatible thumbnail type detection, decoding,
  resizing, and JPEG encoding.
- `src/shotgun_api/footage.rs`: Ruby-compatible footage parsing and formatting
  shared by writes, filters, and cloning.
- `src/shotgun_api/json_text.rs`: text fields stored as JSON documents
  (`PageSetting.settings_json`), Oj-compatible parse faults and output, shared
  by writes, reads, filters, and cloning. `write/page.rs` finishes Page creation.
- `src/credentials.rs`: password and script key hashing, and clone-time
  account password replacement.
- `src/permissions.rs`: stored permission roles, rule types, and rules, and the
  permission-page responses built from them; `src/permissions/summaries.rs`
  recomputes their per-role summaries from the rules, and
  `src/permissions/editing.rs` applies `set_permissions` changes, and
  `src/permissions/roles.rs` stores role edits. `python_tests/permission_catalog.py`
  mirrors its tables for tests.
- `src/schema.rs` and `src/schema/field_type.rs`: typed in-memory schema and lossless SQLite serialization and loading.
  `src/schema/editable.rs` decides caller-independent field editability.
- `src/schema_clone.rs` and `src/schema_clone/`: isolated site schema and record cloning to SQLite.
- `src/schema_clone/files.rs`: optional clone-time download and URL rewriting
  for Attachment files, static images, and filmstrips.
- `src/database.rs`: per-connection access to the site database. In-memory
  sites are named SQLite `memdb` databases, so every request and Python `db()`
  connection opens its own connection and SQLite locking (with a five-second
  busy timeout) applies exactly as for files.
- `src/main.rs`: standalone `fake-sg` server and `clone-schema` command.
- `src/default_site.rs` and `src/vanilla.db`: the bundled empty site used when
  no database is given.
- `src/python.rs`: PyO3 module, background server threads, exit cleanup,
  `ServerInfo`, and shared Python usage documentation in `PYTHON_MODULE_DOC`.
  `src/python/dbapi.rs` implements the `db` DB-API connection, cursor, and
  exception classes; `python_tests/test_server_info.py` tests them.
- `src/bin/generate_stubs.rs`: generates Python types and documentation from Rust.
- `fake_sg.pyi`: generated editor-facing types and docstrings for the public Python API.
  Ignored by version control. Maturin packages it as `fake_sg/__init__.pyi`
  and adds `py.typed`.
- `_build_backend.py`: generates stubs and builds the standalone `fake-sg`
  binary before Maturin wheel and editable builds, staging the binary in ignored
  `fake_sg.data/scripts` so pip installs the CLI. Included in source
  distributions so their installs use the same build process. The CLI stays
  pure Rust and never depends on Python.
- `.github/workflows/ci.yml`: lint, `cargo test`, and pytest on Linux for pull
  requests and `main`. `release.yml` runs on `v*` tags:
  reruns CI with `all_platforms: true` (Linux, macOS, and Windows), stamps the tag's version into `Cargo.toml` and `Cargo.lock` with
  `.github/scripts/set_version.py` (both stay `0.0.0` in source control; never
  bump them, and the Python version is dynamic from `Cargo.toml`), rewrites
  README.md's relative links to GitHub URLs at the tag with
  `.github/scripts/absolute_readme_links.py` so they work on PyPI (keep
  README links relative in source), builds abi3 wheels and CLI archives for Linux glibc/musl, macOS,
  and Windows on x86_64 and arm64, publishes to PyPI through trusted publishing,
  then creates the GitHub release, or, when the release was made first in
  GitHub's Releases page, uploads to it and replaces its title and notes.
- `python_tests/`: pytest integration tests, one module per behavior.
  `conftest.py` loads the reference snapshot and builds the shared synthetic
  site (`client`) and permission callers (`permission_clients`); each module
  gets its own server, and modules needing another site define their own
  `client`. Synthetic-site tests are split into `test_find.py` (read replays and
  filters), `test_mutations.py`, `test_relationship_mutations.py`,
  `test_retirement.py`, `test_task_scheduling.py`, `test_files_and_images.py`,
  `test_identity_attribution.py`, and `test_permissions_{reads,writes,web}.py`.
  `test_schema_editable.py` checks per-caller `editable` values on the
  bundled vanilla site. `test_unique_values.py`, `test_event_side_effects.py`,
  `test_event_order.py`,
  `test_request_faults.py`, `test_link_defaults.py`, `test_calendar_filters.py`,
  `test_open_notes_filters.py`, `test_pending_thumbnails.py`, `test_phases.py`,
  `test_playlist_shares.py`, `test_site_configuration.py`, and `test_webhooks.py` also use that site,
  through `vanilla_site.py`, with results observed on the reference or, for the
  last two, taken from documentation.
  Keep fault, ordering, side-effect, and rollback checks with the behavior they
  cover, and shared helpers in plain modules (`permission_catalog.py`,
  `web_session.py`, `synthetic_site.py`).
- `scripts/`: combined synthetic Shotgun seeding and reference-query capture, plus
  `export_test_schema.py`, which exports standard (non-custom) field metadata
  from a clone for test fixtures without any records or descriptions.
- `python_tests/test_data/shotgun_queries.pkl`: tracked, trusted query/results
  snapshot with timings, timestamps, the operator matrix, and replay inputs.
  Its `note_mutations` and `entity_mutations` steps use placeholders instead of
  site IDs and caller details.
- `python_tests/test_data/standard_schema.json`: standard-field schema subset for
  common entity types, used by `python_tests/test_standard_mutations.py` to replay
  the snapshot's `note_mutations`, `entity_mutations`, `task_dependency_mutations`,
  `dotted_queries`, `field_type_mutations`, `summarize_queries`, `text_search_queries`,
  and `page_settings_queries`;
  `python_tests/test_rest_field_types.py` replays the REST `field_type_mutations`
  section and checks REST-only value rules, `python_tests/test_url_template.py`
  checks `url_template` rendering,
  `python_tests/test_authentication.py` replays `authentication_queries`,
  `python_tests/test_follow_subscriptions.py` replays `subscription_queries`,
`python_tests/test_hours_per_day.py` replays `hours_per_day_mutations` (the
capture changes the site's `hours_per_day` preference and always restores it;
the reference leaves existing Tasks alone but schedules new and edited Tasks
with the new day length), `python_tests/test_thumbnail_queries.py` replays
`thumbnail_queries` (coloured uploads to Shots, Assets, Tasks, Versions, and
Notes, recorded by colour), `python_tests/test_task_templates.py` replays
`task_template_mutations` through JSON-RPC and REST (both are captured; the
section adds `sg_fake_sg_tt_*` custom Task fields to the source site if they
are missing), `python_tests/test_task_schedule_rules.py` replays the JSON-RPC-only
`task_schedule_rules` (named scenarios for the finer scheduling rules, with
every Task's schedule after each step; add new cases to
`schedule_rule_scenarios`; the capture needs an administrator, because it
switches two scheduling preferences and always restores them),
`python_tests/test_task_rest_writes.py` checks how REST Task writes differ,
`python_tests/test_create_events.py` replays the JSON-RPC-only
`create_event_mutations` (the order and values of the events logged when
records are created, ordered by `order_create_events` in
`src/shotgun_api/event_log.rs`; it needs a HumanUser caller),
`python_tests/test_time_log_totals.py` replays the JSON-RPC-only
`time_log_totals` (Task time totals and their events as TimeLogs and
estimates change; it also needs a HumanUser caller),
`python_tests/test_magic_fields.py` replays the JSON-RPC-only
`magic_field_mutations` (one scenario per family of server-computed fields; it
needs a HumanUser administrator and a site with Tickets, Deliveries, and
Contracts enabled, changes `project_timeline_app_active` and restores it, and
leaves two ClientUsers and some PageHits behind because the API can't delete
them; run it alone, since other activity shows up in its event steps),
  `python_tests/test_permission_queries.py` replays `permission_queries`, and
  `python_tests/test_calculated_fields.py` replays `calculated_field_queries`
  (formulas set one by one on synthetic `sg_fake_sg_calculated` fields on Asset
  and Task, which stay on the reference site). Recapture these standalone
  sections with `uv run --script scripts/capture_shotgun_queries.py --section <name>`.
- `UNOFFICIAL_APIS.md`: observed web-app-only endpoints (permissions, site
  preferences, and the legacy thumbnail URL route) and their implementation status.
- `Cargo.toml`: Rust dependencies and build targets. The internal library is
  named `fake_sg_core` to avoid Windows debug-symbol collisions with the binary.
- `pyproject.toml`: Maturin extension build and uv test dependencies. Python
  imports the extension as `fake_sg`; there is no separate Python implementation.

`fake_sg.start_server(database=None, port=None, *, authentication=False,
file_storage=None, user_subscriptions=False, in_memory=False,
create_with_ids=True)` loads an existing schema database and returns a
`ServerInfo` (`url`, `port`, `file` (None when in memory), `db()`, `sg()`,
and `copy()`, which starts a new server on a backup of the live database in
memory or a new file, keeping the server options and copying a file storage
directory into a new one), and `shutdown()`, which stops that server on
demand; `ServerInfo` is also a context manager that calls `shutdown()`. `db(autocommit=LEGACY_TRANSACTION_CONTROL, isolation_level="")` opens a DB-API 2.0
connection (`src/python/dbapi.rs`) with `sqlite3.Connection`'s API and
transaction semantics (including `LEGACY_TRANSACTION_CONTROL` and `with db:`).
`sg()` imports `shotgun_api3` lazily (not a dependency) and defaults to login
`fake-sg` / password `fake-sg`. With no database (Python `None`, or no CLI argument), it prints
`No database provided, using an empty default server.` and serves an in-memory
copy of `src/vanilla.db`, compiled into the CLI and extension by
`src/default_site.rs`: the standard schema with no records except statuses,
permission and preference catalogs, and the `fake-sg` ApiUser with key `secret`.
`src/vanilla.db` is tracked despite the `*.db` ignore rule. Omitted ports and port 0 choose a free port. Servers bind on all
interfaces and shut down through `atexit` on normal Python exit. Forced
termination bypasses these hooks. Files default to SQLite with a 64 MiB limit;
`file_storage` selects a directory with no per-file limit. User subscription
methods return the reference server's `Not Found` fault unless
`user_subscriptions=True` / `--user-subscriptions` stores them locally, in the
user ID hashes reported for Shotgun 8.91
(`src/shotgun_api/subscriptions.rs`). By default mutations write to the on-disk
SQLite file; `in_memory=True` / `--in-memory` loads the on-disk database into an
ephemeral in-memory SQLite copy without modifying the source file.
`create_with_ids` (on by default; CLI `--no-create-with-ids` turns it off) lets
creates, including batch and REST creates, set an `id` unused by any active or
retired record of the type (`take_requested_id` / `claim_requested_id` in
`write.rs`); off, `id` faults as read only like the reference server.
`fake_sg.clone_schema` creates a new SQLite database with the full schema.
It always copies `Status` records when `Status` is in the schema, and
`PermissionRuleSet` records when the permission catalogs were cloned, even for
schema-only and selected-type clones (`always_copied_types`), so role links
are not pruned; otherwise it copies no records by default,
`all_data=True` copies all API-visible active records except
`DEFAULT_EXCLUDED_ENTITY_TYPES` (`EventLogEntry`, `Page`, `PageHit`,
`PageSetting`) and any extra types passed via `skip_entity_types`
(CLI: repeated `--skip-entity-type`, valid only with `--all-data`),
`all_data_for_real=True` (CLI: `--all-data-for-real`) copies
all API-visible active records including those four types, `entity_types`
selects types (including any of those four when explicitly requested), and
`include_retired=True` (CLI: `--include-retired`) also copies retired records.
The CLI uses `--all-data` (optionally with repeated `--skip-entity-type`), `--all-data-for-real`, or repeated `--entity-type` flags. Selected copies discard references to
uncopied records and automatically include connections between copied endpoints.
Data copies include archived projects. Site preferences are cloned only when
`CLONED_PREFERENCES` in `src/preferences.rs` allows them (exact keys or `*`
prefixes); add a key there when fake-sg starts reading it. Retired copies get their retirement
second from the source's `Shotgun_{Type}_Retirement` events, which Project
revival uses to restore records retired with the Project.
Its `_fake_sg_display_columns` catalog retains official and JavaScript field
metadata, including reverse and Connection relationship properties. Computed
fields are metadata-only. Hidden multi-entity relationships receive individual
synthetic Connection tables or reuse identifiable joins, with generated routing
and fields recorded separately in `inferred_schema`. Direct and inferred connections
are merged by endpoint roles, with negative IDs for synthetic records. Warnings
identify unreadable fields; nonempty relationships with unresolved routing
abort cloning instead of losing links.
`clone_schema` can download files with `download_files=True` into SQLite or
`file_storage=DIR` into a new or empty directory. These options are mutually
exclusive, and file-download failures are warnings.
Clones can contain sensitive site data and must not be committed. Single-entity
reverse lookups do not use connection tables. The server reads and maintains
routed multi-entity links through their Connection rows.
`FieldType` has a distinct metadata variant for every known field type; typed
accessors read from the original JSON without modifying it. Preserve all three
metadata sources and unfamiliar properties or types across SQLite round trips.

## Code standards

- Every module must have plain-English documentation describing its purpose.
  Use Rust `//!` module docs and Python module-level triple-quoted docstrings,
  including in tests and typing stubs. Keep the exported Python module's
  documentation separate from Rust implementation docs and include Python usage
  instructions. Keep its runtime and stub module docstrings synchronized.
- Every function and method must have documentation, including private helpers
  and tests. Use Rust `///` doc comments and Python triple-quoted docstrings.
  Explain in basic English what the function does and why it exists. Document
  important inputs, return values, errors, and lifecycle behavior when relevant.
- Rust declarations and doc comments are the source of truth for public Python
  signatures and function docs. Add `gen_stub_pyfunction` through `cfg_attr`
  for public PyO3 functions, following the existing pattern.
  Edit Python module docs in `PYTHON_MODULE_DOC` in `src/python.rs`. Builds
  regenerate `fake_sg.pyi`; never edit or check in the generated result.
- Keep changes small and focused. Reuse shared Rust behavior rather than
  duplicating it between standalone and Python entry points.
- Use clear names, Rust type safety, and standard formatting. Avoid unnecessary
  abstractions and unsafe code.
- Propagate failures explicitly. Convert Rust startup failures into Python
  exceptions; do not silently substitute successful-looking results.
- Preserve automatic server cleanup and release the Python GIL while doing
  blocking Rust work.
- Add focused tests for new or fixed behavior. Use HTTP checks for server
  behavior and subprocesses when verifying interpreter-exit cleanup.
- Update related documentation when behavior or setup changes. Keep lockfiles
  in sync with dependency changes.
- Keep generated build files, virtual environments, and caches out of source
  control. Never commit secrets.
- Keep reference scripts and their synthetic pickle fixture in source control.
  Keep credentials in ignored local files. Never include
  actual server addresses, connection details, or unrelated server data in
  scripts, documentation, or fixtures.
- Record query faults explicitly. Do not mistake unsupported filter/type pairs
  or authentication failures for successful empty query results.
- This is a test server, not a production service.

## Development commands

```sh
cargo run -- schema.sqlite
cargo fmt --check
cargo test
cargo clippy --all-targets -- -D warnings
cargo clippy --all-targets --features python -- -D warnings
uv run --no-sync cargo clippy --all-targets --features stub-gen -- -D warnings
uv run --no-sync cargo run --bin generate-stubs --features stub-gen
uv sync
uv run pytest python_tests
uv run --script scripts/capture_shotgun_queries.py
```

Wheel and editable builds automatically generate the stub. `uv sync` tracks
Rust sources, manifests, README, and the backend for build-cache invalidation.
Use `uv sync --reinstall-package fake-sg` to force a rebuild before testing.

The `stub-gen` feature links Python for the generator. The `extension-module`
feature is used by Maturin for the importable extension; do not combine them
when running the generator.
