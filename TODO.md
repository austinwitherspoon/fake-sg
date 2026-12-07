# REST API TODO

Tasks for implementing the Shotgun REST API, broken out from
[REST_API_PLAN.md](REST_API_PLAN.md). Section numbers (§) refer to that plan,
which holds the observed reference behavior each task must match. Record
faults explicitly, reuse the shared engine instead of duplicating it, and keep
server details and credentials out of fixtures and docs.

Phases 1–2 can overlap with phase 0. Every other phase ends when its listed
reference sections replay green.

## Phase 0: Capture infrastructure and REST fixture (§5)

### `RestShotgun` client adapter (§5.2)

- [x] Add `scripts/shotgun_rest_client.py` with `class RestShotgun(Shotgun)`,
  constructed with `connect=False` plus a token grant.
- [x] Add a `raw(method, path, …)` method for REST-only capture sections.
- [x] Translate `find` / `find_one` to `POST /entity/{plural}/_search`:
  array filters, `filter_operator="any"` as a hash with `or`, `fields`, `sort`
  from `order`, `page` from `limit`/`page`, `limit=0` following pages until a
  short page, `find_one` with `page[size]=1`, `retired_only` →
  `options.return_only=retired`, and `include_archived_projects`.
- [x] Translate `summarize` and `text_search` (`limit` → `page.size`).
- [x] Translate `create`, `update`, `delete`, `revive`, and `batch`
  (CamelCase `entity`).
- [x] Translate `schema_read`, `schema_entity_read`, `schema_field_read`
  (with `project_id`), and `schema_field_create` / `_update` / `_delete`.
- [x] Translate `upload`, `upload_thumbnail`, and
  `upload_filmstrip_thumbnail` through the three-step upload flow, and
  `download_attachment` through `alt=original`.
- [x] Translate `follow`, `unfollow`, `followers`, `following`,
  `activity_stream_read`, and `note_thread_read`.
- [x] Translate `nav_expand`, `nav_search_string`, `nav_search_entity`,
  `work_schedule_read`, `work_schedule_update`, `preferences_read`,
  `update_project_last_accessed`, `export_page`, `user_subscriptions_read`,
  and `user_subscriptions_create`.
- [x] Raise `RestUntranslatable(Fault)` for `additional_filter_presets`,
  `text_search` `project_ids`, `share_thumbnail`, `get_session_token`,
  `authenticate_human_user`, `_call_rpc`, and RPC-shaped `info`.
- [x] Translate results back to `shotgun_api3` shapes: merge `attributes`
  and `relationships[*].data` into flat dicts and parse datetimes like
  `convert_datetimes_to_utc=False`.
- [x] Raise `Fault(title)` for REST errors with the full error on
  `fault.rest_error`; raise `AuthenticationFault` for 401s.
- [x] Keep setup helpers such as `seed_project` on a plain JSON-RPC client.

### Exchange recording (§5.3)

- [x] Append every HTTP exchange to the active `CaptureRequestTrace`: method,
  prefixed path, ordered query pairs, `content-type` and `accept`, and body
  (JSON, form fields with secrets replaced, or `{"bytes_sha256","length"}`).
- [x] Record response `status`, `content-type`, and body (JSON, text, or
  bytes digest).
- [x] Attach `"rest_exchanges"` next to `"request"` in
  `CaptureCases.append` and `attach_captured_request`.
- [x] Add `--api rpc|rest|both` (default `both`); keep `--section` working
  per API.
- [x] Write `python_tests/test_data/shotgun_rest_queries.pkl` with the
  existing top-level layout plus `rest_api_version`,
  `rest_spec: {"sha256","paths"}`, and REST-only sections.
- [x] Seed a separate project for each REST run; pair cases with the RPC
  pickle by section and case ID.
- [x] Add `REST_SECTIONS` listing which standalone sections run through the
  adapter (all phase exit sections, not `authentication_queries`,
  `permission_queries`, or `subscription_queries`).

### REST-only capture sections (§5.4)

- [x] `rest_protocol`: version prefixes; 404s for unknown routes, methods,
  and IDs; trailing slash, HEAD, OPTIONS (with CORS headers), and `Accept`
  variants; every 415 case; invalid JSON (empty, garbage, array-for-hash);
  paging boundaries (0, 1, 4999, 5000, 5001, `abc`, past the end); link
  canonicalization (unknown parameters, spaces, commas, `*`); `sort=` empty;
  default ordering; auth-versus-validation ordering.
- [x] `rest_simple_filters`: reissue every scalar and dotted scalar `is`/`in`
  case from the filter matrix as `GET ?filter[...]=<string>`, plus link-field
  and empty-value faults.
- [x] `rest_auth`: every grant and fault in §2.3 (claim names and shapes,
  not values); refresh rotation; sudo scope (valid, unknown, retired);
  session-token exchange; a script grant when `SHOTGUN_SCRIPT_NAME` and
  `SHOTGUN_API_KEY` are set; Bearer header variants; an optional `--slow`
  expired-token case.
- [x] `rest_records`: list versus single default fields; `fields=*`; the
  attribute/relationship split per data type; dotted link fields; `related`
  links; the relationships endpoint and faults; file-field GETs with `alt`;
  create, update, and batch shapes (create-format datetimes,
  `options[fields]=` empty, second-delete code, batch rollback).
- [x] `rest_uploads`: record attachment, image, and filmstrip flows;
  signature and expiry faults; multipart rejection; missing completion keys.
- [x] `rest_site`: info, spec (hash and paths only), preferences GET and
  update, license, subscriptions, transcode, export 422, work day rules,
  `_update_last_accessed`, hierarchy faults, and social-route validation
  faults.

### Entity name checks (§5.5)

- [x] Output agreement: for every `/schema` type with a record, check that
  the record `self` link equals `name_pluralized_underscored`; store
  mismatches (expected none).
- [x] Input resolution: build `rest_entity_path_forms` from every routable
  type (exact, `name_underscored`, `name_pluralized_underscored`, upper case,
  lower camel case, spaced, dashed), the §2.5 hand-picked edge cases, and some
  non-routable internal and disabled types, using `GET /schema/{form}`.
- [x] Add opt-in `--custom-entities` that enables one unused custom entity of
  each kind, creates and retires a record, runs the path forms, and restores
  `use_<plural>` in a `finally` block.

### Normalization (§5.6)

- [x] Replace JWTs with `<token>` and decoded claims with
  `<claims:{sorted names}>`.
- [x] Replace dashed UUIDs (`upload_id`, batch delete `uuid`, `jti`) with
  `<uuid>`.
- [x] Replace absolute URL origins with `<origin>`.
- [x] Replace `signature`, `expiration`, `Expires`, `Signature`, and
  `AccessKeyId` query values with placeholders, keeping names and order.
- [x] Route IDs in link paths (`/entity/<plural>/<id>`, `/entity/<Type>/<id>`,
  `…/projects/<id>/…`) through `dynamic_ids`, learning plurals from response
  records and request paths.
- [x] Replace server timestamps with `<datetime:iso>` or `<datetime:ruby>`.
- [x] Replace the caller's login and display name with `<caller>`.

### Capture and fixture tests

- [x] Capture `shotgun_rest_queries.pkl` from the reference site.
- [x] Run `check_public_data` on the REST pickle.
- [x] Extend `write_query_matrix` with the REST part of `TEST_QUERIES.md`
  (§5.7) and extend the "every capture is listed" test to the REST pickle.
- [x] Add `python_tests/test_rest_reference.py` (no server): spec path and
  method coverage, no private values, placeholders resolve,
  `RestUntranslatable` only where listed, and paired RPC/REST equality with a
  documented list of differences.
- [x] Load the REST snapshot in `conftest.py` next to `snapshot`.

## Phase 1: Engine refactor and REST skeleton

- [x] Add `OpContext` (schema, database, caller claim, origin,
  `ServerOptions`) and extract each `shotgun_api::dispatch` arm into an
  `op_*` operation returning `Result<Value, Fault>` (§3.2). Ship alone with no
  behavior change; the full pytest suite must pass.
- [x] Add the structured `Fault` type (code, message, summary, field, detail,
  kind) (§3.3); keep JSON-RPC output byte-identical.
- [x] Convert fault sites to structured faults one family at a time, driven
  by paired captures: unknown fields, invalid relations, value types, missing
  records, and invalid entity types first. Every paired engine fault the
  pytest suite produces now renders the captured REST error, except the
  navigation faults listed under phase 7.
- [x] Add `src/rest_api.rs` and `src/rest_api/` with module docs (§3.1).
- [x] Merge `rest_api::routes` in `src/lib.rs` and add `/api/v1` to
  `prefixed_route`'s prefix list.
- [x] Route under `/api/v1` and `/api/v1.1`, keeping the called prefix
  (`RestPath`) for the links built in phase 3; `/api/v2` returns 404.
- [x] `rest_api/error.rs`: `RestError` and rendering (`id` as 32-hex, `null`
  for unparseable bodies with no charset, `1` for upload signature errors),
  and conversion from `Fault` and auth errors.
- [x] Preserve the observed `meta.crud_error_uuid` on applicable CRUD failures.
  Every captured CRUD failure fake-sg produces is classified; create-time
  failures without a capture (such as text length limits) stay unclassified.
- [x] Generic 404 code 103 for unknown paths, unknown methods, and
  non-numeric IDs; accept trailing slashes.
- [x] HEAD as GET with empty body; OPTIONS as 200 with empty body and no
  content type.
- [x] Response content type from `Accept` (`text/html` echoes the JSON body
  as `text/html; charset=utf-8`).
- [x] 415 checks: api3 array/hash types for `_search`, `_summarize`, and
  `_text_search`; `application/json` elsewhere; form encoding for
  `/auth/access_token`.
- [x] JSON body parser with Ruby-style parse messages (unexpected token at
  column N, empty input) and `Expected Hash but received Array.`
- [x] `GET /` info with the §2.2 keys, values describing fake-sg like
  JSON-RPC `info()`.

## Phase 2: Authentication (§2.3, §3.4)

- [x] Add `_fake_sg_secrets(name, value)`, created on demand, holding the JWT
  key and upload signature key; confirm `in_memory` copies it.
- [x] HS256 JWT sign and verify (keep dependencies small; update
  `Cargo.lock`).
- [x] Access and refresh token claims per §2.3, plus the private
  `fake_sg_name` claim; `iss`/`aud` from the request host; 600 s and
  86,400 s lifetimes.
- [x] `password` grant through the human-user check.
- [x] `client_credentials` grant through the script check.
- [x] `session_token` grant through `authenticate_session`.
- [x] `refresh_token` grant with rotation of both tokens.
- [x] `scope=sudo_as_login:<login>` through `identity::sudo`.
- [x] Token endpoint faults from the §2.3 table, with `source: {}` (400) and
  `source: null` (401).
- [x] Respect `ServerOptions.authentication`: any password works when off,
  but session and refresh tokens are always checked.
- [x] Bearer middleware producing `identity::Claim`; 401 `Unauthorized` for
  missing, malformed, non-Bearer, expired, or tampered tokens.
- [x] Route REST calls through the same per-caller permission checks as
  JSON-RPC.
- [x] Rust unit tests for the JWT round trip, expiry, and tampering.

## Phase 3: Reads

### Entity names (§2.5)

- [x] Add `schema::Entity` accessors for `name_underscored` and
  `name_pluralized_underscored` from `javascript_schema`.
- [x] `rest_api/inflect.rs`: port ActiveSupport `underscore`, `camelize`, and
  `singularize` with the default English rules (singulars, irregulars,
  uncountables).
- [x] Resolve paths by comparing `camelize(singularize(underscore(path)))`
  with `camelize(underscore(Type))` over types `GET /schema` lists; 404 with
  `Entity type '<x>' does not exist.` otherwise.
- [x] Unit tests with the §2.5 accept/reject matrix.

### Parameters (§2.5, §2.6)

- [x] `rest_api/params.rs`: bracket query parsing (`filter[a.b]`,
  `page[size]`, `options[x]`, `entity_fields[T]`) keeping raw strings.
- [x] Dry-validation-style checks building the `source` tree, listing all
  failures together, with string array index keys and the §2.6 messages.
- [x] `fields` (`*` for all), `sort` with `-` and `sort must be filled`.
- [x] `page[size]` and `page[number]` limits (default 500; settle the 5000
  boundary).
- [x] `options[return_only]` and `options[include_archived_projects]` (reference
  boolean coercion).
- [x] Simple `filter[...]`: comma split to `in`, AND combination,
  `filter must be a hash`.

### Read mapping and `_search` (§2.7)

- [x] Map `fields`, `sort`, `page`, and `return_only` to `read::read`; list
  default no fields, single-record default all fields.
- [x] Send simple filters as string values so the engine produces the
  observed coercion faults.
- [x] `GET /entity/{entity}` list.
- [x] `POST /entity/{entity}/_search` with array and nested hash filters,
  `Query is not an Array/Hash`, `Invalid condition`, `filters is missing`, and
  `fields`/`sort`/`page`/`options` in the body.
- [x] Translate engine read faults to REST titles and `source` (unknown
  fields, unsupported operators, simple-filter link values via `ruby.rs`).

### Envelope (§2.4, §2.5)

- [x] `rest_api/envelope.rs`: record envelope key order; split attributes and
  relationships by data type (dotted paths always in attributes).
- [x] Relationship `self` links and `related` links for non-null single
  links only; keep extra link-item keys.
- [x] Record `self` links with `name_pluralized_underscored`.
- [x] Canonical collection links: sorted form-encoded query, unknown params
  dropped, `page` only when sent, always-present `next`, `prev` when
  `page[number] > 1`, `_search` links from URL query only.
- [x] Emit attributes and relationships in schema field order.
- [x] Unit tests for envelope splitting and query canonicalization.

### Single records and field endpoints (§2.6, §2.7)

- [x] `GET /entity/{entity}/{id}` with `Asset: N not found` (404, 104).
- [x] `GET /entity/{entity}/{id}/relationships/{field}` with non-link (400,
  103) and unknown-field (404) faults.
- [x] `GET /entity/{entity}/{id}/{field}` for `image`, `filmstrip_image`, and
  url/attachment fields, returning the URL, hash, or null.
- [x] `alt=original` streaming (images as `image/jpeg`, attachments with
  stored content type) through existing `upload` download code.
- [x] `alt=thumbnail` 404 code 104 with `text/html` content type; bad `alt`
  and non-file field faults. (The reference actually serves an attachment's
  own bytes for `alt=thumbnail` and an image's rendered JPEG; fake-sg does
  the same. For images `alt=original` serves the uploaded original on the
  reference, but fake-sg keeps only the rendered JPEG.)
- Not done in Phase 3: dotted relationship field names (406 on the
  reference); IDs and number filters outside int32 (reference: 400 code 104
  `Read failed for entity type [Asset]`, JSON-RPC CRUD ERROR #10).

## Phase 4: Writes (§2.4, §2.8)

- [x] `POST /entity/{entity}` create through `write::write`, returning 201
  with no top-level links.
- [x] Create-format renderer: non-null fields only without `options[fields]`
  (multi-entity always, as `[]`), Ruby `Time#to_s` datetimes, and empty
  `options[fields]=`; unit test the datetime renderer.
- [x] Translate write faults (invalid data, bad date_time, unknown create
  field).
- [x] `PUT /entity/{entity}/{id}`: write, re-read with `options[fields]` or
  all fields, add `links: {}` and `status: "successful"`; accept `{}`.
- [x] Update and delete of missing records (`Entity of type [...] with id=N
  does not exist.`, 104).
- [x] `DELETE /entity/{entity}/{id}` returning 204; second delete uses code
  103.
- [x] `POST /entity/{entity}/{id}?revive=true` with `meta.did_revive`,
  `revive is missing`, and `revive must be true`.
- [x] `POST /entity/_batch`: exact CamelCase `entity` (code 104 otherwise),
  `request_type` and `data` checks, batch-specific field fault text.
- [x] Batch: one transaction, positional results, delete results with dashed
  event UUID and `did_delete`, `id=0` without `record_id`, empty list
  `{"data":[]}`.
- [x] Batch: roll back and return the failing request's single error.
- [x] Settle `multi_entity_update_modes` support in `PUT` (§2.8).

## Phase 5: Summaries, text search, schema

- [x] `POST /entity/{entity}/_summarize`: `filters`, `summary_fields`,
  `grouping`, `options`; enum validation tree; `{"data":{summaries, groups}}`.
- [x] `POST /entity/_text_search`: `text`, `entity_types`, `sort`, `page`;
  map engine output to `{"id","type","attributes":{"name","links","status"},
  "links":{"self"}}`; no pagination links.
- [x] Settle how `_text_search` applies `sort` and `page`.
- [x] `GET /schema` and `GET /schema/{entity}` (path kept as given) with
  `project_id`.
- [x] `GET /schema/{entity}/fields[/{field}]` field records with `project_id`
  affecting `visible` and `valid_values`.
- [x] `POST /schema/{entity}/fields` (201, `name_underscored` self link,
  `data_type is not valid`, missing `name` fault).
- [x] `PUT /schema/{entity}/fields/{field}` (200, invalid property fault).
- [x] `DELETE /schema/{entity}/fields/{field}` (204, then 404).
- [x] New field revive in `schema_ops` and
  `POST /schema/{entity}/fields/{field}?revive=true` (204).

## Phase 6: Files (§2.9 uploads)

- [x] `GET …/_upload?filename=x`: `timestamp`, `upload_type` by field,
  signed absolute `upload` link, `complete_upload` link.
- [x] Faults: `filename is missing`, non-file field, and multipart rejection
  with the `sg` storage source text.
- [x] Reject `GET …/_upload/multipart` and `POST …/multipart_abort` on `sg`
  storage.
- [x] Signed `PUT`: check signature and expiry (`id: 1`, `Signature did not
  match`), store bytes through `file_storage` with the 64 MiB SQLite limit,
  return a v1 `upload_id`.
- [x] Add `_fake_sg_pending_uploads` and clean it up on completion or expiry.
- [x] `POST …/_upload` completion: validate `upload_info` and `upload_data`
  (listing every missing key), call existing `write::upload` /
  `upload_thumbnail`, return 201 with body `" "`.
- [x] `filmstrip_image` uploads (settle their `upload_type`).
- [x] `POST /transcode/attachment_metadata/{id}` with the
  `{"error": "Attachment N not found"}` 404 (settle the success body).
- [x] Unit test the upload signature round trip.

## Phase 7: Social, navigation, site endpoints (§2.9)

- [x] `POST /entity/human_users/{id}/follow` (`entity`/`record_id` items,
  204).
- [x] `PUT /entity/{entity}/{id}/unfollow` (`user_id`, 204).
- [x] `GET /entity/{entity}/{id}/followers` with CamelCase type links and no
  top-level links.
- [x] `GET /entity/human_users/{id}/following` with `entity` and
  `project_id` filters.
- [x] `GET /entity/{entity}/{id}/activity_stream` with `limit`, `min_id`,
  `max_id`, and `entity_fields[...]`.
- [x] `GET /entity/notes/{id}/thread_contents` with `entity_fields[...]`.
- [x] `POST /hierarchy/_expand` and `POST /hierarchy/_search`. Their code 107
  faults need `source: null`, and `Uncaught exception!` messages drop that
  prefix in the REST title.
- [x] `PUT /entity/projects/{id}/_update_last_accessed`.
- [x] `GET /preferences` with `prefs` filtering and `links.self` only when
  filtered.
- [x] `PUT /preferences/update` returning 400 code 111.
- [x] `GET` and `PUT /schedule/work_day_rules` (`recalculate_field`, date
  range self link).
- [x] `GET /license_info` returning 401 code 110.
- [x] Subscription routes returning 404 code -1 by default; serve the local
  store when `user_subscriptions=True` (207 on partial failure).
- [x] `GET /exports/page/{id}[/{layout}].{format}` CSV and the 422
  `text/csv` retired-page fault.

### Spec from the clone (§4.10)

- [x] `clone_schema` fetches `spec.json`, `spec.yaml`, and `/api/v1.1/`
  into `_fake_sg_rest_metadata`, with warnings on failure.
- [x] `GET /spec.{json,yaml}` serves the stored document with server URLs
  rewritten to the request origin, and the reference 404 when absent.

## Tests (§6)

- [ ] `python_tests/test_rest_api.py`: start fake-sg from `build_database`,
  run each `REST_SECTIONS` capture function through `RestShotgun`, and compare
  with the REST pickle. Existing split replays cover protocol, reads, uploads,
  social/site routes, and cloned REST metadata; mutation capture sections still
  need an end-to-end fake-sg replay harness. A record replay attempt also
  exposed missing source-specific inferred Connection routing in the standard
  test schema (`Asset._fake_sg_addressings_cc_connections`), so the harness
  needs an appropriate fixture before those cases can be compared reliably.
- [ ] Replay REST-only sections literally (placeholders, normalized body,
  status, content type). Protocol, read, and upload cases have focused literal
  replays; replaying every REST-only capture section remains open.
- [x] HTTP checks: auth on/off, token tampering and expiry, token acceptance
  across two servers sharing a database, `in_memory`, and the REST upload
  size limit.
- [x] Rust unit tests for bracket parsing and dry-validation message trees.
- [x] Keep REST test helpers in a plain helper module.

## Documentation (§7)

- [x] `COMPATIBILITY.md`: REST API section with a per-endpoint status table
  and the §2.10 differences.
- [x] `README.md`: REST served under `/api/v1.1` on the same port, with a
  short token-and-query example.
- [x] `AGENTS.md`: REST layout, shared operations, structured `Fault`,
  secrets table, REST fixtures, and capture flags, as each part ships.
- [x] `PYTHON_MODULE_DOC`: one paragraph on REST access.
- [x] Regenerate `TEST_QUERIES.md`.

## Open questions to settle on the reference site (§8)

- [x] Expired-token 401 body (`Token Expired` in the capture), session grant
  claim set (confirmed on the live site), and whether `scope` works with
  refresh (a valid sudo scope was ignored).
- [ ] Script-grant claim set; script credentials were not configured.
- [ ] Retired-user bearer 401 body; no valid token for a retired user was
  available for a non-mutating probe.
- [x] Order of auth, content-type, JSON, and parameter checks (captured cases
  assert each validation boundary).
- [x] Exact `page[size]` upper bound: 5000 succeeds; 5001 fails with 400.
- [x] Default list ordering with no `sort`: captured records are ordered by
  ascending IDs.
- [x] Whether `_text_search` honors `sort` and `page`.
- [x] `multi_entity_update_modes` in `PUT` (§2.8).
- [x] Filmstrip upload type, transcode success body, and upload URL
  `expiration` window.
- [x] CORS headers on `OPTIONS` and normal responses (live preflight and info
  probes echoed the supplied origin).
- [ ] `PUT /preferences/update` on a site that allows it; the available
  self-hosted site returns code 111, and no preference write was attempted.
- [x] Unexported routes: `.xml` and `.yml` specs, a record trailing slash,
  and `GET /entity/_batch` were probed; only `.json`/`.yaml` and the trailing
  slash record route succeeded.
- [ ] Whether REST writes the same EventLogEntry and activity records as
  JSON-RPC; this requires reference-site writes, so it remains unverified.
- [x] Whether JSON-RPC image URLs also use the configured host: a live
  JSON-RPC image URL was an absolute thumbnail route but did not match the
  `.env` server origin.
