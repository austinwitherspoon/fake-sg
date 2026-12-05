# TODO: 1:1 parity with Shotgun

Changes needed before `fake-sg` behaves exactly like a real Shotgun server. Each
item matches a difference listed in [COMPATIBILITY.md](COMPATIBILITY.md). When an
item is finished, remove it here and update that file.

## Fault text

- [ ] Create a record with default values when a raw `create` request has no
  `fields` key, as the source does for `Tag`, instead of faulting. Check whether
  an empty `fields` array behaves the same.

- [ ] Check the remaining `... is not implemented` faults against Shotgun and use
  its text wherever Shotgun also rejects the request.

## Filtering and sorting

- [ ] Sort by multi-entity fields. Shotgun accepts these sorts, but the order
  observed on a real site (links first, the same for both directions) needs more
  research.
- [ ] Match Shotgun's text sort collation exactly. `fake-sg` compares lowercase
  values.
- [ ] Apply dotted sorts when a query also sorts by a `calculated` field.
  Those queries sort in memory and ignore dotted sort paths.

## Site permission rules

`fake-sg` clones the human and script permission catalogs, including default
templates, and serves the preserved responses for fake-to-fake cloning. Its
generic data clone copies selected caller and role records and their links.
Reads partially enforce entity, field, conditional, and assigned-project rules
for the claimed caller, including linked values. Direct and batch creates also
check entity visibility and `create_entity` rules, and validate visibility of
the supplied Project for all project-scoped types. Direct and batch updates
enforce verified field, value, and conditional update rules. Delete and revive
enforce verified retirement and conditional retirement rules; `EventLogEntry`
also retains a hard-coded non-retireable rule.
[UNOFFICIAL_APIS.md](UNOFFICIAL_APIS.md) documents the web endpoints that read and
write permissions and the stored rule format. The steps below are in dependency
order.

### 1. Research on a real site

Record each answer in `scripts/capture_shotgun_queries.py` and the pickle
fixture, using synthetic roles and users. Don't use site IDs or names.

Preliminary observations on admin-derived disposable human and script roles (not yet
captured in the fixture): denying `see` on Asset caused direct Asset reads to
fault, and returned Task links and dotted Asset values became null. Dotted
filters through that Asset still evaluated normally. Denying Asset.description
omitted that field, including in dotted returns, and removed its direct and
dotted filter conditions; denying Task.entity likewise omitted the link and
its dotted returns and removed dotted conditions. These probes used an ID
condition to isolate the synthetic records. A matching conditional rule exposed
the record, and a nonmatching rule hid it and its linked values. The plain
current-user token resolved to either a human or script caller. A copied child
role did not pick up later parent changes. For both caller types,
Field tokens in entity values, including unknown field names, were compared
using the token's literal type and ID rather than the caller's linked values;
this was also observed for multi-entity conditions. A numeric
`logged_in_user_token.id` condition resolved a sole zero value to the caller's
ID, but retained nonzero and multi-value inputs literally. An
assigned-project-only human or script could see its assigned Project and
Asset, but not unassigned ones.
Linked unassigned entities became null or were removed from multi-links, while
dotted filters continued to evaluate them. A projectless Attachment remained
visible; projectless Tasks were visible only with `see_tasks_with_no_project`.
Existing projectless Notes stayed hidden even with `see_notes_with_no_project`.
They had no links, and the API also rejected both creating a Note without a
project and clearing its project after creation. For both caller types, denying
an intermediate Asset link omitted deeper dotted fields and ignored filters
through it. A denied sort field was ignored, while an allowed secondary sort
still applied.

For both caller types, read request validation rejects invalid operators and
values before entity or field visibility checks. Entity denials precede
deferred SQL faults; hidden direct and dotted filters do not raise their
deferred faults, including wrong-type existing link references. Visible filters
still raise deferred faults when another filter is hidden. These observations
are implemented and tested but not yet captured in the fixture.

For both caller types, create checks follow field and missing-project validation.
Entity visibility denials take precedence over create denials; an absent create
rule denies without naming a rule. Denied creates roll back, including batches.
Fields denied by `see_field` are omitted from successful create results.
Creates can return records excluded by `see_entity_condition`. With assigned
projects enabled, creating in an unassigned project faults after the create
permission check. Creating an Asset, Shot, Task, Version, Sequence, or Playlist
also faults if the supplied project is hidden by a Project visibility rule.
These cases and missing-project faults are implemented for both caller types;
the observations are not yet captured in the fixture.

For both caller types, direct updates honor field and value-specific denials.
Conditional update rules see changes from earlier fields in the request, but
the current field's old value. The tested status-transition request stores a
specific condition for the allowed target and a generic deny condition for
other targets. Delete and revive first check entity and record visibility, then
retirement rules and conditions. Their denials also roll back batches. These
observations are not yet captured in the fixture.

For both caller types, updating an accessible Asset can move it to an
unassigned or hidden Project, and the update result returns the new link even
when later reads hide the record or Project. Updates to Task.entity and
Version.entity similarly return a hidden Asset link, while Task creation
returns it as null. Explicitly setting or removing a hidden Task assignee is
rejected on create or update, including conditionally hidden users; clearing
the list succeeds. A denied batch rolls back earlier updates. These cases are
implemented and tested but not yet captured in the fixture.

For both caller types, creating an Asset with a URL-valued field creates a
linked Attachment and checks both `see_entity` and `create_entity` on
Attachment. The same Attachment create check applies when a URL field is
updated. Denials roll back the owner and any side-effect records. These cases
are implemented and tested but not yet captured in the fixture.

For both caller types, `summarize` faults on denied entity types, excludes
invisible records, omits hidden summary and grouping fields, and ignores
hidden-field filters. Inaccessible single-link groups retain the link ID with
an empty name, while dotted summaries can still use the linked record.
`text_search` excludes inaccessible entities and records, but continues to
evaluate hidden-field filters and search linked names. These observations are
implemented but are not yet captured in the fixture. The tested entity and
field visibility denials do not change schema-read metadata.

- [ ] Rule precedence: capture the observed generic, entity-specific, and
  field-specific read cases, and investigate field-value-specific, conditional,
  and same-level conflicts.
- [ ] Inheritance: how a role with `parent_set_id` (e.g. Vendor → Artist) merges
  its parent's rules, and whether a child rule overrides the parent or adds to it.
- [ ] Conditional rules: capture the observed `see_entity_condition` behavior,
  and investigate retirement conditions and other `allow` / `retrieve_value`
  combinations, including `retrieve_value: "null"`.
- [ ] Current-user tokens: capture the observed plain and field-token behavior
  for human and script callers, and investigate other caller fields.
- [ ] Read behavior: capture the observed entity, conditional, field, link,
  dotted-filter, and sorting results; investigate remaining combinations.
- [ ] Project scoping: capture the observed assigned-project and projectless
  Task behavior, and investigate other entity types and projectless Notes.
- [ ] Write faults: capture the observed create, update-field, status-value,
  conditional, batch, retire, and revive denials and conditions in the fixture.
  Investigate `update_field_values` transitions and remaining write cases.
  One known format is
  `API {method}() CRUD ERROR #4: Entity of type X can not be {verb} by this user. Rule: <Role> -- PermissionRule <id>: DENY <rule_type> FOR <params>`.
- [ ] Script (`ApiUser`) permissions: capture the observed read behavior.
  Script roles without a `sudo` rule are refused `sudo_as_login` with
  `The script does not have permission to 'sudo': <hidden login>` (fake-sg
  uses the script name).
- [x] Advanced rules that affect the API: `api_access`, `bulk_import`, and
  `export_csv` had no API effect for human or script callers (logins,
  existing sessions, reads, summaries, creates, batches). An allowing
  `create_toolkit_events` rule lets a caller create `Toolkit_`-prefixed
  (case-sensitive) EventLogEntries, including in batches, even when
  `create_entity` denies EventLogEntry; other events follow `create_entity`.
- [ ] Capture the observed immediate effect of rule edits on existing sessions
  and investigate caching of role assignments and inherited rules.

### 2. Clone permissions

Roles, rule types (with their names and `parameter_names`), and rules are
stored in separate tables (`src/permissions.rs`), and the original
permission-page responses, including unfamiliar properties, round-trip exactly.
Field permission summaries are cloned separately when available. Data clones
copy human and script role links, including users assigned to default
templates, and retired `PermissionRuleSet` records. Cloning
also fetches site preferences from `/preferences/get_prefs`, with a fallback and
warning if unavailable.

### 3. Rule engine

The read engine resolves the claimed caller's role on each read and compiles
supported `see_entity_condition` filters, substituting the plain current-user
token. It also checks entity and field rules using the observed precedence.

- [x] Resolve inheritance and precedence: copied roles are snapshots (later
  parent changes don't apply), equally specific allow/deny rules resolve to
  the deny as the source did for a copied manager template, and copies number
  rules in listed order. Rules are read per request, so no cache is needed.
- [x] Extend rule evaluation beyond reads to actions, field values, and record
  conditions, returning matching rules for denial faults (creates, updates,
  retirement, schema edits, schedules, follows, and downloads).
- [x] Support the conditions cloned roles use: `logged_in_user_token` values,
  `logged_in_user_token.id`, and the Page condition on the computed
  `current_user_can_see` field (approximated from reference comparisons; see
  `COMPATIBILITY.md`). Other current-user field tokens did not appear in the
  reference site's rules.
- [x] `update_field_values` transitions: repeated requests, null and empty
  lists, and null statuses were probed and are stored as the source stores
  them; the engine enforces the stored conditions against the old value.
- [x] Unit-test precedence, generic entity checks, token substitution, and the
  Page condition (`src/shotgun_api/permissions.rs`); inheritance is covered by
  role copy tests, since roles are snapshots.

### 4. Caller identity

The engine needs a trustworthy caller. This depends on
[Server info and authentication](#server-info-and-authentication).

- [x] Extend claimed-caller enforcement beyond reads and writes: schema field
  edits check `DisplayColumn` rules, `work_schedule_update` checks
  `create_entity` on `WorkDayRule`, and `follow` checks the follower's
  visibility, as observed. Identities (including `sudo_as_login` targets) are
  authenticated only when the server is started with authentication.
- [x] Direct HTTP routes: uploads use their form credentials, web pages and
  `/file_serve` use the `_session_id` cookie (downloads without one stay open
  because `shotgun_api3` never sends it to a server on a port), and thumbnail
  URLs need no caller.

### 5. Enforce writes

- [x] `create`: enforce entity visibility and create rules for human and script
  callers, including batch rollback and verified project visibility checks.
- [x] `update`: enforce the verified field and status-value rules and conditional
  rules in field order for human and script callers, including batch rollback.
- [x] `delete` / `revive`: enforce the verified entity visibility, retirement,
  and conditional retirement rules for human and script callers.
- [x] Preserve verified update results when moving an Asset into an inaccessible
  project or updating a single link to a hidden entity.
- [x] Reject inaccessible `Task.task_assignees` in create and update inputs,
  including conditional visibility and batch rollback.
- [x] `create`: verify fields set by defaults. Direct field and status-value
  `update_field` denials do not prevent default values from being applied.
  Entity visibility and `create_entity` checks also apply in batches.
- [x] Check Attachment visibility and create permission for URL-field
  Attachment side effects on owner create and update.
- [x] `create` project visibility: check the supplied Project for project-scoped
  types. Confirmed against the source for Asset, Shot, Task, Version, Episode,
  and Note, for both human and script callers.
- [x] `create` TaskTemplate exception: a Task can be created without a Project
  from a TaskTemplate even when the caller cannot see Projects.
- [x] `create` project visibility: the source denied hidden-Project creates for
  every type in the project-scoped helper, including Shot, Asset,
  Version, Episode, Playlist, PublishedFile, Composition, Level, Cut, CutItem,
  Performer, Mocap, Routine, Task, Note, TimeLog, and FilesystemLocation types.
  Synthetic tests cover both human and script callers.
- [x] `create` URL side effects: URL-valued fields check Attachment visibility
  and create permission.
- [x] Upload-created records: upload endpoints bypass CRUD permissions for
  Attachment and Tag creation, as observed for uploads and thumbnails.
- [ ] `create` Tag side effects: check `tag_list` translation when enabled.
  The reference site used for probing has that preference disabled.
- [x] `update` project visibility: changing Asset, Episode, or Note to an
  inaccessible Project succeeds and returns the submitted link.
- [x] `update`: remaining precedence and non-URL side effects. An entity-level
  update condition still applies to a field with its own allow, a field-level
  condition replaces the entity-level one, and an explicit deny is reported
  before conditions. Multi-entity updates ignore the Connection's create and
  retire rules and the linked side's update rules (`Playlist.versions`).
- [x] Reject inaccessible targets on multi-entity `set`, `add`, and `remove`
  writes, including `Shot.assets` and polymorphic `Note.note_links`; clearing
  the list remains allowed.
- [x] `delete` / `revive`: match the observed non-retireable behavior for
  `EventLogEntry`, `PageHit`, and `PageSetting`.
- [x] Project deletion cascades to its Asset, and Asset deletion cascades to
  its Task, Version, Note, and Reply; TaskTemplate deletion cascades to its
  Tasks. Each was verified when the caller was denied direct retirement of the
  affected child type.
- [x] Cascade permissions for other parents: deleting a Shot, Sequence,
  Episode, Version, Note, Playlist, Task, or Asset retires (and revive
  restores) its Tasks, Versions, Notes, Replies, TaskDependencies, and
  Connections even when the caller is denied retiring those child types.
- [x] `batch`: a permission denial anywhere rolls back the whole batch.
- [x] Uploads and thumbnails: confirmed that upload endpoints bypass the
  `update_field` rule for the target field.


### 6. Enforce reads

Supported entity and conditional rules filter direct and linked reads;
`see_field` denials omit returned fields and remove filters and sort keys,
including dotted paths.

- [x] Cover conditional, validation-precedence, inherited-role snapshot, and
  linked-read cases verified for both caller types.
- [x] Extend project-assignment rules to project-bearing schema entities and
  implement observed projectless behavior for Tasks, Notes, Attachments,
  Bookings, WorkDayRules, and Pages.
- [x] Apply the verified entity, record, field, and linked-name cases to
  `summarize` and `text_search` for human and script callers.
- [x] Verify that entity, field, and assigned-project rules do not filter schema
  reads.
- [x] Apply the verified validation and deferred-fault precedence to hidden
  direct and dotted filters and denied entities for both caller types.
- [x] Verify multi-link summary groups and search behavior, and schema reads
  under entity, field, and assigned-project rules.

### 7. Web permission endpoints

These let frontend tests and backend containers change rules the same way the
real UI does. Reproduce the documented request and response shapes and quirks,
but not the hazards that corrupt data. Web pages require the `_session_id`
cookie, ignore `csrf_token`, and check `set_permissions` / `admin_ui_access`
for the session's caller (`src/shotgun_api/web.rs`).

- [x] Serve `GET|POST /page/simple_global_permissions` from cloned catalogs.
- [x] Serve `POST /page/get_permissions` from cloned rule groups.
- [x] Serve `POST /page/permissions_for_entity_type` from cloned summaries.
- [x] Clone and serve `GET /permissions/fields_data/{entity_type}`, including
  default roles and fake-to-fake cloning.
- [x] Recompute the `/permissions/data` and `/permissions/fields_data` summaries
  from the rules and the current schema (`src/permissions/summaries.rs`).
- [x] Implement `POST /page/set_permissions` for entity, field, conditional,
  status transition, app, admin menu, and advanced rules, with the source's
  responses, error messages, and partial application.
- [x] Implement `delete_permission_rule`, `new_group` / `new_permission_group`,
  `rename_permission_group`, `reset_group` / `reset_permission_group`, and
  `retire_permission_group` with user retargeting, keeping `PermissionRuleSet`
  records in step (`src/shotgun_api/web/roles.rs`).
- [x] Reject an empty role name and a null-entity `update_field_condition`
  instead of copying the real server's broken results (noted in
  `COMPATIBILITY.md`).
- [x] Support the `permissions` payload in `POST /preferences/update_prefs`,
  and apply `display_name_*` preferences to the permission page's entity
  names and order (`schema_entity_read` already applies them).
- [x] Keep the engine in sync after every web write: callers' roles and rules
  are read from SQLite on each request, so edits apply to the next request.

### 8. Tests and documentation

- [ ] Add HTTP tests for remaining web endpoint shapes and error cases from
  `UNOFFICIAL_APIS.md`; preference and cloned permission-data tests exist.
- [ ] Capture and replay reference denial faults for each rule type and the
  read-filtering results. Synthetic `shotgun_api3` tests already cover the
  implemented read rules, including human and script callers.
- [ ] Update `COMPATIBILITY.md`, `README.md`, and the Python module docs
  (`PYTHON_MODULE_DOC`) with how to clone, enable, and edit permissions.
- [ ] Mark each endpoint in `UNOFFICIAL_APIS.md` as implemented or not as it lands.

## Site preferences

Cloning now copies all site preferences from `/preferences/get_prefs` (redacting
sensitive values such as serial keys, credentials, certificates, and email
addresses), serves `GET|POST /preferences/get_prefs`, `POST /preferences/update_prefs`,
and `preferences_read`, and enforces `hours_per_day`, `api_max_entities_per_page`,
`format_footage_fields`, `frames_per_foot`, `enable_tag_list_translation`,
`enable_strong_and_multi_entity_filtering`,
`field_to_recalculate_on_task_schedule_changes`,
`enable_task_splits_with_zero_duration`,
`enforce_type_validation_polymorphic_multi_entities_fields`,
`enable_projects_checks_on_entity_field_updates`,
`bookings_link_people_to_projects`, `user_default_permission_rule_set_id`,
`script_default_permission_rule_set_id`, and `use_<entity>s` on reads and writes.

Remaining preference-related items that depend on unimplemented features:

- [ ] `enable_ssl_urls` and `media_expiration`: `fake-sg` keeps using the
  request scheme (`http`) so local attachment/thumbnail downloads work without
  TLS; decide if signed/expiring URLs should ever be emulated.
- [ ] `generate_events_on_join_model_deletion`: adds Connection change and
  retirement EventLogEntries when a multi-entity link is removed. This only
  matters once writes generate event log entries.
- [ ] `has_tasks` / `has_notes` / `has_versions` / `has_publishes` effects on
  `schema_*_read` (`display_name_<entity>` and `use_<entity>s` are applied).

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
- [ ] Accept thumbnail uploads that can't be decoded, as Shotgun does (for
  example, a PNG with a bad checksum), instead of returning an error.

## Server info and authentication

- [ ] Find out whether `session_expiry` measures idle time or session age.

## Schema reads

- [ ] Investigate schema-read permission combinations beyond the tested entity
  and field denials, which leave schema metadata unchanged.

## Unimplemented API methods

Each of these returns `501` today.

- [ ] Notes and activity: `note_thread_read`, `activity_stream_read`. These need
  event log and activity records generated on writes.
- [ ] Navigation: `nav_expand`, `nav_search_entity`, `nav_search_string`.
- [ ] Other: `export_page`, `update_project_last_accessed`.

## Checks against a real site

- [ ] Check symmetric multi-entity links against a site that has one.
- [ ] Check month and year relative date filters at month-end boundaries.
- [ ] Check whether Shotgun has the same limits as `fake-sg` on relative date
  ranges (1,000 years) and calendar-week offsets (52,000), and match them.
