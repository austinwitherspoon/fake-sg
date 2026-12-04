# TODO: 1:1 parity with Shotgun

Changes needed before `fake-sg` behaves exactly like a real Shotgun server. Each
item matches a difference listed in [COMPATIBILITY.md](COMPATIBILITY.md). When an
item is finished, remove it here and update that file.

## Reading fields

- [ ] Return values for field types that `find` currently rejects:
  - `summary` (e.g. `Asset.open_notes_count`)
  - `pivot_column` (e.g. `Asset.step_0`)
  - `calculated` (e.g. `Task.workload`)
  - `password`, which Shotgun returns as `"*******"`
  - `uuid` (e.g. `EventLogEntry.session_uuid`)
  - `footage` and `system_task_type`
  - every `serializable` field, not just `tracking_settings`, `filters`,
    `splits`, and `split_durations` (e.g. `EventLogEntry.meta`)
- [ ] Decide how clones capture values for computed fields (`summary`,
  `pivot_column`, `calculated`). These fields are metadata-only today, so they
  have to be stored at clone time or recomputed on read.

## Dotted paths

- [ ] Support dotted paths that end at a single-entity or multi-entity field,
  both as return fields (`entity.Shot.sg_sequence`, `entity.Shot.assets`) and as
  filters (`["entity.Shot.sg_sequence", "is", None]`).
- [ ] Support entity relations on a dotted link leaf: `type_is`, `type_is_not`,
  `name_is`, `name_contains`, `name_not_contains` (e.g. on `tasks.Task.entity`).
- [ ] For dotted return fields that go through a multi-entity link (e.g.
  `assets.Asset.code`), leave the key out of the result like Shotgun does,
  instead of returning a fault.
- [ ] Allow a multi-entity hop anywhere in a dotted filter, not only as the first
  hop (e.g. `entity.Shot.assets.Asset.code`).
- [ ] Allow more than one multi-entity hop in a dotted filter (e.g.
  `assets.Asset.shots.Shot.code`).
- [ ] Allow `is` / `is_not` `None` filters on dotted `image` and `color` fields.

## Fault text

- [ ] Use Shotgun's fault for filters on types it can't filter (`url`,
  `serializable`, `calculated`, `summary`), including dotted paths:
  `API read() <Entity>.<field>'s '<type>' data type cannot be used in a filter:`
  followed by the Ruby `pp` condition.
- [ ] Use Shotgun's fault for relations a dotted multi-entity filter doesn't
  allow (e.g. `not_between`), including its `Valid relations:` list.
- [ ] List the valid entity types in faults for invalid `entity_type` field values.
- [ ] Check the remaining `... is not implemented` faults against Shotgun and use
  its text wherever Shotgun also rejects the request.

## Writing fields

- [ ] Allow writes to `password`, `jsonb`, `footage`, and `uuid` fields where the
  schema marks them editable.
- [ ] Allow writes to every editable `serializable` field, not just
  `Project.tracking_settings`, `SavedFilter.filters`, and `Task.splits`.
- [ ] Allow writes to `color` fields on entities other than `Task`, `Project`,
  `Department`, and `Step`, with Shotgun's validation (e.g. `Status.bg_color`).
- [ ] Accept and store `timecode` values that are not integers, for both reads
  and writes, including dotted timecode values.

## Site permission rules

- [ ] Clone the site's permission rule sets and the role of each user and script.
- [ ] Enforce them on `create`, `update`, `delete`, and `revive`, using Shotgun's
  faults that name the rule (e.g. refusing `EventLogEntry` creation by human users
  and retiring an already retired Project).
- [ ] Decide whether reads also need permission filtering (hidden entities, fields,
  and projects).

## Task dependencies and scheduling

- [ ] Reject `TaskDependency` writes that would create a loop, with Shotgun's fault.
- [ ] Reschedule dependent Tasks when a Task's dates change, following the
  site's dependency settings.
- [ ] Support moving a split Task's `start_date` when it has no `duration`.
- [ ] Remove the clone-time ambiguity for precedence-1 site exceptions whose
  retired owners read as `None`.

## Reviving records retired before cloning

- [ ] Find out whether the event log or another API source shows which records
  were retired by a cascade before the clone. If it does, record that at clone
  time so `revive()` restores them like Shotgun.

## Files, uploads, and thumbnails

- [ ] Implement S3-style cloud uploads: `/upload/api_get_upload_link_info`,
  `/upload/api_get_upload_link_for_part`, `/upload/api_complete_multipart_upload`,
  and `/upload/api_link_file`, with local storage in place of S3. Advertise them
  in `info()` once they work.
- [ ] Remove or raise the 64 MiB per-request limit to match Shotgun.
- [ ] Implement the legacy `/upload/get_thumbnail_url` route.
- [ ] Add an optional clone mode that downloads Attachment files, thumbnails, and
  filmstrips, so cloned files can be downloaded and shared and cloned `image`
  URLs no longer point at the original site.
- [ ] Match Shotgun's thumbnail resizing pixel for pixel, if that's possible.

## Server info and authentication

- [ ] Return Shotgun's full `info()` payload (`full_version`, S3 flags,
  authentication settings, and the other site details), with values that match
  what `fake-sg` actually supports.
- [ ] Check passwords in `authenticate_human_user` and password logins. This needs
  test passwords stored per user, because clones can't copy real ones.
- [ ] Check script API keys.
- [ ] Issue real session tokens that are checked on later requests and expire.

## Unimplemented API methods

Each of these returns `501` today.

- [ ] Schema reads: `schema_read`, `schema_entity_read`, `schema_field_read`,
  `entity_types`, `schema`. The cloned metadata already holds the data.
- [ ] Schema changes: `schema_field_create`, `schema_field_update`,
  `schema_field_delete`. These need SQLite schema migrations.
- [ ] Aggregation and search: `summarize`, `text_search`.
- [ ] Notes and activity: `note_thread_read`, `activity_stream_read`. These need
  event log and activity records generated on writes.
- [ ] Following and subscriptions: `follow`, `unfollow`, `followers`, `following`,
  `user_subscriptions_read`, `user_subscriptions_create`.
- [ ] Navigation: `nav_expand`, `nav_search_entity`, `nav_search_string`.
- [ ] Other: `preferences_read`, `export_page`, `update_project_last_accessed`.

## Checks against a real site

- [ ] Check symmetric multi-entity links against a site that has one.
- [ ] Check month and year relative date filters at month-end boundaries.
- [ ] Check whether Shotgun has the same limits as `fake-sg` on relative date
  ranges (1,000 years) and calendar-week offsets (52,000), and match them.
