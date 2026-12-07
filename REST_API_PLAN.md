# Shotgun REST API plan

This plan covers adding the Flow Production Tracking (Shotgun) REST API to
fake-sg, with 1:1 compatibility with a real server. It is based on:

- the public documentation at <https://developers.shotgridsoftware.com/rest-api/>;
- the OpenAPI 3.0 spec served by the reference site itself
  (`GET /api/v1.1/spec.json` and `spec.yaml`, server `v8.87.0.9461`, API `1.1`).
  The site serves this spec without authentication, and it is more complete
  than the public page, whose text cuts off;
- about 150 live probes against the local reference site. They are recorded
  below as **Observed** behavior. Anything not yet checked is marked
  **To verify**.

The plan follows the project rules in `AGENTS.md`: record faults explicitly,
never describe planned work as done, reuse shared Rust behavior, and keep
server details and credentials out of fixtures.

---

## 1. Goal and definition of done

fake-sg already serves JSON-RPC (`/api3/json`) on top of a SQLite engine:
reads, writes, faults, permissions, files, activity, navigation, and more.
The REST API is a second front end over that **same engine**. The reference
server works the same way: REST faults echo the same Ruby `inspect` text, use
the same `API read() …` messages, and follow the same dotted-path rules as
JSON-RPC.

The REST API is done when:

1. Every endpoint in the reference spec (§2.1) is routed under both `/api/v1`
   and `/api/v1.1`, with the reference server's status codes, envelopes,
   links, headers, and error bodies. Endpoints whose reference behavior is
   "not available on this site" return that same fault.
2. Every captured REST exchange in the REST reference fixture replays against
   fake-sg and matches after normalization (§5.6).
3. Each case runs through both APIs from one shared query catalog (§5), and
   every expected difference between them is listed in the fixture tests.
4. `COMPATIBILITY.md`, `README.md`, `AGENTS.md`, and `PYTHON_MODULE_DOC` are
   updated, and REST coverage gaps are listed explicitly.

---

## 2. Reference behavior

### 2.1 Endpoint inventory and existing engine pieces

Paths are relative to `/api/v1.1` (or `/api/v1`, §2.2). "Engine" is the
existing fake-sg function the REST handler should call.

| Method & path | Purpose | Engine reuse |
| --- | --- | --- |
| `GET /` | Server info (no auth) | new REST info shape, built like `server_info` |
| `GET /spec.{json,yaml}` | OpenAPI spec (no auth) | new: serve the spec stored by the clone (§4.10) |
| `POST /auth/access_token` | OAuth2 token grants | `identity` + new JWT module |
| `GET /entity/{entity}` | List records (simple filters) | `read::read` |
| `POST /entity/{entity}` | Create | `write::write` (create) |
| `POST /entity/{entity}/_search` | Complex filter read | `read::read` |
| `POST /entity/{entity}/_summarize` | Summaries | `summarize::summarize` |
| `POST /entity/_text_search` | Text search | `text_search::text_search` |
| `POST /entity/_batch` | Batch create/update/delete | `write::write` (batch) |
| `GET /entity/{entity}/{id}` | Read one record | `read::read` |
| `PUT /entity/{entity}/{id}` | Update | `write::write` (update) + re-read |
| `DELETE /entity/{entity}/{id}` | Retire | `write::write` (delete) |
| `POST /entity/{entity}/{id}?revive=true` | Revive | `write::write` (revive) |
| `GET /entity/{entity}/{id}/relationships/{field}` | One link field | `read::read` |
| `GET /entity/{entity}/{id}/{field}` (`?alt=`) | Image/attachment info or bytes | `read` + `upload::download_attachment`/`thumbnail_image` |
| `GET /entity/notes/{id}/thread_contents` | Note thread | `note_thread` |
| `GET /entity/{entity}/{id}/activity_stream` | Activity stream | `activity::activity_stream` |
| `GET /entity/human_users/{id}/following` | Following | `follow::following` |
| `GET /entity/{entity}/{id}/followers` | Followers | `follow::followers` |
| `POST /entity/human_users/{id}/follow` | Follow | `follow::follow` |
| `PUT /entity/{entity}/{id}/unfollow` | Unfollow | `follow::unfollow` |
| `PUT /entity/projects/{id}/_update_last_accessed` | Project last accessed | `user_state` / update_project_last_accessed |
| `GET /schema` | All entity types | `schema_ops::schema_entity_read` |
| `GET /schema/{entity}` | One entity type | `schema_ops::schema_entity_read` |
| `GET /schema/{entity}/fields` | All fields | `schema_ops::schema_field_read` |
| `GET /schema/{entity}/fields/{field}` | One field | `schema_ops::schema_field_read` |
| `POST /schema/{entity}/fields` | Create field | `schema_ops::schema_field_create` |
| `PUT /schema/{entity}/fields/{field}` | Update field | `schema_ops::schema_field_update` |
| `DELETE /schema/{entity}/fields/{field}` | Retire field | `schema_ops::schema_field_delete` |
| `POST /schema/{entity}/fields/{field}?revive=true` | Revive field | **new** (no JSON-RPC equivalent) |
| `POST /hierarchy/_expand` | Navigation expand | `nav` (nav_expand) |
| `POST /hierarchy/_search` | Navigation search | `nav` (nav_search) |
| `GET /preferences` | Site preferences | `SitePreferences::preferences_read` |
| `PUT /preferences/update` | Enable custom entities | **new** (reference returns code 111) |
| `GET/PUT/POST /entity/{e}/{id}[/{field}]/_upload` | Upload URL, data, completion | `write::upload` / `upload_thumbnail` |
| `GET …/_upload/multipart`, `POST …/multipart_abort` | Multipart (S3 only) | rejected on `sg` storage |
| `GET /schedule/work_day_rules` | Work day rules | `schedule` (work_schedule_read) |
| `PUT /schedule/work_day_rules` | Set work day rule | `write::work_schedule_update` |
| `GET /license_info` | License | fixed fault on non-Identity sites |
| `GET/POST /subscription_seat/user_subscriptions` | Seats | `subscriptions` (fault by default) |
| `POST /transcode/attachment_metadata/{id}` | Transcode metadata | **new** |
| `GET /exports/page/{id}[/{layout}].{format}` | Page export | `export_page` |

The spec has an "Access Webhooks" tag but no webhook paths, so this server
version has no webhook endpoints. They return the generic 404 (§2.6).

### 2.2 Versions, routing, and content negotiation (Observed)

- `/api/v1` and `/api/v1.1` behave the same, except that every link uses the
  prefix the client called (`/api/v1/entity/…` versus
  `/api/v1.1/entity/…`). `/api/v2` returns 404. Spec `tokenUrl` values
  use `/api/v1`.
- Unknown paths, unknown methods (for example `PATCH /entity/assets/1`), and
  non-numeric record IDs return **404** with `Accept: application/json`:
  `{"errors":[{"id":"<32 hex>","status":404,"code":103,"title":"Not Found","source":null,"detail":null,"meta":null}]}`.
  With no `Accept` header or with `Accept: text/html`, the current reference
  site instead returns 302 to `/user/login`; the api3 hash and array media
  types alone yield 406, but a supported alternative can be selected. The same
  negotiation applies to `/api/v2`; a valid entity GET also returns 406 when
  those media types alone are requested.
- For the probed response media, Rails orders alternatives by `q` (including
  `q=0`) and ignores unregistered types. Parameters before `q`, such as
  `application/json; charset=utf-8`, make that alternative unrecognized;
  parameters after `q` are ignored. Info prefers JSON or XML over HTML, while
  an unknown route may instead select HTML and redirect. Registered aliases
  such as `text/xml` and `text/x-json` use their canonical response type.
- A trailing slash is accepted (`GET /entity/assets/` lists records).
- `HEAD` works like `GET` with an empty body. `OPTIONS` returns 200 with an
  empty body and no content type. With an `Origin` and
  `Access-Control-Request-Method`, the reference echoes the origin and returns
  `Access-Control-Allow-Credentials: true`,
  `Access-Control-Allow-Methods: GET, POST, PUT, PATCH, DELETE`,
  `Access-Control-Max-Age: 3600`, and
  `Vary: Origin,Access-Control-Request-Method`.
- Responses are `application/json; charset=utf-8`. The content type follows
  the request's `Accept` header: `Accept: text/html` gets `text/html;
  charset=utf-8` with the same JSON body.
- Request content types are enforced with **415**:
  - `_search`, `_summarize`, `_text_search`:
    `application/vnd+shotgun.api3_array+json` or `…api3_hash+json`. Fault
    source:
    `{"content_type":"Content-Type must be one of: 'application/vnd+shotgun.api3_array+json', 'application/vnd+shotgun.api3_hash+json'."}`.
  - Other JSON bodies: `application/json` only.
  - `/auth/access_token`: `application/x-www-form-urlencoded` only.
  Search parameter validation can precede this media-type check: `{}` reports
  missing parameters even with an unsupported content type, while a valid
  filter body receives 415. An api3 media type with a `charset` parameter is
  also rejected after validation.
- Query endpoints reject empty bodies and top-level non-object JSON after
  authentication but before parameter and media-type validation. With a
  non-`application/json` content type, malformed JSON is also parsed after
  authentication using the later parser's diagnostics.
- For entity create, update, and batch writes, an absent Content-Type is
  accepted; an explicitly supplied JSON type with a charset is rejected.
  An empty body produces `No data in request body.` before the media-type
  check, but after bearer authentication. Without a Content-Type, whitespace
  also counts as empty and malformed JSON is reported by the later body parser,
  whose diagnostics include the input and differ from the early middleware.
- `GET /` works with or without a trailing slash. It returns `{"data": {...}}`
  with these keys: `shotgun_version`, `api_version` (`"1.1"`),
  `shotgun_version_number`, `shotgun_build_number`, `commit_hash_id`,
  `portfolio_version`, `unified_login_flow_enabled`,
  `authentication_app_session_launcher_enabled`, `user_authentication_method`,
  `site_id`, `site_name`, `os`.

### 2.3 Authentication (Observed)

`POST /auth/access_token` with form fields:

| grant_type | fields | success |
| --- | --- | --- |
| `password` | `username`, `password`, optional `scope` | 200 |
| `client_credentials` | `client_id` (script name), `client_secret` (key), optional `scope` | 200 |
| `refresh_token` | `refresh_token` | 200 |
| `session_token` | `session_token` | 200 (claim names and shapes captured) |

The success body is
`{"token_type":"Bearer","access_token":"<JWT>","expires_in":600,"refresh_token":"<JWT>"}`.
Refreshing returns a new access token and a new refresh token.
The old refresh token becomes invalid immediately, including when another
server shares the database; the old access token remains usable until expiry.
Unrecognized scopes fail before credential checks. A valid sudo scope on a
refresh grant is ignored rather than changing the caller.

Both tokens are **HS256 JWTs**. Their claims are:
`jti` (a v1 UUID string), `iss` and `aud` (the site host; the refresh token's
`aud` is `<host>/api/v1/auth/access_token`), `exp`, `iat`,
`user: {"type":"HumanUser","id":N}`, `sudo_as_login` (`null` or the login),
`auth_type` (`"login"` for the password grant), and `session_uuid` (`null`).
Access tokens last 600 s and refresh tokens last 86,400 s.
`scope=sudo_as_login:<login>` requests sudo.
For sudo grants, `user` still identifies the original caller; the sudo login is
recorded separately. Script and session grants use `auth_type` values
`"api_key"` and `"session_token"` respectively. Refreshed tokens omit
`session_uuid`.

Token endpoint faults all use HTTP 400 unless noted:

| Case | code | title |
| --- | --- | --- |
| no `grant_type` | 103 | `Missing grant_type` |
| unknown grant | 103 | `Unsupported grant_type` |
| missing password/username | 103 | `Missing or invalid authentication arguments` |
| wrong password or unknown login | 102 | `Can't authenticate user '<login>'.` |
| bad script name/key | 102 | `Can't authenticate script '<name>'` (no period) |
| bad session token | 102 | `Can't authenticate session token ending with '<last 4 chars>'` |
| bad refresh token | 102 | **401** `Unauthorized`, `source: null` |
| sudo to unknown/retired user | 102 | `Cannot 'sudo' - unknown or retired user: '<login>'` |
| JSON body | 103 | **415** `Unsupported Content-Type 'application/json'` |

These token faults use `"source": {}`, except the 415 fault, whose source
names the required form content type. The 401 faults use `"source": null`.

Other endpoints need `Authorization: Bearer <access_token>`. A missing,
malformed, or non-Bearer header returns **401**
`{"status":401,"code":102,"title":"Unauthorized","source":null,...}`.
The reference also accepts the lowercase `bearer` scheme. An expired token
returns 401 with `detail: "Token Expired"`, and a tampered 3-part JWT returns
401 with `detail: "Token invalid"`. When authentication is active, a direct
token for an inactive or retired user returns 401 with
`detail: "User is inactive"` or `"User is retired"`, and a sudo token whose
target is inactive or retired returns 401 with
`detail: "Cannot 'sudo' - inactive user account: '<login>'"` or
`"Cannot 'sudo' - unknown or retired user: '<login>'"`.

### 2.4 Record envelope and value serialization (Observed)

A record is
`{"type", "attributes", "relationships", "id", "links": {"self": "/api/v1.1/entity/<plural>/<id>"}}`,
with keys in that order.

- **Attributes:** every requested non-link field, plus dotted fields of any
  type. Entity-valued dotted fields such as `project.Project.created_by`
  land here as plain `{id,name,type}` hashes or arrays.
- **Relationships:** direct `entity` and `multi_entity` fields as
  `{"data": <value>, "links": {"self": ".../<plural>/<id>/relationships/<field>"}}`.
  Non-null single-entity values also get
  `"related": "/api/v1.1/entity/<target plural>/<target id>"`.
  Multi-entity values never get `related`. Link items keep the extra keys the
  engine adds; for example, `open_notes` items carry `created_at` in Ruby
  `to_s` form and `subject`, just as in JSON-RPC.
- **Default fields:** list and `_search` reads return no fields by default
  (`attributes: {}`, `relationships: {}`). A single-record GET returns all
  fields by default. `fields=*` means all fields. Unknown fields and
  multi-entity dotted paths (`shots.Shot.code`) are silently dropped, as in
  JSON-RPC.
- **Value formats** for reads, `_search`, update results, and single GETs:
  date `"YYYY-MM-DD"`; date_time ISO-8601 UTC `"2026-12-05T00:17:27Z"`; numbers,
  floats, currency, percent, duration, and timecode as JSON numbers; footage
  as JSON-RPC renders it; `image` as an absolute signed URL
  (`<origin>/thumbnail/api_image/<id>?AccessKeyId=…&Expires=…&Signature=…`);
  url/attachment fields as the JSON-RPC hash
  (`url, name, content_type, link_type, type, id`). These are the
  JSON-RPC wire values.
- **Create responses differ** (`POST /entity/{e}` and batch creates):
  - without `options[fields]`, only fields with non-null values are returned
    (attributes and set single links; multi-entity links always, as `[]`);
  - `date_time` values, including `created_at` and `updated_at`, use Ruby
    `Time#to_s` form `"2026-12-06 03:45:24 UTC"`, not ISO;
  - `options[fields]=` (empty) returns empty `attributes` and `relationships`;
  - the status is 201 and there is no top-level `links`.

  This looks like the raw `create` result serialized by Ruby. fake-sg must
  copy it exactly.
- **Update responses** re-read the record, using ISO dates and all fields
  when `options[fields]` is absent. They add `"links": {}` and
  `"status": "successful"` at the top level. `PUT` with `{}` succeeds with
  status 200.
- **Key order:** attribute and relationship order follows the schema's field
  order, not alphabetical order, and is consistent between reads. Tests
  compare parsed JSON (order-insensitive). fake-sg should still emit schema
  order to help clients that print raw bodies.

### 2.5 Links, paging, and URL canonicalization (Observed)

- Collection `self` links keep the entity path the client used
  (`/entity/Project?…` stays `Project`). Record links always use the
  canonical plural.
- **Canonical plural: already in every clone.** Each entity's JavaScript
  schema (`_fake_sg_entities.javascript_schema`) has `name_underscored`
  (`asset`) and `name_pluralized_underscored` (`assets`), plus
  `name_pluralized` and `display_name_pluralized`. Every record `self` link
  the reference returned matches `name_pluralized_underscored`: 52 of 52
  entity types with records, including all 11 irregular plurals:
  - `Reply`→`replies`, `Status`→`statuses`, `Software`→`software`;
  - `EventLogEntry`→`event_log_entries`, `MocapPass`→`mocap_passes`;
  - `Delivery`, `Launch`, `AssetLibrary`, `TaskDependency`,
    `TankDependency`, and `PublishedFileDependency` follow the same rules.

  The output side needs no inflector. Read `name_pluralized_underscored`
  for record and `related` links, and `name_underscored` for the singular
  schema-create link. `standard_schema.json` keeps entity `javascript_schema`,
  so test databases have these values too.

  Custom entities follow the clone too. I temporarily enabled
  `CustomNonProjectEntity01` and `CustomEntity10` on the reference site
  through the `use_<plural>` site preferences, then disabled them again. The
  record links were `/entity/custom_non_project_entity01s/<id>` and
  `/entity/custom_entity10s/<id>`, exactly the clone's
  `name_pluralized_underscored`. The public docs example
  (`custom_non_project_entity_01s`) is wrong for output; that form is only
  *accepted* as input (below). Disabled entity types are not routable: both
  returned 404 before enabling and after disabling.
- **Which types are routable:** exactly the types `GET /schema` lists. On the
  reference site that is the 92 entities that have `official_schema` in the
  clone. A further 15 JavaScript-enabled internal types (`AppWelcome`,
  `Banner`, `DisplayColumn`, `Tagging`, `Thumbnail`, …) and all disabled
  types return 404. That set is the same one `schema_entity_read` already
  serves.
- **Entity path resolution is a loose inflection, not a lookup.** The
  observed accept/reject matrix fits ActiveSupport's
  `camelize(singularize(underscore(path)))` compared with
  `camelize(underscore(Type))`. That second form makes
  `Version_sg_deliveries_Connection` match its own name.

  | Accepted (200) | Rejected (404) |
  | --- | --- |
  | `assets`, `Assets`, `asset`, `Asset` | `humanuser` |
  | `human_users`, `HumanUsers`, `humanUsers`, `HUMAN_USERS`, `Human_User`, `human_user` | `Human-Users`, `human-users` |
  | `event_log_entries`, `EventLogEntries`, `EVENT_LOG_ENTRIES`, `event_log_entry` | `event_log_entries_`, `entrys` |
  | `event_log_entrys`, `event_log_entry_s` | `statuss`, `human_userses` |
  | `softwares`, `statuses`, `status`, `Replies` | `workdayrule` |
  | `version_sg_deliveries_connections`, `Version_sg_deliveries_Connection` | |
  | `custom_non_project_entity01s`, `custom_non_project_entity_01s`, `custom_non_project_entity_01`, `CustomNonProjectEntity01s`, `customNonProjectEntity01`, `CUSTOM_NON_PROJECT_ENTITY01S` | `custom_non_project_entities01` |
  | `custom_entity10s`, `custom_entity_10s`, `custom_entity_10`, `CustomEntity10s` | `customentity10` |

  The custom rows fit the same rule: `camelize` drops the underscore before
  a digit run (`custom_entity_10` → `CustomEntity10`), and `singularize` only
  changes the end of the word (`…_entities01` stays plural and fails).

  So the input side does need ActiveSupport's `underscore` and `camelize`,
  and `singularize` with the default English inflection rules (singular
  regexes, irregulars, uncountables). Matching the stored names is not
  enough: `event_log_entrys` and `softwares` resolve only because Rails
  singularizes them. Unknown names return 404 code 103 with
  `"detail":"Entity type 'nonsense' does not exist."`.

  Batch `entity` values are stricter: only the exact type name works.
  `assets`, `custom_entity10s`, and `custom_entity10` all fail with 400 code
  104 `Invalid entity type: entity type [<given>] does not exist.` (§2.8).
- **Other link styles:**
  - `followers` and `following` link to `/api/v1.1/entity/<Type>/<id>`, using
    the CamelCase type name, not the plural.
  - `POST /schema/{e}/fields` returns `self` with `name_underscored`
    (`/schema/asset/fields/<name>`).
  - `GET /schema/{e}` keeps the path as given.
- **Query canonicalization in `self`, `next`, and `prev`:** parameters are
  re-encoded in sorted key order with form encoding (space→`+`, `,`→`%2C`,
  `*`→`%2A`, brackets percent-encoded). Unknown parameters and unknown
  `options[...]` keys are dropped.
  - `self` includes `page[...]` only when the client sent it.
  - `next` is **always** present, even on the last or an empty page, and
    always adds `page[number]` and `page[size]` (default 500).
  - `prev` is present when `page[number] > 1`.
  - For `_search`, links reflect only the URL query; body parameters
    (`fields`, `sort`, `page`, `options` are also accepted in the body) are
    not included.
- **Paging:** default size 500. `page[size]` must be an integer greater
  than 0, and 5000 is accepted. The fault text says "size must be less than
  5000", but 5000 itself passes; the exact boundary is **to verify**.
  `page[number]` must be an integer greater than 0. A page past the end
  returns `data: []` with `next` and `prev`.
- **Default order:** without `sort`, rows come back in a stable server order.
  It looks like `id` ascending within visible records (**to verify**, using a
  table with out-of-order inserts). `sort=a,-b` gives multi-key order, and
  unknown sort fields are ignored, as in JSON-RPC. `sort=` (empty) faults
  with `sort must be filled`.

### 2.6 Error model (Observed)

Every error body is `{"errors":[{id, status, code, title, source, detail, meta}]}`.

- `id` is normally a random 32-hex string. It is `null` when the JSON body
  can't be parsed at all; that response also has no `charset`. It is the
  integer `1` for upload signature errors.
- `status` repeats the HTTP status.
- `code` is a Shotgun code:
  - 102: authentication;
  - 103: request, parameter, or route problem;
  - 104: record not found, entity type or field faults inside batch, and
    some read faults;
  - 110: license;
  - 111: preferences;
  - -1: Identity-only features.

**Parameter validation** (dry-validation style): title
`Request Parameters invalid.`, with `source` mirroring the parameter tree.
All failing parameters are listed together. Array items use string index
keys (`{"requests":{"0":{"request_type":[…]}}}`). Messages seen:
`X is missing`, `X must be an integer`, `X must be greater than 0`,
`X must be less than 5000`, `X must be one of: a, b`, `X must be boolean`,
`X must be filled`, `X must be a hash`, `X must be true`,
`X is not valid`, `date format is not valid. Valid format is 'YYYY-MM-DD'`,
and `data hash containing field/value pairs is required for the given request`.

For `_search`, body keys replace URL query keys at the top level, including
entire nested `page` and `options` objects. `fields` and `sort` accept
nonempty arrays of strings or comma-separated strings without spaces or empty
elements. `page[size]` accepts 5000 but rejects 5001, and JSON numeric
fractions are coerced to integers; decimal strings are invalid. An invalid
`options` container can produce a generic 500 rather than a parameter fault.

**Engine faults** are translated from the JSON-RPC message:

- Read with an unknown filter field: 400 code 103,
  `title: "API read() Asset.nonexistent doesn't exist."`,
  `source: {"Asset.nonexistent": " does not exist. Value: {\"path\" => \"nonexistent\", \"relation\" => \"is\", \"values\" => [\"1\"]}"}`.
- Unsupported operator: the title is the summary, and `source[<Type.field>]`
  holds the remainder, including the `Valid relations: [...]` list.
- Write value errors: `title: "Invalid data for 'number' data type"`,
  `source: {"<field>": "Invalid data for 'number' data type. Value: abc"}`.
- Bad date_time:
  `Invalid date time format: garbage. Correct format is 2011-01-21T13:26:09Z (UTC), 2011-01-21T13:26:09-07:00 (UTC Offset) or any ISO8601 compatible string.`
  with `source: {}`.
- Unknown create field: `API create() Asset.nope_field doesn't exist.`
  with `source: {}`.
- Inside batch, the text differs:
  `Invalid field name: field [Asset.nope] does not exist or user does not have access permission.`
  (code 104, `source: null`).
- Simple-filter link value:
  `API read() Asset.project expected [Hash,\n ActiveSupport::HashWithIndifferentAccess,\n ActionDispatch::Http::Parameters,\n ActionDispatch::Http::ParamsHashWithIndifferentAccess,\n NilClass] data type(s) but got String: "1238"`.
  This uses the `ruby.rs` pretty layout.

**Filter-shape faults:**

- `Query is not an Array: <inspect>` or `Query is not an Hash: <inspect>`
  when the content type doesn't match the body shape.
- `Invalid condition: ["code", "is"]`.
- `filters is missing`.

**Invalid JSON:** `title: "Invalid JSON body"`,
`source.body: "<parser message>"`. The message comes from the Ruby JSON
parser, for example
`not a number or other value (after ) at line 1, column 1 in 'not json`.
A JSON array where a hash is expected gives
`Invalid JSON body. Expected Hash but received Array.`
The parser and ordering depend on the content type: malformed
`application/json` is rejected before authentication, with a null ID and no
charset, while malformed api3 search bodies are authenticated first and use a
normal error ID and charset. An empty body is authenticated first in both.

**Not found:**

- Missing record: 404 code 104, `detail: "Asset: 999999 not found"` (GET).
- Update or delete of a missing record:
  `detail: "Entity of type [Asset] with id=999999 does not exist."` (code 104).
  A second delete of a retired record uses the same text but **code 103**.
- Missing field: `detail: "Field 'Asset.nope' does not exist."` (404, 103).

Engine faults need structured parts (summary, source key, remainder) instead
of one flattened string, so both front ends can render them (§4.3). The
paired capture (§5) gives the RPC message and the REST error for the same
input, which pins down the mapping.

### 2.7 Reads in detail (Observed)

- **Simple filters:** `filter[<field or dotted path>]=<value>` means `is`. A
  comma-separated value means `in`. Values arrive as **strings** and go
  through the engine's normal coercion:
  - `filter[checkbox]=true` and date strings work;
  - a number field with `abc` gives the write-style "Invalid data" fault;
  - an empty value splits to `[]` and faults with
    `API read() 'is' 'relation' expects a 1-element array: []`;
  - `filter=abc` gives `filter must be a hash`.

  Text matches are case-insensitive, as in JSON-RPC. Multiple filters are
  combined with AND.
- **`_search`:** the body is `{"filters": <array or hash>}` plus optional
  `fields`, `sort`, `page`, and `options`. Array filters use JSON-RPC's
  condition list. Hash filters are
  `{"logical_operator":"and|or","conditions":[…]}` and nest. Link values are
  `{"type","id"}` hashes. Every operator and dotted path the engine supports
  is available here.
- **Options:** `options[return_only]=active|retired` and
  `options[include_archived_projects]` accepts boolean values and the
  strings `true`, `false`, `1`, `0`, `yes`, `no`, `on`, `off`, `t`, `f`,
  `y`, and `n`. Some uppercase and capitalized variants are accepted, but
  arbitrary case is not (`YeS` faults). Numeric JSON 1 and 0 are accepted.
- **Relationships endpoint:** returns `{"data": <link value or array>, "links":{"self":…}}`
  with no `related`. A non-link field gives 400 code 103,
  `Field 'code' is not a relationship field`, with
  `source.related_field: [" is not an Entity or Multi Entity field."]`.
  An unknown field gives 404 `Field 'Asset.nope' does not exist.`
- **File-field endpoint:** `GET /entity/{e}/{id}/{field}` returns
  `{"data": <image URL string | attachment hash | null>, "links":{"self":…}}`.
  - `alt=original` streams the bytes. Images come back as `image/jpeg`, even
    for PNG bytes; attachments use the stored content type
    (`text/plain; charset=UTF-8`).
  - `alt=thumbnail` with no thumbnail gives 404 code 104 `File not found`,
    with **`text/html`** content type and a JSON body.
  - A bad `alt` value gives `alt must be one of: original, thumbnail`.
  - A non-file field gives 400 `Field Asset.code is not an image or attachment.`
    with `source: null`.

### 2.8 Writes in detail (Observed)

- Create returns 201; the body is described in §2.4. Update returns 200.
  Delete returns 204 with an empty body.
- Page creation responses omit unset false `shared`, `admin`, and
  `system_owned` values; the adapter presents them as `None` when requested.
  RPC returns `false`. PageSetting updates return decoded `settings_json` in
  REST, while RPC returns compact JSON text, including inside batch results.
- The same omitted-false response behavior occurs for captured Project,
  Asset, Version, and Note defaults; Task defaults in the capture match RPC.
- An update with an offset datetime returns a parsed datetime through REST
  rather than RPC's UTC text. REST rejects the captured invalid calendar date
  that RPC normalizes.
- REST rejects string values for `Note.meta` that RPC accepts. Its footage
  `greater_than` filter also rejects the captured string operands that RPC
  accepts.
- REST Task links may include `template_task_id: null`. REST update response
  field order can differ from RPC, and the captured ordering changes dependent
  Task scheduling for simultaneous pin/date and duration/date updates.
  The six paired schedule updates containing start, due, and duration also
  retain different due dates and durations. Some user-calendar and recurring
  rule captures differ by one work day; their exact cases are checked in the
  paired fixture tests.
  Three Task create captures combining splits or dates with other scheduling
  fields also produce different schedules; their exact REST results are checked.
  Fourteen split-update cases likewise differ in dates, duration, milestone,
  or split state; eight split-validation faults differ only by RPC's CRUD
  prefix. The paired fixture test checks each observed value and fault.
- Dotted-filter faults use compact REST titles: CRUD read prefixes are
  omitted, relation and missing-field titles exclude the RPC value dump, and
  scalar value faults use inline formatting. The valid-entity list remains in
  REST's invalid-entity-type title.
- The paired smart-cut sequence has seven updates whose computed fields differ
  between transports. Booking creation returns an omitted `vacation` value
  rather than RPC's false, and Attachment display names are unwrapped text.
- Booking date-validation REST titles omit RPC's CRUD prefix. When two
  reversed dates are updated together, REST echoes the final stored dates,
  while RPC echoes the submitted dates.
- Web URL writes return the underlying Attachment type and ID in REST;
  RPC returns only URL metadata. Repeated equivalent writes reuse the same
  Attachment ID.
- Revive: `POST /entity/{e}/{id}?revive=true` returns 200
  `{"data":{"type","id"},"links":{"self"},"meta":{"did_revive":true|false}}`
  (`false` when the record was already active). A missing `revive` gives
  `revive is missing`; `revive=false` gives `revive must be true`.
- **Batch:** the body is
  `{"requests":[{request_type, entity, record_id, data, options:{fields:[…]}}]}`.
  - `entity` is the **CamelCase type name**. Plural names fail with 400 code
    104 `Invalid entity type: entity type [assets] does not exist.`
  - Results are positional: creates and updates use the single-request
    bodies (update keeps `links: {}` and `status: "successful"`). Deletes
    return
    `{"request_type":"delete","type","id","uuid":"<event uuid with dashes>","did_delete":true}`.
  - The whole batch rolls back when any request fails. The response is that
    request's single error (for example 404 for a missing record).
  - An empty list returns `{"data":[]}`.
  - A delete without `record_id` reports `id=0`.
- **Multi-entity update modes:** the reference PUT spec exposes only
  `options[fields]`. Probes with both
  `options[multi_entity_update_modes][shots]=add` and
  `multi_entity_update_modes[shots]=add` silently performed a set, while
  putting `multi_entity_update_modes` in the body treated it as an unknown
  entity field. The adapter must reject nonempty modes rather than silently
  change their meaning; these cases cannot be paired with RPC mutations.
- **Draft Notes:** updating a draft Note can succeed with `data: {}`. The
  adapter raises `RestUntranslatable` after the successful write rather than
  inventing the returned field values; subsequent reads still observe the write.
- Note create responses use a different key order. Note and Reply updates
  return `cached_display_name` as plain text in REST, but as a wrapped string
  in RPC.
- **Non-integer mutation IDs:** a numeric string in a REST path is coerced to
  an integer even though RPC rejects it. The adapter rejects non-integer IDs
  before update, delete, or revive to avoid changing the wrong record.
- **SavedFilter:** the reference REST API permits reads but rejects create,
  update, and delete with `Action not allowed`. Shared captures create and
  clean up their SavedFilter through the RPC setup client and record each REST
  update fault instead of inventing a successful result.
- Relationship validation errors omit RPC's CRUD prefix in REST. REST batch
  faults report the failing request directly instead of wrapping it in an
  `API batch()` index message.
- **WorkDayRule:** direct REST create, update, delete, and revive also return
  `Action not allowed`. Calendar captures use RPC for rule setup and cleanup;
  rule-mutation cases record the REST faults and the actual resulting state.
  Their paired Task states differ in due dates and split segments after RPC
  setup interventions; exact values are checked in the fixture test.
- **Work schedule:** an update with an empty description is rejected, and an
  update with `"yes"` for `working` succeeds. Invalid date formats yield
  `HTTP 400`, while other parameter validation uses `Request Parameters invalid.`
  The rejected empty-description update leaves the prior project holiday in
  place. Typed or incomplete owner links
  cannot be represented faithfully by REST's ID-only parameters and are
  reported as untranslatable instead of dropping the invalid type.

### 2.9 Other endpoints (Observed)

- **Schema:**
  - Entity records are `{"name":{"value","editable"},"visible":{…}}`.
  - Field records have `name, description, custom_metadata, entity_type,
    data_type, editable, mandatory, unique, properties{…}, visible,
    ui_value_displayable`, each as `{value, editable}`.
  - `project_id` must be an integer, and it changes `visible` and list
    `valid_values`.
  - REST field schemas match RPC `schema_field_read`, but not always RPC
    `schema_read`: for example, some polymorphic `valid_types` lists differ.
    The adapter assembles `schema_read` from REST field schemas and preserves
    that reference difference instead of inventing inaccessible metadata.
  - Field create returns 201 with the field record. Update returns 200 with
    the field record.
  - Delete returns 204; a second delete returns 404.
  - Revive (`?revive=true`) returns 204.
  - Create with an invalid `data_type` gives `data_type is not valid`.
    Missing `name` gives
    `API schema_field_create() missing required 'properties' ["name"]`.
  - An invalid update property gives the multi-line
    `API schema_field_update() invalid property 'bogus':\n{…}\nValid property names:\n[…]`.
- **Follow:**
  - The body is `{"entities":[{"entity":"Asset","record_id":N}]}`.
    `{type,id}` items fail validation.
  - Follow returns 204.
  - Unfollow takes `{"user_id":N}` and returns 204.
  - Followers returns `{"data":[{"id","type","attributes":{"name"},"links":{"self":"/api/v1.1/entity/HumanUser/<id>"}}]}`
    with no top-level links.
    RPC `followers` also returns a `uuid` not exposed by REST or the public
    HumanUser schema; the adapter preserves the available user name and status
    but omits that inaccessible UUID.
  - Following accepts `entity` and `project_id` filters and returns
    `[{"id","type","links"}]`.
- **Activity stream:** `{"data":{entity_type, entity_id, latest_update_id, earliest_update_id, updates:[…]}, "links":{"self"}}`.
  The `limit`, `min_id`, `max_id`, and `entity_fields[<Type>]=a,b`
  parameters must be integers where applicable; `entity_fields` adds keys to
  `primary_entity`. Update items match JSON-RPC `activity_stream_read`.
- **Thread contents:** `{"data":[Note, Reply…], "links"}`.
  `entity_fields[Note]=subject,content` adds fields.
- **Hierarchy:**
  - `_expand` with `{"path","seed_entity_field","entity_fields"}` returns
    JSON-RPC `nav_expand` output wrapped in `data`.
  - `_search` with `{"root_path","search_criteria":{"search_string"|"entity"},"seed_entity_field"}`
    returns `nav_search` items wrapped in `data`.
- **Preferences:**
  - `GET /preferences` returns all preferences, and `?prefs=a,b` filters
    them. Unknown names are dropped, and only the filtered form has
    `links.self`.
  - `PUT /preferences/update`, documented as "enable custom entity", returns
    400 code 111 `Updating the preferences is not available` on the
    reference site for any body.
- **Work day rules:**
  - `GET` needs `start_date` and `end_date`, with optional `user_id` and
    `project_id`. It returns
    `[{"date","working","description","reason"}]`.
  - `PUT` takes `{date, working, description?, user_id?, project_id?, recalculate_field?}`.
    It returns `{"date","working","description","project","user"}` and a
    `self` link with the date range.
- **License and subscriptions** on this non-Identity site:
  - `GET /license_info` returns **401** code 110
    `License information is available only for Identity enabled sites`.
  - Both subscription routes return 404 code **-1** `Not Found`,
    `detail: "Not available in non-identity context"`.
- **Transcode:** a missing attachment returns 404 with a different body
  shape: `{"error":"Attachment 999999 not found"}`. An existing attachment
  (active or retired) returns 200 with body `" "` (one space).
- **Exports:**
  - For a retired page the response is 422 with `text/csv` content type and
    body `Trying to perform export for retired Page id=1`.
  - A success returns CSV, like `export_page`.
  - RPC embeds export exceptions in its result; REST returns HTTP faults.
    A zero Page ID is invalid in RPC but treated as a missing Page in REST;
    exporting a dotted multi-entity field returns HTTP 500 in REST.
    The paired Task export also contains a different scheduled date for one
    milestone; the fixture test checks the rest of that CSV exactly.
- **Navigation:** REST turns RPC's embedded exception or failed-result
  messages into HTTP faults. It also rejects some inputs that RPC accepts,
  including empty paths, extra path parts, and some entity field options.
- **Activity and threads:** REST turns RPC's embedded exceptions into HTTP
  faults, validates activity limits and ID bounds more strictly, accepts a
  lowercase entity path, and reports one captured thread attachment as
  `application/octet-stream` rather than `text/plain`. Project last-accessed
  REST calls have no RPC-style boolean result; a sudo observation also differs.
- **Project last accessed:** the body is `{"user_id":N}`. It returns
  `{"data":{"type":"Project","id"},"links":{"self"}}`. A missing `user_id`
  gives a validation fault.
- **Uploads** (`storage_service: "sg"`, the only storage fake-sg has):
  1. `GET …/_upload?filename=x` returns
     `{"data":{timestamp, upload_type ("Attachment" for the record path,
     "Thumbnail" for image fields), upload_id: null, storage_service:"sg",
     original_filename, multipart_upload:false}, "links":{"upload":
     "<origin>/api/v1.1/…/_upload?expiration=<unix>&filename=x&signature=<b64 HMAC>&user_id=N&user_type=HumanUser",
     "complete_upload":"/api/v1.1/…/_upload"}}`. The `expiration` timestamp is
     15 seconds after `timestamp`, and the signed `PUT` URL does not require a
     Bearer token.
  2. `PUT <upload>` with the raw body returns 200
     `{"data":{"upload_id":"<v1 uuid>","original_filename"},"links":{"complete_upload"}}`.
     A bad signature returns 400 with `"id": 1` and
     `Signature did not match`.
  3. `POST <complete_upload>` with
     `{"upload_info":{…from steps 1+2…},"upload_data":{"display_name",…}}`
     returns **201 with body `" "`** (one space). Missing parts list every
     missing key.
     The completion accepts `upload_data.created_at` even though the spec
     omits it; setting `upload_info.timestamp` alone did not set the
     Attachment's creation time. Both image and filmstrip uploads use
     `upload_type: "Thumbnail"`. The filmstrip URL does not expose its
     thumbnail ID, but the corresponding `EventLogEntry` change's
     `meta.new_value` does. The adapter uses that event and fails explicitly
     if it cannot identify a unique new thumbnail.
  4. `multipart_upload=true` gives
     `Multi-part is not supported for this upload.` with
     `source.multipart_upload: "not supported for this storage service (sg)."`.
  5. A non-file field gives
     `Field sg_fake_sg_text isn't a data type that accepts uploads.`
  6. A missing `filename` gives `filename is missing`.

  Completing an attachment upload creates an Attachment linked through
  `attachment_links`. Completing an image upload sets the record's thumbnail.

### 2.10 Differences that are fine to keep

- The reference builds absolute URLs (upload links, `iss`, `aud`, image URLs)
  from its configured host. fake-sg builds them from the request origin, as
  `upload::expand_urls` already does for JSON-RPC. Normalization treats both
  as `<origin>` (§5.6).
- Random `id`, `jti`, UUID, and signature values only need the right shape.

---

## 3. Architecture

### 3.1 Module layout

Add `src/rest_api.rs` with `src/rest_api/`. Every file gets `//!` docs, and
every function gets `///` docs.

| File | Responsibility |
| --- | --- |
| `rest_api.rs` | Router for `/api/v1` and `/api/v1.1`, the version prefix extractor, the shared handler wrapper (auth, then parameter validation, then engine call, then envelope) |
| `rest_api/error.rs` | `RestError { status, code, title, source, detail, meta, id_kind }`; JSON rendering; conversion from engine faults and auth errors |
| `rest_api/params.rs` | Bracket query parsing (`filter[a.b]`, `page[size]`, `options[x]`, `entity_fields[T]`) that keeps raw strings; dry-validation-style checks producing the `source` tree |
| `rest_api/inflect.rs` | Entity path resolution: ports ActiveSupport `underscore`, `singularize` (default English rules), and `camelize`, then matches against the routable types. Output plurals don't come from here: they are read from the entity's JavaScript metadata through typed accessors on `schema::Entity` (§2.5) |
| `rest_api/envelope.rs` | Splitting a record into attributes and relationships, link building, canonical query strings, create versus read value formats |
| `rest_api/auth.rs` | Token endpoint, HS256 JWT signing and checking, refresh, the sudo scope, mapping to `identity::Claim` |
| `rest_api/entity.rs` | List, `_search`, single read, create, update, delete, revive, batch, relationships, file fields |
| `rest_api/query.rs` | `_summarize`, `_text_search` |
| `rest_api/schema.rs` | Schema endpoints, including field revive |
| `rest_api/upload.rs` | Upload URL, signed PUT, completion, multipart rejection, transcode metadata |
| `rest_api/social.rs` | Follow, unfollow, followers, following, activity stream, thread contents, last accessed |
| `rest_api/site.rs` | Info, spec, preferences, work day rules, license, subscriptions, hierarchy, exports |

`src/lib.rs` gets one `.merge(rest_api::routes(&options.file_storage))`.
`prefixed_route` in `shotgun_api.rs` adds `/api/v1` to its prefix list so
site base paths keep working.

### 3.2 Engine operations shared by both front ends (refactor)

`shotgun_api::dispatch` currently builds axum `Response`s inside each method
arm. Before adding REST, split each arm into an **operation**:

```rust
pub(crate) fn op_read(ctx: &OpContext, params: &Value) -> Result<Value, Fault>
```

The JSON-RPC handler wraps operations into `{"results": …}` and
`{"exception": true, …}`. The REST handler wraps the same results in
envelopes. This avoids duplicating the `spawn_blocking`, transaction, URL
expansion, and permission code (AGENTS.md: "reuse shared Rust behavior").
`OpContext` carries the schema, database, caller claim, origin, and
`ServerOptions`. This refactor ships alone first, with no behavior change,
and the full pytest suite must pass on it.

### 3.3 Structured faults

Today faults are mostly `ReadError::Fault(String)`. Add a `Fault` type with
optional structure:

```rust
pub(crate) struct Fault {
    pub code: i64,                 // Shotgun error code (103/104/…)
    pub message: String,           // exact JSON-RPC text, unchanged
    pub summary: Option<String>,   // REST title when it differs
    pub field: Option<String>,     // "Asset.code" → REST source key
    pub detail: Option<String>,    // REST source value (" does not exist. Value: …")
    pub kind: FaultKind,           // NotFound, Validation, Auth, …
}
```

JSON-RPC keeps using `message`. REST uses the structured parts, falling back
to `title = message, source = {}`. Convert fault sites one family at a time,
driven by the paired captures (§5): unknown fields, invalid relations, value
types, missing records, and invalid entity types first.

### 3.4 Authentication and secrets

- Add a per-database secret table, `_fake_sg_secrets(name TEXT PRIMARY KEY,
  value BLOB)`, created on demand. It holds the JWT HS256 key and the upload
  signature key, so servers sharing one database (and server restarts) accept
  each other's tokens. `in_memory=True` copies it with the rest of the
  database. Verification checks the signed issuer/audience relationship rather
  than the current request host, so shared-database servers on different ports
  can accept each other's tokens.
- JWT claims match §2.3. `iss` and `aud` come from the request origin's host.
  Add one private claim, `fake_sg_name` (the login or script name), because
  `identity::Claim` identifies callers by name and, with authentication off,
  names without records must still work, as in JSON-RPC. Tokens are opaque to
  clients, so the extra claim does not affect compatibility.
- Grants reuse `identity`:
  - `password` uses the human-user check;
  - `client_credentials` uses the script check;
  - `session_token` uses `authenticate_session`, which also refreshes the
    session;
  - `refresh_token` checks a refresh JWT;
  - `scope=sudo_as_login:x` uses `identity::sudo`.

  With `authentication=False`, the same rules apply as for JSON-RPC: any
  password works, but session and refresh tokens are always checked.
- Bearer parsing and expiry: an expired, malformed, or wrongly signed token
  gives 401 `Unauthorized`. Lifetimes are constants (600 s and 86,400 s)
  until a capture shows they come from a site preference.
- Permissions: REST calls go through the same per-caller permission checks as
  JSON-RPC.

### 3.5 Request flow

```
axum route ─▶ version prefix ─▶ auth (Bearer → Claim; 401 on failure)
           ─▶ content-type check (415) ─▶ JSON parse (Invalid JSON body)
           ─▶ params.rs validation (Request Parameters invalid.)
           ─▶ translate to engine params (fields, filters, order, paging, options)
           ─▶ operation (spawn_blocking) ─▶ Fault → RestError
           ─▶ envelope.rs (attributes/relationships/links, URL expansion)
           ─▶ response (status, content type from Accept)
```

**To verify:** the order of auth, content-type, and parameter checks. For
example, does a bad page size beat a missing token? JSON-RPC needed
`argument_fault_or_denied` for exactly this kind of question; capture these
combinations (§5.4).

---

## 4. Implementation phases

Each phase ends with its reference sections replaying green. Phases 1–2 can
overlap with phase 0, because the probes above already settle most of their
behavior.

### Phase 0: Capture infrastructure and REST fixture (§5)

1. Add the REST client adapter and exchange recording (§5.2–5.3).
2. Add REST-only capture sections (§5.4) and the entity name checks (§5.5).
3. Capture `python_tests/test_data/shotgun_rest_queries.pkl` from the
   reference site and generate the REST section of `TEST_QUERIES.md`.
4. Add fixture-only tests: privacy, coverage, and the RPC/REST pairing
   differences list.

**Exit:** the fixture exists, is checked by `check_public_data`, and covers
every endpoint in §2.1.

### Phase 1: Engine refactor and REST skeleton

1. Extract operations from `dispatch` (§3.2), with no behavior change.
2. Add the structured `Fault` (§3.3). JSON-RPC output stays byte-identical
   (existing tests).
3. Add the REST router with version prefixes, 404 fallback, HEAD, OPTIONS,
   Accept-driven content type, the 415 checks, and the JSON body parser with
   Ruby-style parse messages. Port the messages for the common cases:
   unexpected token at column N, and empty input.
4. Add `GET /` info, with values describing fake-sg the same way JSON-RPC
   `info()` does.

**Exit:** the protocol section's routing and content-type cases pass.

### Phase 2: Authentication

1. `_fake_sg_secrets`, HS256 sign and verify (the `hmac` and `sha2` crates,
   or `jsonwebtoken`; keep dependencies small and update `Cargo.lock`).
2. All four grants, the sudo scope, refresh rotation, and the error table in
   §2.3.
3. Bearer middleware that produces an `identity::Claim`. Authentication
   on/off follows `ServerOptions.authentication`.

**Exit:** the `rest_auth` section passes, and Rust unit tests cover token
expiry and tampering.

### Phase 3: Reads

1. Entity names:
   - add `schema::Entity` accessors for `name_underscored` and
     `name_pluralized_underscored`, read from `javascript_schema` without
     changing it;
   - `inflect.rs` resolves request paths with the ActiveSupport port and
     the §2.5 accept/reject matrix as its test table.
2. `params.rs`: `fields`, `sort` (with `-`), `page[size|number]` (limits),
   `options[return_only|include_archived_projects]`, and `filter[...]`
   (simple `is`/`in` with string values).
3. Map requests to `read::read`:
   - `fields` → `return_fields`; `*` means every schema field; list default
     is no fields, and the single-record default is all fields;
   - `sort` → `sorts`;
   - `page` → `paging`;
   - `return_only` → `return_only`;
   - simple filters → `{"path","relation":"is"|"in","values":[strings]}` so
     the engine produces the observed string-coercion faults.
4. `_search`: content-type-specific filter shape checks, `Invalid condition`,
   `filters is missing`, and body parameters for `fields`, `sort`, `page`,
   and `options`.
5. `envelope.rs`: splitting fields into attributes and relationships by
   field data type (dotted paths always go to attributes), `related` links,
   record self links, canonical collection links with always-present `next`,
   and schema field order.
6. The single-record GET with 404 texts. The relationships endpoint and its
   faults.
7. The file-field GET for `image`, `filmstrip_image`, and url/attachment
   fields, including `alt=original|thumbnail`, streaming through the existing
   `upload` download code, and the `text/html` 404.

**Exit:** REST replay of the filter matrix (`queries`), `dotted_queries`, and
the protocol read cases.

### Phase 4: Writes

1. Create:
   - field validation goes through `write::write`;
   - the response uses **create format** (non-null fields only without
     `options[fields]`, Ruby `to_s` datetimes);
   - status 201.
2. Update: write, then re-read with `options[fields]` or all fields, adding
   `links: {}` and `status: "successful"`.
3. Delete (204) and revive (`meta.did_revive`). Add the second-delete code
   103 quirk.
4. Batch:
   - check that `entity` is a CamelCase type;
   - check `request_type` and `data`;
   - run one transaction;
   - return positional results, with delete results that include the event
     log UUID with dashes;
   - on failure, roll back and return that request's single error.

**Exit:** REST replay of `mutations`, `mutation_defaults`, `entity_mutations`,
`note_mutations`, `field_type_mutations`, `relationship_mutations`,
`booking_mutations`, `parent_retirement_mutations`, the `task_*` sections,
and the calendar and work day rule sections.

### Phase 5: Summaries, text search, schema

1. `_summarize`: the body is `{filters, summary_fields, grouping, options}`;
   the enum checks produce the `Request Parameters invalid.` tree; results
   come back as `{"data":{summaries, groups}}`.
   Paired captures show REST accepts duplicate summary fields, `count` on a
   status list, a status-percentage summary without a value, and a grouping
   without a direction, where JSON-RPC faults. The paired fixture test checks
   these four exceptions and compares all other successful summary results.
2. `_text_search`: the body is `{text, entity_types:{Type: filters}, sort?, page?}`.
   - The result items are
     `{"id","type","attributes":{"name","links":["",""],"status"},"links":{"self"}}`.
     This item shape needs to be mapped from the engine's `text_search`
     output.
   - There are no pagination links.
   - REST accepts the captured two-character query `ab`, while RPC rejects
     text shorter than three characters.
   - Observed on the reference site: `page.size` and `page.number` are
     validated (`size must be greater than 0`, etc.) and slice the ranked
     results with no pagination links; `sort` (including `""`, `"name"`,
     `"-name"`, and `"-id"`) is ignored.
3. Schema reads with `project_id`, field create, update, and delete, and the
   **new** field revive (unretire the field's metadata in `schema_ops`).

**Exit:** `summarize_queries`, `text_search_queries` (except the
`project_ids` cases, §5.2), and the `rest_schema` cases.

### Phase 6: Files

1. Upload URL issue: `timestamp`, `upload_type` by field, a signed `upload`
   URL using the secrets table, and the multipart and non-file faults.
2. Signed PUT: check the signature and expiry, store the bytes through
   `file_storage` (64 MiB limit with SQLite storage), and return a pending
   `upload_id`. Pending uploads live in a new
   `_fake_sg_pending_uploads(upload_id, user, path, bytes_ref, created_at)`
   table, cleaned up on completion or after expiry.
3. Completion: validate `upload_info` and `upload_data`, then call the
   existing `write::upload` or `upload_thumbnail` logic, so Attachment
   creation, `attachment_links`, and thumbnail processing match JSON-RPC.
   Return 201 with `" "`.
4. `filmstrip_image` uploads (**to verify** their `upload_type`).
5. Transcode metadata (the `{"error": …}` shape for missing attachments;
   success to verify).

**Exit:** REST replay of `uploaded_attachment`, `thumbnail_mutations`,
`web_url_attachments`, `local_url_attachments`, and the upload protocol
cases.

### Phase 7: Social, navigation, site endpoints

1. Follow, unfollow, followers, and following with the type-name links.
2. Activity stream (`entity_fields[...]`) and thread contents.
3. Hierarchy `_expand` and `_search`.
4. Project `_update_last_accessed`.
5. Preferences GET and filter. `PUT /preferences/update` returns code 111,
   like the reference site. Enabling custom entities is out of scope until a
   reference site that allows it is captured.
6. Work day rules GET and PUT with `recalculate_field`.
7. License (401, code 110) and subscriptions (404, code -1). With
   `user_subscriptions=True`, serve the local store in the shape the spec
   documents (multi-status 207 on partial failures, **to verify** against a
   site that has it).
8. Exports: CSV and the 422 `text/csv` fault.
9. Spec serving (§4.10).

**Exit:** REST replay of `activity_queries`, `navigation_queries`,
`export_page_queries`, `follow_queries`, `work_schedule_api`, and the
`rest_site` protocol cases.

### Phase 8: Documentation and compatibility

See §7.

### 4.10 Spec and info from the clone

The spec is the vendor's document, and fake-sg should serve the version that
matches the cloned site, so it should not be vendored into the repository.
Instead:

- `clone_schema` fetches `/api/v1.1/spec.json`, `/api/v1.1/spec.yaml`, and
  `/api/v1.1/` (no auth needed) and stores them in `_fake_sg_rest_metadata`.
  If any of these fetches fails, record a warning, like file-download
  failures.
- `GET /spec.{json,yaml}` serves the stored document, with server URLs
  rewritten to the request origin. If none is stored, it returns the
  reference 404 body. `format` values other than json or yaml give the
  reference's 404 (**to verify**).
- Per `no-backwards-compat`, older clones simply lack the spec. The
  `export_test_schema.py` fixture stays spec-free, and tests store only a
  hash and the path/method list (§5.4).

---

## 5. One query catalog, two APIs

### 5.1 How it works today

`scripts/capture_shotgun_queries.py` runs capture functions that take a
`shotgun_api3.Shotgun` `client`. A profiler (`CaptureRequestTrace`) records
each top-level public client call with its arguments and attaches the
normalized `{"method","kwargs"}` to each recorded case. Tests such as
`test_standard_mutations.py` **call the same capture functions** with a
`Shotgun` client pointed at fake-sg and compare the output to the pickle.
`TEST_QUERIES.md` is generated from the pickle.

The key reuse: the capture functions don't care which API sits behind
`client`. A REST-backed client with the same method names and return shapes
lets those functions capture REST behavior on the reference site and replay
it against fake-sg, without rewriting them.

### 5.2 `RestShotgun`: a REST-backed `shotgun_api3` client

Add `scripts/shotgun_rest_client.py` with `class RestShotgun(Shotgun)`. It
subclasses `Shotgun` so `isinstance` tracing still works, and is constructed
with `connect=False` plus a token grant. Each public method used by the
capture script is reimplemented on REST:

| `shotgun_api3` call | REST translation | Not translatable |
| --- | --- | --- |
| `find` / `find_one` | `POST /entity/{plural}/_search` with an array filter (`filter_operator="any"` uses a hash with `or`), `fields`, `sort` from `order`, and `page` from `limit`/`page`. `limit=0` follows pages until a short page, because `next` is always present. `find_one` uses `page[size]=1`. `retired_only` → `options.return_only=retired`; `include_archived_projects` → `options` | `additional_filter_presets` |
| `summarize` | `POST /entity/{plural}/_summarize` | REST accepts the four validation cases in phase 5 |
| `text_search` | `POST /entity/_text_search` (`limit` → `page.size`) | `project_ids` |
| `create` | `POST /entity/{plural}?options[fields]=…` | none |
| `update` | `PUT /entity/{plural}/{id}` | `multi_entity_update_modes`, non-integer IDs, or a successful response that omits the record |
| `delete` / `revive` | `DELETE …` / `POST …?revive=true` | non-integer IDs |
| `batch` | `POST /entity/_batch` (CamelCase `entity`) | `multi_entity_update_modes` |
| `schema_read`, `schema_entity_read`, `schema_field_read` | `GET /schema…` (with `project_id`) | none |
| `schema_field_create`, `schema_field_update`, `schema_field_delete` | `POST`/`PUT`/`DELETE /schema/{e}/fields…` | none |
| `upload`, `upload_thumbnail`, `upload_filmstrip_thumbnail` | The three-step upload flow | external storage |
| `download_attachment` | `GET /entity/attachments/{id}/this_file?alt=original` | URLs that are not Attachment file URLs |
| `follow`, `unfollow`, `followers`, `following` | Social routes | none |
| `activity_stream_read`, `note_thread_read` | `activity_stream`, `thread_contents` | none |
| `nav_expand`, `nav_search_string`, `nav_search_entity` | `/hierarchy/_expand`, `/hierarchy/_search` | none |
| `work_schedule_read`, `work_schedule_update` | `/schedule/work_day_rules` | invalid Project or HumanUser owners that cannot be represented in REST |
| `preferences_read` | `GET /preferences?prefs=…` | none |
| `update_project_last_accessed` | `PUT /entity/projects/{id}/_update_last_accessed` | none |
| `export_page` | `GET /exports/page/{id}[/{layout}].csv` | none |
| `user_subscriptions_read`, `user_subscriptions_create` | `/subscription_seat/user_subscriptions` | none |
| `share_thumbnail`, `get_session_token`, `authenticate_human_user`, `_call_rpc`, `info` (RPC shape) | none | yes |

Rules for the adapter:

- **Translate back to `shotgun_api3` shapes.** Merge `attributes` and
  `relationships[*].data` into flat dicts, and parse datetimes the way
  `shotgun_api3` does with `convert_datetimes_to_utc=False`. Then the capture
  functions' own logic (reading created IDs and chaining steps) keeps
  working.
- **Faults:** REST errors raise `Fault(title)`. The full error object goes on
  `fault.rest_error`, and the raw exchange is recorded either way. 401s raise
  `AuthenticationFault`, so the capture still aborts on bad credentials.
- **Untranslatable calls** raise `RestUntranslatable(Fault)`, a `Fault`
  subclass. Query cases record it in `error.type`; Note and raw-RPC-style
  recorders retain it as `fault_type`. Tests check that the same steps are
  untranslatable on fake-sg.
- **Setup is not under test.** `seed_project` and similar setup helpers run
  through a plain JSON-RPC client. The adapter is used only for the capture
  functions, and IDs from the seed become placeholders as they do today.

### 5.3 Recording raw HTTP exchanges

Comparing only the translated results would hide envelope, link, header, and
error-body differences. So:

- `RestShotgun` appends every HTTP exchange to the active
  `CaptureRequestTrace`:
  - the request: `method`, `path` (including version prefix), `query` (an
    ordered list of pairs), the `content-type` and `accept` headers, and the
    body (JSON, form fields with secrets replaced, or
    `{"bytes_sha256", "length"}` for binary);
  - the response: `status`, the `content-type` header, and the body (parsed
    JSON, text, or the bytes digest).
- `CaptureCases.append` and `attach_captured_request` attach
  `"rest_exchanges": [...]` next to `"request"`, using the same sequence
  markers, so every case keeps both its canonical call and its exact HTTP
  traffic. Root navigation responses are an exception: their `children` are
  filtered to synthetic projects before recording, so replay must apply the
  same filter. Site-wide schema and info probes and HTML response documents
  replace response bodies with `<site-data>` rather than saving unrelated site
  data; JSON returned with a `text/html` content type is still captured. The
  two-character text-search probe redacts its global response, records only
  the seeded Shot's match, and limits subsequent metadata reads to that Shot.
  Replay checks the seeded match without retaining unrelated results.
- The first `rest_protocol`, `rest_records`, `rest_uploads`, and `rest_site`
  cases record ordered `setup` operations and placeholder results, so replay
  can create their disposable entities through JSON-RPC and retire the test
  Page. The first file case in `rest_records` also records the upload bytes and
  Attachment placeholder; upload transfer cases keep synthetic `body_bytes`
  alongside their digests. The web and local URL attachment sections also
  record their RPC-created Project, Asset, and, for local URLs, LocalStorage.
  The project- and user-calendar sections record their RPC-created Project
  and assignees before the schedule and Task exchanges. Recurring calendar
  and precedence cases also record each rule and their ordered Task/rule cleanup.
  Workday-rule cases record RPC fallback interventions at their exact exchange
  boundaries, because the reference REST rule writes fail.
  The uploaded-attachment and thumbnail sections keep their Project/Asset
  setup in `_rest_setup_metadata` and retain their known synthetic transfer bytes.
  The dotted-query section records its linked seed graph, retirement, and
  thumbnail setup before the first query. Summary capture similarly records
  its seed graph; the REST-only duplicate-ID summary records the sum as an
  expression over the synthetic Shot placeholders, not source-site IDs.
  Text-search capture records its synthetic graph and short-query match too.
  Note mutation capture records its initial graph, the intermediate Reply,
  Project retirement, and scoped Project/Group teardown.
  Cross-entity mutation capture records per-case setup, the initial Shot
  creation, SavedFilter fallback retirement, and scoped cleanup.
  Field-type capture records idempotent synthetic schema prerequisites, the
  Active Icon lookup, interleaved field setup, and site-record cleanup.
  Page settings capture records its Project setup and Page/Project cleanup.
  Navigation capture records the seeded hierarchy, interleaved settings and
  retirements, scoped cleanup, and portable hierarchy paths and name prefix.
  Follow capture records the seed, retire/revive transitions, and cleanup.
  Activity capture records its ordered seed mutations, synthetic upload bytes,
  sudo identity, stream snapshot and offset paging bounds, and scoped cleanup.
  Thumbnail event IDs, image IDs, and filmstrip owner IDs use typed placeholders,
  including event-log range boundaries and thumbnail IDs in image URLs.
  Thumbnail replay runs the shared upload exchanges once and checks the
  image, filmstrip, and clearing observations against the resulting records.
  Attachment replay likewise checks the file metadata, owner, project, links,
  and synthetic tags while cleaning up the uploaded file and tags.
  Fixed dates supplied to synthetic creates retain their RPC wire values.
  Caller IDs are normalized by entity type even when numeric IDs collide.
  Boolean and decimal-string IDs retain their input types when normalized.
  Static replay checks also validate request-only cases without HTTP exchanges.
  Exchanges nested in setup, intervention, and teardown actions are checked
  in order before their result identities are bound.
  Seed-based Booking, parent-retirement, and Task scheduling captures retain
  their final REST cleanup exchanges as teardown on the last case. Earlier
  cleanup exchanges remain at the start of the following case.
  Relationship observations use ordered setup stages for intervening REST
  calls, SavedFilter RPC setup and cleanup, and final REST cleanup.
  Mutation-default cases retain their create and delete exchanges, and the
  main mutation capture retains its final Asset and Shot cleanup.
  Upload captures retain their final cleanup and explicit synthetic overrides
  for the invalid-signature and expired-URL cases.
  Exchanges record whether an Authorization header was present without storing
  its value, and distinguish JSON, form, text, binary, and absent request
  bodies. Protocol captures retain their synthetic CORS request headers and
  final cleanup.
  Record, schema, and site captures retain their final REST cleanup, with
  site calendar-rule cleanup recorded between the surrounding REST calls.
  Export capture records its seeded records, structured web forms, preference
  save/restore, interleaved retirements, and cleanup. Task setup uses REST to
  preserve the source's observed scheduling behavior.
  Work-schedule dictionary captures use ordered section setup stages keyed
  by the observation they precede, plus cleanup after the error cases.
  Task dependency capture records its owners and interleaved REST-created
  Tasks, preserving the source's scheduling behavior.
  Other standalone sections still need equivalent replayable setup metadata.
  `rest_auth` records the synthetic sudo user,
  session-token setup, the intervening retirement, and binding instructions
  for credentials, refresh rotation, bearer variants, and optional expiry.
  Request preparation resolves explicit bindings and verifies binary payloads.
  Response comparison normalizes captured values and binds matching identities
  only after the whole response matches. Individual exchanges can be replayed
  and compared, including token bindings. Ordered case replay supports create
  setup, session creation, retirement, and recorded REST teardown, with
  cleanup through the RPC setup client on failure or exit, including records
  already retired by a replayed REST case. Authentication replay checks claim shapes and rotation
  and can explicitly opt in to waiting for a freshly granted token to expire;
  supported interventions run at their recorded exchange boundaries, embedded
  REST setup creates replay their exchanges with failure cleanup, and
  synthetic file and thumbnail uploads use temporary files and owned records.
  Calendar rule teardown checks the captured deletion result, including
  already-retired rules; omitted cleanup results require a successful deletion.
  RPC setup can validate the shared synthetic footage/timecode fields, update
  and revive owned records, and bind verified lookup results. Fresh synthetic
  prefixes are normalized in replayed responses, including uppercase search
  inputs. Navigation replay scopes root children to owned Projects and
  normalizes synthetic Project IDs in navigation faults.
  Distinct generated user logins, email values, and Status codes receive
  independent synthetic bindings so their uniqueness survives replay.
  Seeded case replay recreates the recorded seed operations with fresh names,
  resolves links and connection IDs, and retires its created records on exit.
  Full REST capture also retires its separately created seed records and linked
  attachments, including after a partial seeding or capture failure.
  Split-task captures retain their setup values as observations; replay checks
  the recorded exchanges and normalizes Task IDs in scheduling faults.
  Successful single-record and batch REST creates are also registered for
  cleanup before their responses are compared.
  PageSettings cannot be retired on the reference server, so replay only
  creates them under owned Pages; retiring those Pages clears their links.
  Known typed record IDs in echoed Ruby fault hashes are normalized for replay.
  Generated Booking, PublishedFileType, PageSetting, and TaskDependency names retain their
  record identities, as do typed IDs in CRUD faults.
  Embedded web and local Attachment IDs in file fields are bound as records;
  URL attachments created on replay-owned records are retired with them.
  Summary comparisons evaluate recorded sums of freshly bound record IDs.
  Request-only mutation, text-search, and raw-RPC translation faults, and
  locally rejected find filters, are checked with HTTP disabled rather than
  being mistaken for successful empty exchanges.
  Known caller links retain their redacted typed shape; replay must bind the
  caller ID and provide the display name for `<caller>` in request inputs.
  A redacted HumanUser login lookup instead uses the supplied caller login;
  last-accessed timestamps are normalized as server-generated values.
  Scoped caller cases grant a fresh sudo token only for a replay-owned user.
  Raw-RPC translation faults retain their inputs and are checked without HTTP.
  Signed-upload replay carries
  forward the live URL signature, expiration, and transfer information.
  Activity replay checks signed uploads and stream snapshots, binds update and
  original event IDs, and resolves paging bounds and self links against the
  fresh stream. All 108 activity cases have replayed against the reference.
  Dictionary observation stages can be converted into ordered exchange cases,
  including intervening RPC setup and timestamp-boundary waits. The 26
  relationship observations' exchanges replay against the reference, and
  all 26 derived values, including timestamp and ID relationships, reverse
  links, cascades, and fault titles, are checked against replayed responses.
  Work-schedule captures replay their reads, staged rule and Task setup,
  observations, validation faults, and scoped cleanup in order; derived
  schedule data, recalculated Task fields, and faults are checked.
  Export replay saves and restores the site flag even on failure, checks web
  forms on owned Pages, and cleans up URL attachments created with records.
  Fifty-two export cases replay, including byte-preserving CSV Id-column
  comparisons. The unknown-Page web mutation still needs safe replay handling.
  Site replay verifies redacted info/spec metadata and retires scoped workday
  rules on success or failure. Schema replay tracks its uniquely named
  synthetic field through retirement and revival and cleans it up on failure.
  Redacted entity-link probes validate any available record's canonical plural
  without persisting its contents. Custom entity replay checks that each type
  is unused and restores its preference even after failure. Other setup actions
  still need implementation.
- The capture runs as `--api rpc|rest|both` (default `both`). It writes the
  existing `shotgun_queries.pkl` (unchanged layout) and a new
  `python_tests/test_data/shotgun_rest_queries.pkl`. That file has the same
  top level (`format_version`, `captured_at`, `server_version`,
  `rest_api_version: "1.1"`, `seed`, sections, `_request_metadata`) plus
  `rest_spec: {"sha256", "paths": {path: [methods]}}` and the REST-only
  sections. `--section` works per API (`--api rest --section dotted_queries`).
- The two APIs are stored separately because each pickle is recaptured
  independently. Each REST run seeds its own project, since mutations aren't
  repeatable. Cases pair up across files by section and case ID (`query_id`
  or step `label`), which come from the same generators (`make_queries`,
  the step lists).
- `REST_SECTIONS` lists which standalone sections run through the REST
  adapter: all §4 exit sections. `authentication_queries`,
  `permission_queries`, and `subscription_queries` are JSON-RPC-specific and
  are replaced by the REST-only sections below.

### 5.4 REST-only capture sections

These sections use `RestShotgun.raw(method, path, …)` directly. Each lists
explicit cases:

- **`rest_protocol`:**
  - version prefixes;
  - 404s for unknown routes, methods, and IDs;
  - trailing slash, HEAD, OPTIONS (including CORS headers), and `Accept`
    variants;
  - every 415 case and invalid JSON (empty, garbage, array-for-hash);
  - entity path forms (§5.5);
  - paging boundaries (0, 1, 4999, 5000, 5001, `abc`, past the end) and the
    link canonicalization cases (unknown parameters, spaces, commas, `*`);
  - `sort=` empty;
  - default ordering;
  - the order of auth versus validation errors.
- **`rest_simple_filters`:** generated from the filter matrix. Every
  `is`/`in` case on a scalar field or dotted scalar path is reissued as
  `GET /entity/{plural}?filter[...]=<string>`, plus the faults for link
  fields and empty values. This shows what string coercion does for each
  data type. Cases without a field-type label are included when the seed
  identifies their field as scalar, as is the ID no-match case. Simple list
  filters accept the strings `123` and `Alpha,123` even though their RPC
  inputs contain non-string values; invalid number and date strings fault.
- **`rest_auth`:**
  - every grant and fault in §2.3, recording **claim names and shapes, not
    values**;
  - refresh rotation, the sudo scope (valid, unknown, retired);
  - session token exchange (from a JSON-RPC `get_session_token`);
  - a script grant when `SHOTGUN_SCRIPT_NAME` and `SHOTGUN_API_KEY` are
    present;
  - Bearer header variants;
  - an optional `--slow` case that waits out a token to record the
    expired-token body. The tracked fixture includes this observation;
    replaying it requires `allow_expiry_wait=True` and takes about ten minutes.
- **`rest_records`:**
  - default fields for list versus single reads;
  - `fields=*`;
  - the attribute/relationship split for each data type;
  - dotted link fields;
  - `related` links;
  - the relationships endpoint and its faults;
  - file-field GETs with `alt`;
  - create, update, and batch response shapes, including the create-format
    datetime quirk, `options[fields]=` empty, the second-delete code, and
    batch rollback.
- **`rest_uploads`:** the full flow for record attachments, image, and
  filmstrip; signature and expiry faults; multipart rejection; missing
  completion keys; default-field upload and multipart route probes. On the
  reference, default-field initiation returns 200, an unsigned PUT or empty
  completion returns 400, and both multipart routes return 400 with or
  without a field.
- **`rest_schema`:** redacted entity and field-list reads plus create, read,
  update, retirement, and revival of a disposable custom Asset field.
- **`rest_site`:** info, spec (hash and paths only), redacted schema,
  preferences GET and update, license, subscriptions, transcode, the export
  422, work day rules,
  `_update_last_accessed`, the hierarchy faults, and the social-route
  validation faults.

### 5.5 Entity names

The clone already has the canonical plurals (§2.5), so the capture doesn't
need to build a plural map. It checks the two things the clone can't show:

- **Output agreement:** for every type in `/schema` that has a record, check
  that the record `self` link equals the clone's
  `name_pluralized_underscored`. Store the mismatches; the expected result is
  none. This keeps the assumption checked when the reference server
  upgrades.
- **Input resolution:** store a `rest_entity_path_forms` case list. For every
  routable type, try the exact type, `name_underscored`,
  `name_pluralized_underscored`, upper case, lower camel case, and spaced
  and dashed variants. Add the hand-picked edge cases from §2.5
  (`event_log_entrys`, `event_log_entry_s`, `softwares`, `statuss`,
  `human_userses`, `workdayrule`) and a few non-routable internal and
  disabled types. Use `GET /schema/{form}`: it is read-only and needs no
  records. `inflect.rs` must reproduce every 200/404 exactly.

To cover custom entities, the capture can briefly enable one unused custom
entity of each kind through `/preferences/update_prefs`, as was done once
by hand (§2.5). It creates and retires one record, runs the path forms, and
then restores the original `use_<plural>` values in a `finally` block. This
step is opt-in (`--custom-entities`), because it touches site-wide
preferences.

### 5.6 Normalization

Extend `CaptureRequestTrace.normalize`. All existing rules still apply; for
example, 32-hex error IDs already become `<uuid>`.

- JWT access and refresh tokens become `<token>`, and decoded claims become
  `<claims:{sorted claim names}>`.
- Dashed UUIDs (`upload_id`, batch delete `uuid`, `jti`) become `<uuid>`.
- The origin in absolute URLs (`http://127.0.0.1`, or fake-sg's
  `http://127.0.0.1:<port>`) becomes `<origin>`.
- `signature`, `expiration`, `Expires`, `Signature`, and `AccessKeyId` query
  values become placeholders. The parameter names and order are kept.
- **IDs inside link paths:** `/entity/<plural>/<id>`,
  `/entity/<Type>/<id>`, and `…/projects/<id>/…` go through `dynamic_ids`,
  giving for example `/entity/assets/<Asset#3>`. The normalizer learns each
  plural's type from the responses themselves: every record object carries
  both `type` and a `links.self` path. The request side uses the path
  `RestShotgun` built for a known type.
- Server timestamps in ISO and Ruby `to_s` forms in `created_at`,
  `updated_at`, and upload `timestamp` become `<datetime>`. The two formats
  are kept distinguishable as `<datetime:iso>` and `<datetime:ruby>`,
  because the format is the behavior under test.
- Login and display name of the caller become `<caller>`, as they do today.

`check_public_data` runs on the REST pickle too. The tests' private-detail
check covers it.

### 5.7 `TEST_QUERIES.md`

`write_query_matrix` gains a REST part. For each paired case it shows the
`shotgun_api3` call, the REST request line(s) (method, path with query,
body), and the REST status and outcome, then lists the REST-only sections.
The existing "every capture is listed" test is extended to the REST pickle.

---

## 6. Tests

1. **Fixture-only (`python_tests/test_rest_reference.py`, no server):**
   - the REST pickle covers every spec path and method (from `rest_spec`)
     except paths listed as unreachable on the reference;
   - no private values;
   - placeholders resolve;
   - `RestUntranslatable` appears only for the listed methods and arguments;
   - **paired RPC/REST equality:** for each case in both pickles, the
     translated REST result equals the RPC result, except for a short,
     documented list of differences (including REST `schema_read` field
     metadata, follower UUIDs, batch delete shape, and fault text families).
     This catches adapter bugs and documents the
     differences.
2. **Replay (`python_tests/test_rest_api.py`):**
   - start fake-sg on the same database builders the JSON-RPC tests use
     (`build_database` from `standard_schema.json`);
   - construct `RestShotgun(f"http://127.0.0.1:{port}", login=…, password="not-checked")`;
   - run each `REST_SECTIONS` capture function and compare with the REST
     pickle, the same way `test_standard_mutations.py` does;
   - replay REST-only sections literally: substitute placeholders, send the
     exchange, and compare the normalized response, status, and content
     type.
3. **HTTP checks for server behavior** (AGENTS.md): auth on/off, token
   tampering and expiry (with a short lifetime set through a test-only
   path, or by signing an expired token in-process), shared-database token
   acceptance across two servers, `in_memory` behavior, and the upload size
   limit through REST.
4. **Rust unit tests:** the ActiveSupport `underscore`, `singularize`, and
   `camelize` port and the §2.5 path-resolution matrix, query canonicalization, bracket
   parameter parsing, dry-validation message trees, envelope splitting, the
   create-format datetime renderer, the JWT round trip, and the
   upload-signature round trip.
5. CI needs no new commands: `cargo test` and `uv run pytest python_tests`
   cover everything above.
6. Follow the `python_tests/` layout of one module per behavior. Load the
   REST snapshot in `conftest.py` next to the existing `snapshot` fixture,
   and keep REST helpers (`RestShotgun` construction, exchange replay) in a
   plain helper module, like `web_session.py`.

---

## 7. Documentation updates

- **`COMPATIBILITY.md`:** a new "REST API" section with a per-endpoint
  status table (Supported, Partial, Fault-only, Not implemented), plus
  links to the REST-only differences in §2.10.
- **`README.md`:** say that REST is served on the same port under
  `/api/v1.1`, with a short token-and-query example using `urllib`/`requests`.
- **`AGENTS.md`:** describe the REST layer accurately once it exists
  (module layout, shared operations, the structured `Fault`, the secrets
  table, REST fixtures and capture flags). Remove any planned-only wording
  as each part ships.
- **`PYTHON_MODULE_DOC`** (`src/python.rs`): one paragraph on REST access to
  a started server. No Python signature changes are needed. Regenerate the
  stubs through the build as usual.
- **`UNOFFICIAL_APIS.md`:** no change. REST is an official, documented API.
- **`TEST_QUERIES.md`:** regenerated (§5.7).

---

## 8. Open questions to settle on the reference site

1. The expired-token and retired-user 401 bodies, the script and session
   grant claim sets, and whether `scope` also works with refresh.
2. The order of auth, content-type, JSON, and parameter checks when a
   request has several problems.
3. The exact `page[size]` upper bound (the message says "< 5000", but 5000
   passes).
4. Default list ordering with no `sort`.
5. Whether `_text_search` honors `sort` and `page` (one probe returned
   unsorted results with no paging links).
6. Settled: the documented PUT interface has no multi-entity update mode;
   the probed query forms are ignored and the body form faults (§2.8).
7. Filmstrip upload type; the transcode metadata success body; the upload
   URL `expiration` window.
8. CORS headers on `OPTIONS` and on normal responses.
9. `PUT /preferences/update` (REST "enable custom entity") on a site that
   allows it. Custom entities can already be toggled through the web
   preference `use_<plural>`, which is reversible (§2.5).
10. Unexported routes: `spec.{other}` formats, `/entity/{e}/{id}/` with a
    trailing slash, and `GET /entity/_batch`.
11. Whether REST requests write the same EventLogEntry and activity records
    as JSON-RPC (meta, `session_uuid`, `request_uuid`). Compare paired
    `activity_queries`.
12. Image URLs: the reference returned its configured host. Confirm JSON-RPC
    does the same, so both front ends can stay on the request origin.

Read-only follow-up checks against the development site in `.env` confirmed
that a session-token grant returns the expected claim names, refresh ignores a
valid sudo scope, CORS echoes the supplied origin on preflight and normal
responses, and record URLs accept a trailing slash. The `page[size]` boundary,
default ID ordering, request-validation precedence, and expired-token detail
are already asserted by the sanitized REST fixture. `.xml` and `.yml` spec
paths returned 406 with `Accept: application/json`, while `.json` and `.yaml`
were available; `GET /entity/_batch` returned 404. The sampled JSON-RPC image
URL was absolute but did not match the `.env` server origin. Script-grant
claims could not be checked because script credentials were not configured.
No preference or entity writes were made to settle the remaining write-dependent
questions: a site that accepts `/preferences/update`, retired-user bearer
faults, and REST-vs-JSON-RPC EventLogEntry side effects.

---

## 9. Risks

- **Fault text drift.** REST titles and sources are derived from engine
  messages. Without the structured `Fault`, every new fault would need
  string surgery. Do the §3.3 refactor first.
- **Quirk density.** Create-format datetimes, always-present `next`, type
  names in follow links, singular names in schema create links, `text/html`
  404s, `" "` bodies, `id: 1`, and the `{"error": …}` transcode body are
  each easy to "fix" by accident. Each needs a named replay case so it
  can't regress silently.
- **Pickle size.** The REST fixture repeats many cases with full HTTP
  bodies. Keep binary bodies as digests, and consider compressing the
  pickle if it grows past a few MB. It is tracked, trusted test data, just
  like `shotgun_queries.pkl`.
- **Reference-site pollution.** REST capture creates and retires records,
  fields, and work day rules in synthetic projects. Keep every created name
  synthetic and unique, as the current capture does.
