# Compatibility

`fake-sg` aims to match the
server behavior expected by the Python [`shotgun_api3`](https://developers.shotgridsoftware.com/python-api/reference.html)
client.

If your code calls an unsupported method, field, or filter, `fake-sg` returns an
error (`501 Not Implemented` or an API fault) instead of silently pretending it
worked.

## Quick reference: `shotgun_api3` methods

### Reading and searching

| Method | Status | Notes |
| --- | --- | --- |
| `find`, `find_one` | Partial | Core queries, sorting, pagination, retired/archived flags, and most field types work. See [Finding and filtering records](#finding-and-filtering-records). |
| `summarize` | Not supported | Returns `501`. |
| `text_search` | Not supported | Returns `501`. |
| `note_thread_read` | Not supported | Returns `501`. |
| `activity_stream_read` | Not supported | Returns `501`. |

### Creating, updating, and deleting

| Method | Status | Notes |
| --- | --- | --- |
| `create`, `update` | Partial | Most common fields, links, defaults, and validations work. See [Creating, updating, and deleting records](#creating-updating-and-deleting-records). |
| `delete`, `revive` | Supported | Soft-deletes and restores records, matching Shotgun's cascades, non-retireable errors, unique-field checks, and Connection rules. See [Deleting and reviving records](#deleting-and-reviving-records). |
| `batch` | Partial | Runs supported `create`, `update`, and `delete` operations together in one atomic transaction. |

### Files, URLs, and thumbnails

| Method | Status | Notes |
| --- | --- | --- |
| `upload` | Partial | Direct uploads up to 64 MiB are stored in SQLite. Cloud/multipart uploads are not supported. |
| `download_attachment`, `get_attachment_download_url` | Partial | Works for files uploaded to `fake-sg` while the Attachment is active. Cloned sites do not include existing file bytes. |
| `upload_thumbnail`, `upload_filmstrip_thumbnail` | Partial | Direct uploads up to 64 MiB work. Static thumbnails are resized to 232px-wide JPEGs. |
| `share_thumbnail` | Partial | Works for images stored in `fake-sg`; cannot share cloned filmstrips without stored bytes. |

### Connection and login

| Method | Status | Notes |
| --- | --- | --- |
| `info` | Partial | Returns basic server info (`version: [7, 3, 0]`) needed by `shotgun_api3`. |
| `get_session_token` | Partial | Issues a local placeholder token that tracks the caller's claimed name, without real authentication. |
| `authenticate_human_user` | Partial | **Does not check passwords.** Returns any active `HumanUser` matching the login as long as a non-empty password is passed. |
| `connect`, `close`, `set_session_uuid`, `add_user_agent`, `reset_user_agent` | Supported | Client-side helpers in `shotgun_api3`; work without extra server support. |

### Schema, schedules, and other APIs

| Method | Status | Notes |
| --- | --- | --- |
| `schema_read`, `schema_entity_read`, `schema_field_read`, `entity_types`, `schema` | Not supported | Returns `501`. |
| `schema_field_create`, `schema_field_update`, `schema_field_delete` | Not supported | Returns `501`. |
| `work_schedule_read`, `work_schedule_update` | Supported | Reads studio, project, user, and combined work schedules and updates studio, project, or user dates with `due_date` or `duration` recalculation. Project/user queries and updates require a full-data clone; see [Task scheduling and workday calendars](#task-scheduling-and-workday-calendars). |
| `preferences_read` | Not supported | Returns `501`. |
| `follow`, `unfollow`, `followers`, `following` | Not supported | Returns `501`. |
| `nav_expand`, `nav_search_entity`, `nav_search_string` | Not supported | Returns `501`. |
| `export_page`, `update_project_last_accessed`, `user_subscriptions_read`, `user_subscriptions_create` | Not supported | Returns `501`. |

---

## Finding and filtering records

### What works

- **Query options:** `fields`, `order`, `limit`, `page`, `retired_only`, and `include_archived_projects`.
- **Supported field types (reading and filtering):** `id`, `text`, `list`, `status_list`, `checkbox`, `number`, `float`, `currency`, `duration`, `percent`, integer `timecode`, `date`, `date_time`, `image` (presence filters like `is` / `is_not` `None`), single-entity links, and multi-entity links (including tags and addressing fields like `addressings_to`).
- **Additional readable-only fields:** `color`, `entity_type`, `url`, and specific serialized fields (`Project.tracking_settings`, `SavedFilter.filters`, `Task.splits`, `Task.split_durations`).
- **Following linked fields (dotted paths):**
  - Returning dotted fields works across single-entity links (for example, `entity.Shot.project.Project.code`).
  - Filtering on dotted fields works across single-entity links and one multi-entity hop.
- **Reverse and two-way links:** Unambiguous reverse lookups of single-entity links work, as do two-way (symmetric) multi-entity links. *(Symmetric links have not yet been verified against a real site that has one.)*
- **Date and datetime filters:** Relative and calendar day, week, month, and year filters run in UTC. Calendar weeks run Sunday through Saturday, and nonzero offsets include that many consecutive previous or next weeks.

### Limitations

- `additional_filter_presets` is not supported and returns an error.
- Case-insensitive text filtering only handles ASCII letters (`A–Z` / `a–z`).
- Filtering is not supported on `url`, `color`, `entity_type`, `serializable`, `uuid`, `password`, `jsonb`, `footage`, `calculated`, `summary`, or `pivot_column` fields.
- Reading is not supported on `uuid`, `password`, `jsonb`, `footage`, `calculated`, `summary`, `pivot_column`, or `serializable` fields other than the four listed above.
- Relative date ranges over 1,000 years (or the equivalent in smaller units) and week offsets over 52,000 return an error. Month and year arithmetic uses SQLite's floor behavior at month ends, which has not been verified against a real server yet.

---

## Creating, updating, and deleting records

### General behavior

- **Fields and timestamps:** Basic scalar fields, single-entity links, and multi-entity links (`set`, `add`, `remove`) are supported; unsupported fields return an error. `created_at` and `updated_at` are maintained automatically when present in the schema.
- **Batching:** `batch()` runs all supported `create`, `update`, and `delete` operations in one atomic transaction—if any step fails, the whole batch is rolled back.
- **IDs:** Record and Connection IDs are never reused after a deletion or a rolled-back write.

### How field values are validated and normalized

- **Text, lists, and statuses:** Text writes trim leading/trailing ASCII whitespace and store blank text as `None`. Blank list and status values clear the field; non-blank values are not trimmed.
- **Numbers and money:** Integer fields enforce signed 32-bit bounds (fractional durations are truncated before checking). `float` and `currency` values round to 6 and 2 decimal places respectively (half away from zero), and decimal fields enforce Shotgun's storage bounds.
- **Datetimes:** Timestamps normalize to second precision with UTC offsets.
- **Links and reverse links:** Updating a multi-entity field (`set`, `add`, `remove`) preserves unchanged Connection rows, including symmetric links. Unambiguous single-entity reverse links can be updated. `Task.entity`, `Version.entity`, and `Note.note_links` accept existing entity types even if they are outside the schema's `valid_types`.
- **Colors, entity types, and JSON fields:** `Task` colors follow Shotgun's separate color rules from `Project`, `Department`, and `Step`. Entity-type fields validate against schema entity names (though error messages omit Shotgun's ordered list of valid types). `Project.tracking_settings` accepts JSON objects; `SavedFilter.filters` accepts JSON objects and arrays.

### Entity defaults and special rules

- **Required projects and auto-generated names:** Common project-scoped types (`Asset`, `Shot`, `Version`, `Task`, `Sequence`, `Episode`, `Playlist`, `Level`, `Cut`, `CutItem`, `PublishedFile`, `Composition`, `Performer`, `Mocap*`, `Routine`, `FilesystemLocation`) require a `project` and generate a Shotgun-style default code/name when omitted. `Note` and `TimeLog` also require a `project`. `Project`, `Group`, `Tag`, `TaskTemplate`, `Contract`, and `PipelineConfiguration` also generate default names/codes and keep their display names in sync.
- **Other defaults:**
  - Checkboxes without a schema default start as `False`.
  - `Task.color` defaults to `pipeline_step`; empty `Task.content` displays as `-`.
  - A `Note` without a `subject` uses an empty display name.
  - `Department` requires a `name`, generates `code` when omitted, and syncs its display name with `name`.
  - `HumanUser` `name`, `firstname`, and `lastname` stay in sync with Shotgun-style defaults, replacing unsupported characters with hyphens.
  - `TimeLog` defaults its date to today (UTC) and its `user` to the matched human caller when omitted.
- **Unique names:** Active `Tag` names must be unique (Unicode case-insensitive), and active `Project` names must be unique (case-sensitive). Retired names can be reused, but conflicting retired Tags or Projects cannot be revived.
- **Bookings:** New `Booking` records require ordered start/end dates and either a `project` or a `vacation` flag (not both). Existing dates cannot be cleared and adjust the opposite date if the range reverses.
- **Contracts:** `Contract` writes enforce date order and prevent overlapping contracts for the same user; reviving a Contract requires an active linked user.

### Deleting and reviving records

- **Soft deletes:** `delete()` retires records without erasing data, and `revive()` restores them. Single-entity references to retired records read and filter as `None`, and retired links stay hidden until revived.
- **Non-retireable entities:** `PageHit` and `PageSetting` reject `delete()` (`Entity type ... doesn't respond to retirement`) and return `False` on `revive()`. `EventLogEntry` rejects both `delete()` and `revive()` with `CRUD ERROR #4`. Missing IDs return `CRUD ERROR #3` first.
- **Unique checks on `revive()`:** Conflicting retired `Tag` (`name`, case-insensitive), `Project` (`name`, case-sensitive), `HumanUser` (`login`, case-insensitive), and `PublishedFileType` (`code`, case-sensitive) records cannot be revived while an active record uses the same value.
- **Automatic cascades when deleting:**
  - Retiring `Asset`, `Shot`, `Sequence`, `Episode`, `Level`, `PublishedFile`, `Performer`, `Routine`, `Contract`, `FilesystemLocation`, `PipelineConfiguration`, or `Mocap*` entities also retires linked `Task` and `Version` records.
  - Retiring `Playlist`, `Composition`, `Cut`, `CutItem`, `Group`, `HumanUser`, `Department`, `Tag`, `Version`, `Booking`, `TimeLog`, or `Attachment` retires linked `Task` records (but not `Version` records).
  - Retiring a `Task` retires linked `TaskDependency` records on both sides (`task` and `dependent_task`); retiring a `TaskTemplate` retires `Task` records linked via `task_template`.
  - Retiring the types above (including `TaskTemplate`) also retires `Note` records left with no remaining active links (a retired `Task` link still prevents this cascade).
  - Retiring a `Note` retires its `Reply` records. Deleting an active `Reply` whose parent entity is missing or retired returns an error; reviving it is allowed.
  - Retiring a `HumanUser` retires their active `Contract` records and recalculates assigned `Task` schedules.
  - Retiring a `Project` retires its project-owned records (including `Page` records).
  - Retiring an entity retires its active Connection records (except `CutVersionConnection`, `ApiUserProjectConnection`, and `PublishedFileDependency`, matching Shotgun).
- **Restoring cascades on `revive()`:**
  - `revive()` restores records that `fake-sg` automatically retired, not records retired independently. (Shotgun's API does not expose automatic-retirement causes for records that were already retired before cloning.)
  - Exception: reviving a `Project` also restores project-owned records retired in the same second as the Project, including independently retired ones (matching Shotgun).
- **Connection records:** Direct Connection records can be deleted and replaced. Reviving a retired duplicate on a unique-indexed Connection (including `TaskDependency`) returns Shotgun's `CRUD ERROR #10` with the matching `sgcu_*` index name; Connection types without a unique index (`AssetEpisodeConnection`, `AssetLevelConnection`, `ProjectTaskTemplateConnection`, `PipelineConfigurationUserConnection`, `PublishedFileDependency`, `ApiUserProjectConnection`) allow duplicates on both `create()` and `revive()`.

---

## Files, URLs, and thumbnails

- **File uploads and downloads:** Standard `upload()` saves files directly in SQLite (up to 64 MiB per request) and serves them through `download_attachment()` while the Attachment is active. Cloning a site does **not** download existing Attachment files.
- **Cloud uploads:** Not supported (`501 Not Implemented`).
- **URL fields:** Web URLs and local file paths can be read, set, and cleared; writes create linked `Attachment` records. Local paths are resolved using your cloned `LocalStorage` roots, with common MIME types inferred from file extensions.
- **Thumbnails and filmstrips:** Direct uploads are validated and stored in SQLite. Static thumbnails are converted to 232px-wide JPEGs (preserving aspect ratio); filmstrips keep the uploaded image. Exact pixel values may differ slightly from Shotgun's image processing.
- **Sharing and clearing thumbnails:** `share_thumbnail()` works for images stored in `fake-sg`, but cloned filmstrips without stored bytes cannot be shared. Clearing `image` also clears `filmstrip_image`. Cloned image URLs may still point to the original Shotgun site.

---

## Task scheduling and workday calendars

- **Work schedule API (`work_schedule_read`, `work_schedule_update`):** `work_schedule_read` evaluates effective working days, descriptions, and reasons (`STUDIO_WORK_WEEK`, `STUDIO_EXCEPTION`, `PROJECT_WORK_WEEK`, `PROJECT_EXCEPTION`, `USER_WORK_WEEK`, `USER_EXCEPTION`, or `0` for higher-precedence / combined rules) using Shotgun's exact precedence, scope, and `start_date`/`end_date` tie-breaking order. Studio-wide `work_schedule_read` works on any clone; project/user `work_schedule_read` and all `work_schedule_update` calls require a full-data clone (`--all-data` / `all_data=True`). `work_schedule_update` replaces existing precedence-1 exceptions on that date, creates the new `WorkDayRule` (with synced `cached_display_name`), and recalculates affected tasks using `recalculate_field="due_date"` (default) or `"duration"` (including split merging and segment dropping).
- **Automatic schedule calculations:** When you create or update `Task` records, `fake-sg` calculates dates and durations using the cloned site-wide workday calendar, workday length, and project/user `WorkDayRule` exceptions (including combined project-user, recurring, and date-bounded rules, with `start_date`/`end_date` tie-breaking). A day counts as working if any assigned user can work. **Requires a full-data clone** (`--all-data` / `all_data=True`).
- **Workday rule changes:** Creating, deleting, or reviving `WorkDayRule` records automatically reschedules affected `Task` records, including splits, and keeps `WorkDayRule.cached_display_name` in sync with `description` (defaulting to `"Work Day Rule"`). *(Edge case: single-day and recurring precedence-1 site exceptions are checked against the source calendar—including descriptions for single-day exceptions—during cloning; rules whose retired owners read as `None` can still affect site-wide precedence when the source calendar does not disambiguate them.)*
- **Splits and milestones:** Explicit `splits` can be set, cleared (optionally updating dates/duration at the same time), moved by start date, resized by duration, or extended/shortened by due date. Non-null split payloads take priority over simultaneous schedule changes, except on existing milestones (which ignore them). Milestones keep start/due dates in sync, keep duration at `0`, and clear existing splits.

---

## Authentication, sessions, and user attribution

- **No real authentication:** Passwords, API keys, and tokens are **not verified**. Any credentials let `shotgun_api3` connect.
- **Sessions:** `get_session_token()` returns a server-local placeholder token that remembers the caller's claimed identity, not proof of identity.
- **Author fields (`created_by`, `updated_by`, `Version.user`, `TimeLog.user`):** `fake-sg` matches the caller's `login` (ASCII case-insensitive) or `script_name` (case-sensitive) against active cloned `HumanUser` or `ApiUser` records. Unknown callers leave author fields unset or unchanged; ambiguous names return an error. `Version.user` defaults to the matched caller.

---

## Server basics

- **Running the server:** Runs as a standalone CLI binary or a Python package (`fake_sg.start_server`). Both load and validate the cloned SQLite schema on startup.
- **HTTP routes:** `GET /` returns `200 OK` (`Server running`). JSON-RPC requests use `POST /api3/json` (and also work under a base URL path prefix such as `/site/api3/json`). Unimplemented Shotgun routes return `501 Not Implemented`.
