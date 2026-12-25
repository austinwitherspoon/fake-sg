# Magic fields audit

Fields that look like ordinary stored fields in `schema_read` but whose values
the Shotgun server computes, rewrites, or filters specially. These are *not*
the `calculated` / `summary` / `query` fields that the schema already
announces; those are covered by `src/shotgun_api/computed.rs` and friends.

Every non-custom entity type was enabled on the dev reference site, both
schemas were dumped (1,861 API fields, 2,008 JavaScript fields across 120 API
entity types), and suspects were probed against throwaway records. fake-sg now
implements everything listed as confirmed; the next section says where.

## Implementation in fake-sg

`python_tests/test_magic_fields.py` replays the `magic_field_mutations` capture
(19 scenarios, 641 steps) and matches the reference on every step.

| Behavior | Code |
| --- | --- |
| Values computed on read: `open_notes`, `sibling_tasks`, `step_N`, Project dates and `landing_page_url`, `Tag.usage`, `task_count`, `workload_assignee_count`, `external_share_count`, Page hits, `Ticket.time_logs_sum`, `autodesk_*` | `src/shotgun_api/derived.rs` |
| Per-caller read, viewed, and favorite flags and their times | `src/shotgun_api/user_state.rs` |
| Approval stamps, `path_cache_storage`, a new Project's `layout_project`, Ticket and Delivery names, Playlist sharing | `src/shotgun_api/write/stamps.rs` |
| Phase validation, milestones, and date dragging | `src/shotgun_api/write/phase.rs` |
| HumanUser and ClientUser names, `cached_display_name`, server defaults | `src/shotgun_api/write.rs` |
| `step_N` columns following Steps, Phases following the Project Timeline preference | `src/shotgun_api/enablement.rs` |
| `Version.image`, transcoding status, and Attachment file names after an upload | `src/shotgun_api/write/upload.rs` |
| Ticket time total events | `src/shotgun_api/time_log.rs` |
| File and link field events, and Playlist share events | `src/shotgun_api/event_log/urls.rs`, `event_log/shares.rs` |

Details the capture settled, beyond the tables below:

- `open_notes` leaves out Notes that are `clsd` or have no status. Null and
  dotted filters use only open Notes, but `is`, `in`, `type_is`, and name
  filters on it compare **every** linked Note.
- `sibling_tasks` includes the Task itself and ignores Steps. Only `is` and
  `is_not` with one Task work as filters; the rest fault `CRUD ERROR #10`.
- `Project.duration` follows PostgreSQL's `age`: a year counts as 365.25 days
  and a month as 30, so spans over a month differ from the calendar by a few
  days (`2026-12-06 .. 2027-11-01` is 327).
- Fields in one update apply in request order. A `client_approved_at` listed
  after `client_approved` wins, one listed before it is overwritten, and a
  `firstname` after `name` renames the person again.
- Sharing a Playlist with the same person again silently retires the earlier
  `PlaylistShare`. Disabled people are refused.
- Uploading to `Version.sg_uploaded_movie` sets
  `sg_uploaded_movie_transcoding_status` to 0 for images and movies (which also
  set `image`) and 2 for any other file.
- An upload logs its Attachment field by field without `in_create`, and the
  legacy upload route and the REST API do so in different orders. Its status
  stays empty, and `Attachment.filename` holds the name with spaces and
  punctuation replaced by `_`, while `original_fname` keeps it.
- Every write to a `PlaylistShare`, even a deletion, first logs
  `CRS_PlaylistShare_Create` (one per field for an update). It always reports
  required sign-in and no thumbnails in emails, and `Playlist` logs
  `external_share_count` as it changes. Sharing with a record that isn't a
  person, or that doesn't exist, faults, and so does reviving a share whose
  Playlist or person is retired or already joined by another active share.
- `PlaylistShare.require_user_authentication` always stays true, though turning
  it off is logged as a change from true to true.
- `HumanUser.password_set` is a plain checkbox as far as the API goes. It starts
  false, and neither supplying a password, signing in, nor people changing their
  own password sets it; only writing it does, and null faults.
  `password_change_next_login` starts true. While it is true, signing in on the
  web leads to an invite page for choosing a password, whatever `password_set`
  holds. That page probably sets `password_set`, but submitting it accepts terms
  of use, so it was not tried. fake-sg has no web sign-in.
- `PublishedFile.path_cache_storage` follows `path`; writing it on a record
  without a local path faults `Value is not legal.`

Known differences: fake-sg never transcodes, so the status stays 0; it lets a
Playlist be shared with any active person, while the reference refused people
whose role isn't an administrator's (`invalid_permissions`); Phases report an
unset `milestone` as false rather than null in the event that first sets it, and
name themselves in events by their new name when the same request renames them;
events describing a
file uploaded through REST leave out its `attachment_uuid`; and `autodesk_*`
always read `Not invited` and 0.

## How suspects were found

`schema_read` hides almost everything useful (for example `open_notes` is just
a read-only `multi_entity` to Note). The JavaScript schema
(`/page/reload_schema`) is more honest, and these properties were the signals:

| Signal (JavaScript schema) | Meaning in practice | Count |
| --- | --- | --- |
| `is_aggregate: true` | Value aggregated from other rows or per-user state | 14 |
| `is_derived: true` | Value derived from external state (Autodesk identity) | 2 |
| `has_custom_filter: true` | Server has hand-written filter SQL for the field | 73 (42 are `step_N`) |
| `through_join_field` naming a filtered join (`open_note_links`, `open_note_tasks`) | Link set is a subset of a Connection, chosen by a condition | 23 |
| `read_only` / API `editable: false` with no `query`, `calculated_function`, or `summary` | Something else fills it | ~60 distinct names |
| `field_type: system_owned` on a writable field | Server or transcoder normally sets it | ~100 |
| Field present in JavaScript schema but missing from `schema_read` | Hidden per-user field | `read_by_current_user`, `password_proxy_confirm` |
| Name patterns: `*_current_user*`, `*_count`, `*_sum`, `open_*`, `last_*`, `*_at` paired with a checkbox | Usual magic naming | - |

`field_type: dynamic` turned out to mean "custom `sg_*` field", so it is not a
signal. Site preferences also hint at magic: `use_legacy_open_notes_ordering`
and `use_explicit_blocking_lock_for_time_logs_sum` exist only because these
fields have server logic.

## Confirmed magic (probed on the reference)

| Entity.field | What the server does | Writable? | Why suspicious |
| --- | --- | --- | --- |
| `<many>.open_notes` (23 types) | Linked Notes whose status is open. Closing the Note (`sg_status_list` → `clsd`) removed it immediately, while `notes` kept it. Items carry extra keys (`subject`, `created_at`). Task uses `NoteTask.open_note_tasks`, everything else `NoteLink.open_note_links`. | No (`is read only` fault) | Filtered `through_join_field`; read-only link with no query |
| `<many>.open_notes_count` | Count of the above (1 → 0 on close) | No | Schema calls it `summary` with a query, but it follows `open_notes`, not a normal summary |
| `Task.sibling_tasks` | Every Task on the same `entity`, including itself, whatever its Step | No | `read_only` + `has_custom_filter` |
| `Task.duration` | Derived from `start_date`/`due_date` and the work calendar (5 days → 2400 min); writing `duration` moves `due_date` instead | Yes | Editable but clearly schedule-driven |
| `Task.workload_assignee_count` | Number of `task_assignees` (1 vs 0) | No | Read-only number, no query |
| `Task.workload`, `workload_per_day`, `workload_per_day_per_assignee` | Filled from duration and assignees | No | Type `calculated` but only `workload` has a `calculated_function` |
| `Tag.usage` | Count of records tagged (0 → 1 after tagging a Shot) | No | `is_aggregate`, read-only |
| `<all>.cached_display_name` | Mirrors the display field (`code`/`name`/`content`). A direct write is **accepted and silently overwritten** with the display name. | Accepted, ignored | Editable on 112 types but never holds what was written |
| `Version.client_approved_at` / `client_approved_by` | Setting `client_approved` stamps now and the caller; clearing it nulls both. A direct `client_approved_at` write on create is kept until the next approval toggle. | Yes | Editable timestamp/user paired with a checkbox |
| `Playlist.locked_at` / `locked_by` | Setting `locked` stamps now and the caller | No | Read-only pair beside a checkbox |
| `Version.viewed_by_current_user` / `viewed_by_current_user_at` | Per-caller state; the creator reads as `read` with `_at` = creation time | List yes, `_at` no | `has_custom_filter` / `is_aggregate`, per-user name |
| `Playlist.media_center_viewed_by_current_user` / `_at` | Same as above for Playlists | List yes, `_at` no | Same |
| `Note/Ticket/Delivery.read_by_current_user` | Per-caller read state; creator reads `read`. Missing from `schema_read` entirely. | Yes | JavaScript-only field, `has_custom_filter` |
| `Note/Ticket/Delivery.reply_content` | Constant placeholder string ("Warning: If you see this displayed in the UI…") regardless of replies | Accepted, ignored | `has_custom_filter` |
| `TaskTemplate.task_count` | Count of template Tasks, returned as a **string** (`"1"`) | No | Has a query but a number field that returns text |
| `HumanUser.autodesk_account_status` | `"Not invited"` etc. from Autodesk identity | No | `is_derived` |
| `HumanUser.autodesk_pat_assigned` | Checkbox from Autodesk identity | No | `is_derived` |
| `Project.landing_page_url` | `/page/project_default?entity_type=Task&project_id=<id>` | No | Read-only URL, `fundamental` |
| `Page.current_user_can_see` | Per-caller visibility | No | `has_custom_filter`, `no_filtering` |
| `Attachment.filename` / `file_size` / `file_extension` | Derived from the uploaded file | No | Read-only, `system_owned`-style |
| `<52 types>.image_source_entity` | Record that supplies the thumbnail | No | Read-only `fundamental` |

### Confirmed magic (second round)

| Entity.field | What the server does | Writable? |
| --- | --- | --- |
| `Page.hits_last_month`, `last_accessed`, `accesses_by_current_user`, `last_accessed_by_current_user` | Aggregated from `PageHit`. **Creating a Page through the API logs a hit for the caller** (new Page reads 1 / now / 1 / now). Creating another `PageHit` by API raised `hits_last_month` to 2 but left `accesses_by_current_user` at 1. | No |
| `Page/Project/Playlist.current_user_favorite` | Per-caller flag; `update` stores it for the caller | Yes |
| `Project.last_accessed_by_current_user` | Per-caller. A direct write faults `CRUD ERROR #5 … Value is not legal`; the `update_project_last_accessed_by_current_user` RPC sets it to now | No (RPC only) |
| `Playlist.external_share_count` | Count of `PlaylistShare`s (0 → 1) | No |
| `PlaylistShare.access_key` | Random token generated on create | No |
| `HumanUser.contracts` | Reverse of `Contract.user`; a new Contract appeared immediately | No |
| `HumanUser/ClientUser.name` | Built from `firstname` + `lastname`. **Writing `name` splits it** into `firstname`/`lastname` ("Renamed Person" → `Renamed` / `Person`); writing `firstname` rebuilds `name` | Yes |
| `Task.split_durations` | Recomputed from `splits`: splits 5–6 Jan and 12–16 Jan gave `[2, 3, 5]` (working days in each split and gap), and `duration` dropped from 4800 to 3360 minutes with the gap excluded | No |
| `Ticket.time_logs_sum` | Sum of TimeLogs on the Ticket (0 → 90) | No |
| `PublishedFile.path_cache_storage` | Set automatically to the `LocalStorage` whose root matches `path.local_path`; filterable. A local path outside every storage **faults** `Path … doesn't match any defined Local Storage`. The `path` value comes back expanded with `local_storage`, `relative_path`, and all three OS paths. | Yes, but derived |
| `Note.publish_status` | State machine: `draft`, `pending_publication`, `published`. Notes default to `published`; `published → draft` and `draft → published` both fault (`Publish status can't go from …`). Draft Notes are hidden from searches. | Constrained |
| `Version.image` after `sg_uploaded_movie` upload | Uploading to `sg_uploaded_movie` (both a PNG and a real 1 s MP4) set `image` immediately | - |
| `LocalStorage/WorkDayRule.uuid` | Server-generated v1 UUID on create; writes fault `is read only` | No |
| `Status.system` | `false` for API-created Statuses and for `wtg`, `true` for some built-ins; read only | No |
| `Page.admin`, `system_owned`, `page_type`, `ui_category` | Set by the server on create (`canvas`, `reports`, `false`, `false`); `page_type` faults on create, `admin` on update | No |
| `EventLogEntry.session_uuid` | Read only even on create (`is read only`); null on events made through the API. API callers can't create EventLogEntries at all under the default Admin rules (`DENY create_entity`). | No |
| `Shot.step_N` pivot columns | Reading `step_N` through the API returns null even with a matching Task; a plain filter on it faults `of data type 'pivot_column' not supported in API`; but a dotted filter `step_N.Task.sg_status_list is ip` **works** and matched the Shot | No |

### Project dates and the Project Timeline app (`Phase`)

`Project.start_date`, `end_date`, and `duration` come from **`Phase`** records,
a hidden "system" entity type that the Project Timeline app creates. Probed by
enabling the app in *Apps → Manage Apps → Project Timeline* (site preference
`project_timeline_app_active`, left on), drawing a phase in the app, and then
editing Phases through the API.

- **Enablement:** while `project_timeline_app_active` is `no`, `Phase` is
  missing from `schema_read` and so is `Project.phases`. Existing Phases still
  set the three Project fields. Turning the app on makes `Phase` an API
  entity with `code`, `project` (mandatory), `start_date`, `end_date`,
  `milestone`, `color`, `description`, `notes`, `open_notes`, and
  `open_notes_count`. There is no `use_phases` preference.
- **What the app writes:** drawing a bar on a Project row and clicking *Add this
  Phase* sends a normal CRUD create of `Phase` (`code`, `project`, `start_date`,
  `end_date`, `color: "project"`, `milestone: false`). (The app's own hint says
  double-clicking makes a milestone; not tried.) The app reads Phases plus `EventLogEntry` rows for updates.
- **Aggregation:** `start_date` = earliest live Phase `start_date`, `end_date` =
  latest live Phase `end_date`, both including milestones; `duration` = days
  inclusive (`2026-12-06 .. 2026-12-22` → 17; one-day milestone → 1).
  Updates are immediate on phase create, date edit, retire (drops out), revive
  (comes back), and moving a Phase to another Project (both Projects recompute).
  No Phases → all three null. No `Shotgun_Project_Change` events are logged for
  these fields.
- **Phase validation:** create faults with `CRUD ERROR #6 … Invalid properties for
  new Phase: end_date is required` / `start_date is required` / `start_date must
  be before end_date`, and `missing 'project' attribute` without a project.
- **Milestones:** a milestone has one date. Created with `start_date`, `end_date`,
  and then `milestone`, **`end_date` wins** and `start_date` is overwritten
  (`09-01 .. 09-20` became `09-20 .. 09-20`); without an end date that order
  faults. Dates sent after `milestone` set both dates, and the last one wins.
- **`Project.phases` is writable** (schema says the field is editable) and is the
  reverse of `Phase.project`. Setting it to `[]` logged `Shotgun_Phase_Change
  project … removed` for each Phase, and those Phases then **stopped existing**:
  they vanished from `find` (live and `retired_only`), and `delete` faults
  `CRUD ERROR #3: Entity of type [Phase] with id=1 does not exist`. Setting it to
  a Phase from another Project moves that Phase.
- **Field order:** fields apply in request order. A milestone's two dates always
  move together, so the last date sent wins, and turning `milestone` on copies
  the end date over the start. `update` returns the dates that were sent, while
  the record keeps the dragged ones, and each step logs its own events.
- **Read-only, unsummarizable:** writes to the Project fields fault `is read
  only`. `summarize` offers no summary types for `duration`. Filters on them work
  against the computed value.

### Probed and *not* magic (plain stored values through the API)

- `Version.frame_count` / `frame_range` stayed null after setting
  `sg_first_frame`/`sg_last_frame`.
- `CutItem.cut_item_duration` and the `timecode_*_text` fields stayed null with
  in/out values set, and `cut_item_duration` accepts arbitrary writes. `Cut.duration`
  and Cut timecodes stayed null too.
- `Version.sg_path_to_frames`, `sg_first_frame`, `sg_last_frame`,
  `sg_frames_have_slate`, `sg_movie_aspect_ratio` store and return what was written.
- `Version.sg_uploaded_movie_mp4/_webm/_image/_frame_rate`, `uploaded_movie_duration`,
  `uploaded_movie_audio_offset_mp4`: nothing filled them within 90 s of uploading a
  real MP4, and `sg_uploaded_movie_transcoding_status` stayed `0`. The dev site
  appears to have no transcoder, so on a hosted site these are probably filled
  by the transcoder. They accept direct writes (`sg_uploaded_movie_frame_rate` → 99.0 stuck).
- `ClientUser.password_strength` stayed null after setting `password_proxy`, and
  accepts direct writes. Whatever fills it is client side.
- `PlaylistShare.access_count` (writable, stuck at 7), `last_accessed` (null),
  `revoked_at` (accepted on create as written).
- `PublishedFile.path_cache` stayed null on create from a local path and accepts
  any text.
- `Project.is_template_project` stayed `false` on a Project created with
  `is_template: true`. It probably marks the site's own template project, not
  `is_template`. `Project.is_demo` is read only and false.
- `HumanUser.merge_in_progress` and `autodesk_identity_invite_expiry_date` are null
  and read only (`merge_in_progress` write faults). Nothing reachable sets them.
- `<52 types>.image_blur_hash` was null on a fresh thumbnail after 25 s and on
  every record with an image sampled across Shot, Asset, Version, Project, Note,
  and Attachment (≈200 records). It's never populated on this site.
- `Icon.url` is an empty string on every Icon sampled; Icons can only be
  `permanent_status`/`custom_status`.

### Not probeable through the API

- `PermissionRuleSet.code`, `display_name`, `entity_type`, `parent_set`:
  read-only catalog rows; not written on purpose.
- `EventLogEntry.audit_trail`: null on every API-made event; nothing seen fills it.

### Implemented before this audit (not re-probed)

`Task.dependency_violation`, `inventory_date`, `TaskDependency.task_id`/`dependent_task_id`
(`dependency.rs`); `Task.time_logs_sum`, `time_vs_est`, `time_percent_of_est`
(`time_log.rs`); `Shot/Element.smart_*` and the smart display fields (`smart_cut.rs`).

### Fields with server-side filter logic (`has_custom_filter`)

`has_custom_filter` is set on `addressings_cc`, `addressings_to`,
`attachment_links`, `attachment_reference_links`, `note_links`,
`publish_event_links`, `tank_container_links`, `task_assignees`,
`task_reviewers`, `Software.user_restrictions`, `path_cache_storage`,
`reply_content`, `sibling_tasks`, `current_user_can_see`,
`viewed_by_current_user`, `media_center_viewed_by_current_user`,
`read_by_current_user`, and every `step_N` pivot column.

Probed: **there is no Group expansion**. With a Group containing the caller
assigned to a Task / addressed on a Note, `task_assignees is <me>`,
`task_reviewers is <me>`, `addressings_cc is <me>`, and `addressings_to is <me>`
all returned nothing; `is <group>`, `type_is Group`, `name_contains`, and
`task_assignees.Group.users is <me>` matched as for any polymorphic link. What
the custom filter does for these link fields is still unknown. It is probably
just the polymorphic join. For `step_N`, it's the dotted-only filter above.

## Types enabled for this audit

The dev site had these turned off and now has them on (left on):
AssetLibrary, Blendshape, Camera, Candidate, Delivery, DeliveryTarget,
Element, Launch, PhysicalAsset, PublishEventLink, PublishEvent, Reel, Release,
Revision, Scene, ShootDay, Slate, SourceClip, TankAction, TankContainer,
TankDependency, TankPublishedFile, TankType, TemerityNode, Ticket, Tool,
WatermarkingPreset. The Project Timeline app (`project_timeline_app_active`) was
also turned on, which makes `Phase` visible.
