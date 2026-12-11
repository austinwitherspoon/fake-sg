# Unofficial web APIs

This file documents backend HTTP endpoints that the Shotgun / ShotGrid / Flow
Production Tracking web app calls but `shotgun_api3` does not expose. fake-sg
already uses `/page/reload_schema` (the "JavaScript schema") during site
cloning, and implements the legacy `/upload/get_thumbnail_url` route. Each
endpoint heading says whether fake-sg implements it: every permission and site
preference endpoint below is implemented, and the related preference endpoints
that were not exercised are not.

Everything here was observed by reading the shipped 
JavaScript bundles and calling the endpoints directly. It
documents server behavior, not the browser UI. "Observed" means a real request
and response were checked. "From source" means the request shape comes from the
bundled JavaScript and was not fully exercised.

## Common conventions

### Authentication

These endpoints use the web session cookie, not JSON-RPC credentials. A session
from the official API works:

1. Call the JSON-RPC method `get_session_token` on `/api3/json` with user
   credentials. The result is `{"session_id": "...", "user_type": "HumanUser", "user_id": 89}`.
2. Send that value as the `_session_id` cookie on every request.

Without a valid session, endpoints return `302` to
`/user/login?return_path=...`. The `return_path` is the request path and query,
except that `/permissions/data/{type}` and `/permissions/fields_data/{type}`
leave out the type segment. This is the same approach as
`SiteClient::fetch_schema` in `src/schema_clone.rs`. fake-sg requires the
cookie on these pages in both authentication modes.

Reads such as `/permissions/data` work for any signed-in user. Role edits
(`set_permissions`, `delete_permission_rule`, `new_group`, `reset_group`,
`rename_permission_group`) need an allowing `set_permissions` rule, and site
preferences and `retire_permission_group` need `admin_ui_access`. A caller
without the rule gets `{"error_message": "User doesn't have permission to set
permissions."}` (HTTP 200) from `set_permissions` and `delete_permission_rule`,
the same text as `{"status": "error", "error": ...}` (HTTP 400) from the other
role edits, a `302` to `/page/bad_request?...&warning[message_type]=page_forbidden`
from `get_prefs`, and HTTP `401` with a blank page from `update_prefs`
(observed). The legacy `new_permission_group` and `reset_permission_group`
refused a caller that had both rules.

### CSRF

The web app sends `csrf_token=<value of the csrf_token cookie>` as a form
parameter on every write. Requests made with a `get_session_token` session were
accepted with no `csrf_token` and with mismatched values, so the server did not
enforce it for those sessions. A browser tab that had conflicting session
cookies received `403` with the plain-text body `Please refresh the page`.

### Request and response encoding

- Writes are `POST` with `application/x-www-form-urlencoded` bodies. Structured
  values are JSON strings inside form fields (for example `permission_changes`).
- Most reads are `GET`. The browser adds a cache-busting `_dc=<ms>` query
  parameter, which the server ignores.
- Wrong methods return `405` (`Method 'GET' is not allowed.`) for `/page/*`
  routes and `404` for the `/permissions/data` and `/permissions/fields_data`
  reads. `GET /permissions/new_group` and `GET /permissions/reset_group`
  redirect (`302`) to `/page/index`.
- Responses are usually `application/json`. Several writes return
  `text/html` bodies such as `SUCCESS`, the new name, or a single space.
- Validation errors are often HTTP `200` with `{"error_message": "..."}`; check
  the body as well as the status code. Unhandled server errors are HTTP `500`
  with `{"errors": [{"status": 500, "code": 100, "title": "Shotgun Server Error", ...}]}`.

### Permission rule sets ("roles")

A role is a `PermissionRuleSet` entity. It is readable through the official API,
but `code`, `display_name`, `entity_type`, and `parent_set` are read-only there.
Its `entity_type` is `HumanUser` for people roles, `ApiUser` for script roles,
and `PermissionRuleSet.HumanUser` / `PermissionRuleSet.ApiUser` for the read-only
"system default" templates used by reset (`admin_system_default`,
`artist_system_default`, `manager_system_default`, `api_admin_system_default`).
Roles are addressed by `set_id` (the entity ID) in some endpoints and by `code`
in others. `code` is derived from the display name when the role is created
(`Probe Role` → `probe_role`; a repeat becomes `probe_role_1`) and does not
change on rename.

A rule set contains `rule_groups`, one per rule type:

```json
{
  "rule_type": "update_field_condition",
  "rule_type_name": "Conditionally update fields in",
  "parameter_names": ["entity_type", "field_name", "field_value"],
  "rules": [
    {
      "id": 3022,
      "allow": false,
      "parameter_1": "Shot",
      "parameter_2": "description",
      "parameter_3": null,
      "parameter_4": null,
      "retrieve_value": "{\"logical_operator\":\"and\",\"conditions\":[...]}"
    }
  ]
}
```

`parameter_N` follows `parameter_names`. `retrieve_value` holds the condition
filter as a JSON string for `*_condition` rules and is `null` otherwise.
Condition filters use the same `{path, relation, values}` and
`{logical_operator, conditions}` structure as JSON-RPC `read` filters. A
condition value can be a current-user token (see
[Custom rules](#custom-rules-interactive-ui)).

Human role rule types observed: `admin_ui_access`, `api_access`,
`api_webhooks_access`, `bulk_import`, `can_modify_field_visibility`,
`can_see_action_menu_item_audit_history`, `create_entity`,
`create_toolkit_events`, `edit_global_formatting`,
`edit_project_default_work_schedules`, `export_csv`, `import_csv`,
`manage_project_nav_bar`, `retire_entity`, `retire_entity_condition`,
`review_app_without_watermarking`, `save_as_project_page`,
`save_entity_creation_form_layout`, `save_home_page`, `save_my_tasks`,
`save_project_nav_pages_and_detail_pages`, `save_shared_page`,
`see_admin_settings`, `see_app`, `see_client_notes`, `see_entity`,
`see_entity_condition`, `see_field`, `see_full_crew_app_menu_item`,
`see_media_app_in_projects`, `see_project_bar_crew_app_brick`,
`set_permissions`, `share_playlist`, `sso_site_admin`, `sudo`, `update_field`,
`update_field_condition`. Script roles use a subset.

## Legacy thumbnail URL

`POST /upload/get_thumbnail_url` is used by `shotgun_api3` only with very old
servers. fake-sg implements it for compatibility. Parameters may be in the query
string or an `application/x-www-form-urlencoded` request body. Include
`entity_type` and `entity_id`, plus either `user_login` and `user_password` or
`script_name` and `api_key`.

Credentials are checked before the entity parameters. A missing or rejected
credential returns `0\nnot authorized\n`. Missing required parameters return
`0\nmissing required parameter [ 'entity_type', 'entity_id']\n`; unknown entity
types and missing records return the source's text faults. IDs use Ruby-style
integer parsing. For a record with an image, the response is
`1\n/files/thumbnail/api_image/<id>\n`; records without an image return
`0\n1\n\n\n`. Every POST response uses `200 text/html; charset=utf-8`.
Other methods return `405`, with an empty body for `HEAD`.

## Permissions pages

`/page/1427` (page type `permissions`, "Permissions - People") and `/page/4599`
(page type `script_permissions`, "Permissions - Scripts") use the same widget
and endpoints. The only difference is the role entity type: `HumanUser` for
people and `ApiUser` for scripts. Below, `{entity_type}` is one of those two.

### `GET /permissions/data/{entity_type}` (observed, implemented)

Loads every active role for the entity type and all non-field permissions. This
is the page's first request.

fake-sg rebuilds the response for `HumanUser` and `ApiUser` from the stored
roles and rules. The per-role summaries are recomputed from the rules as
described below, keeping the cloned list of entity types, apps, and advanced
rule types; roles created after cloning use another role's list.

```json
{
  "permission_rule_sets": {
    "artist": {
      "set_id": 8, "code": "artist", "display_name": "Artist",
      "description": null, "parent_set_id": null,
      "rule_groups": [ ... ],
      "updated_by": ..., "updated_by_login": ..., "updated_at": ...
    }
  },
  "reset_to_default": [ { "set_id": 9, "code": "admin_system_default", "display_name": "Admin Defaults", "rule_groups": [ ... ] } ],
  "entity_permissions": {
    "artist": [
      {
        "entity_type": "Asset", "display_name": "Asset",
        "permissions": {
          "set_id": 8, "code": "artist", "display_name": "Artist",
          "see": true, "create": false, "retire": false,
          "update_field_generic": false,
          "update_field_generic_restricted": "special_rules",
          "update_field_generic_exceptions": {"allow": ["sg_status_list"], "deny": []}
        }
      }
    ]
  },
  "connected_workflow_permissions": {
    "artist": {"set_id": 8, "code": "artist", "display_name": "Artist", "use_connected_workflow_permissions": []}
  },
  "app_permissions": {
    "artist": {
      "crew": {"set_id": 8, "code": "artist", "display_name": "Artist",
               "permissions": [{"rule_type": "admin_ui_access", "display_name": "use admin options", "allow": false}]}
    }
  },
  "advanced_permissions": {
    "artist": {"set_id": 8, "code": "artist", "display_name": "Artist",
               "permissions": [{"rule_type": "export_csv", "display_name": "export records to csv and copy records from the ui", "allow": true}]}
  },
  "advanced_admin_menu_items": {
    "artist": [{"setting_code": "fields", "allow": false}]
  }
}
```

- `permission_rule_sets`, `entity_permissions`, and the other per-role maps
  are keyed by role `code`.
- `*_restricted` keys (for example `"update_field_generic_restricted": "special_rules"`)
  appear only when a checkbox is locked or has exceptions.
- `app_permissions` keys observed for the admin role: `crew`,
  `project_timeline`, `res_plan`, `review_notes`, `review_app`,
  `sg_review_mobile`, `client_review_site`, `my_tasks_app`, `media_app`,
  `inbox_app`, `site_activity_monitor`, `creative_review`, `live_review`,
  `generative_scheduling`.
- Unknown entity types return `200` with `{}`.
- `entity_permissions` lists entity types sorted by display name. Each
  `display_name` is the `display_name_<entity>` site preference when there is
  one (`Attachment` is `File`, `HumanUser` is `Person`), otherwise a fixed
  label (`TimeLog`, `Event` for `EventLogEntry`). fake-sg keeps the cloned
  list and labels, applies the current preferences, and sorts again.
- Summary values, checked against a reference site: `see`, `create`, and
  `retire` come from the most specific `see_entity`, `create_entity`, and
  `retire_entity` rule (entity rule over wildcard), and `update_field_generic`
  from the most specific `update_field` rule without a field.
  `see_restricted` is `special_rules` when a `see_entity_condition` names the
  entity, otherwise `not_configurable` for `HumanUser` and `Project`.
  `retire_restricted` is `special_rules` when a `retire_entity_condition` names
  it. `update_field_generic_restricted` is `special_rules` when an
  `update_field_condition` names it or a field rule has no entity.
  `update_field_generic_exceptions` lists field rules for the entity or any
  entity as `field` or `field (value)` (`$BLANK$` shows as `blank`); the
  source's order is unpredictable, and fake-sg uses rule ID order.
- Advanced and app `permissions` entries take `allow` from the rule type's
  rule without parameters (`false` when absent). `see_app_permissions` lists
  the `see_app` rules by app code, `phase_permissions` and
  `booking_permissions` are the `Phase` and `Booking` entity summaries, and
  `advanced_admin_menu_items` lists the `see_admin_settings` rules by rule ID.
- If any role for the type has a null `code`, this endpoint returns `500` (see
  [Known hazards](#known-hazards)).

### `GET /permissions/fields_data/{entity_type}?rs_ids[]=5&rs_ids[]=8` (observed, implemented)

Loads field-level permissions for the listed role IDs. The page splits all role
IDs into up to four groups and makes one request per group.

```json
{
  "artist": {
    "Asset": [
      {"field_id": 217, "name": "description", "display_name": "Description", "see": false, "update": true},
      {"field_id": 2720, "name": "created_by", "display_name": "Created by", "see": true, "update": false, "update_restricted": "read_only"}
    ]
  }
}
```

The response is keyed by role code, then entity type. Unknown IDs return `{}`.
Omitting `rs_ids[]` returned `500`.
fake-sg recomputes the summaries from each role's rules and the current
schema, using the cloned field lists (including default roles) as the layout:
removed fields are dropped, display names follow the schema, and fields added
after cloning are inserted by display name. If the source summaries were
unavailable during cloning, the endpoint returns `501`.

Field values, matching a reference site for every cloned role and field:

- `see` comes from the most specific `see_field` rule (entity, then field,
  over wildcards). A hidden entity type adds
  `"see_restricted": "entity_type_not_visible"`.
- `update` comes from the most specific `update_field` rule without a value;
  a value-specific denial makes it `false`. `current_user_favorite` and
  `Task.task_reviewers` are always `true`. Non-editable fields are `false`
  with `"update_restricted": "read_only"`; otherwise a hidden entity type
  gives `entity_type_not_visible`.
- Other fields get `"update_restricted": "special_rules"` when an
  `update_field_condition` covers the field or a value-specific rule exists,
  and `update_exceptions` lists value-specific rules as in
  `update_field_generic_exceptions`.
- Status fields list `update_from` (valid values, then null) and `update_to`
  (the same list rotated by one). Transition conditions (value-specific
  `update_field_condition` rules) limit `update_to` to their targets and
  `update_from` to the values they accept; the source's hidden
  `system_field_update_deny_rule` condition is ignored. Other conditions add
  `"custom_status_rules": true`, and when `update` is also `false` (or the
  entity is hidden) both lists are empty. `special_rules` appears on a status
  field only with such a condition and an explicit field denial.

### `GET|POST /page/simple_global_permissions` (observed, implemented)

Returns a flat list of roles with advanced and app visibility permissions. The
permissions page uses this to lazy-load advanced permissions for one role. The
apps pages also use it.

- Optional parameter: `permission_rule_set_entity_type` (`HumanUser` by
  default; `ApiUser` returns script roles).
- fake-sg derives the response from the stored advanced and app rules.

```json
[
  {
    "set_id": 5, "code": "admin", "display_name": "Admin",
    "permissions": [{"rule_type": "export_csv", "display_name": "...", "allow": true}],
    "see_app_permissions": [{"app_code": "media_app", "allow": true}]
  }
]
```

### `POST /page/set_permissions` (observed, implemented)

This is the main write endpoint. It creates or replaces rules for existing roles.
fake-sg implements every mapping, response, and error below
(`src/permissions/editing.rs`), and API requests use the changes immediately.

Form parameter `permission_changes` is a JSON array of change objects:

```json
[
  {"permission_rule_set_code": "artist", "rule_type": "see", "entity_type": "Asset", "allow": false}
]
```

Change object keys:

| key | used by |
| --- | --- |
| `permission_rule_set_code` | always; role `code` |
| `rule_type` | always; see below |
| `allow` | simple rules (omitted for `*_condition` rules) |
| `entity_type` | entity, field, and condition rules (`null` means all types for entity conditions) |
| `field_name` | field rules |
| `field_value` | value-specific field rules, such as status `fin` |
| `app_code` | `see_app` |
| `setting_code` | admin settings menu items (`see_admin_settings`) |
| `workflow_code` | `use_connected_workflow`; stored as `parameter_1` (observed, any string accepted) |
| `subsection` | admin settings checkboxes (from source) |
| `apps` | `true` on app-section checkboxes (from source) |
| `conditions` | `*_condition` rules; a filter object |
| `update_from`, `update_to` | `update_field_values` status transition rules; arrays of status codes, `null` meaning empty (from source) |

`rule_type` names in requests differ from the stored rule group names. Observed
request rule types:

| request `rule_type` | effect |
| --- | --- |
| `see`, `create`, `retire`, `update_field_generic` | per-entity checkboxes; reflected as `see` / `create` / `retire` / `update_field_generic` in `entity_permissions` |
| `see_field`, `update_field` (with `field_name`) | per-field checkboxes; `update_field` also adds the field to `update_field_generic_exceptions.allow` or `.deny` |
| `update_field` with `field_value` | stored as `update_field` rule with `parameter_3` set to the value |
| `see_entity_condition`, `retire_entity_condition`, `update_field_condition` | custom conditional rules (see [Custom rules](#custom-rules-interactive-ui)) |
| advanced rule type names such as `export_csv` | advanced permission checkboxes |
| `see_app` + `app_code` | app visibility |
| `see_admin_settings` + `setting_code` | admin settings menu items |

The UI also expands some checkboxes into several changes. For example,
`share_playlist` sends `create` on `PlaylistShare`, and enabling it also sends
`update_field` on `Playlist.locked`. App entity checkboxes send `create`,
`update_field_generic`, and `retire` together.

The checkbox state for `hide_page_filters_in_filter_panel`,
`hide_other_in_project_nav`, `see_assigned_projects_only`, and
`cannot_see_globalnav` is inverted in the UI. The `allow` value sent is the
stored rule value, not the checkbox state.

Success returns a JSON array containing the updated rule set for each changed
role code, in request order (`[]` for an empty change list):

```json
[{"set_id": 8, "code": "artist", "display_name": "Artist", "rule_groups": [ ... ]}]
```

Each role has only these four keys. Its rules are those it had before the
request: rules updated in place show their new values, but rules the request
created are missing until the next read. Only a JSON `true` `allow` allows;
an omitted, `null`, `"true"`, or `1` value stores a denial. Simple rule types
(those without parameters, such as `export_csv` or `cannot_see_globalnav`)
ignore `entity_type` and store no parameters.

Errors are HTTP `200` with `error_message`. Changes are applied in order and
not rolled back: changes before the failing one stay saved.

- `invalid permission_changes` (body is not JSON)
- `no implicit conversion of String into Integer` (a JSON object instead of an array)
- `Invalid permission rule set code nope`; a missing code or a change that is
  not an object reports an empty code
- `Invalid rule type bogus`
- `Invalid rule arguments: {}` (for example, `rule_type: "see_entity"`; use `see`)
- `Invalid rule arguments: {}` also for `create_entity`, `retire_entity`, and
  other parameterized rule types without a request mapping, such as `import_csv`
- `Invalid rule type see` / `create` / `retire` when `entity_type` is `"*"` or
  `null` (these need a concrete entity type)
- `Invalid rule type see_field_condition` / `create_entity_condition`
- `no implicit conversion of nil into Array` when `update_field_values` has a
  null `update_from` or `update_to`

Each change is an upsert. A rule is identified by its stored rule type and
parameters (entity type, field name, field value). `"*"` and `null` entity
types and field names store null parameters; `see_app`, `see_admin_settings`,
and `use_connected_workflow` store `app_code`, `setting_code`, and
`workflow_code` as `parameter_1`. If a matching rule already
exists, the server updates its `allow` or condition in place and keeps the same
`id`. Otherwise, it creates a new rule. For example, sending
`see_entity_condition` for `Shot` twice replaced the first condition.

### Custom rules (interactive UI)

Adding `?interactive_ui_visible=true` to either permissions page URL turns on a
hidden rule editor. The editor replaces each role's read-only "Summary" section
with a table of the role's raw rules. It shows rule IDs, an add button, and
edit and delete buttons for these rule types: `create_entity`, `see_entity`,
`see_entity_condition`, `retire_entity`, `retire_entity_condition`,
`see_field`, `update_field`, and `update_field_condition`.
The flag only changes the browser. The editor uses `set_permissions`,
`delete_permission_rule`, and one extra read, `get_permissions`. Each table row
stores its rule IDs as `data-ids="[3021,3022]"`, which is the JSON-array format
those endpoints expect.

The editor chooses a rule type (`create`, `see`, `retire`, `see_field`, or
`update_field`), an entity type or `*`, and **Allow**, **Deny**, or
**Condition**. Field rules also choose one or more fields. It sends one change
per selected field. The following table shows what the editor sends and what
the server stores (observed):

| Editor choice | `set_permissions` change | Stored rule |
| --- | --- | --- |
| Allow/deny `see`, `create`, `retire` on an entity | `rule_type` `see` / `create` / `retire`, `entity_type`, `allow` | `see_entity` / `create_entity` / `retire_entity`, `parameter_1` = entity |
| Allow/deny on `*` entities | same with `entity_type: "*"` | rejected: `Invalid rule type see` |
| Allow/deny `see_field` | `see_field`, `entity_type`, `field_name` | `see_field`, `parameter_2` = field |
| `see_field` on all fields (`*`) | `field_name: "*"` | `see_field` with `parameter_2: null` |
| Allow/deny `update_field` on the `*` field | `rule_type: "update_field_generic"` | `update_field` with `parameter_2: null`; `entity_type: "*"` or `null` stores `parameter_1: null` (all entities) |
| `update_field` on a status value | `field_name: "sg_status_list"`, `field_value: "ip"` (the UI's `sg_status_list.ip`) | `update_field`, `parameter_3: "ip"` |
| Condition on `see` / `retire` | `see_entity_condition` / `retire_entity_condition`, `entity_type` (`null` for `*`), `conditions` | same type, `allow: false`, `retrieve_value` = JSON of `conditions` |
| Condition on `update_field` | `update_field_condition`, `entity_type`, `field_name` (or `null`), optional `field_value`, `conditions` | same type, `parameter_1`–`parameter_3`, `retrieve_value` |
| Condition on `see_field` | `see_field_condition` | rejected: `Invalid rule type see_field_condition` (the dialog offers it, but the server refuses it) |
| Condition on `create` | not offered by the editor; `create_entity_condition` is rejected as an invalid rule type | |

Conditional rules always come back with `allow: false`. The condition decides
the effect.

The `conditions` value is a query-builder filter. The editor simplifies it
before sending. A one-condition group becomes the bare
`{"path", "relation", "values"}` object. Otherwise it sends
`{"logical_operator": "and" | "or", "conditions": [...]}`. Dotted paths such as
`project.Project.name` are accepted.

**Current-user tokens.** In the editor, entity condition values can include
special entries that mean the current user:

```json
{"type": "HumanUser", "id": 0, "valid": "logged_in_user_token", "name": "logged_in_user_token"}
{"type": "HumanUser", "id": 0, "valid": "logged_in_user_token.projects", "name": "logged_in_user_token.projects"}
```

The plain token is offered when the field accepts `HumanUser`. When the field
targets another entity type, the editor offers `logged_in_user_token.<field>`
for every `HumanUser` field that links to that type. An example is
`logged_in_user_token.projects` on a `project` field. Built-in default rules
use the same token without `name`. Both forms are stored exactly as sent.
In API read conditions on the tested site, field tokens in entity values were
compared as literal entity links using their supplied type and ID, rather than
expanded to the caller's linked values. This was observed for `projects`,
`department`, several other fields, and an unknown field name, with both human
and script callers and in single- and multi-entity conditions. The plain token
did resolve to the caller.
The tested site's `logged_in_user_token.id` uses a different condition shape,
for example `{"path":"id","valid":"logged_in_user_token.id","relation":"is",
"values":[0]}`. For both caller types, a sole zero is replaced by the caller's
numeric ID; nonzero or multiple values remain literal.

**Validation is minimal.** The server stored, without error:
- an unknown entity type (`retire` on `NoSuchEntity`),
- an unknown field (`see_field` on `Shot.no_such`),
- an unknown condition path or relation,
- a conditional rule with no `conditions`, stored as `retrieve_value: "null"`.

An `update_field_condition` with `entity_type: null` was also accepted, but it
breaks `fields_data` (see [Known hazards](#known-hazards)).

**Effect on the summary maps.** Custom rules change the computed
`entity_permissions` values. For example, a role with a `see_entity_condition`
on `Shot` showed `"see": false, "see_restricted": "special_rules"`. A status
value rule appears in `update_field_generic_exceptions.allow` as
`"sg_status_list (ip)"`.

**Status transitions.** `update_field_values` (with `entity_type`,
`field_name`, `update_from`, and `update_to`; `field_value` is ignored)
replaces the field's rules. It deletes the field's `update_field` rule and all
its `update_field_condition` rules, then creates, in this order:

1. `update_field` for the field, allowed when `update_to` is not empty;
2. a condition without a value,
   `{"path":"id","relation":"is","values":[-1],"system_field_update_deny_rule":true}`;
3. one condition per `update_to` value (`$BLANK$` for null) whose
   `retrieve_value` is an `or` of `{"path": field, "relation": "is", "values": [from]}`
   for each `update_from` value.

If the field had its own custom condition (without a value), its members
(the `and` group's conditions, or the condition itself) are kept: the hidden
rule and the target conditions become `and` groups that start with them. An
entity-wide `update_field_condition` (no field) stays as it is and is also
prepended to the target conditions. With an empty `update_to`, only the
denied `update_field` rule and the custom condition (as an `and` group) remain.

### `POST /page/get_permissions` (observed, implemented)

Loads the raw rules being edited when the user clicks a rule row's edit button.

- `ids`: a JSON array string of rule IDs, for example `[3756, 3747]`

```json
[
  {"id": 3756, "allow": false, "rule_type": "see_entity_condition",
   "parameter_1": "Shot", "parameter_2": null, "parameter_3": null, "parameter_4": null,
   "retrieve_value": "{\"path\":\"project\",\"relation\":\"in\",\"values\":[...]}"}
]
```

These rows have the same fields as the rules in `rule_groups`, plus
`rule_type`. Unknown IDs and `[]` return `[]`. A comma list returned
`400 {"status":"error","error":"invalid ids"}`, and a bare integer returned
`500`. `GET` returned `405`.
fake-sg returns rules from both cloned catalogs, preserving request order and
duplicate IDs, and reproduces these errors.

To save an edit, the editor first deletes the old rule IDs with
`delete_permission_rule`. It then sends the new rules with `set_permissions`.
The two requests are not atomic.

### `POST /page/delete_permission_rule` (observed, implemented)

Deletes custom rules by rule ID. The custom rule editor calls this and then
`set_permissions` when editing an existing rule.

- `permission_rule_ids`: a JSON array string, for example `[3021, 3022]`.

Returns `{"success": "SUCCESS"}`, including for `[]`. A bare integer or
repeated form keys return
`{"error_message": "undefined method 'each' for an instance of Integer"}`, and
`permission_rule_ids[]`, a missing value, or text that is not JSON returns
`{"error_message": "invalid permission_rule_ids"}`. A JSON object returns
`undefined method 'to_i' for an instance of Array`, as does a nested array.
IDs are deleted in order from any role; an unknown ID returns
`{"error_message": "Permission Rule not found"}` and keeps the earlier
deletions. Each response is HTTP `200`.

### `POST /permissions/new_group` (observed, implemented)

Creates a role by copying an existing one (used for "Create a new role" and
"Duplicate role" when the `enable_new_permissions_search` feature flag is on).

- `set_id`: ID of the role to copy (template)
- `new_name`: display name; `code` is derived from it
- `new_description`: optional
- `entity_type`: `HumanUser` or `ApiUser`

Returns the new role together with every permission section for it:

```json
{
  "rule_set": {"set_id": 18, "code": "probe_role", "display_name": "Probe Role", "description": "made by probe", "parent_set_id": 8, "rule_groups": [ ... ]},
  "entity_permissions": [ ... ],
  "field_permissions": {"Asset": [ ... ]},
  "app_permissions": {"crew": { ... }},
  "advanced_permissions": { ... },
  "advanced_admin_menu_items": [ ... ],
  "connected_workflow_permissions": { ... }
}
```

These sections have the same shape as the per-role values from
`/permissions/data` and `/permissions/fields_data`. `parent_set_id` is the
template's ID, and the new role's caller type is the template's, whatever
`entity_type` says. The template's rules are copied under new rule IDs above
every existing one. The code keeps lowercase ASCII letters and digits and turns
every other character into `_` (`A-B  C (d/e)` becomes `a_b__c__d_e_`). Duplicate
display names are allowed: a taken code, including one used by a retired role,
receives `_1`, `_2`, and so on. An unknown or non-numeric `set_id` returns
`400 {"status":"error","error":"Invalid rule set id: <value>"}`. An empty
`new_name` returned `500` but still created a broken role (see
[Known hazards](#known-hazards)); fake-sg returns
`400 {"status":"error","error":"Role name can't be blank"}` instead.

### `POST /page/new_permission_group` (observed, implemented)

The legacy version of `new_group`, used when the feature flag is off. It accepts
the same parameters and returns only the new rule set object (no permission
sections). The source refused it (and the legacy reset page) for a copy of the
admin role that had every rule `new_group` needs, but allowed the `admin` role
itself, so fake-sg also requires the caller's role code to be `admin`.

### `POST /page/rename_permission_group` (observed, implemented)

- `set_id`, `new_name`, `new_description`

Returns `text/html` containing the HTML-escaped new name. `code` does not
change. A missing `new_description` keeps the description and an empty one
clears it; an empty `new_name` clears the display name. An unknown or
non-numeric `set_id` returns `400 {"status":"error","error":"Invalid rule set id: <value>"}`.

### `POST /permissions/reset_group` (observed, implemented)

Replaces a role's rules with a copy of another rule set, normally a system
default template.

- `reset_permission_group_code`: code of the role to reset
- `copy_permission_group_code`: code to copy from, for example
  `manager_system_default` (see `reset_to_default` in `/permissions/data`)

Returns the same structure as `/permissions/new_group`. Any stored role can be
the source, including an active role or another caller type's template; the
copied rules get new IDs. An unknown code returns
`400 {"status":"error","error":"Invalid rule set code: <code>"}`. The legacy
`POST /page/reset_permission_group` takes the same parameters and returns only
`set_id`, `code`, `display_name`, and `rule_groups`.

### `POST /page/retire_permission_group` (observed, implemented)

Retires a role.

- `set_id`: role ID (numeric; a string returned `400 {"status":"error","error":"Invalid rule set id: "}`)
- `retarget_set_id`: role to move assigned users to, or `-1` for none

Returns `text/html` `SUCCESS`, and moves the role's users to `retarget_set_id`
or clears their role for `-1`. Retiring an already retired role succeeds again.
A missing, unknown, or non-numeric `retarget_set_id` returns
`400 {"status":"error","error":"Invalid rule set id: <value>"}`. The check uses
`admin_ui_access`, not `set_permissions`. Before retiring, the UI counts users assigned to
the role through a normal CRUD summary. If the count is nonzero, it asks the
user to choose `retarget_set_id`.

### Other reads made by these pages

- `POST /crud/requests`: the generic batched CRUD endpoint, used here to
  read the current `HumanUser`. It is not specific to permissions.
- `GET /page/js_globals`, `GET /page/schema`, `GET /page/i18n_data`: page
  bootstrap data shared by every page.

## Site preferences page

`/page/1076` (Site Preferences).

### `GET|POST /preferences/get_prefs` (observed, implemented)

Returns every site preference.

```json
{
  "sorted_keys": ["allow_all_admins_to_update_hidden_prefs", "..."],
  "prefs": {
    "allow_unlimited_results_on_pages": {
      "default_value": "no",
      "value": "no",
      "options": ["yes", "no"],
      "display_name": "Allow Unlimited Results on List Pages",
      "description": "..."
    },
    "api_max_entities_per_page": {"default_value": 5000, "value": 5000, "options": "number", "display_name": "...", "description": null},
    "language": {"default_value": "en", "value": "en", "options": [{"value": "en", "display": "db_display_values.HumanUser.language.en"}], "...": "..."}
  },
  "ld_online": false,
  "ld_prefs": ["automated_workflows_kill_switch", "..."]
}
```

- The test site had 880 preferences. `sorted_keys` contains the same keys as
  `prefs`. fake-sg clones keep only the ones it uses (`CLONED_PREFERENCES` in
  `src/preferences.rs`), so its `get_prefs` returns that subset.
- Each pref has `default_value`, `value`, `options`, `display_name`, and
  `description`. Feature-flag-backed prefs (listed in `ld_prefs`) also have
  `ld_value`. Some have `planned_retirement_date`.
- `options` is either a list of allowed values (most often `["yes", "no"]`),
  a list of `{value, display}` objects whose `display` is an i18n key, or a
  type string: `text`, `number`, `float`, `textarea`, `json_textarea`, or
  `certificate`.
- Values are mostly strings. `number` prefs are JSON numbers. Yes/no prefs
  use the strings `"yes"` and `"no"`, not booleans.
- Hidden prefs use i18n keys as `display_name` (for example
  `preferences.hidden.automated_workflows_kill_switch`).

Useful pref families:

- `use_<entity_plural>` (211 keys, such as `use_assets` and
  `use_custom_entity01s`) enables or disables an entity type. Disabled entity
  types disappear from `schema_entity_read`.
- `display_name_<entity_snake>` (such as `display_name_custom_entity01`)
  renames an entity type. The change appears in `schema_entity_read` `name.value`.
- `format_*`, `week_end_day`, `language`, `session_expiry`, and other
  display and formatting settings.
- `enable_export_csv_api` enables JSON-RPC Page CSV exports when set to `"yes"`;
  its default is `"no"`.

### `POST /preferences/update_prefs` (observed, implemented)

Saves changed preferences. Only modified keys are sent.

- `pref_type=site` (required; omitting it returned `500`)
- `<pref_key>=<new value>` for each changed pref, as strings
- `permissions` (optional): JSON object of entity permission changes made from
  the entity-type section of the page:

```json
{
  "CustomEntity01": {
    "see": [["artist", true]],
    "create": [["artist", false]],
    "retire": [],
    "update_field_generic": []
  }
}
```

Each list entry is `[role_code, allow]`. Observed on disposable roles of both
caller types: the four keys set `see_entity`, `create_entity`,
`retire_entity`, and the entity's generic `update_field` rule, updating an
existing rule in place or creating one, like `set_permissions`. Other keys
(including `see_field`) are ignored. Entity names are stored as given, so
`"*"`, `"null"`, and unknown names become literal rule parameters. `allow` is
true for `true`, `"true"`, and `1`, and false for `false`, `"false"`, `0`,
`"yes"`, `"True"`, and `[]`; extra entry items are ignored, and an object of
`{code: allow}` works like a list. Entries are applied in order. An unknown
role code (or a role ID instead of a code), a null or empty `allow`, a short
entry, an entry or entity value of the wrong type, or a payload that is not an
object (including `null` and an empty value) returns `500` with an HTML error
page and keeps the entries before it. A value that is not JSON returns
`400 {"status":"error","error":"Invalid JSON in parameter(s)"}`. fake-sg
applies the payload before the preference keys and saves no preferences when
it fails; the source's order was not checked.

Observed response: HTTP `200`, `text/html`, body `" "` (single space) on success.
According to the source, the server may instead return a JSON background job
that the UI polls with its progress indicator, or `{"error": "<html message>"}`.

#### Enabling and disabling entity types

Changing a `use_<entity_plural>` key turns an entity type on or off. On the
reference, the request blocks for a moment; enabling or disabling threaded
types and some built-ins (such as `Scene`) returns
`{"job_id": <id>, "job_type": "background_job"}` instead of `" "`, and the type
appears or disappears once the job finishes. fake-sg applies the change before
it responds and always returns `" "`.

Observed while a type is off:

- It is missing from `schema_entity_read`, `schema_read`, and the REST API
  (`404`), and JSON-RPC requests that name it fault with
  `invalid/missing string entity 'type'`. Its records are kept.
- Fields on other types that link only to it are hidden (retired display
  columns), such as `Shot.sg_scene` and `Asset.scenes` for `Scene`, and the
  `HumanUser.email_<plural>` and `email_all_<plural>` notification checkboxes
  of a threaded type. Connection entity endpoints stay visible.
- It is removed from the `valid_types` of polymorphic link fields, which list
  the JavaScript schema's `allowed_entity_types` minus disabled types.
- The JavaScript schema (`/page/reload_schema`) still lists the type with
  `enabled: false`, and keeps its fields once it has been enabled.

Enabling a type reverses all of this and brings back its records, links, and
hidden field values. The first time a type the site never used is enabled,
it has no fields, so the server creates its default fields. These are the
same for every custom type in a category, apart from names:

- `CustomEntityNN`: `id`, `code`, `description`, `project`, `sg_status_list`,
  `tags`, `image`, `image_source_entity`, `image_blur_hash`, `filmstrip_image`,
  `cached_display_name`, `created_at`, `updated_at`, `created_by`, and
  `updated_by`.
- `CustomNonProjectEntityNN`: the same without `project`.
- `CustomThreadedEntityNN`: `id`, `code`, `description`, `project`,
  `sg_status_list`, `tags`, `sg_contents`, `attachments`, `reply_content`,
  `addressings_to`, `addressings_cc`, `read_by_current_user`, the image fields,
  `cached_display_name`, and the created and updated fields. Enabling one also
  adds `HumanUser.email_<plural>` and `email_all_<plural>`.

Records of `Scene` and custom types are named like `Shot`: a create without
`code` gets `New <display name> <id>` (for example `New Custom Entity75 3`),
`code` is copied into `cached_display_name` (the `name` of links to the
record), and setting it empty or null faults with
`Cannot set identifier field to empty. (<type>)`. Custom non-project types get
the generated code and the fault, but the reference leaves their
`cached_display_name` null, and its links show an empty name.

The reference also creates the type's List and Detail Pages, their
PageSettings, an EntityFieldPref, and event log entries; fake-sg does not.
fake-sg bundles the captured defaults in `src/shotgun_api/entity_defaults.json`
(one template per custom category, plus built-ins such as `Scene`), recorded
with `uv run --script scripts/capture_entity_defaults.py`. A built-in type
without captured defaults that was never enabled at clone time gets fields
derived from its JavaScript metadata, and the clone cannot know which fields
on other types it hides. Changes are saved to the SQLite catalog: hidden
fields keep their columns and catalog rows, marked with
`fake_sg_disabled_with` in their inferred metadata.

Validation is minimal:

- An unknown key is silently ignored.
- A value outside `options` was stored as-is (`allow_unlimited_results_on_pages=maybe`
  was returned as the value afterward).
- Number prefs accept numeric strings and are returned as numbers.

Before submitting, the UI changes some values. It converts newlines in
`email_notifications_body_template_for_*` to `<br>`. It converts newlines in
`client_whitelist_ips` and `s3_replication_ips` to commas. It removes whitespace
from JSON prefs such as `view_master_settings`, `creative_review_settings`,
`feature_service_data`, `transcoder_profiles`, and `s3_config`. Keys written as
`pref~property` in the UI edit one property of a JSON-valued pref, and the whole
JSON string is submitted under `pref`.

### `POST /page/permissions_for_entity_type` (observed, implemented)

Called when a user expands an entity type's permissions on the preferences page.

- `entity_type`

Returns one entry per human role:

```json
[
  {"set_id": 8, "code": "artist", "display_name": "Artist",
   "see": true, "create": false, "retire": false, "update_field_generic": false,
   "update_field_generic_exceptions": {"allow": ["sg_status_list"], "deny": []}}
]
```

A disabled or unknown entity type returns
`400 {"status":"error","error":"Invalid entity type or user doesn't have permission. CustomEntity01"}`.
fake-sg recomputes the summaries from the current rules, as for
`/permissions/data`.

### Related preference endpoints (from source, not exercised, not implemented)

- `POST /preferences/set_current_user_settings` with
  `current_user_settings=<JSON>`: per-user UI settings, such as
  `date_display_format`.
- `POST /preferences/set_page_overlay_settings`

## Page export layouts

JSON-RPC `export_page` uses the exportable layout stored for a Page. It returns
the `This functionality is currently not available` fault unless the
`enable_export_csv_api` site preference is `"yes"`.

### `POST /page/set_page_exportable` (observed, implemented)

This session-protected form endpoint stores a Page's CSV export layout. It
accepts `id`, `csv_spec` (JSON), `page_display_name`, `layout_name`,
`layout_display_name`, and `exportable`. The optional `csrf_token` is accepted
but not checked. The handler does not validate the Page ID or CSV specification.

The first registration returns HTTP `201`, `text/html`, and
`Page available for export`; later updates return HTTP `200`,
`Page exportable status updated`. A GET request returns HTTP `405` with
`Method 'GET' is not allowed.` The JSON-RPC export's `layout_name` is matched
against the stored layout display name; a missing or null value selects the
`body` layout.

## Field configuration dialog

### `POST /background_job/configure_dc` (observed, not implemented)

The web app's field dialog creates and edits fields through this
session-protected form endpoint. It is the only observed way to create a
`url_template` field or set its template: JSON-RPC and REST
`schema_field_create` refuse the type, and no schema property holds the
template. The form has one `dialog_params` value holding a JSON object:

- `field_owner_entity_type`: the entity type, such as `Asset`.
- `field_data_type`: the field type, such as `url_template`.
- `col_name`: the field to edit, or `null` to create one named from
  `field_name` (`Fake SG X` becomes `sg_fake_sg_x`).
- `field_name`: the display name; `field_name_prefix`: `""`.
- `allow_recode`: `false`.
- `url_template_template` and `url_template_link_name`: the template and link
  text for `url_template` fields.

The server applies the change in a background job, so the field and its
template appear in `schema_field_read` and the JavaScript schema
(`/page/reload_schema`, as `url_template_template` and
`url_template_link_name`) some seconds later. The reference capture's
`ensure_url_template_field` uses this request when `schema_field_create`
refuses the type. fake-sg reads templates from cloned JavaScript schemas but
has no way to create or edit them.

## Known hazards

- `POST /permissions/new_group` with an empty `new_name` returns `500`, but it
  still creates a `PermissionRuleSet` with null `code` and `display_name`.
  After that, `GET /permissions/data/HumanUser` returns `500`, and the People
  permissions page cannot load. `rename_permission_group`,
  `retire_permission_group`, the JSON-RPC `update` (fields are read-only), and
  the JSON-RPC `delete` (`Cannot set identifier field to empty`) all fail on that
  record.
- `set_permissions` accepts an `update_field_condition` with
  `entity_type: null`. After that, `GET /permissions/fields_data/...` returns
  `500` for any request that includes that role, and the page's field
  permission sections fail to load. `/permissions/data` still works, so the rule
  ID can be found there and removed with `delete_permission_rule`, which fixes
  it. Other junk rules tested did not break either read: unknown entities,
  unknown fields, null-entity `see_entity_condition` and
  `retire_entity_condition`, and null-entity `update_field`. fake-sg refuses
  a null or `"*"` entity for `update_field_condition` with
  `{"error_message": "Invalid rule type update_field_condition"}`, and an
  empty role name as described under `new_group`.