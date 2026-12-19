# fake-sg compatibility audit (2026-12-18)

This audit looks for places where fake-sg behaves differently from a real
Shotgun / ShotGrid / Flow Production Tracking server. It does not repeat the
gaps already listed in `TODO.md` and `COMPATIBILITY.md`; section 5 lists those
briefly for completeness.

## How this was done

1. **Documentation.** I read the shotgun_api3 reference (filters, data types,
   event types, localization), the cookbook pages (attachments and local files,
   usage tips, smart cut fields, task scheduling, dependencies, splits, the
   action-menu handler), and the changelog through **v3.11.0 (2026-12-16)**. I
   also read the REST API v1.1 reference, the Webhooks guide, the Webhooks batch
   delivery page, and about 15 GitHub issues on `python-api` and
   `shotgunEvents`. The forum sites (forum.shotgridsoftware.com,
   community.shotgridsoftware.com, and forums.autodesk.com) could not be reached
   from here: DNS failures, stub pages, or 403s.
2. **Differential probes.** I wrote probe scripts (in
   `%TEMP%\claude_audit\probe*.py`). Each one runs the same calls against the
   local reference server (8.87.0.9461) and against fake-sg built from this
   commit. fake-sg served a fresh selective clone of the same site, in memory.
   The scripts then diff the results after hiding ids, timestamps, and hosts.
   There were about 45 probes covering roughly 400 cases. Some differences came
   from different data on the two sites (not from behavior); those are left out
   below.
3. **Code review.** I checked each feature the documentation describes against
   `src/`.

Labels used below:
- **[confirmed]**: reproduced against the live reference server.
- **[docs]**: comes from documentation or an issue, but could not be tested on
  8.87; for example, the feature needs a newer server or a cloud site.
- **[code]**: found by reading the code.

---

## 1. Confirmed behavior differences (live probes)

Ordered roughly by how likely each is to break real pipeline code.

### 1.1 Unique-value rules fake-sg does not enforce [confirmed]

| Entity / field | Reference | fake-sg |
| --- | --- | --- |
| `HumanUser.login` (case-insensitive: `AWITHERSPOON` collides with `awitherspoon`) | `CRUD ERROR #6: Create failed for [HumanUser]: The value for the Login field is required to be unique. <br> ` | Creates the duplicate. **Every later request by that login then fails** with `Caller identity matches more than one active user`, which made the rest of my probe run unusable. |
| `ApiUser.firstname` | `Validation failed: Firstname is already in use by an active or retired script` (note: retired scripts count too) | Creates the duplicate |
| `LocalStorage.code` | `Validation failed: Code is already in use by an active or retired local storage` | Creates the duplicate |
| `PublishedFileType.code` | `The value for the Published File Type Name field is required to be unique. <br> ` | Creates the duplicate |

These already match the reference: Project name, Tag name, Status code.
These are not unique on either side: Group, Step, Software, ActionMenuItem,
PipelineConfiguration. The existing rules are in `src/shotgun_api/write.rs`
(around line 4075 and line 4401). Other entities may have uniqueness rules
that I did not probe: `PermissionRuleSet`, `Department`, `CustomNonProjectEntity*`,
and `ClientUser.login` or email.

### 1.2 Upload-created Attachments miss fields and events [confirmed]

When `sg.upload(...)` creates an Attachment on the reference, it sets
`filename`, `original_fname`, and `display_name` (for example `red.png`). It
also gives the Attachment its own `image` thumbnail when the upload is an image.
fake-sg leaves all four `None`.

The event logs differ too:
- Reference: `New`, then Change events for `attachment_links`, `filename`,
  `file_size`, `original_fname`, `image`, `project`.
- fake-sg: `New`, `sg_status_list`, `attachment_links`.

Code is in `src/shotgun_api/write/upload.rs`. The same applies to the
Attachment behind `sg_uploaded_movie` (see 1.3).

### 1.3 Uploaded movies and pending thumbnails [confirmed]

The test uploaded a 2-second mp4 to `Version.sg_uploaded_movie`.

| Field | Reference (right away, and still 25 s later) | fake-sg |
| --- | --- | --- |
| `Version.image` | `<host>/images/status/transient/thumbnail_pending.png` | `None` |
| `sg_uploaded_movie_transcoding_status` | `0` | `None` |
| Linked `Shot.image` | the same pending placeholder | `None` |
| Linked `Shot.image_source_entity` | the new Version | `None` |

So the reference treats a movie upload as a thumbnail source at once: it fills
the pending placeholder and switches the Shot's query thumbnail to the Version.
The local dev server never finishes transcoding. A hosted site would then fill
`sg_uploaded_movie_mp4`, `sg_uploaded_movie_webm`, `sg_uploaded_movie_frame_rate`,
`uploaded_movie_duration`, `sg_uploaded_movie_image`, `filmstrip_image`, and a
real `image`. fake-sg does none of this.

Related **[docs]**:
- The `/images/status/transient/` placeholder is documented as a state that
  clients must handle. Toolkit, `share_thumbnail` (`ShotgunThumbnailNotReady`),
  and the REST image fields all check for it.
- fake-sg never returns it, so client code that waits for a placeholder to
  clear can't be tested. A suggested opt-in: a "pending thumbnails" or
  "fake transcode" mode that returns the placeholder for N seconds and then
  fills the movie fields using ffmpeg or stub values.

The reference's filmstrip URL has a cache-busting suffix
(`/thumbnail/filmstrip/Shot/123?1734567890`); fake-sg's has none. Neither side
checks the documented 240px-per-frame width: a 100px-wide filmstrip was
accepted on both.

### 1.4 `sudo_actual_user` is missing from event meta [confirmed]

With `sudo_as_login`, every reference event (`new_entity` and each
`attribute_change`) has `meta.sudo_actual_user`: a full user link with `status`,
`uuid`, and `valid` naming the account that actually authenticated. fake-sg
gives the sudo user correctly as `user`, but leaves out the meta key. This is
documented in the shotgun_api3 reference. Event daemons use it for auditing.
Code is in `src/shotgun_api/event_log.rs`.

### 1.5 Login events are not logged [confirmed]

A failed `authenticate_human_user` on the reference creates an EventLogEntry:

- `event_type`: `Shotgun_User_FailedLogin`
- `entity`: the user
- `description`: `"<Name> Invalid password"`
- `meta`: `{"failure_type": "Invalid password"}`

fake-sg logs nothing. A successful API login and `get_session_token` logged
nothing on either side. The docs also list `Shotgun_User_Login` and `_Logout`
(web logins), and webhooks list `Shotgun_User_PasswordChange` and the
`ClientUser_*` events. None of these exist in fake-sg.

### 1.6 Read-state events on create are missing [confirmed]

On the reference, creating a record logs `Shotgun_Reading_Change` events before
the `_New` event:
- A new Note logs three of them: `read_by_current_user` set to `read`, then
  `unread`, then `read`.
- A new Version logs one: `viewed_by_current_user` set to `read`.

fake-sg can emit these events (`event_log.rs:1037`), but only for explicit
read-state writes, not on create. Activity-stream and event-daemon replays will
differ. fake-sg's create-event ordering (`order_create_events`) does not cover
these.

### 1.7 Writes don't update the other record's `updated_at` [confirmed]

- Creating a Reply changes its Note's `updated_at` on the reference; fake-sg
  leaves it unchanged.
- Linking a Version to a Shot (through `entity`, which shows up in
  `Shot.sg_versions`) and adding the Shot to `Asset.shots` both change
  `Shot.updated_at` on the reference. fake-sg leaves the Shot's `updated_at`
  unchanged.

The reverse-side `attribute_change` events (`sg_versions`, `assets` with
`added`/`removed`) do match. So the event is logged, but the timestamp isn't
updated. `touch_updated_at` exists (`write/links.rs:214`), but it only touches
the Connection row. Sync tools that poll `updated_at` will miss these changes.

### 1.8 `sibling_tasks` in a create result [confirmed]

`create("Task", {...entity: shot...}, ["sibling_tasks"])` returns:
- Reference: every Task on the entity, **including the new Task itself**.
- fake-sg: `[]`.

A later `find` may be correct; only the create return value was compared.

### 1.9 Creating a Project [confirmed; part is in TODO]

The reference sets `layout_project` to "Start From Scratch" (already in
TODO.md). It also:

- creates **57 Pages** for the new project;
- sets `landing_page_url` to
  `/page/project_default?entity_type=Task&project_id=<id>`.

fake-sg creates no Pages (COMPATIBILITY.md mentions this) and leaves
`landing_page_url` empty.

**New bug:** `create("Project", {...}, ["start_date", ...])` crashes in fake-sg
with `Field "start_date" has no stored value` (`read.rs:918`). The clone's
`Project.start_date` has no stored column (it is probably computed or a query
field on the reference), and the create-return path doesn't handle it. A
`find` for the same field may hit the same error.

### 1.10 Local file links [confirmed]

- **`local_storage` + `relative_path` input is not supported.** The documented
  alternative to `local_path`, `{"local_storage": {"type": "LocalStorage",
  "id"|"name": ...}, "relative_path": "a/b/c.txt"}`, works on the reference.
  fake-sg rejects it with `unrecognized "local_storage" key`. The reference also
  rejects Windows separators here, with `invalid/missing relative_path hash
  string 'relative_path'`.
- **`PublishedFile.path_cache_storage`** is set to the matching LocalStorage on
  the reference when `path` is a local link. fake-sg leaves it `None`.
  `path_cache` stays `None` on both sides; Toolkit sets it itself.
- **Create results for local links** carry `"id": <attachment id>` and
  `"type": "Attachment"` inside the url dict on the reference. fake-sg's create
  return leaves both out. The `link_type: "web"` result includes them on both
  sides.
- `local_path` matching, the "doesn't match any defined Local Storage" fault,
  content-type guessing, and the per-OS paths all match.

### 1.11 Fault-text differences [confirmed]

| Case | Reference | fake-sg |
| --- | --- | --- |
| Any url-field fault raised during **create** | `API create() ...` | `API update() ...` (hard-coded in `src/shotgun_api/url.rs:151`, `:158`, `:230`) |
| Unknown key in a url hash | `unrecognized 'extra' key` (single quotes) | `unrecognized "extra" key` (Rust `{key:?}`) |
| A string given for a url field | `Attachment.this_file expected [Hash, ActiveSupport::HashWithIndifferentAccess, ... NilClass] data type(s) but got String:` | `URL mutations require a URL object or null` (`url.rs:132`, `write/values.rs:991`) |
| Missing mandatory field | `API create() missing mandatory fields: icon` | `Required field Status.icon is missing` (`write.rs:1918`) |
| EventLogEntry without a project | `API create() missing 'project' attribute: [...]` (the reference **requires `project`** on EventLogEntry creates, and checks it before permissions) | `Required field EventLogEntry.description is missing`, or a permission fault. The required field differs, and so does the check order. |
| Unknown JSON-RPC method | 200 with fault `Uncaught exception! undefined method 'bogus' for an instance of API3Handler` | HTTP `501 Not Implemented`, so shotgun_api3 raises `ProtocolError` instead of `Fault` |
| `query_display_name_cache` (text_search) with a raw `[]` filter for a type | `API query_display_name_cache() invalid filter for Shot` | accepted |

### 1.12 NUL bytes in text [confirmed]

Writing `"\x00"` in a text field on the reference fails with
`API update() CRUD ERROR #5: Update failed for [Shot.description]: string
contains null byte`, which comes from PostgreSQL. fake-sg stores it. Emoji and
other 4-byte characters are stored on both.

### 1.13 `in_last 0 DAY` [confirmed]

`["created_at", "in_last", 0, "DAY"]` matched nothing on the reference, but
matched a record created seconds earlier on fake-sg. `in_last 0 HOUR`,
`in_next 0 DAY`, and `not_in_last 0 DAY` matched each other. The zero-width
window for `DAY` is probably an off-by-one in fake-sg's range start (in
`read/filter.rs`).

### 1.14 `tag_list` filter [confirmed, minor]

`["tag_list", "is", "x"]` on Version faults on the reference with
`'is' 'relation' expects a 1-element array: []`. The value seems to be
converted to an empty list first. fake-sg returns no results.

### 1.15 REST [confirmed]

- **Webhooks routes:**
  - `GET /api/v1.1/webhook/hooks` returns `400` code `111` `Feature not yet
    available.` on the 8.87 local server.
  - `POST` validates the body first, for example `url should be a valid url,
    not a shotgun site or reserved/internal ip address`.
  - fake-sg returns the generic `404`.
  - See 2.1 for hosted sites.
- **`options[local_timezone_offset]`** (`_search` and the in_calendar
  filters, the main change in v1.1) is checked and used on the reference: an
  out-of-range value gives `400 local_timezone_offset must be greater than -N`.
  fake-sg ignores the option and always uses UTC. This is not implemented
  anywhere (`grep local_timezone_offset src` finds nothing).
- These match: `/schema/permission_groups` (the route is absent on 8.87, and
  absent on both sides), `locale=auto`, and the unknown `/custom_entities` route.

### 1.16 Clone warnings worth tracking [confirmed, clone-time]

A selective clone of the reference printed:
- `SourceClip.source_clip_versions has an unresolved reverse field; routing was not inferred`
- `Attachment.attachment_links has a reverse field on Cut not listed among its allowed types`
- `spec.json` returned 404 and `spec.yaml` returned 302, so REST `/spec.*` is
  missing from such clones.

---

## 2. Missing features (from documentation; can't be tested on 8.87)

### 2.1 Webhooks [docs] (high impact for "backend containers share test data")

fake-sg has no webhook support. Hosted sites provide:

- **REST endpoints** (from the v1.1 table of contents): list, create, get,
  update, and delete webhooks; "Test connection"; list deliveries; get delivery
  details; "Update a Delivery" (acknowledgement, up to 4 KB); and "Redeliver
  delivery".
- **Delivery engine:**
  - Events: entity `Created`, `Updated`, `Deleted`, and `Revived`, plus custom
    events (`Shotgun_User_Login`, `Shotgun_ActionMenuItem_Triggered`,
    `ShotGrid_PAT_*`, `Shotgun_Webhook_*`, and others).
  - Filters by project, entity, and field.
  - Updates are not sent for fields set during creation.
  - API users, EventLogEntries, and `*Connection` entities are excluded.
- **Signing:** `X-SG-SIGNATURE: sha1=<HMAC-SHA1(secret, raw body)>`.
- **Headers:** `x-sg-webhook-id`, `x-sg-delivery-id`, `x-sg-event-batch-id`,
  `-batch-size`, `-batch-index`, and `x-sg-webhook-site-url`.
- **Payload:** `{timestamp, data: {id, event_log_entry_id, event_type,
  operation, user, entity, project, meta, created_at, attribute_name,
  session_uuid, delivery_id}}`. Payloads are capped at 1 MB; above that,
  `new_value` and `old_value` are dropped and a warning is added.
- **Batched format:** `data.deliveries[]`, up to 50 events gathered over about
  2 seconds.
- **Delivery rules:**
  - Timeout is 6 s, or 1 s per event in a batch.
  - Any status below 400 counts as success.
  - The first 100 characters of the response body are kept.
  - Delivery history lasts 7 days.
- **Health:**
  - A webhook is Active, Unstable, Failed (100 failures in 24 h stops
    deliveries), or Disabled.
  - The "Show Webhooks" advanced permission controls access.

fake-sg already logs events with the right meta, so it could drive a delivery
engine from `EventLogEntry` writes. That would let tests exercise
webhook-consuming services.

### 2.2 shotgun_api3 3.11.0 methods (released 2026-12-16, needs server 8.91+) [docs]

The reference (8.87) answers these with `Uncaught exception! undefined method`;
fake-sg answers with `501`.

- **`custom_entity_read`, `custom_entity_enable`, `custom_entity_disable(force=)`,
  and `custom_entity_configure(display_name, entity_config{enable_tasks,
  enable_versions, enable_publishes, enable_detail_page, include_in_search,
  include_in_global_menu}, description)`.** These need admin rights.
  - Enable and disable are idempotent.
  - Disabling a type that has records is refused unless `force=True`.
  - The description is limited to 1000 characters, and an empty string clears
    it.
  - fake-sg already supports turning types on and off through `update_prefs`
    (`enablement.rs`), so most of the logic exists.
- **`schema_permission_group_read`, `schema_permission_entity_read`, and
  `schema_permission_field_read`**, plus REST
  `GET /schema/permission_groups[/{code}/entity_types/{entity}[/fields]]`:
  - The responses report actions (`create`, `read`, `update`, `retire`,
    `delete`), each `allowed`, `denied`, or `conditional` with its condition,
    plus `field_exceptions` and `value_exceptions`.
  - Per field they report `see` and `update`, and `status_transitions` for
    status fields.
  - Callers without `set_permissions` see only their own group.
  - fake-sg already stores the full rule catalog (`src/permissions*`), so this
    is mostly presentation work.
- To match the reference, an unknown method should produce a 200 fault
  response, not a 501 (see 1.11).

### 2.3 `user_subscriptions` on 8.91 [docs, python-api#463]

On 8.91, `user_subscriptions_create` with the documented
`{"users": [{"humanUserId", "subscription"}]}` shape faults with `Uncaught
exception! Invalid humanUserId users`. The server only accepts a hash keyed by
user id (`{"<id>": "<subscription>"}`), and `user_subscriptions_read` returns a
hash keyed by user id. fake-sg's opt-in `user_subscriptions=True` mode follows
the documented list contract instead. Shotgun 8.91 doesn't follow its own
documentation here; decide which one to match.

### 2.4 Localization [docs, code]

With `sg.config.localized = True`, shotgun_api3 sends the `locale: auto` header,
and REST takes `?locale=auto` or a `Locale: auto` header. The reference then
localizes the `name` values from `schema_entity_read`, `schema_read`, and
`schema_field_read` into the user's language (API users get the site language).
fake-sg ignores the header (`grep locale src` finds nothing). With an English
user both sides give the same results; a non-English user or site would differ.

### 2.5 Authentication variants [docs, code]

None of these are implemented:
- **Two-factor auth:** the `auth_token` parameter, and the
  `MissingTwoFactorAuthenticationFault` / `FailedTwoFactorAuthenticationFault`
  faults.
- **SSO sites:** `UserCredentialsNotAllowedForSSOAuthenticationFault`.
- **REST password grant with `auth_token`.**
- **`ClientUser` logins.**

`info()` already reports `default` authentication, so clients won't attempt
these. They only matter for testing client code paths.

### 2.6 Other documented behaviors not covered [docs/code]

- **`image_blur_hash`** exists on the reference schema (for example on
  Attachment). It was `None` on both sides for these small test images.
  fake-sg never computes it. Check on a hosted site whether it gets filled.
- **`Attachment.processing_status`:** documented as `'Thumbnail Pending'`
  while processing. Not on this 8.87 schema.
- **Thumbnail upload formats:** `.exr`, `.dpx`, `.tga`, `.tif`, and `.bmp` are
  documented as accepted. fake-sg gives an id with a 404 image for formats it
  can't decode. That matches "accepted but undecodable", but the reference
  likely decodes these formats.
- **`Shotgun_Attachment_View`** (documented) was not logged by either side on
  an API download, so there is no difference for API callers.
- **Rate limits and errors:** HTTP 502, 503, and 504 retry paths in the client,
  and S3 `503 Slow Down` during create-with-thumbnail (python-api#241). There is
  no way to inject these faults, so client retry code can't be tested. An
  optional fault-injection switch would help.
- **Concurrency:** SQLite with a 5-second busy timeout can fail concurrent
  writes that Postgres would serialize. That isn't a semantic difference, but
  heavy parallel test suites may hit it.
- **`api_return_image_urls: false`** and `return_paging_info` with counts are
  client parameters whose non-default values are untested. shotgun_api3 always
  sends the defaults, but other clients might not.

---

## 3. Verified matches (no difference found)

Same results on both sides for:
- date-time write formats and faults (`Invalid date time format`, `1969` and
  `1900` years, empty strings);
- `created_at` / `created_by` settable on create and `updated_at` /
  `updated_by` not;
- int32 overflow, float, string, and boolean coercion on number fields, and
  text length limits;
- invalid statuses;
- Task date, color (`pipeline_step`), and milestone coercion;
- update and create return shapes, including dotted return fields;
- `this_file` immutability;
- `web`, `rvlink`, and `ftp` URLs;
- `add`/`remove`/`set` multi-entity modes, duplicates, PlaylistVersionConnection
  sort order, and their events;
- the symmetric `Asset.parents` / `assets` link (this partly verifies the
  "symmetric links" caveat in COMPATIBILITY.md);
- text filters: case, accents, `%` and `_` as literal characters,
  leading spaces, and empty `in` lists;
- relative date units including the `MINUTE` fault, and `between` with `None`;
- `summarize` grouping types and summary types, including faults;
- delete and revive return values and faults, and EventLogEntry being
  immutable;
- custom `Toolkit_` EventLogEntry creation;
- `session_uuid` on events;
- Task defaults (`color`, `time_logs_sum`, `implicit`, and others);
- HumanUser create defaults and `name` recomputation;
- empty batches, batch rollback, and nested fault text;
- the text_search 3-character minimum fault;
- `info()` keys and `preferences_read()` keys;
- TimeLog defaults (`New Time Log`, negative durations, pre-1970 dates);
- link-field type faults;
- multi-entity `added` / `removed` meta and `in_create`;
- `AssetShotConnection_New` events.

---

## 4. Suggested priorities

1. **Uniqueness rules (1.1).** A single duplicate HumanUser makes the server
   unusable for that login. This is quick to fix.
2. **Upload Attachment fields and events (1.2), the cross-record `updated_at`
   update (1.7), and create read-state events (1.6).** These are common paths
   that event daemons and sync tools depend on.
3. **`sudo_actual_user` (1.4) and FailedLogin events (1.5).**
4. **The Project create crash on `start_date` (1.9), and the url fault label
   (1.11).** Both are small bugs.
5. **Local storage + relative path input, and `path_cache_storage` (1.10).**
   Toolkit publishes use these.
6. **REST `local_timezone_offset` (1.15).**
7. **The pending thumbnail / transcode simulation mode (1.3).**
8. **New feature work:**
   - webhooks (2.1);
   - the 3.11 custom-entity and permission-schema methods (2.2);
   - deciding the `user_subscriptions` shape (2.3);
   - localization (2.4).

## 5. Already known (TODO.md / COMPATIBILITY.md), for completeness

- `Version.tasks` routing. This also crashed one of my probes:
  `No connection routing for Version.tasks`.
- New Projects' `layout_project` and project Pages.
- HumanUser create placeholder values in events.
- S3 and multipart uploads.
- Clones without file bytes.
- Retired-before-clone cascades.
- Permission edge cases (projectless Notes, Page visibility,
  `api_access` / `bulk_import` / `export_csv` not enforced).
- 1,000-year range limits.
- REST footage/`url_template` permission quirk.
- `create_with_ids` divergence (intended).
- Task-template copy order.
- Oj lenient JSON forms.
- Script key update lockout.

## Leftover test data on the reference server

The probes created records in **Demo: Animation** (id 70) whose names end in a
6-character run id (`base_`, `dtw_`, `coerce_`, `pl_`, `mov_`, `th_`, `se_`,
`p4_`, and others). As of the final count there were about 30 Shots,
14 Versions, 11 Tasks, and 6 Notes, plus Replies, Playlists, Assets,
Attachments, PublishedFiles, TimeLogs, and EventLogEntries. The temporary
Project, HumanUsers, ApiUsers, LocalStorages, and schema fields were retired or
deleted.
