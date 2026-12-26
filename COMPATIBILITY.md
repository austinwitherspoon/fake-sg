# Compatibility

`fake-sg` aims to match the
server behavior expected by the Python [`shotgun_api3`](https://developers.shotgridsoftware.com/python-api/reference.html)
client.

If your code calls an unsupported method, field, or filter, `fake-sg` returns an
error (`501 Not Implemented` or an API fault) instead of silently pretending it
worked.

**Supported** means `fake-sg` behaves like a real Shotgun server, including its
fault text. **Partial** means the method works, with the differences listed in
the notes and in the linked section. Requirements of the cloned database are
listed separately; they are not behavior differences.

## Quick reference: `shotgun_api3` methods

### Reading and searching

| Method | Status | Differences from Shotgun |
| --- | --- | --- |
| `find`, `find_one` | Supported | Supports all known field types and their Shotgun filter variants, dotted paths, sorting, pagination, and fault text. Cloned read permissions are enforced; see [Finding and filtering records](#finding-and-filtering-records). |
| `summarize` | Supported | Supports all summary types (`record_count`, `count`, `sum`, `minimum`, `maximum`, `average`, `earliest`, `latest`, `checked`, `unchecked`, `status_list`, `status_percentage`, `status_percentage_as_float`, `percentage`), nested grouping, multi-entity and dotted-field grouping/summaries, archived-project toggle, permissions, and Shotgun fault text. |
| `text_search` | Supported | Searches display names and linked entity names (and `HumanUser` logins, and Page project or `Global` context plus folder, for `reports`, `project`, and `global_report` Pages only), applies per-entity filters, `project_ids`, archived-project exclusion, retired/draft filtering, ranking, `limit`, HTML term escaping, permissions, and Shotgun fault text. |
| `note_thread_read` | Supported | Reads Notes, Replies, and active attachments with the observed ordering and defaults. |
| `activity_stream_read` | Supported | Records activity from eligible EventLogEntry writes and supports entity/project/user streams and paging. |

### Creating, updating, and deleting

| Method | Status | Differences from Shotgun |
| --- | --- | --- |
| `create`, `update` | Partial | Create, update-field, value-specific, and conditional update permissions are enforced. Some field types can't be written. By default `create` may set an unused `id` (any record of the type, active or retired, blocks it) so tests can choose stable IDs; the reference server rejects `id` as read only, which `create_with_ids=False` / `--no-create-with-ids` restores. See [Creating, updating, and deleting records](#creating-updating-and-deleting-records). |
| `delete`, `revive` | Partial | Retirement and conditional retirement permissions are enforced. `revive()` restores Project-owned records retired before cloning, but not other cascades. See [Deleting and reviving](#deleting-and-reviving). |
| `batch` | Partial | Batching itself matches Shotgun: requests run in order in one transaction, any fault rolls back the whole batch, and faults use Shotgun's text. Each request has the same differences as a standalone `create`, `update`, or `delete`. |

### Files, URLs, and thumbnails

| Method | Status | Differences from Shotgun |
| --- | --- | --- |
| `upload` | Partial | Files go directly to `fake-sg`; S3 and cloud multipart upload are not supported. SQLite storage has a 64 MiB per-file limit; directory storage is unlimited. |
| `download_attachment`, `get_attachment_download_url` | Partial | Files uploaded to `fake-sg` and files downloaded during cloning can be served. Clones without `download_files` keep no file bytes. |
| `upload_thumbnail`, `upload_filmstrip_thumbnail` | Partial | SQLite storage has a 64 MiB per-file limit; directory storage is unlimited. Captured synthetic fixtures match source JPEG bytes except for an EXIF-oriented JPEG, whose decoded pixels match exactly. Undecodable accepted image formats get an ID but serve `404 File not found`. |
| `share_thumbnail` | Partial | Cloned filmstrips can be shared when clone-time file downloads are enabled; otherwise no filmstrip bytes are available. |

### Connection and login

| Method | Status | Differences from Shotgun |
| --- | --- | --- |
| `info` | Supported | Returns the source's keys in its order. Values describe `fake-sg`: version `8.91.0` (the oldest that `shotgun_api3` 3.11 accepts for its custom entity methods; the reference reports `8.87.0`), no S3 uploads, no browser, unified, or app-session-launcher login flows, the `default` authentication method, no analytics site, and the cloned `api_max_entities_per_page`. |
| `get_session_token` | Supported | Issues a real session (`session_id`, `user_type`, `user_id`). Tokens are checked on later requests and expire; see [Authentication](#authentication-sessions-and-user-attribution). |
| `get_auth_cookie_handler` | Supported | Client-side helper used for authenticated downloads that wraps `get_session_token()` in a `urllib` `_session_id` cookie handler. Because `shotgun_api3` scopes that cookie to the host and port and `urllib` omits it on explicit-port URLs, `fake-sg` serves `/file_serve/attachment/{id}` without the cookie (skipping Attachment permission checks unless `_session_id` is sent explicitly), while web pages still require `_session_id`; see [Download identity](#files-urls-and-thumbnails). |
| `authenticate_human_user` | Supported | Checks the password when the server is started with authentication. Otherwise any password is accepted, as described below. |
| `connect`, `close`, `set_session_uuid`, `add_user_agent`, `reset_user_agent` | Supported | These run inside the `shotgun_api3` client and need no server support. |

### Schema, schedules, and other APIs

| Method | Status | Differences from Shotgun |
| --- | --- | --- |
| `schema_read`, `schema_entity_read`, `schema_field_read` | Supported | Returns cloned and dynamically modified entity and field schemas, including per-project field visibility overrides, `use_<entity>s` / `display_name_<entity>` site preferences, and each field's `editable` value for the caller's permission role. |
| `entity_types`, `schema` | Supported | Deprecated in `shotgun_api3`, which raises `ShotgunError` locally without calling the server. |
| `schema_field_create`, `schema_field_update`, `schema_field_delete` | Supported | Updates both SQLite tables/columns and schema metadata atomically, including custom `entity` reverse fields, `multi_entity` Connection tables, retired-field name tombstones, and per-project `visible` overrides. With cloned permissions, the caller's role needs `create_entity`, the generic `update_field`, or `retire_entity` on `DisplayColumn`, as observed. |
| `work_schedule_read`, `work_schedule_update` | Supported | With cloned permissions, updates need `create_entity` on `WorkDayRule`, even for days that already have a rule. See [Task scheduling and workday calendars](#task-scheduling-and-workday-calendars). |
| `preferences_read` | Supported | Returns API-visible and hidden whitelisted site preferences matching Shotgun's whitelists and yes/no boolean coercion. |
| `follow`, `unfollow`, `followers`, `following` | Supported | Matches Shotgun's response shapes, ordering, filters, faults, retirement/revival visibility, and auto-follow side effects for Task assignees, Notes, and Replies. With cloned permissions, `follow()` refuses records the follower (not the caller) can't see, as observed. Data clones do not copy follow relationships from the source; follow relationships are maintained locally by `fake-sg`. |
| `user_subscriptions_read`, `user_subscriptions_create` | Reference fault by default | The reference server (self-hosted, without subscription management) answers both with `API <method>(): Not Found` (error code 100) for any valid credential and any parameters, so `shotgun_api3` raises `Fault`; `fake-sg` does the same. Other site configurations, such as Autodesk-hosted sites, have not been observed. The opt-in `user_subscriptions=True` / `--user-subscriptions` mode instead stores subscriptions in SQLite with the shapes reported for Shotgun 8.91 ([python-api#463](https://github.com/shotgunsoftware/python-api/issues/463)): `create` takes and `read` returns a hash from user ID to subscription, and the documented `{"users": [...]}` list faults with `Uncaught exception! Invalid humanUserId users`. Per-user error text is `fake-sg`'s own. |
| `custom_entity_read`, `custom_entity_enable`, `custom_entity_configure`, `custom_entity_disable` | Unverified | New in `shotgun_api3` 3.11 and Shotgun 8.91, newer than the reference server. They follow the client's documentation and change the same preferences as the web preferences page. Fault text is `fake-sg`'s own, descriptions are always available, and the detail page, search, and menu switches are only stored. |
| `schema_permission_group_read`, `schema_permission_entity_read`, `schema_permission_field_read` | Unverified | Also new in 3.11. They describe the stored permission rules; callers without `set_permissions` see only their own group. Fault text is `fake-sg`'s own. |
| `nav_expand`, `nav_search_entity`, `nav_search_string` | Supported | Expands cloned project navigation chains and supports entity and substring searches. |
| `export_page` | Supported | Exports configured Page layouts as CSV when `enable_export_csv_api` is `yes`; see [Page export layouts](UNOFFICIAL_APIS.md#page-export-layouts). |
| `update_project_last_accessed` | Supported | Stores access times for the effective caller or requested HumanUser without changing the Project record. |

### REST API

REST is served on the same port under `/api/v1.1`; requests other than token
grants use a bearer access token. The implemented route groups are:

| Route | Status | Differences from Shotgun |
| --- | --- | --- |
| `GET /`, `POST /auth/access_token` | Supported | Info values describe fake-sg; JWT keys and refresh-token state are stored in the database. |
| `GET /entity/{entity}`, `POST /entity/{entity}/_search` | Supported | Uses the shared read engine; REST query values follow REST coercion and response-envelope rules. |
| `POST /entity/{entity}`, `PUT`/`DELETE /entity/{entity}/{id}`, `POST ...?revive=true`, `POST /entity/_batch` | Supported | Uses the shared write engine and transaction behavior; unsupported field types retain their API faults. |
| `GET /entity/{entity}/{id}`, `GET .../relationships/{field}`, `GET .../{field}?alt=...` | Supported | Image and attachment downloads require bytes stored by fake-sg or downloaded during cloning. |
| `POST /entity/{entity}/_summarize`, `POST /entity/_text_search` | Supported | Uses the shared summarize and text-search engines with REST envelopes. |
| `GET /schema`, `GET /schema/{entity}`, `GET /schema/{entity}/fields[/{field}]`, schema field `POST`/`PUT`/`DELETE` and revive | Supported | Uses the shared schema operations; a field revive has no JSON-RPC equivalent. |
| `GET`/`PUT`/`POST .../_upload`, thumbnail and filmstrip uploads | Partial | SQLite uploads have a 64 MiB limit; directory storage is unlimited. S3 multipart is not supported. |
| `POST /transcode/attachment_metadata/{id}` | Supported | A successful update returns the reference single-space response body. |
| `POST /entity/human_users/{id}/follow`, `PUT /entity/{entity}/{id}/unfollow` | Supported | Uses the shared follow engine and returns `204`. |
| `GET /entity/{entity}/{id}/followers`, `GET /entity/human_users/{id}/following` | Supported | Follower links use CamelCase types; filters include entity type and project. |
| `GET /entity/{entity}/{id}/activity_stream`, `GET /entity/notes/{id}/thread_contents` | Supported | Uses the shared activity and Note-thread engines, including `entity_fields[...]`. |
| `POST /hierarchy/_expand`, `POST /hierarchy/_search` | Supported | Uses the shared navigation engine; code 107 faults use REST's `source: null` shape. |
| `PUT /entity/projects/{id}/_update_last_accessed` | Supported | Uses the shared project-access operation. |
| `GET /preferences`, `PUT /preferences/update` | Supported | Preference updates return the reference code 111 fault. |
| `GET`, `PUT /schedule/work_day_rules` | Supported | Uses the shared schedule engine and returns date-range self links. |
| `GET /license_info` | Supported | Returns the reference 401/code 110 response on non-Identity sites. |
| `GET /schema/permission_groups[/{code}/entity_types/{entity}[/fields]]` | Unverified | Follows the 3.11 documentation, like the JSON-RPC methods. |
| `/webhook/hooks[...]`, `/webhook/deliveries[...]` | Unverified | Webhooks work, while the reference server answers `Feature not yet available.` after checking parameters. See [Webhooks](#webhooks). |
| `/subscription_seat/user_subscriptions` | Supported | Returns the reference 404 by default; `user_subscriptions=True` enables the local store, with the same user ID hashes as JSON-RPC. |
| `GET /exports/page/{id}[/{layout}].csv` | Supported | Exports configured Page layouts; a retired Page returns the reference 422 `text/csv` fault. |
| `GET /spec.json`, `GET /spec.yaml` | Partial | Cloning stores available documents and serves them with server URLs rewritten to the request origin; an absent document returns 404. |
| Other paths and methods | Unsupported | Return the generic REST not-found response. |

As noted in [REST API plan §2.10](REST_API_PLAN.md#210-differences-that-are-fine-to-keep),
REST URLs are derived from the request origin rather than the configured
reference host. Random identifiers and signatures need only have the correct
shape.

REST `url_template` handling differs from JSON-RPC as on Shotgun: `_batch`
rejects a write to a read-only field such as a `url_template` before running
any request (code 104, `Invalid field: field [Asset.F] is read-only.`),
`_summarize` silently skips `url_template` summaries, and grouping on one
fails with code 103. Shotgun's REST create also fails with `insufficient
permissions` when it sets a footage field that a `url_template` on the same
entity references; fake-sg does not reproduce that.

REST `greater_than` and `less_than` filters on numeric fields (number, `id`,
float, currency, duration, percent, timecode, and footage, including dotted
paths) reject strings that aren't plain decimals (optional whitespace and `-`,
digits, at most one `.`) with `'greater_than' 'relation' expects a numeric
value for 'footage' data type`, before converting them. JSON-RPC accepts such
strings, so footage text like `10-00` compares by Ruby's `to_i` there.

REST `POST /entity/{entity}` creates refuse strings (even empty ones) for
JSONB fields such as `Note.meta`, listing the serializable classes, in the
same field order as other class faults. JSON-RPC creates and REST `_batch`
creates store such strings as JSON strings.

Single REST creates and updates take plain decimal strings for numbers and
`"true"` or `"false"` for checkboxes, and refuse other strings. REST `_batch`
converts like Ruby instead: a number keeps its leading digits (`"1e3"` is 1),
and a checkbox is true for `1`, `"1"`, `"t"`, `"T"`, `"true"`, `"TRUE"`, `"on"`,
and `"ON"`, and false for anything else. An empty string for a checkbox is
refused, but with different wording than Shotgun's. A batch that sets a Task's
`milestone` with one of those spellings instead of `true` only sets the flag; the
Task keeps its dates, duration, and splits until it gets a new date. A REST update may wrap the links
of a multi-entity field as `{"multi_entity_update_mode": ..., "value": [...]}`.

### Notes, activity, navigation, and exports

The note-thread, activity, navigation, and export methods are replay-tested
against sanitized responses captured from Shotgun. Activity updates are created
from eligible EventLogEntry writes and linked to their primary, project, and
related entity streams. Page exports use the configured layout's fields,
filters, and ordering, including the stored `Task.time_logs_sum` total. The session-protected `/page/set_page_exportable` endpoint and
the `enable_export_csv_api` preference are documented in
[UNOFFICIAL_APIS.md](UNOFFICIAL_APIS.md#page-export-layouts).

---

## Finding and filtering records

### Matches Shotgun

Query options (`fields`, `order`, `limit`, `page`, `retired_only`,
`include_archived_projects`, and the `LATEST` / `CUT_SHOT_VERSIONS` filter
presets), result layout, and filtering match Shotgun for these field types:
`id`, `text`, `list`, `status_list`, `checkbox`, `number`, `float`, `currency`,
`duration`, `percent`, `timecode`, `footage`, `date`, `date_time`, `entity_type`,
`jsonb`, `image`, `color`, `uuid`, single-entity, and multi-entity (including tags,
addressings, and reverse links). `url`, `password` (returned as `"*******"`),
`system_task_type`, all `serializable` fields, and computed
`summary`, `pivot_column`, `calculated`, and `url_template` fields can be returned (including
across single-entity dotted paths). Computed fields remain metadata-only in
cloned databases and are evaluated dynamically on read. Filters on `url`,
`serializable`, `password`, `calculated`, `summary`, and `url_template` fields,
including dotted paths, return Shotgun's `cannot be used in a filter` fault.

A `url_template` field fills the template stored in its JavaScript-schema
metadata (`url_template_template`) from the record. Each `{field}` token is
replaced in one pass with the field's value printed as PostgreSQL prints the
column (floats with six decimals, currency with two, checkboxes as `t`/`f`,
date-times as `YYYY-MM-DD HH:MM:SS`, footage as frames, JSONB in PostgreSQL's
text form, and calculated fields as their value) and HTML-escaped; nulls print
empty. `{{code}}` prints `{value}`, and text that isn't a `{name}` token of
letters, digits, `_`, and `.` stays literal. A token naming a link, image,
summary, password, another `url_template`, a dotted path, or an unknown field
makes the whole value `None`. `url_template` fields are read-only on writes,
ignored by sorts, rejected by `summarize` summaries, and rejected for grouping
with Shotgun's `grouping is not allowed` fault (as are other fields the
JavaScript schema marks `no_grouping`). `schema_field_create` refuses the type
as Shotgun does; the web app creates it through
[`configure_dc`](UNOFFICIAL_APIS.md#post-background_jobconfigure_dc-observed-not-implemented).
`shotgun_api3` turns `&lt;` back into `<` in returned strings; REST returns
`&lt;`.

Dotted paths (such as `entity.Shot.sg_sequence.Sequence.code`) match Shotgun:

- Paths can end at any field above, including single-entity and multi-entity
  fields, and filters accept every relation those fields accept.
- Filters can go through any number of single-entity and multi-entity links in
  any order. Through a multi-entity link, a filter matches when any linked
  record matches. Negative relations match when no linked record matches the
  positive relation, so records without links match them.
- An empty link, a link to another entity type, or a link to a retired record
  reads as empty. A filter hop to a type a polymorphic or custom `sg_*` link
  doesn't allow never matches. Through a multi-entity link or a strict
  single-entity link (see below), such a hop fails with `CRUD ERROR #10`.
- Returned fields through a multi-entity link, or with a missing or misspelled
  part, are left out of the result. Returned link fields read as `None`
  when the path doesn't reach a record.
- Unknown types and fields, incomplete paths, and faults for unsupported
  relations and values use Shotgun's text.

Request and filter validation follow Shotgun's order and fault text: request
parameters, then each condition's shape, path, filterable type, relation, value
count, and value types and formats. Problems Shotgun only finds while running
SQL (such as a `None` inside an `in` list or a malformed UUID) return its
generic `CRUD ERROR #10` after the other checks pass.

`in` and `not_in` filters on strict link fields follow Shotgun's rules. Strict
fields are single-type entity fields other than custom `sg_*` fields (and
`Step.department`, `HumanUser.custom_home_page`, and `Composition.content`),
and single-type multi-entity fields stored through Connection entities. On
these fields, a filter that references an existing, active entity of another
type fails with `CRUD ERROR #10`. On the multi-entity ones, when none of the
referenced entities exist (retired ones count as missing), `in` matches records
without links and `not_in` matches records with links. `Task.sibling_tasks`
rejects `in`, `not_in`, and `None` filters with `CRUD ERROR #10`.

Sorting ignores unknown fields, `summary` and `url_template` fields, and paths that don't resolve
to an allowed type, puts nulls last in both directions, breaks ties by
ascending ID, sorts text fields using Shotgun's case-insensitive `en_US.UTF-8`
collation (folding case so case-only variants tie, shifting punctuation, and
ordering accents and `$` like PostgreSQL), sorts entity fields by the linked
record's display name, sorts multi-entity fields by the minimum (ascending) or
maximum (descending) active linked display name, and follows dotted
single-entity paths. A sort path through a multi-entity hop fails with
`CRUD ERROR #10`, like Shotgun.

### Differences

- **Site permission rules:** Cloning attempts to copy the human and script
  permission catalogs. If successful, reads resolve the claimed caller against
  copied `HumanUser` or `ApiUser` records and apply entity and field visibility
  and supported conditional rules, including to linked results. Denied fields
  are omitted from results and ignored in filters and sorting, including when
  an intermediate field in a dotted path is denied. Invalid filters are
  validated before permissions; deferred SQL faults are skipped for hidden
  filters and follow entity visibility checks. A missing caller or role
  is a fault. The most specific rule applies (entity over wildcard, field over
  entity, value over field); between equally specific rules, such as a role
  with both an allow and a deny for one field, the deny wins, as observed.
  Copied roles keep that order. Schema-only clones contain no caller records. When the
  catalogs cannot be read, cloning warns and read permissions are not enforced.
  Assigned-project restrictions use the copied caller's project links for
  project-bearing entities with a `project` field. Projectless Tasks follow
  `see_tasks_with_no_project`; projectless Notes remain hidden even when
  `see_notes_with_no_project` is enabled, as observed for Notes with no links.
  The API requires a project on Note creation and does not allow clearing it,
  so   projectless Notes with links could not be probed. Projectless Attachments,
  Bookings, WorkDayRules, and Pages remain visible. Non-admin source roles hide
  Pages through the computed `current_user_can_see` field; fake-sg hides
  `admin` Pages from roles without `admin_ui_access` and Pages whose
  `entity_type` the role can't see or a `use_<entity>s` preference turns off.
  Compared with a reference site this matched all but 3 of about 95 Pages for
  artist and vendor roles and 39 of about 3,700 for a manager role (some
  Phase, Composition, and EventLogEntry layouts, and admin layouts for types
  such as Reply and PageSetting). Other projectless
  project-bearing entities currently default to hidden; this remains
  unverified for types without source records. Project-bearing metadata without
  a usable `project` field still faults.
  Current-user field tokens in entity values are compared as literal links, as
  observed on the tested site. A numeric `logged_in_user_token.id` condition
  resolves a sole zero value to the caller's ID; other condition-level field
  tokens fault. The `api_access`, `bulk_import`, and `export_csv` advanced rules
  had no observed effect on API calls (logins, sessions, reads, `summarize`,
  creates, and batches) and are stored without being enforced; other advanced
  rules only affect the web UI. With `sudo_as_login`, the target user's role applies.
  Summaries enforce entity, record, and field visibility, ignoring hidden-field
  filters and blanking inaccessible single- and multi-link group names while
  retaining link IDs. Text search excludes inaccessible entities and records,
  but still evaluates hidden-field filters and searches supported linked names.
  Multi-link user names alone do not produce text-search matches, as observed.
  Caller identities are only authenticated when the server is started with
  authentication.
  `POST /page/set_permissions` edits entity, field, conditional, status
  transition, app, admin menu, and advanced rules as the source does, and API
  permission checks use the changes immediately. The role summaries in `/permissions/data` and
  `/permissions/fields_data` are recomputed from the current rules and schema,
  keeping the cloned layout (listed entity types, fields, apps, and advanced
  rules); fields added after cloning are inserted by display name. Field update
  exceptions are listed in rule ID order, where the source's order is
  unpredictable. The role pages create, duplicate, rename, reset, and retire
  roles (moving their users) and delete rules, keeping `PermissionRuleSet`
  records in step. Unlike the source, an empty role name is rejected with
  `400 Role name can't be blank` instead of creating a role that breaks the
  permission pages, and `set_permissions` refuses an `update_field_condition`
  without an entity type (`Invalid rule type update_field_condition`) instead
  of storing a rule that breaks `/permissions/fields_data`.
- **Date range limits:** Relative date ranges longer than 1,000 years (or the
  same span in smaller units) and calendar-week offsets over 52,000 return a fault.
- **Symmetric links:** Self-referencing multi-entity links are read in both
  directions. This has not been checked against a real site that has one.

---

## Creating, updating, and deleting records

### Matches Shotgun

Field validation and order, faults (including Ruby `pp` value echoes), results,
display names, IDs, and defaults match Shotgun. This includes footage values in
every format Shotgun accepts (and its Ruby `to_i` fallback for anything else),
integer-only timecodes, color validation on every color field, serializable
fields such as `RvLicense.meta`, the create-only `Note.meta` JSONB field with
PostgreSQL's key order and number format, and password rules (3 to 40
characters, not blank, and an empty password on update keeps the old one). This includes multi-entity
`set`/`add`/`remove` modes, Connection entities, Shot smart cut fields, per-user
fields such as `read_by_current_user` and `current_user_favorite`, Note and Reply
publishing and read state, locked Playlists, unique Tag, Project, and
PublishedFileType names, person logins, script names, and storage codes,
`Status.code` six-character and active/retired uniqueness rules, standard text
column length limits, writable schema-read-only fields (such as
`HumanUser.oxygen_user_id`, `permission_rule_set`, and `TaskTemplate.entity_type`),
Booking and Contract date rules, and `url` writes that create linked Attachments,
including `local_storage` with `relative_path`. NUL characters are trimmed from
the ends of text and refused inside it.

A new Project's `layout_project` links the site's "Start From Scratch" Project,
the one marked `is_template_project`. The bundled empty site has none, so the
field stays empty there.

Writes also move `updated_at` on the records they link, and log the change on
the other side of the link. New Versions, Playlists, and Notes log that their
author has read them, and a Note logs `unread` then `read` whenever its
conversation gains text. Scripts have no read states: records stay unread to
them, and their text only makes a Note unread for the people who had read it. A
batch's read states and the EventLogEntry records it creates get its first event
IDs. `sudo_as_login` events carry `sudo_actual_user`, and a
wrong password logs `Shotgun_User_FailedLogin`. These follow the reference
server. They need a site whose schema includes `EventLogEntry`, and read states
also need a caller with a user record.

`PageSetting.settings_json` is a `text` field that holds a JSON document, as on
Shotgun: writes take only a JSON string or `None` (blank text stores `None`),
malformed text faults with the Oj parser messages observed on the source,
reads return the decoded document, `update` returns it as compact JSON text,
and filters on it are ignored (every record matches). PageSettings are named
`PageSetting_{id}`. Creating a Page requires `entity_type` (create-only), makes
a `reports` canvas Page named `New Report` by default and always shared when it
has a Project, and gives it a global PageSetting copied from the type's
"Default Layouts" List page, or Shotgun's generic tree when there is none. In a
project Page's copy, every query over a project-scoped type is limited to that
Project.

Setting an entity's `task_template` (on create, update, or in a batch, through
JSON-RPC or REST) copies the template's active Tasks onto it before the write
returns, as Shotgun does. Each copy gets the entity, its Project, and a
`template_task` link back to the template Task, plus every editable field the
template Task has set, custom fields included; it shares the template Task's
thumbnail, joins the `tasks` of the template Task's Notes, and drops links to
records retired since. The template's TaskDependencies are recreated between
the copies, which schedules them. The template's `entity_type` and `projects`
are not checked. Setting the template the entity already has, or `None`, does
nothing. Setting one again later refreshes the copies it finds by
`template_task` and recreates missing or retired ones and their missing
dependencies: only set values are copied, status lists never are, dates and
duration only when the copy has neither date, assignees only when the copy has
none, and other multi-entity fields are replaced. Upstream links that differ
from the template's are replaced too. Switching templates or
applying over Tasks with the same names only adds Tasks. A Task created with
both `task_template` and `project` faults, `Project.task_template` doesn't
exist, and retired or missing templates fault as `Value is not legal`. The
event log records the copies right after the `task_template` change and
before the request's later fields. A Step created without `code` or
`short_name` is named `New Step <id>` and `stp`, and neither can be set empty.

Shotgun creates the copies of Tasks that have dependencies in no fixed order;
fake-sg always creates copies in template Task ID order.

The attribute-change events logged when a record is created follow Shotgun's
order:
1. Defaults set as the record is built: a Task's `color`, a Note's or Reply's
   `user`, and a TimeLog's `date`.
2. The identifier (`code`, a Task's `content`, a TimeLog's `description`, or a
   Project's or Tag's `name`), including generated names such as `New Shot 12`.
3. Every status list, `sg_status_list` first. Empty ones are logged as `None`.
4. Other defaults: a Shot's `sg_shot_type`, a Version's or TimeLog's `user`,
   and a HumanUser's inbox settings.
5. The request's other fields, in request order. A Task's estimate is
   preceded by the figures derived from it.
6. A Task's schedule fields, ordered by which of the start date, due date,
   duration, `milestone`, and `splits` the request set, then a Playlist's lock
   details and a HumanUser's `name`.

A checkbox the request sets is logged as changing from `False`, and a
TimeLog's `duration` from 0. Date-time values are logged as
`YYYY-MM-DD HH:MM:SS UTC` text. Events that a create causes on other records
carry `in_create`, and changes to a TaskTemplate's own Tasks, though not to the
copies, carry `draft` and `template`. A schedule field that moves away and back
within one change is still logged, and the days in event text have the site's
`hours_per_day`. Locking a Playlist sets `locked_by` to the caller and
`locked_at` to the current time, and unlocking it clears both.

An update logs its fields in request order, links and plain fields alike. Each
field's event is followed by that field's side effects, and names the record as
it was at that moment, so fields before a rename use the old name:
- `client_approved` and `locked` are followed by who and when. Values the
  request gives for those are logged as changes of their own.
- `firstname` and `lastname` are each followed by the `name` they give, and
  `name` by both halves.
- Read states (`Shotgun_Reading_Change`) come before everything else. A Note's
  or Reply's `content` marks the Note unread and read again only when the text
  changes.
- Adding Tasks to a Note also links the entities of those Tasks, right after the
  `tasks` events, or after all other events when the Note is new.
- A URL field's new Attachment is logged just before the field, and linked to
  the record at the end. One made while creating a record is logged before
  everything else, except in a batch, and never gets links or a Project.
- The other sides of a link change are logged one reverse field at a time, removed
  links before added ones. Most follow the linked records' IDs; Tasks on Notes,
  Asset parents, Task dependencies, and PublishedFile dependencies follow the
  order the links were made.

A Task stores three read-only time totals, as Shotgun does:
- `time_logs_sum` adds up the durations of the Task's active TimeLogs.
- `time_vs_est` is the estimate (`est_in_mins`) minus that total, and is
  empty when the Task has neither.
- `time_percent_of_est` is the total as a rounded percentage of the
  estimate, and is empty when the estimate is empty or 0.

Creating, editing, moving, retiring, or reviving a TimeLog, or changing a
Task's estimate, recalculates them and logs each change. An update
recalculates as each TimeLog field is written, so a request that moves a
TimeLog and changes its duration first logs totals that use the old
duration. The totals filter, sort, and summarize like other number fields.
Clones made before fake-sg stored `time_logs_sum` fault when it is read;
clone the site again.

### Differences

- **Link events in no fixed order:** Shotgun logs the other sides of
  `Shot.assets`, `Shot.shots`, and `Shot.parent_shots`, and those removed from
  `Sequence.shots`, in an order that changes between runs. fake-sg uses
  record IDs.
- **Event text and extra events:** A new Connection's event text is shorter than
  Shotgun's, and changed date-times and script names are worded differently.
  `NoteTask` and `PublishedFileDependency` records log no creation event.
- **Logged values fake-sg can't reproduce:** A new HumanUser's events start
  from empty values, not Shotgun's random placeholder names.
- **Account lockout:** The reference locks an account after repeated wrong
  passwords (`Can't authenticate user '<login>' because the account is
  locked.`). fake-sg logs the failures but never locks anyone out.
- **Pending thumbnails:** An image or movie uploaded to
  `Version.sg_uploaded_movie` shows the reference's
  `/images/status/transient/thumbnail_pending.png` placeholder, and keeps it,
  because nothing is transcoded. REST downloads serve the placeholder for
  `alt=thumbnail`, though fake-sg's picture is a plain gray one, and answer
  `404 File not found` for `alt=original`.

- **Pages and PageSettings:** Oj parse faults were captured for the common
  malformed inputs (truncated, unterminated, missing separators or keys,
  extra closes, trailing text, bad literals and numbers); other malformed
  text gets the same message layout with the closest matching reason. Oj's
  lenient forms (`NaN`, `Infinity`, a bare `-`, unknown string escapes, raw
  control characters) are rejected instead of stored. Creating a Page records
  the usual create events, not the source's extra PageSetting change events,
  and creating a Project does not create its project Pages. Project UUIDs in
  copied PageSetting conditions are generated, because Shotgun keeps its own
  internal.
- **Site permission rules:** When cloned catalogs are available, standalone and
  batch creates check the claimed caller's entity visibility and create-entity
  rules. An allowing `create_toolkit_events` rule also lets the caller create an
  `EventLogEntry` whose `event_type` starts with `Toolkit_` (case-sensitive)
  when `create_entity` denies EventLogEntry, as observed. For project-scoped
  types, creates also check the supplied Project's
  existence and visibility, including assigned-project restrictions; this was
  confirmed for all project-scoped types in `fake-sg`. A Task created from a
  TaskTemplate can be projectless even when the caller cannot see Projects.
  Updates check entity and record visibility and field, value-specific, and
  conditional update rules; conditions see earlier fields in request order but
  the target's old value. Updating an accessible Asset, Episode, or Note can
  move it to an inaccessible Project; update results return submitted single
  links even when later reads hide them. Explicit inaccessible targets on
  multi-entity `set`, `add`, and `remove` writes are rejected, including
  `Shot.assets` and polymorphic `Note.note_links`; clearing the list succeeds.
  URL-valued fields check Attachment visibility and create permissions for the
  generated Attachment on create and update. Upload and thumbnail endpoints
  bypass CRUD field and create permissions, including upload-created Attachment
  and Tag records, as observed. With `enable_tag_list_translation` on, a
  create or update turns `tag_list` into `tags` links before checking
  anything else, even for an unknown entity type or one without `tags`, so
  faults echo the rewritten `tags` entry. Missing Tags are made regardless of
  the caller's Tag create, field, and visibility rules and are kept when the
  rest of a standalone write faults, but roll back with a failed batch. A
  `tag_list` naming a Tag the caller can't see faults like a missing link, and
  results report `tag_list` names (hidden when `tags` is) instead of `tags`.
  JSON-RPC `read` and `summarize` filters are rewritten the same way before any
  other check, and names in them become the active Tags with those names; REST
  has no `tag_list`, so naming it faults, while JSON-RPC `text_search` treats it
  as an unknown field, which matches anything except null.
  An entity-level update condition still applies
  to a field that has its own allow rule, a field-level condition replaces the
  entity-level one, and an explicit field deny is reported before conditions.
  Multi-entity updates such as `Playlist.versions` ignore the Connection's
  create and retire rules and the linked side's update rules, as observed.
  Delete and revive check entity and record visibility and retirement rules.
- **Passwords and script keys:** `password` fields and `ApiUser.salted_password`
  are stored as salted PBKDF2-SHA256 hashes. Reads return `"*******"`, or `""`
  for a script without a key. Like the source, creating a script without a key
  leaves it unable to log in, and updating a key returns a 64-character salted
  digest. Invalid updated keys all report `Password is too long (maximum is 40
  characters)`, as observed. Unlike the source, which then rejects every later
  key update on that script, `fake-sg` allows them. Cloned users and scripts
  have no password, because Shotgun only returns `"*******"`; see
  [Authentication](#authentication-sessions-and-user-attribution).

### Deleting and reviving

Retirement, cascades, non-retireable types, unique-value checks on `revive()`,
and Connection rules match Shotgun. The differences are:

- **Site permission rules:** Delete and revive check entity and record visibility,
  `retire_entity`, and supported `retire_entity_condition` rules for both caller
  types. Project deletion cascades to its Asset, and Asset deletion cascades to
  its Task, Version, Note, and Reply; TaskTemplate deletion cascades to its
  Tasks. These cascades proceed even when the caller is denied direct retirement
  of the affected child type. The tested non-retireable behavior matches for
  `EventLogEntry`, `PageHit`, and `PageSetting`; `EventLogEntry` retains a
  hard-coded non-retireable rule. Cascades from Shot, Sequence, Episode,
  Version, Note, Playlist, Task, and Asset to Tasks, Versions, Notes, Replies,
  TaskDependencies, and Connections likewise ignore child retirement denials,
  and `revive()` restores them, as observed.
- **Records retired before cloning:** Reviving a `Project` restores
  project-owned records retired in the same second as the Project, as Shotgun
  does. Clones read each retired record's retirement time from the source's
  `Shotgun_{Type}_Retirement` events, so this also works for records retired
  before the clone. Records whose events were trimmed from the event log keep
  no time and aren't restored. Other cascades (such as a Note's Replies or an
  entity's Tasks) are restored only when `fake-sg` retired them. Shotgun
  restores only the records the deletion itself retired, and its event log
  records direct and cascaded retirements identically, so a clone can't tell
  them apart.
- **Cascade event order:** Cascaded records log their dependents before their
  own retirement or revival events. Project connections precede the Project's
  retirement-date change; observed project-owned types follow in this order:
  Asset, Note, Shot, Version, Sequence, PublishedFile, Playlist, Task, and
  TimeLog. Other project-owned types are placed after TimeLog because their
  relative order has not been observed. Connection endpoint event order is an
  inferred rule: fields beginning with `parent` come first, then the field
  named for the connection type's leading entity, then remaining fields
  alphabetically.

---

## Files, URLs, and thumbnails

- **Direct uploads only:** `info()` doesn't advertise S3 uploads, so
  `shotgun_api3` sends files directly to `fake-sg`. The default SQLite storage
  has a 64 MiB per-file limit; `--file-storage DIR` and
  `start_server(..., file_storage=DIR)` use directory storage without a
  per-file limit. S3 and cloud multipart upload routes
  (`/upload/api_get_upload_link_info`, multipart parts and completion,
  `/upload/api_link_file`) remain unimplemented.
- **Cloned files:** Cloning doesn't copy file bytes by default. `--download-files`
  or `download_files=True` downloads Attachment files, static images, and
  filmstrips into SQLite; `--file-storage DIR` or `file_storage=DIR` stores
  bytes in an empty directory instead. Failed downloads warn and keep their
  source URLs. SQLite downloads larger than 64 MiB are skipped with a warning.
- **Download identity:** Shotgun's `/file_serve/attachment/{id}` requires the
  `_session_id` cookie and checks that its caller can see the Attachment.
  `shotgun_api3` scopes that cookie to the host and port, and `urllib` never
  sends such a cookie to a server on an explicit port, so `fake-sg` serves
  requests without the cookie. Requests that send one are checked like the
  source: invalid sessions are redirected to the login page, callers who can't
  see the Attachment get `403 User does not have permission to view
  Attachment.`, and missing or retired Attachments get the source's `404`
  messages. Upload routes authenticate their form credentials, and thumbnail
  URLs need no caller, standing in for the source's signed URLs.
- **Thumbnail processing:** Static thumbnails are resized to 232px-wide JPEGs
  using the observed ImageMagick-compatible pipeline. Synthetic real-server
  fixtures cover grayscale, alpha, palette, 16-bit grayscale, enlargement,
  subsampled/progressive/grayscale JPEGs, and EXIF orientation. Their JPEG
  bytes match except for the EXIF-oriented fixture, which decodes to the same
  pixels but has a different luma DC Huffman table. Accepted but undecodable
  inputs get a thumbnail ID and their URL serves `404 File not found`, as on
  Shotgun.
- **Legacy URL endpoint:** `POST /upload/get_thumbnail_url` is implemented for
  older API clients. It accepts form or query parameters and checks credentials
  before validating entity fields. Other methods return `405`.

---

## Site preferences

Cloning copies only the site preferences fake-sg uses from
`/preferences/get_prefs` (falling back to `preferences_read` with a warning
when web preferences cannot be read): the `use_*` and `display_name_*`
families, the `has_*` link preferences, the settings listed below, and the
preferences `preferences_read` serves by default. Others can hold credentials,
certificates, and server addresses, so they are dropped, and email addresses
are scrubbed from the kept values. The list is `CLONED_PREFERENCES` in
`src/preferences.rs`; `get_prefs` and `update_prefs` on a clone see only these. `fake-sg` serves `GET|POST /preferences/get_prefs`,
`POST /preferences/update_prefs` (including its `permissions` payload of entity
checkbox changes),
and JSON-RPC `preferences_read`.

API behaviors dynamically follow the stored preferences: `hours_per_day`,
`api_max_entities_per_page`, `format_footage_fields`, `frames_per_foot`,
`enable_tag_list_translation`, `enable_strong_and_multi_entity_filtering`,
`field_to_recalculate_on_task_schedule_changes`,
`enable_task_splits_with_zero_duration`,
`enforce_type_validation_polymorphic_multi_entities_fields`,
`enable_projects_checks_on_entity_field_updates`,
`bookings_link_people_to_projects`, `generate_events_on_join_model_deletion`,
`user_default_permission_rule_set_id`, `script_default_permission_rule_set_id`,
`display_name_<entity>` (in `schema_entity_read`), `has_tasks`, `has_notes`,
`has_versions`, `has_publishes` (in `schema_read` and `schema_field_read`),
`enable_ssl_urls`, `media_expiration` (signed thumbnail URLs with expiry and
signature enforcement), and `use_<entity>s` (on reads, writes, and schema
methods). Turning `use_<entity>s` on or off through `update_prefs` also adds a
never-used type's default fields, hides and restores fields that link only to
the type, and keeps its records while it is off (see `UNOFFICIAL_APIS.md`).

---

## Task scheduling and workday calendars

`work_schedule_read`, `work_schedule_update`, automatic Task date and duration
calculation, splits, milestones, and `WorkDayRule` rescheduling match Shotgun.

`TaskDependency` behavior also matches Shotgun:

- Writes that would create a loop are rejected with Shotgun's faults. This covers
  creating or reviving a dependency, editing its `task` or `dependent_task`, and
  editing `upstream_tasks` or `downstream_tasks`.
- `dependency_type` is checked, and it defaults to `finish-to-start-next-day`.
- Shotgun always schedules dependencies live, and so does `fake-sg`.
  - An unpinned Task moves to follow its upstream Tasks, using its own working
    calendar and each dependency's `offset_days`.
  - Moves cascade down the dependency chain after date, calendar, assignee,
    dependency, and retirement changes.
  - Dependent Tasks follow only when the upstream Task's due date, duration, or
    milestone flag changes. Moving just its start or its splits leaves them alone.
  - Setting a dependent Task's `start_date` pins it, unless the date is the one
    its dependencies already give it.
  - `dependency_violation` is updated the same way Shotgun does it. It is empty,
    not false, when the Task has no start date or had no dependency start before.
  - Several dependencies that change in one request take effect together.

**Order within a request:** JSON-RPC applies a Task's schedule fields after its
other fields, in Shotgun's own order. REST applies them one at a time, in the
request's order, so `{"due_date": ..., "duration": ...}` ends with the duration.
`pinned`, links, and assignees take effect where the request lists them. A new
Task is saved once when the request reaches its upstream links and again at the
end, so fields listed after those links are logged as changes from the defaults.

**Calendar changes:** Creating, editing, deleting, or reviving a `WorkDayRule`,
changing a Task's assignees, and deleting or reviving a person all follow the
site's `field_to_recalculate_on_task_schedule_changes` preference.
`work_schedule_update` follows it too, unless the call names a
`recalculate_field`. With `duration`, dates stay and the working days between
them are counted again. If a split segment or gap has no working days left,
the first one is removed and the rest is laid out again; if another one is also
empty, the change is refused with Shotgun's split fault.

**Deleting:** Deleting a Task first takes its assignees off, which lays it out in
its Project's calendar and moves its followers. Deleting its Shot, Project, or
other parent does the same for all of the parent's Tasks. It is refused if that
breaks a split Task, and logs only the moves of Tasks that aren't deleted.
Reviving brings the assignees back but doesn't lay the Tasks out again for them.

**Finding a working day:** A Task's own start, due date, and duration look at
most 112 days ahead for the first working day, and after 113 days without one
they count every day as working. Dependencies and split segments have no such
limit. When none ever comes, Shotgun searches forever; `fake-sg` returns a
fault instead.

**Splits:** Editing a split Task counts the working days of its segments and
gaps in the current calendar. Calendar and assignee changes use the stored
`split_durations`, and a change that would leave no gap between segments
returns Shotgun's fault. Laying a split Task out again always updates its
`updated_at`, even when no date changes.

**Not matched:**

- Shotgun handles some records in the order its database happens to store them.
  `fake-sg` uses ID order for the Tasks a calendar change visits, which can
  matter when a dependent Task and its upstream Task are both split or moved by
  the same change.
- Shotgun works through the Tasks of a calendar change 50 at a time and misses
  some when more than 50 are affected. `fake-sg` moves all of them.

**Calendar data:** Every clone copies the site-wide work week and exceptions.
Project and user rules are ordinary `WorkDayRule` records, so schedules use only
the ones the clone copied; a clone that skips `WorkDayRule` schedules as if the
site had none. A database with no cloned calendar uses a new site's defaults:
Monday through Friday working, weekends off, and 8-hour days unless
`hours_per_day` is set.

**Clone edge case:** A precedence-1 exception whose owner has been retired
reads as having no owner. Cloning uses the site's `WorkDayRule` event log to
recover the owner, and leaves out rules that belong to a user or project. A
rule with no retained events is still matched against the source calendar.
Such a rule may affect site-wide precedence if the calendar can't tell it apart.

---

## Authentication, sessions, and user attribution

- **Authentication is optional:** By default any password or script key is
  accepted for any login or script name, including names with no record, so
  tests can connect without stored credentials. Reads against a database with
  cloned permission catalogs still require a matching caller and role. With
  authentication on (`start_server(..., authentication=True)` or
  `--authentication`), the password or key must match the stored hash of an
  active, non-retired account, with the source's faults: `Can't authenticate
  user '<login>'.`, `... because the account is disabled.` (checked before the
  password), and `Can't authenticate script '<name>'`. Accounts without a
  stored password or key can't log in.
- **Credential shapes:** As on the source, a request uses a script name and key,
  then a login and password, then a session token; a lone login or script name
  is ignored. Requests without a usable credential fault with error 103 naming
  the submitted authentication keys (`get_session_token` reports `Can't
  authenticate request.`), and uploads answer `0\nnot authorized`. These checks
  apply in both modes.
- **Fault precedence:** A missing credential is reported before anything else.
  A supplied but rejected credential (including a refused `sudo_as_login`)
  loses to the method's parameter faults, as on the source: `fake-sg` runs the
  request without a caller against a throwaway copy of the database and
  returns its fault if it is a parameter fault (`API <method>() ...`, not a
  CRUD error or a failed nested batch request). Schema and entity reads, user
  subscriptions (before their `Not Found` fault), `get_session_token`, and
  uploads check the credential first.
  Copying the database makes rejected requests slower on large clones.
- **Sessions:** `get_session_token` issues a new 32-character token each time,
  including when called with a session. Tokens are stored as SHA-256 digests in
  the database's `_fake_sg_sessions` table, so every server using the database
  accepts them and they survive restarts. Unknown tokens fault with `Can't
  authenticate session token ending with '<last 4>'` in both modes. As on the
  source, a session expires after the `session_expiry` site preference
  (`24 hours` by default) without use: expiry measures idle time since the
  last recorded use, not session age, and a request only records a new use
  once the previous one is at least 5 minutes old. Expired sessions are kept
  and fault with `Session token '<token> has expired.'` on every later use.
  With authentication on, a session for a user who was since
  disabled or retired faults with `User associated with session token
  '<token> no longer authorized.'`; password changes don't end sessions.
- **`sudo_as_login`:** A script or user credential may act as another active
  `HumanUser`, matched case-insensitively; writes are attributed to the target
  and the target's role applies, and `get_session_token` returns a session for
  the target. Checks follow the source's order and faults: session tokens
  can't sudo (`The 'sudo_as_login' option can only be used with script
  authentication.`); then, with authentication on, the caller's cloned role
  must have an allowing `sudo` rule (`The user does not have permission to
  'sudo': <caller>`); then the target must exist (`Cannot 'sudo' - unknown or
  retired user: '<login>'`, also for an empty or `null` login) and be active
  (`Cannot 'sudo' - inactive user account: '<login>'`). A non-string login
  reproduces the source's uncaught Ruby error. With authentication off, only
  the session and empty-login checks apply. Script roles without a `sudo` rule
  are refused with `The script does not have permission to 'sudo': <name>`;
  the source names the script by a hidden internal login that the API never
  returns, so `fake-sg` uses the script's name.
- **Caller identity:** Author and per-user fields use the claimed `login` (ASCII
  case-insensitive) or `script_name` (case-sensitive), matched against active
  `HumanUser` or `ApiUser` records. Unknown callers leave author fields unset and
  see per-user fields as `unread` / `False`. Ambiguous names return a fault.

---

## Webhooks

Webhooks are managed through REST (`/webhook/hooks` and `/webhook/deliveries`)
by callers whose role allows `api_webhooks_access`. After each request that
writes, fake-sg posts the new matching `EventLogEntry` rows to the subscribed
URLs, one webhook's deliveries in order. Editing a webhook doesn't affect events
already waiting for it. It supports entity, field, project,
and single-event-type subscriptions, `X-SG-SIGNATURE` signing, batches of up to
50 events, test connections, acknowledgements, redelivery, seven days of
history, and stopping after 100 failures in a day.

All of this follows Autodesk's documentation. The reference server has webhooks
turned off, so only its parameter checks were compared; delivery payloads were
never compared with a real one. Known differences:

- Any `http` or `https` URL is accepted, since test consumers usually run on
  local addresses.
- Every event has its own event batch ID, even when one request logs several.
- Writes made directly through `ServerInfo.db()` are delivered only after the
  next API request that may write.

## Server basics

- **Running the server:** Use the standalone CLI binary or the Python package
  (`fake_sg.start_server`). Both load and validate the cloned SQLite schema on
  startup.
- **HTTP routes:** `GET /` returns `200 OK` (`Server running`). JSON-RPC requests
  use `POST /api3/json`, which also works under a base URL path prefix such as
  `/site/api3/json`, as do the web pages below. Shotgun routes that are not
  implemented return `501 Not Implemented`.
- **Web pages:** The permission, preference, and schema pages in
  [UNOFFICIAL_APIS.md](UNOFFICIAL_APIS.md) identify the caller by the
  `_session_id` cookie from `get_session_token`, in both authentication modes.
  Requests without a valid session get the source's `302` to
  `/user/login?return_path=...`; `csrf_token` fields are ignored, as observed.
  When permission data was cloned, role edits need an allowing
  `set_permissions` rule and site preferences need `admin_ui_access`, with
  the source's responses for callers without them.
