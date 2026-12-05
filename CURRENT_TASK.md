# Current task: implement the TODO.md "Unimplemented API methods"

Goal: make `note_thread_read`, `activity_stream_read`, `nav_expand`,
`nav_search_entity`, `nav_search_string`, `export_page`, and
`update_project_last_accessed` respond exactly as the real server does for the
same data. Capture the real responses, replay them against fake-sg in tests,
and update the docs.

The real test server's credentials are in `.env` (git-ignored, copied from the
main checkout along with `db.sqlite`). Never commit either file, and never
write server addresses or logins into fixtures.

## Done

### Reference captures (`scripts/capture_shotgun_queries.py`, recorded into `python_tests/test_data/shotgun_queries.pkl`)

- Added `RawRpcRecorder`, which sends raw JSON-RPC calls, keeps key order with
  OrderedDict, and records faults with their `error_code`. It replaces site
  details with placeholders: `<Type#n>`, `<Update#n>`, `<caller>`,
  `<caller name>`, `<caller login>`, `<prefix>`, `<datetime>`, `<uuid>`, and
  `<origin>`. Its `verbatim_keys` setting replaces names only, which keeps
  dates inside CSV text intact.
- Added `admin_role(client)`.
- New standalone sections, registered in `STANDALONE_SECTIONS` and recorded
  from the real server:
  - `activity_queries` (108 steps): `ula/*` (last accessed), `thread/*`, and
    `stream/*`.
  - `navigation_queries` (71 steps): `expand/*`, `search/*`, and `client/*`.
    Root expansions are filtered to this capture's projects. `tracking_settings`
    is set by an update, because the real server ignores it on create.
  - `export_page_queries` (53 steps): `fault/*`, `web/*`, and `csv/*`. The
    capture toggles the `enable_export_csv_api` preference via
    `/preferences/update_prefs` and restores it afterwards. It creates a Page
    through the API, which works with `name`, `entity_type`, and `project`.
- Recapture one section with:
  `uv run --script scripts/capture_shotgun_queries.py --section <name>`.
- A backup of the pickle as it was before navigation/export is at
  `%TEMP%\claude\s\681266204888\scratchpad\shotgun_queries.activity.pkl`. The
  original is next to it as `shotgun_queries.orig.pkl`.

### Test fixture

- Added `Page` to `python_tests/test_data/standard_schema.json`, exported from
  `db.sqlite` with `scripts/export_test_schema.py`. This is a merge only:
  existing entries are unchanged.
- New file `python_tests/test_activity_navigation_export.py`:
  - Each test gets a fresh server per test.
  - It seeds `_fake_sg_site_preferences_data` with `enable_export_csv_api=no`.
  - It replays all three sections and compares them step by step.

### Rust (compiles as of the last build, before the `read_all` edit below)

- `src/shotgun_api.rs`:
  - New `RpcMethod` variants: `NoteThreadContents`, `ActivityStream`,
    `NavExpand`, `NavSearch`, `ExportPage`, and `UpdateProjectLastAccessed`,
    with their RPC names parsed.
  - One shared dispatch arm. Each module returns the **whole response body**
    (results or a fault with its own code). A `ReadError::Fault` from inside a
    module becomes code 104. URLs are expanded unless the body is a fault.
  - New `mod` lines: `activity`, `export_page`, `nav`, and `note_thread`.
- `src/shotgun_api/user_state.rs`:
  - `update_project_last_accessed()` is implemented. Access times are stored
    in `_fake_sg_project_accesses` and exposed through the temp view
    `_fake_sg_project_access_state`.
  - `Kind::LastAccessed` now reads that view.
  - `event_log::now_iso_utc` was made `pub(super)`.
- `src/shotgun_api/note_thread.rs` is implemented, with unit tests, per the
  spec below.
- `src/shotgun_api/read.rs`: I had **just added** `read_all()`, which reads
  every row in pages of 5000. It is placed right above `read_in_transaction`,
  and `note_thread.rs` now uses it. It has **not been compiled yet**: check
  whether read.rs imports `Map` and `json` from serde_json.
- `src/shotgun_api/activity.rs`, `nav.rs`, and `export_page.rs` are still
  **stubs** (`//! stub` plus a function returning a fault). Replace them.

### Replay status

- All `ula/*` steps already matched.
- `thread/*` steps were failing only because of the paging cap, which
  `read_all` should fix.
- Debug runner, which prints every mismatching step:
  `%TEMP%\claude\s\681266204888\scratchpad\diffrun.py <section> <capture_function> [label filters]`
  - Run it with `.venv/Scripts/python.exe` and `PYTHONIOENCODING=utf-8`.
  - Run `uv sync --reinstall-package fake-sg` first.
  - Viewers in the same folder: `showsec.py` and `shownav.py`.

## Remaining work

1. Build, then get `thread/*` to match.
2. **activity_stream** (`activity.rs`):
   - Generate updates from `event_log::insert_event`. This is a hook that runs
     only when the event log is enabled; check what happens when it is off.
   - Store them in update and link tables.
   - Serve the stream per the spec below.
3. **nav_expand / nav_search** (`nav.rs`), per the spec below.
4. **export_page** (`export_page.rs`), per the spec below, plus:
   - Add the web route `POST /page/set_page_exportable` in `web.rs`, with a
     storage table.
   - Make `enable_export_csv_api` a known preference: with default `no`,
     unknown keys are otherwise ignored by `update_prefs`.
5. Run `uv run pytest python_tests/test_activity_navigation_export.py`, then
   the full suite.
6. Docs:
   - TODO.md: remove the finished items.
   - COMPATIBILITY.md, README.md, and the AGENTS.md overview.
   - UNOFFICIAL_APIS.md: `set_page_exportable` and `enable_export_csv_api`.
   - Remove the 501 mentions for these methods.
   - Every function and module needs doc comments.
7. Checks:
   - `cargo fmt --check`
   - `cargo test`
   - `cargo clippy --all-targets -- -D warnings` (also with `--features python`)
   - `uv run pytest python_tests`
8. Delete this file when finished.

## Observed real-server behavior (spec)

### update_project_last_accessed (RPC `update_project_last_accessed_by_current_user`) — implemented

Result:
- Returns `{"results": true}`.
- With no `user_id`, the time is stored for the effective caller: the sudo
  target, ApiUser, or HumanUser.
- With a `user_id`, it is stored for that HumanUser. An unknown user is
  silently accepted.
- Retired and archived projects are accepted.
- `updated_at` is unchanged and no event is logged.

Faults with code 103:
- `invalid/missing integer entity 'project_id':\n{ruby}`
- `invalid integer entity 'user_id'`
- `unrecognized 'extra' key`
- A list as params gives `invalid/missing hash method argument:\n[]`.

Faults with code 104:
- An unknown or zero project gives `API ...() CRUD ERROR #: `.

### note_thread_read (RPC `note_thread_contents`) — implemented

Shape and order:
- Returns a bare array.
- The Note comes first. Replies and active `Note.attachments` follow, sorted
  by `created_at` ascending; on a tie, Replies come before Attachments, then
  by id.
- Note keys: `type`, `id`, the requested Note fields in order (unknown fields
  and multi-entity dotted fields are omitted), then the defaults `content`,
  `created_at`, and `created_by`.
- Reply keys are fixed: `type`, `id`, `content`, `user` (with an added
  `image`), and `created_at`.
- Attachment keys: the requested fields, then `created_by` and `created_at`.

Special cases:
- A draft Note gives `[null]`.
- A retired, unknown, or zero id gives `Not Found` (103).
- A negative id gives `Uncaught exception! Every request must contain a note_id` (no code).

Faults:
- `'note_id' missing:\n{ruby}` (103) for a missing, string, float, or null `note_id`.
- `entity_fields` as a list: `no implicit conversion of String into Integer`.
- A `Note` value that is a string: `no implicit conversion of Array into String`.
- A non-string item in a field list: `undefined method '[]' for nil`.
- These three are `Uncaught exception! ...` messages with no code.

### activity_stream_read (RPC `activity_stream`)

Response shape:
- `{"entity_type","entity_id","latest_update_id","earliest_update_id","updates":[...]}`.
- Each update has `id`, `update_type`, `meta` (the EventLogEntry meta),
  `created_at`, `read: false`, `primary_entity`, and `created_by`.
- `primary_entity` is `{type,id,name,status?}` plus `entity_fields[type]`.
  Unknown fields are null and dotted fields are allowed. `status` comes from
  `sg_status_list` and is omitted when the type has none.
- `created_by` is `{type,id,name,status,image:null}`. Its status is null for
  an ApiUser. `entity_fields` are not applied to it.
- Update ids come from a global sequence.

Which events create updates:
- `new_entity` becomes `create`, for types whose JS schema has
  `quick_searchable` true and a category that is not "restricted". That
  excludes Attachment, Tag, TimeLog, and others. Draft Notes create nothing.
- A Reply `new_entity` becomes `create_reply`. Its primary entity is the Note,
  and its meta gets an added `content`.
- A `sg_status_list` attribute change becomes `update`, but only for Shot,
  Asset, and Sequence, only when the change is not `in_create`, and only when
  the value really changed.
- Any `Playlist.versions` change becomes `update`. This includes `in_create`
  changes and reverse changes from `Version.playlists`, whose meta has
  `original_event_log_entry_id` and `actual_attribute_changed`.

Which streams an update appears in (fixed when the update is created):
- The primary entity's own stream and its project's.
- The entity linked by `Version.entity`, `Task.entity`, or `PublishedFile.entity`.
- Entities in `Note.note_links` and `Note.tasks`.
- The creator HumanUser's stream, for Version, Task, and PublishedFile
  creates. A HumanUser's own create goes into its own stream.
- Not added: `Shot.sg_sequence`.

Filtering:
- Updates whose primary entity is retired are hidden. They reappear when the
  entity is revived, and this follows retirement cascades.
- For each Note, only the newest create or create_reply is kept within the
  window. This de-duplication happens before the limit is applied.

Paging:
- The limit defaults to 25; null or 0 also mean 25. Strings and floats are
  accepted ("2", or 1.5 becoming 1).
- Without `min_id`: take ids below `max_id` (exclusive), newest first, up to
  the limit.
  - latest = min(max_id-1, global_max), where global_max includes hidden updates.
  - earliest = the last returned id if the page is full, else 0.
- With `min_id`: take ids above `min_id` ascending up to the limit, then
  return them newest first.
  - earliest = min_id+1.
  - latest = the highest returned id if the page is full, else global_max.

Faults:
- `min_id and max_id can not be both defined` (103).
- `Invalid parameter: id` (103) for a missing, null, or float id. A string id is OK.
- `Invalid parameter: type` (103) for a missing, unknown, lowercase, or null
  type, and for no params at all.
- An unknown record: `Uncaught exception! Entity does not exist or user does not have permission`.
- A negative limit: `Uncaught exception! Invalid parameter: page_size`.
- `Invalid parameter: max_id` / `min_id` (103). A negative `min_id` also
  gives the `min_id` fault.
- An `entity_fields` value that is a string: `Uncaught exception! undefined method '[]' for nil`.
- Params as a list: `Uncaught exception! no implicit conversion of String into Integer`.

Other:
- Extra keys are ignored.
- The streams of Reply, Attachment, and EventLogEntry records are empty.

### nav_expand

Parameters:
- `{path, seed_entity_field, entity_fields}`.
- `seed_entity_field` is the string "Type.field" (default `Version.entity`;
  extra parts are ignored). A bad value faults with
  `Invalid seed entity type field provided.` (107). A Hash value gives
  `Uncaught exception! undefined method 'split' for an instance of Hash`.
- `entity_fields` as a list gives
  `Uncaught exception! undefined method 'has_key?' for an instance of Array`.

Every node carries
`target_entities: {type: seedType, additional_filter_presets:[{preset_name:"NAV_ENTRIES", path:<node path, "" for root>, seed:{type,field}}]}`.

Root:
- These all give root: `/`, `""`, null, a missing path, no params, and any
  path ending in `/`.
- Keys: `{label:"root", ref:{kind:"root",value:null}, path:"/", target_entities, has_children:true, children}`.
- Children are projects that are not templates, archived, or retired,
  sorted by name in en_US collation. Each child has keys `label, ref,
  parent_path:"/", path, target_entities, has_children:true`.

Project node:
- Keys: `label, ref, parent_path, path, target_entities, has_children, children`.
- Children are categories, one per type in `Project.tracking_settings.navchains`
  order. The default navchains are Asset `__flat__`, Shot `Shot.sg_sequence`,
  Cut `Cut.entity`, and CutItem `CutItem.cut.entity`.
- Categories are filtered to the seed field's valid_types.
- Each category is `{label:"Assets", ref:{kind:"entity_type",value}, path:".../Asset", target_entities, has_children:true}`.
- A multi-entity seed such as `Note.note_links` gives no children, and
  expanding a category under it faults with
  `Entity type provided is not part of the tree: Asset`.

Category and group nodes:
- Keys: `label, ref, path, target_entities, has_children, parent_path, children`.
- `__flat__`: entity leaves `{label:code, ref:{kind:"entity",value:{type,id,+entity_fields}}, path:".../Asset/id/N", target_entities, has_children:false}`, sorted case-insensitively.
- A list field (`Asset.sg_asset_type`):
  - One node per valid value, in schema order: `{label, ref:{kind:"list",value}, path:".../Asset/sg_asset_type/Prop", has_children:true}`.
  - Then `{label:"Assets with no Type", ref value "__none__", path ".../sg_asset_type/__none__"}`.
  - An empty value group's only child is `{label:"No Vehicles", ref:{kind:"empty",value:null}, has_children:false}`.
  - The leaves of a list group use the path `.../sg_asset_type/Prop/id/N`.
- An entity field (`Shot.sg_sequence`):
  - Sequences sorted by name, each a node `.../Shot/sg_sequence/Sequence/ID`.
  - After **every** sequence comes `{label:"Shots with no Sequence", ref:{kind:"entity_type",value:"Shot"}, path:".../Sequence/__none__", has_children:true}`.
  - With no sequences, the only child is `No Shots`, an empty node.
  - Sequence and none-group children are leaves `.../Sequence/ID/id/N`, or `No Shots`.
- Empty node keys: `label, ref, has_children` (plus `parent_path` when the
  node itself was expanded). A missing or retired leaf id gives `No Assets`
  with `parent_path`.

Leaf node:
- Expanding a leaf path returns the leaf with `parent_path`.
- `entity_fields[type]` values go into `ref.value`. Unknown fields are null
  and dotted fields are allowed.

Faults (107):
- `Unexpected field name in path: id (expecting sg_sequence)`
- `... x (expecting id)`, which also applies when the chain is `__flat__`
  but the path says `sg_asset_type`.
- `Unexpected result looking for project: N: 0 found.` for an unknown,
  archived, template, or retired project.
- `Only 'Project' nav paths are currently supported: /Nope/1`
- `No project code in path: /Project`
- `Entity type provided is not part of the tree: Version`

### nav_search (both client variants)

Parameters and result:
- `{root_path, seed_entity_field, search_criteria:{search_string}|{entity}}`.
- Returns a bare list of `{label, incremental_path, path_label, ref:{id,type}, project_id}`.

Matching:
- A case-insensitive substring match on the labels of project, category, and
  entity nodes. Group nodes do not match.
- An empty string matches only categories, which have ref
  `{id:null,type:null}` and `path_label` "".
- Results are sorted by label in byte order.

Paths and labels:
- Root `/` includes template projects, but not archived ones.
- `path_label` joins ancestor labels with " > ". It includes the project
  name only when the root is `/`. A project's own `path_label` is "".
- Paths of shots in a sequence: `.../Shot/sg_sequence/Sequence/S/id/N`.
- Paths of orphan shots: `.../Shot/sg_sequence/__none__/id/N`, with the
  label "No Sequence".
- A list group label: "No Type" for `__none__`.
- With a flat chain: `.../Shot/id/N`.

Entity criteria:
- Returns that node, or `[]` if its type is not in the tree.
- A Project gives `{status:"failed",description:"undefined method '[]' for nil"}`.

Errors are returned as data, not faults:
- `{"status":"failed","description":"Unsupported or invalid root_path provided. Only paths with the format '/Project/<project_id>' are currently supported."}`
- `Unsupported search criteria provided: nothing.`
- `Exactly 1 search_criteria must be provided.`

### export_page

Parameters: `{format, page_id, layout_name}`. Checks, in order (all code 103):
1. `'format' missing:\n{ruby}`
2. `'page_id' missing` (also for null)
3. `invalid 'page_id'` (for a string, float, or 0)
4. The preference is not `yes`: `This functionality is currently not available`
5. `Trying to perform export for retired Page id=N` (an unknown or retired Page)
6. `Export for Page id=N not available` (no exportable layout matches)
7. `Invalid format: xls for page export, expected one of csv` (case-sensitive)

Also: params as a list give `invalid/missing hash method argument:\n[]`.

`POST /page/set_page_exportable` (session cookie):
- Form fields: `id`, `csv_spec` (JSON), `page_display_name`, `layout_name`,
  `layout_display_name`, `exportable`, and `csrf_token`.
- It does not validate the id or the spec.
- Responses are `text/html`: 201 `Page available for export` the first time,
  then 200 `Page exportable status updated`. GET gives 405
  `Method 'GET' is not allowed.`

How the export picks its layout:
- `layout_name` matches the **display** name. Null or missing means the
  `body` layout.
- `exportable=false` disables that layout.

CSV output:
- The result is `{"results": "﻿" + csv}`.
- Every cell is quoted, with `""` escaping and newlines kept. Each line ends
  with a trailing `,` and `\n`.
- Exceptions: a null duration or `est_in_mins` gives a bare empty cell, and
  an empty CSV spec column is unquoted.
- An `Id` column is added first unless `id` is one of the columns.

Headers:
- `column_display_names[col]`, otherwise the field's display name.
- Dotted headers look like `Sequence > Sequence Name` or `Link > Shot > Shot Code`.
- Unknown columns are dropped.
- A column dotted through a multi-entity field gives
  `Uncaught exception! undefined method 'display_column' for an instance of String`
  (no code).

Rows:
- Filtered by the spec's `filters` (web format: logical_operator, conditions,
  path, relation, values).
- Sorted by `sorts[].column`/`direction`; a `field_name` key is ignored. The
  default order is id ascending.
- Retired rows are excluded.

Values:
- Entity: the name. Multi-entity: `a, b`.
- Checkbox: `x` or a single space.
- Datetime: `YYYY/MM/DD hh:mm:ss AM/PM` in UTC. Date: `YYYY-MM-DD`.
- Duration and `est_in_mins`: days as a float at 8 hours per day (`1.25`, `0.0625`, `2.5`, `0.0`).
- Color as stored (`255,0,0` or `pipeline_step`). List and status values as is.
- URL: the link name. Image: "".

## Real-server leftovers (allowed by the user)

These are still on the real server:
- Probe projects and users.
- ApiUser 195.
- The site preference `enable_export_csv_api` is now `yes`.
