# fake-sg compatibility audit

First run 2026-12-18 against `76594e0`; re-run 2026-12-24 against `1909deb`.

This audit looks for places where fake-sg behaves differently from a real
Shotgun / ShotGrid / Flow Production Tracking server. Gaps already listed in
`TODO.md` and `COMPATIBILITY.md` are only summarized, in section 5.
`MAGIC_FIELDS.md` covers server-computed fields.

## Status at a glance

The findings below describe fake-sg at `1909deb`. Most have been implemented
since; the text of each section is kept as the record of what the reference does.

| # | Finding | Status now |
| --- | --- | --- |
| 1.1 | Unique logins, script names, storages, and file types not enforced | Implemented |
| 1.2 | Uploaded Attachments missing fields and events | Fixed before the re-run |
| 1.3 | Movie uploads: status, thumbnail source, pending placeholder | Implemented; nothing is transcoded |
| 1.4 | `sudo_actual_user` missing from event `meta` | Implemented |
| 1.5 | Failed logins not logged | Implemented; account lockout is not |
| 1.6 | Read-state events not logged | Implemented, with a correction in 1.6 |
| 1.7 | Linking a record doesn't change the other record's `updated_at` | Implemented |
| 1.8 | `sibling_tasks` empty in a create result | Fixed before the re-run |
| 1.9 | Creating a Project | `layout_project` implemented; its Pages are **open** |
| 1.10 | Local file links | Implemented |
| 1.11 | Fault text | Implemented |
| 1.12 | NUL bytes stored in text | Implemented |
| 1.13 | Zero-width relative date filters | Implemented |
| 1.14 | `tag_list` filter | Implemented |
| 1.15 | REST `local_timezone_offset`, webhook routes | Implemented |
| 1.16 | Clearing a thumbnail logs the wrong events | Implemented |
| 1.17 | Smaller differences found while implementing | Implemented |
| 2.1 | Webhooks | Implemented from documentation, **unverified** |
| 2.2 | shotgun_api3 3.11 methods | Implemented from documentation, **unverified** |
| 2.3 | `user_subscriptions` shape | Implemented to match 8.91, **unverified** |
| 2.4 | Localization | **Open**: no translated names to serve |
| 2.5 | 2FA, SSO, `ClientUser` logins | Left out on purpose |
| 2.6 | Fault injection, simulated transcoding | Not implemented: optional extras, not Shotgun behavior |
| 4 | `Version.tasks` | Implemented; the routing is inferred, see section 4 |

## How this was done

1. **Documentation.** The shotgun_api3 reference, cookbook, and changelog
   through v3.11.0 (2026-12-16); the REST v1.1 reference; the webhooks guide; and
   about 15 GitHub issues on `python-api` and `shotgunEvents`. The last part of
   the REST reference, including the webhook endpoints, was cut off when read, so
   only those endpoints' names are known. The forums could not be reached.
2. **Differential probes.** The same calls were run against the reference server
   (8.87.0) and against fake-sg serving a fresh, selective clone of that site,
   then compared with ids, times, hosts, and signatures hidden.
3. **Code review** of `src/` for the documented features.

**[confirmed]** means reproduced on the reference server, and **[docs]** means
taken from documentation or an issue and not testable on 8.87.

---

## 1. Differences found by the probes

### 1.1 Unique-value rules are not enforced [confirmed, implemented]

| Entity / field | Reference fault on a duplicate |
| --- | --- |
| `HumanUser.login`, ignoring case | `CRUD ERROR #61: Create failed for [HumanUser]: The value for the Login field is required to be unique. <br> ` |
| `PublishedFileType.code` | `CRUD ERROR #61: Create failed for [PublishedFileType]: The value for the Published File Type Name field is required to be unique. <br> ` |
| `ApiUser.firstname` | `CRUD ERROR #6: Create failed for [ApiUser]: Validation failed: Firstname is already in use by an active or retired script` |
| `LocalStorage.code` | `CRUD ERROR #6: Create failed for [LocalStorage]: Validation failed: Code is already in use by an active or retired local storage` |

fake-sg creates all four duplicates. The login case is the most damaging: the
second user is stored, and every later request by that login then faults with
`Caller identity matches more than one active user`.

Project names, Tag names, and Status codes already match. Group, Step, Software,
ActionMenuItem, and PipelineConfiguration names may repeat on both servers.
Updates to a duplicate value, and other types such as `Department` and
`ClientUser`, were not probed. The existing checks are at
`src/shotgun_api/write.rs:4386` and `:4712`.

### 1.2 Uploaded Attachments [fixed]

`filename`, `original_fname`, `display_name`, the Attachment's own `image`, and
the order of its create events now match.

### 1.3 Uploaded movies [implemented]

After uploading an mp4 to `Version.sg_uploaded_movie`, the transcoding status
(`0`) and the linked Shot's `image_source_entity` now match.

Still different: `Version.image`, and the Shot's `image` that follows it, read as
`<host>/images/status/transient/thumbnail_pending.png` on the reference. fake-sg
returns a normal signed thumbnail URL. The API docs tell clients to look for
`/images/status/transient/`, and `share_thumbnail` raises
`ShotgunThumbnailNotReady` for it, so that client code can't be exercised.

The reference site here has no working transcoder, so what a hosted site writes
to `sg_uploaded_movie_mp4`, `_webm`, `_frame_rate`, `filmstrip_image`, and so on
was not observed. fake-sg does not transcode. An optional simulated transcode
would let tests cover that flow.

### 1.4 `sudo_actual_user` is missing from event `meta` [confirmed, implemented]

With `sudo_as_login`, each reference event has `meta.sudo_actual_user`, a full
user link (`id`, `name`, `type`, `status`, `uuid`, `valid`) naming the account
that signed in. fake-sg reports the sudo user correctly as the event's `user` but
leaves the key out. Code: `src/shotgun_api/event_log.rs`.

### 1.5 Failed logins are not logged [confirmed, implemented]

A wrong password in `authenticate_human_user` makes the reference log a
`Shotgun_User_FailedLogin` event with the user as `entity`, `<Name> Invalid
password` as `description`, and `{"failure_type": "Invalid password"}` as `meta`.
fake-sg logs nothing. The probe ran with fake-sg's authentication off, where any
password is accepted; the code has no such event in either mode. Successful API
logins are logged by neither server.

### 1.6 Read-state events are missing [confirmed, implemented]

The reference logs `Shotgun_Reading_Change` events that fake-sg does not:

- A new Version logs `viewed_by_current_user` → `read` before
  `Shotgun_Version_New`.
- A new Note logs `read_by_current_user` → `read` before `Shotgun_Note_New`.
  **Correction:** a Note created with `content` logs three (`read`, `unread`,
  `read`); only one without `content` logs one. Playlists log one too.
- Adding a Reply logs two more on the Note: `unread`, then `read`.

fake-sg has code to emit this event (`event_log.rs:1105`) but doesn't use it here.

### 1.7 The other record's `updated_at` doesn't change [confirmed, implemented]

| Write | Changes `updated_at` of | Reference | fake-sg |
| --- | --- | --- | --- |
| Create a Version with `entity` | the Shot | yes | no |
| Create a Task with `entity` | the Shot | yes | no |
| Set `Asset.shots` | the Shot | yes | no |
| Create a Playlist with `versions` | the Version | yes | no |
| Create a Reply | the Note | yes | no |
| Set `Note.note_links` | the Shot | no | no |

Tools that poll `updated_at` for changes will miss these. `Note.note_links` shows
that the rule isn't universal, so capture more link fields before generalizing.

### 1.8 `sibling_tasks` in a create result [fixed]

### 1.9 Creating a Project [Pages open]

Returning `start_date` no longer crashes, and `landing_page_url` matches. The
reference also creates 57 Pages and sets `layout_project` to the site's "Start
From Scratch" Project, logged right after `name`. fake-sg now sets and logs the
link; it still creates no Pages.

### 1.10 Local file links [implemented]

`PublishedFile.path_cache_storage` and the `id` and `type` in create results now
match.

Still open: the documented alternative to `local_path`,
`{"local_storage": {"type": "LocalStorage", "id": 1}, "relative_path": "a/b.txt"}`,
works on the reference, but fake-sg rejects it with `unrecognized "local_storage"
key`. The reference refuses backslashes in it with `invalid/missing relative_path
hash string 'relative_path'`.

### 1.11 Fault text [confirmed, implemented]

| Case | Reference | fake-sg |
| --- | --- | --- |
| URL faults during a **create** | `API create() ...` | `API update() ...` (`url.rs:168`, `:175`) |
| Unknown key in a URL value | `unrecognized 'extra' key` | `unrecognized "extra" key` (`url.rs:168`) |
| A string for a URL field | `API create() Attachment.this_file expected [Hash, ... NilClass] data type(s) but got String:` | `URL mutations require a URL object or null` (`url.rs:149`) |
| Status without `icon` | `API create() missing mandatory fields: icon` | `Required field Status.icon is missing` |
| EventLogEntry without `project` | `API create() missing 'project' attribute:` | Creates it when `description` is given; otherwise `Required field EventLogEntry.description is missing` |
| Unknown JSON-RPC method | Fault: `Uncaught exception! undefined method 'x' for an instance of API3Handler` | HTTP 501, so the client raises `ProtocolError` instead of `Fault` |
| `query_display_name_cache` with `[]` as a type's filter | `API query_display_name_cache() invalid filter for Shot` | Accepted |

### 1.12 NUL bytes in text [confirmed, implemented]

The reference faults with `CRUD ERROR #5: Update failed for [Shot.description]:
string contains null byte`. fake-sg stores the text.

### 1.13 Zero-width relative dates [confirmed, implemented]

`in_last` and `in_next` with `0` never match on the reference, and `not_in_last`
and `not_in_next` with `0` always do. fake-sg gets this wrong only for a record
dated in the current second, for every unit. Half a second later the results agree.

### 1.14 `tag_list` filter [confirmed, implemented]

`["tag_list", "is", "x"]` on Shot or Version faults with `'is' 'relation' expects
a 1-element array: []`. fake-sg returns no records.

### 1.15 REST [confirmed, implemented]

- **`options[local_timezone_offset]` is ignored.** On the reference it shifts the
  day used by `in_calendar_*` filters: a record dated 23:30 UTC yesterday counts
  as "today" with an offset of `-8` or `8`, but not with `0`. It takes whole hours,
  greater than -12 and less than 14, with 400 faults such as `local_timezone_offset
  must be greater than -12` and `must be an integer`. fake-sg accepts anything and
  always uses UTC.
- **Webhook routes.** `GET /webhook/hooks` and `/webhook/hooks/{id}/deliveries`
  answer 400, code 111, `Feature not yet available.` on this server. `POST
  /webhook/hooks` checks its parameters first (`url is missing`, `either entity
  types or event type is required`). fake-sg answers 404 for all of them.

### 1.16 Clearing a thumbnail logs the wrong events [confirmed, implemented]

Setting `image` to `None` on a Shot that also has a filmstrip logs two events on
the reference: `filmstrip_image`, then `image`, each with the thumbnail's numeric
id as `old_value`. fake-sg logs only the `image` event, and its `old_value` is an
internal path (`/_fake_sg/thumbnail/api_image/...`).

A related small difference: the reference's `filmstrip_image` URL ends in the
filmstrip's id (`/thumbnail/filmstrip/Shot/123?7372`), and fake-sg's has no suffix.

### 1.17 Found while implementing [confirmed, implemented]

- Linking a Note to a Task also logs `notes` and `open_notes` on the Task, and a
  Reply logs `replies` on its Note. fake-sg logs `open_notes` whatever the
  Note's status; other statuses were not compared.
- Changing `tags` also logs `tag_list`, and a new Delivery logs its number.
- `query_display_name_cache` returns its result without the usual wrapper.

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

fake-sg already logs most events with the right meta, so it could drive a delivery
engine from `EventLogEntry` writes. That would let tests exercise
webhook-consuming services.

### 2.2 shotgun_api3 3.11.0 methods (released 2026-12-16, needs server 8.91+) [docs]

The reference (8.87) answers the two tested with `Uncaught exception! undefined method`;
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

- **`image_blur_hash`** was empty on every record sampled on the reference
  (see `MAGIC_FIELDS.md`), so there is nothing to match yet.
- **`Attachment.processing_status`** is documented as `'Thumbnail Pending'`
  during processing, but this 8.87 schema doesn't have it.
- **Thumbnail formats:** the docs accept `.exr`, `.dpx`, and `.tga`. Whether the
  reference decodes each of them was not tested here.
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

Same results on both servers in both runs, unless noted, for:
- date-time write formats and faults (`Invalid date time format`, `1969` and
  `1900` years, empty strings);
- `created_at` / `created_by` settable on create and `updated_at` /
  `updated_by` not;
- int32 overflow, float, string, and boolean coercion on number fields, and
  text length limits;
- invalid statuses, and duplicate Status codes (re-run only);
- links to an entity in another Project (re-run only);
- uploaded Attachment fields and events, `sibling_tasks`, and `path_cache_storage` (re-run only);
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

## 4. What is still open

- **A new Project's Pages (1.9).** The reference copies 57 Pages from its
  template Project. They are web-app layout, and the bundled site has no
  template to copy.
- **Localization (2.4).** The reference is an English site, so there are no
  translated field names to record or serve.
- **Account lockout.** The reference locks an account after repeated wrong
  passwords; the limit and how long it lasts were not established.
- **A new HumanUser's placeholder old values** in events are random on the
  reference.
- **Verification on 8.91 or a hosted site.** Webhook payloads, the 3.11
  methods, and stored subscriptions follow documentation only.
- **`Version.tasks`.** fake-sg now reads it as the Tasks whose `entity` is the
  Version, which is what the field's `inverse_association` names. This was not
  compared with records on the reference.

## 5. Already known (TODO.md / COMPATIBILITY.md)

- S3 and multipart uploads, and clones without file bytes.
- Cascades retired before cloning.
- Permission edge cases, such as Page visibility for some roles.
- 1,000-year relative date limit.
- `create_with_ids` (intended), task-template copy order, and lenient JSON forms.
- Clones of this site have no REST `spec.json` or `spec.yaml`: the server answers
  404 and 302.
