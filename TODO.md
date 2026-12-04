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

Today `fake-sg` only checks schema editability and fakes one hard-coded rule
(`DENY retire_entity FOR entity_type => EventLogEntry` in `write.rs`).
[UNOFFICIAL_APIS.md](UNOFFICIAL_APIS.md) documents the web endpoints that read and
write permissions and the stored rule format. The steps below are in dependency
order.

### 1. Research on a real site

Record each answer in `scripts/capture_shotgun_queries.py` and the pickle
fixture, using synthetic roles and users. Don't use site IDs or names.

- [ ] Rule precedence: when several rules match (generic vs. entity-specific vs.
  field-specific vs. field-value-specific vs. conditional), which one wins? Does
  deny beat allow at the same level?
- [ ] Inheritance: how a role with `parent_set_id` (e.g. Vendor → Artist) merges
  its parent's rules, and whether a child rule overrides the parent or adds to it.
- [ ] Conditional rules: are `see_entity_condition` and `retire_entity_condition`
  conditions the records the user *may* see/retire, or the ones they *may not*?
  Check how `allow: false` and `retrieve_value` interact, including
  `retrieve_value: "null"`.
- [ ] Current-user tokens: confirm that `logged_in_user_token` and
  `logged_in_user_token.<field>` resolve to the caller, and record what happens
  for script callers.
- [ ] Read behavior: what `find` returns for a hidden entity type (fault or
  empty?), for records hidden by a condition (silently filtered?), and for a
  hidden field that is requested or filtered (left out, `None`, or fault?).
- [ ] Project scoping: `see_assigned_projects_only`, `see_tasks_with_no_project`,
  and `see_notes_with_no_project`.
- [ ] Write faults: capture the exact text of each denial type (create, update a
  field, update a status value, `update_field_values` transitions, retire,
  revive, conditional variants, and batch). The known format is
  `API {method}() CRUD ERROR #4: Entity of type X can not be {verb} by this user. Rule: <Role> -- PermissionRule <id>: DENY <rule_type> FOR <params>`.
- [ ] Script (`ApiUser`) permissions: confirm they use the same engine with
  `api_admin`-style roles, and what `sudo_as_login` changes (the human's role,
  the script's, or both, and the `sudo` rule).
- [ ] Advanced rules that affect the API: `api_access` (refusing API logins),
  `sudo`, `create_toolkit_events`, `bulk_import`, `export_csv`. Rules that only
  affect the UI can be stored without being enforced.
- [ ] Find out whether the `PermissionRuleSet` records and users' roles are
  cached. Does a rule change apply immediately to existing sessions?

### 2. Clone permissions

- [ ] During cloning, fetch `/permissions/data/HumanUser` and
  `/permissions/data/ApiUser` with the same `_session_id` approach as
  `/page/reload_schema`. Fetch the system-default templates from
  `reset_to_default` too. Skip this with a warning when the cloning credentials
  aren't an admin.
- [ ] Store raw rules losslessly in new tables (for example
  `_fake_sg_permission_rules`: id, rule set id, rule type, `parameter_1`–`4`,
  `allow`, `retrieve_value`). Store rule types and their `parameter_names`
  separately, so unfamiliar rule types survive a round trip like unfamiliar
  schema metadata does.
- [ ] Copy the `PermissionRuleSet` records as normal entity rows (they are
  API-readable) and each `HumanUser` / `ApiUser` `permission_rule_set` link,
  including retired rule sets.
- [ ] Optionally clone site preferences from `/preferences/get_prefs`, which
  the permissions page and the entity-enable flags (`use_*`) depend on.

### 3. Rule engine

- [ ] Add a `permissions` module that loads rule sets and rules once per server
  (plus a reload hook for web edits) and resolves a caller's effective rules
  through parent inheritance.
- [ ] Answer "can this caller do action X on entity type E / field F / value V
  for record R?" using the precedence found in step 1. Return the matching
  rule so faults can name it.
- [ ] Evaluate conditional rules by compiling `retrieve_value` with the existing
  read filter compiler, so dotted paths and every supported relation work the
  same as in `find`. Substitute current-user tokens before compiling.
- [ ] Handle `update_field` rules with `field_value` (status values) and the
  `update_field_values` transition rules (`update_from` / `update_to`).
- [ ] Unit-test precedence, inheritance, and token substitution against the
  research results.

### 4. Caller identity

The engine needs a trustworthy caller. This depends on
[Server info and authentication](#server-info-and-authentication).

- [ ] Until authentication is real, enforce rules for the claimed caller
  (`identity.rs` claims, `sudo_as_login`) and document that the identity isn't
  verified.
- [ ] Decide which identity is used by direct HTTP routes (uploads, thumbnails,
  web endpoints) and by `_session_id` cookies.

### 5. Enforce writes

- [ ] `create`: check `create_entity` and the `update_field` rules for every
  field supplied, including fields set by defaults or side effects only if
  Shotgun checks them.
- [ ] `update`: check `update_field` / `update_field_condition` per field,
  status-value rules, and transition rules, evaluating conditions against the
  record's current values (confirm before or after the update in step 1).
- [ ] `delete` / `revive`: check `retire_entity` / `retire_entity_condition`.
  Replace the hard-coded `EventLogEntry` fault with the cloned rule (using its
  real rule ID and role name).
- [ ] `batch`: a denial anywhere rolls back the whole batch, like other faults.
- [ ] Uploads and thumbnails: check the `update_field` rule for the target field.

### 6. Enforce reads (if step 1 shows Shotgun does)

- [ ] Hide entity types without `see_entity`, and filter records with
  `see_entity_condition` by adding the condition to the query's SQL.
- [ ] Hide `see_field`-denied fields in returned fields, dotted returned fields,
  and filters, using Shotgun's observed behavior.
- [ ] Apply project-assignment rules.
- [ ] Apply the same rules to `summarize`, `text_search`, and the schema read
  methods once those exist (Shotgun may hide denied entities and fields from
  `schema_*_read`).

### 7. Web permission endpoints

These let frontend tests and backend containers change rules the same way the
real UI does. Reproduce the documented request and response shapes and quirks,
but not the hazards that corrupt data.

- [ ] Accept the `_session_id` cookie (from `get_session_token`) on non-JSON-RPC
  routes, and ignore `csrf_token` like the observed server does.
- [ ] Reads: `GET /permissions/data/{entity_type}`,
  `GET /permissions/fields_data/{entity_type}`,
  `GET|POST /page/simple_global_permissions`, `POST /page/get_permissions`,
  `POST /page/permissions_for_entity_type`. All of them derive the summary maps
  (`entity_permissions`, `*_restricted`, `update_field_generic_exceptions`,
  field `see` / `update`) from the raw rules.
- [ ] Writes: `POST /page/set_permissions` (upsert by rule key, the request ↔
  stored rule type mapping, and the documented `error_message` cases),
  `POST /page/delete_permission_rule`, `POST /permissions/new_group` and
  `/page/new_permission_group`, `POST /page/rename_permission_group`,
  `POST /permissions/reset_group` and `/page/reset_permission_group`,
  `POST /page/retire_permission_group` (with retargeting users).
- [ ] Reject an empty role name and a null-entity `update_field_condition`,
  instead of copying the real server's broken results. Note both in
  `COMPATIBILITY.md`.
- [ ] Site preferences: `GET|POST /preferences/get_prefs` and
  `POST /preferences/update_prefs`, including the `permissions` payload and
  `use_*` / `display_name_*` effects on `schema_entity_read`.
- [ ] Keep the engine's in-memory rules in sync after every web write.

### 8. Tests and documentation

- [ ] HTTP tests for each web endpoint's shapes and error cases from
  `UNOFFICIAL_APIS.md`.
- [ ] `shotgun_api3` tests that replay the captured denial faults for each rule
  type, and the read-filtering results, with a synthetic schema and roles
  (extend `standard_schema.json` or add a permissions fixture).
- [ ] Update `COMPATIBILITY.md`, `README.md`, and the Python module docs
  (`PYTHON_MODULE_DOC`) with how to clone, enable, and edit permissions.
- [ ] Mark each endpoint in `UNOFFICIAL_APIS.md` as implemented or not as it lands.

## Site preferences

The clone copies only `hours_per_day`. These site preferences were observed to
change API results on a real site. Clone them (through `preferences_read` or
`/preferences/get_prefs`) and follow them.

- [ ] `api_max_entities_per_page` (default 5000): reject larger pages with
  `API read() 'paging' 'entities_per_page' > 5000 (maximum):` plus the Ruby `pp`
  of the paging hash. `fake-sg` has no maximum today.
- [ ] `format_footage_fields` and `frames_per_foot`: footage fields store a
  frame count. Reads return it formatted with the preference (`"10-05"`,
  `"10+5"`, `10'5"`, `"10.3125"`, or the integer frame count for `165`). Writes
  accept any of those forms and convert them with the current `frames_per_foot`.
  Filters compare frame counts (an integer matches, a formatted string does
  not). This is part of the existing "return and write `footage` fields" items.
- [ ] `enable_tag_list_translation` (default `yes`): `tag_list` is accepted as an
  alias of `tags` in return fields and filters, and the result key is
  `tag_list` (requesting both returns only `tag_list`). With the preference off,
  `tag_list` is dropped from return fields and faults in filters.
- [ ] `enable_strong_and_multi_entity_filtering` (default `no`): when it is on,
  sibling dotted conditions in an `and` group that go through the same
  multi-entity field must all match the same linked record. When it is off, each
  condition can match a different linked record. `fake-sg` compiles each
  condition to its own `EXISTS`, which matches the default. Supporting the
  preference means merging sibling conditions on the same route into one
  `EXISTS`.
- [ ] `field_to_recalculate_on_task_schedule_changes` (default `due_date`):
  `work_schedule_update` without `recalculate_field` uses this preference.
  `fake-sg` always uses `due_date`. With `duration`, a new non-working day
  shortened a Task's duration instead of moving its due date.
- [ ] `enable_task_splits_with_zero_duration` (default `no`): when it is on, a
  split segment with no working days is accepted instead of faulting with
  `The split date segment N has 0 working days`. Tasks saved that way make later
  reschedules fail if the preference is turned off again.
- [ ] `enforce_type_validation_polymorphic_multi_entities_fields` (default `no`):
  with the default, Shotgun *accepts* entity types outside `valid_types` in
  polymorphic multi-entity fields (for example a `Step` in `Note.note_links`).
  With it on, it faults with `Invalid entity type: Step`. `fake-sg` only checks
  types for fields with exactly one allowed type, which matches the default.
  Supporting the preference means also checking fields with several allowed
  types.
- [ ] `enable_projects_checks_on_entity_field_updates` (default `no`): when it is
  on, linking a record from another project (multi-entity or single-entity, such
  as `Task.entity`) faults with `Value is not legal.`
- [ ] `bookings_link_people_to_projects` (default `yes`): creating a `Booking`
  adds its user to the project's `HumanUser.projects`. `fake-sg` doesn't do this
  even with the default.
- [ ] `user_default_permission_rule_set_id` and
  `script_default_permission_rule_set_id`: new `HumanUser` and `ApiUser`
  records created without a `permission_rule_set` get this role (Artist and
  API Admin on the test site). The schema's `default_value` is `None`, so this
  default comes only from the preferences. `fake-sg` sets no role.
- [ ] `enable_ssl_urls`: switches `image`, `filmstrip_image`, and Attachment
  `url` values to `https`. `media_expiration` sets the `Expires` time on signed
  image URLs. Decide whether `fake-sg`'s URLs should follow these or keep using
  the request scheme.
- [ ] `generate_events_on_join_model_deletion`: adds Connection change and
  retirement EventLogEntries when a multi-entity link is removed. This only
  matters once writes generate event log entries.
- [ ] `use_<entity>s`, `display_name_<entity>`, and `has_tasks` / `has_notes` /
  `has_versions` / `has_publishes` change the schema: disabled entity types
  disappear from `schema_*_read`, and reading one faults with
  `invalid/missing string entity 'type'` and the valid type list. `has_*`
  changes `valid_types` (for example `Task.entity`). The clone captures the
  schema as it was, so this only matters if preferences become editable in
  `fake-sg`.
- [ ] `preferences_read`: with `prefs: []`, it returns only the preferences in
  `api_visible_whitelisted_prefs`, with yes/no values as booleans and without a
  `results` wrapper. Preferences in `api_hidden_whitelisted_prefs` (for example
  `timecode_framerate` and `language`) are returned only when named. Unknown
  names are omitted. A missing `prefs` faults with `'prefs' must be an array.`

These preferences had no API effect in the tests:
- `duration_units` and `week_end_day`
- `timecode_framerate` (timecode values are unchanged)
- `format_float_fields*` (floats are always stored to six decimals) and the
  other `format_*` display preferences
- `substitute_sort_fields_for_entity_groups` (Step sorting is unchanged)
- `crud_strict_bubbled_field_parser`, `big_data_mode_entity_types`,
  `max_batch_size`, `log_all_api_requests`, `language`,
  `sync_task_names_to_step`, `api_access_query_fields` (tested on a summary
  field only), and `cut_item_rate_source` (CutItem values are stored exactly as
  written, even when the Cut and Version frame rates differ)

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
