# Compatibility

`fake-sg` aims to match the
server behavior expected by the Python [`shotgun_api3`](https://developers.shotgridsoftware.com/python-api/reference.html)
client.

If your code calls an unsupported method, field, or filter, `fake-sg` returns an
error (`501 Not Implemented` or an API fault) instead of silently pretending it
worked.

**Supported** means `fake-sg` behaves like a real Shotgun server, including its
fault text. **Partial** means the method works, with the differences listed in
the notes and in the linked section. Requirements of the cloned database (such as
needing a full-data clone) are listed separately; they are not behavior
differences.

## Quick reference: `shotgun_api3` methods

### Reading and searching

| Method | Status | Differences from Shotgun |
| --- | --- | --- |
| `find`, `find_one` | Partial | Some field types can't be read or filtered, and some dotted paths are rejected. See [Finding and filtering records](#finding-and-filtering-records). |
| `summarize` | Not supported | Returns `501`. |
| `text_search` | Not supported | Returns `501`. |
| `note_thread_read` | Not supported | Returns `501`. |
| `activity_stream_read` | Not supported | Returns `501`. |

### Creating, updating, and deleting

| Method | Status | Differences from Shotgun |
| --- | --- | --- |
| `create`, `update` | Partial | Site permission rules are not emulated. Some field types can't be written. See [Creating, updating, and deleting records](#creating-updating-and-deleting-records). |
| `delete`, `revive` | Partial | Site permission rules are not emulated. `revive()` can't restore cascades for records that were already retired when the site was cloned. See [Deleting and reviving](#deleting-and-reviving). |
| `batch` | Partial | Batching itself matches Shotgun: requests run in order in one transaction, any fault rolls back the whole batch, and faults use Shotgun's text. Each request has the same differences as a standalone `create`, `update`, or `delete`. |

### Files, URLs, and thumbnails

| Method | Status | Differences from Shotgun |
| --- | --- | --- |
| `upload` | Partial | Files are always sent directly to `fake-sg` and stored in SQLite, with a 64 MiB limit per request. Cloud (S3) and multipart uploads are not supported. |
| `download_attachment`, `get_attachment_download_url` | Partial | Only files uploaded to `fake-sg` can be downloaded. Cloned Attachments have no file bytes. |
| `upload_thumbnail`, `upload_filmstrip_thumbnail` | Partial | 64 MiB limit per request. Pixel values of resized thumbnails can differ slightly from Shotgun's. |
| `share_thumbnail` | Partial | Can't share cloned filmstrips, which have no stored bytes. |

### Connection and login

| Method | Status | Differences from Shotgun |
| --- | --- | --- |
| `info` | Partial | Returns only `{"version": [7, 3, 0]}`. Shotgun also returns `full_version`, S3 upload flags, authentication settings, and other site details. |
| `get_session_token` | Partial | Returns a local placeholder token that records the caller's claimed identity. It does not prove that identity. |
| `authenticate_human_user` | Partial | **Does not check passwords.** Returns any active `HumanUser` with a matching login if the password is not empty. |
| `connect`, `close`, `set_session_uuid`, `add_user_agent`, `reset_user_agent` | Supported | These run inside the `shotgun_api3` client and need no server support. |

### Schema, schedules, and other APIs

| Method | Status | Differences from Shotgun |
| --- | --- | --- |
| `schema_read`, `schema_entity_read`, `schema_field_read`, `entity_types`, `schema` | Not supported | Returns `501`. |
| `schema_field_create`, `schema_field_update`, `schema_field_delete` | Not supported | Returns `501`. |
| `work_schedule_read`, `work_schedule_update` | Supported | Project and user queries, and all updates, need a full-data clone. See [Task scheduling and workday calendars](#task-scheduling-and-workday-calendars). |
| `preferences_read` | Not supported | Returns `501`. |
| `follow`, `unfollow`, `followers`, `following` | Not supported | Returns `501`. |
| `nav_expand`, `nav_search_entity`, `nav_search_string` | Not supported | Returns `501`. |
| `export_page`, `update_project_last_accessed`, `user_subscriptions_read`, `user_subscriptions_create` | Not supported | Returns `501`. |

---

## Finding and filtering records

### Matches Shotgun

Query options (`fields`, `order`, `limit`, `page`, `retired_only`,
`include_archived_projects`, and the `LATEST` / `CUT_SHOT_VERSIONS` filter
presets), result layout, and filtering match Shotgun for these field types:
`id`, `text`, `list`, `status_list`, `checkbox`, `number`, `float`, `currency`,
`duration`, `percent`, integer `timecode`, `date`, `date_time`, `entity_type`,
`jsonb`, `image`, `color`, single-entity, and multi-entity (including tags,
addressings, and reverse links). `url` fields and the serialized fields
`Project.tracking_settings`, `SavedFilter.filters`, `Task.splits`, and
`Task.split_durations` can be returned. Dotted fields work for any number of
single-entity hops, and dotted filters can also take one multi-entity hop.

### Differences

- **Fields that can't be read:** Requesting a field of one of these types returns
  a fault. Shotgun returns a value.
  - `summary` (for example, `Asset.open_notes_count`)
  - `pivot_column` (for example, `Asset.step_0`)
  - `calculated` (for example, `Task.workload`)
  - `password` (Shotgun returns `"*******"` for `HumanUser.password_proxy`)
  - `uuid` (for example, `EventLogEntry.session_uuid`)
  - `footage` and `system_task_type`
  - `serializable` fields other than the four listed above (for example,
    `EventLogEntry.meta`)
- **Dotted paths that end at a link field:** These return a fault. Shotgun
  returns the link value, or filters on it.
  - In returned fields, for example `entity.Shot.sg_sequence` and `entity.Shot.assets`.
  - In filters, for example `["entity.Shot.sg_sequence", "is", None]`, and
    `type_is` or `name_contains` on `tasks.Task.entity`.
- **Dotted returned fields through a multi-entity link:** A field such as
  `assets.Asset.code` returns a fault. Shotgun leaves the key out of the result
  instead.
- **Dotted filters:**
  - A multi-entity hop must be the first hop. `entity.Shot.assets.Asset.code`
    and `assets.Asset.shots.Shot.code` return a fault. Shotgun accepts both.
  - Filters on a dotted `image` or `color` field (for example,
    `["sg_sequence.Sequence.image", "is", None]`) return a fault. Shotgun
    accepts them.
- **Fault text:** Shotgun can't filter `url`, `serializable`, `calculated`, or
  `summary` fields, and `fake-sg` rejects them too. Its faults use its own
  messages (for example, `Filtering field "sg_uploaded_movie" is not implemented`
  instead of Shotgun's `... 'url' data type cannot be used in a filter`). This
  also applies to dotted multi-entity filters with relations that Shotgun doesn't
  allow there, such as `not_between`.
- **Timecode values:** `timecode` values that are not integers return a fault.
- **Date range limits:** Relative date ranges longer than 1,000 years (or the
  same span in smaller units) and calendar-week offsets over 52,000 return a fault.
- **Symmetric links:** Self-referencing multi-entity links are read in both
  directions. This has not been checked against a real site that has one.

---

## Creating, updating, and deleting records

### Matches Shotgun

Field validation and order, faults (including Ruby `pp` value echoes), results,
display names, IDs, and defaults match Shotgun. This includes multi-entity
`set`/`add`/`remove` modes, Connection entities, Shot smart cut fields, per-user
fields such as `read_by_current_user` and `current_user_favorite`, Note and Reply
publishing and read state, locked Playlists, unique Tag and Project names,
Booking and Contract date rules, and `url` writes that create linked Attachments.

### Differences

- **Site permission rules:** These are not emulated. `fake-sg` only checks each
  field's schema editability. For example, Shotgun refuses `EventLogEntry`
  creation by human users and retiring an already retired Project (with a fault
  naming the site's rule), but `fake-sg` allows both.
- **Fields that can't be written:** Writing a value other than `None` to these
  returns a fault. Shotgun accepts the writes where the field is editable.
  - `password` fields
  - `jsonb`, `footage`, and `uuid` fields
  - `serializable` fields other than `Project.tracking_settings`,
    `SavedFilter.filters`, and `Task.splits`
  - `color` fields other than `Task`, `Project`, `Department`, and `Step` `color`
  - `timecode` values that are not integers
- **Entity-type fault text:** Faults for invalid `entity_type` values leave out
  Shotgun's list of valid types.

### Deleting and reviving

Retirement, cascades, non-retireable types, unique-value checks on `revive()`,
and Connection rules match Shotgun. The differences are:

- **Site permission rules:** These are not emulated (see above).
- **Records retired before cloning:** `revive()` restores records that
  `fake-sg` retired as a side effect of another deletion. Shotgun's API doesn't
  expose why a record was already retired when you cloned the site, so those
  records are not restored by cascade. One exception matches Shotgun: reviving a
  `Project` restores project-owned records retired in the same second.

---

## Files, URLs, and thumbnails

- **Direct uploads only:** `info()` doesn't advertise S3 uploads, so
  `shotgun_api3` sends files directly to `fake-sg`, which stores them in SQLite.
  Each request is limited to 64 MiB. The cloud upload routes
  (`/upload/api_get_upload_link_info`, multipart parts and completion,
  `/upload/api_link_file`) and the legacy `/upload/get_thumbnail_url` route
  return `501`.
- **Cloned files:** Cloning doesn't copy file bytes. Cloned Attachments can't be
  downloaded, cloned filmstrips can't be shared, and cloned `image` URLs may
  still point to the original site.
- **Thumbnail processing:** Static thumbnails are resized to 232px-wide JPEGs,
  like Shotgun, but pixel values can differ slightly.

---

## Site preferences

Shotgun site preferences can change API results. `fake-sg` copies only
`hours_per_day` and behaves as if every other preference had its default value.
It does not support these preference-dependent behaviors (details in
[TODO.md](TODO.md#site-preferences)):

- The `api_max_entities_per_page` page-size maximum (5000 by default).
- Footage values formatted with `format_footage_fields` and `frames_per_foot`.
- The `tag_list` alias for `tags` (`enable_tag_list_translation`).
- `enable_strong_and_multi_entity_filtering`, which requires sibling dotted
  conditions on one multi-entity field to match the same linked record.
  `fake-sg` always lets each condition match a different linked record, which
  is Shotgun's default.
- `work_schedule_update` without `recalculate_field` always uses `due_date`.
  Shotgun uses `field_to_recalculate_on_task_schedule_changes`.
- Zero-working-day split segments (`enable_task_splits_with_zero_duration`).
- Rejecting entity types outside `valid_types` in fields with several allowed
  types (`enforce_type_validation_polymorphic_multi_entities_fields`).
  `fake-sg` accepts them, which is Shotgun's default.
- Cross-project link checks (`enable_projects_checks_on_entity_field_updates`).
- Adding a Booking's user to its project (`bookings_link_people_to_projects`,
  on by default).
- Default roles for new users and scripts (`user_default_permission_rule_set_id`,
  `script_default_permission_rule_set_id`). Shotgun always assigns one, so this
  differs even with default preferences.
- `https` and expiring signed URLs (`enable_ssl_urls`, `media_expiration`).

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
  - Setting a dependent Task's `start_date` pins it.
  - `dependency_violation` is updated the same way Shotgun does it.

**Requirement:** Writing Task dates, durations, splits, or dependencies, and
creating or changing `WorkDayRule` records, needs a full-data clone (`--all-data` /
`all_data=True`) so that the site calendar is complete. Without one, these
writes return a fault. Studio-wide `work_schedule_read` works on any clone.

**Clone edge case:** A precedence-1 exception whose owner has been retired
reads as having no owner. Cloning uses the site's `WorkDayRule` event log to
recover the owner, and leaves out rules that belong to a user or project. A
rule with no retained events is still matched against the source calendar.
Such a rule may affect site-wide precedence if the calendar can't tell it apart.

---

## Authentication, sessions, and user attribution

- **No real authentication:** Passwords, API keys, and session tokens are **not
  checked**. Any credentials let `shotgun_api3` connect.
- **Caller identity:** Author and per-user fields use the claimed `login` (ASCII
  case-insensitive) or `script_name` (case-sensitive), matched against active
  `HumanUser` or `ApiUser` records. Unknown callers leave author fields unset and
  see per-user fields as `unread` / `False`. Ambiguous names return a fault.

---

## Server basics

- **Running the server:** Use the standalone CLI binary or the Python package
  (`fake_sg.start_server`). Both load and validate the cloned SQLite schema on
  startup.
- **HTTP routes:** `GET /` returns `200 OK` (`Server running`). JSON-RPC requests
  use `POST /api3/json`, which also works under a base URL path prefix such as
  `/site/api3/json`. Shotgun routes that are not implemented return
  `501 Not Implemented`.
