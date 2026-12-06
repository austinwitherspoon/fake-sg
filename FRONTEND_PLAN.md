# fake-sg web UI plan

A basic browser UI for fake-sg: log in, find Pages, browse project and
non-project entities in a Shotgun-style grid, and create, delete (trash), and
revive records. It is **not** a 1:1 copy of the real web app. It reads and
writes the real site's data formats (`Page`, `PageSetting`, `SavedFilter`) so
that cloned layouts show up and UI changes are stored the way the real server
stores them.

Everything here comes from two sources on a reference site (v8.87):

1. Every `Page`, `PageSetting`, and `SavedFilter` record, read through
   `shotgun_api3`.
2. Signing in to the web app, browsing grids, and watching what each UI action
   wrote, checked again through `shotgun_api3`.

Items marked **(unverified)** were not observed and need checking before they
are implemented. The site was disposable, so writes (Page creation, PageSetting
writes, Save Page, saved filters) were tested directly.

---

## 1. Goals and non-goals

**MVP goals**

- Log in and out with the same credentials and sessions JSON-RPC uses.
- A header like the real site's: a site-wide entity search, a **Pages** menu
  with page search (typing `Shots Global` finds the global Shots page), a
  **Projects** menu, and a user menu.
- Entity grid pages, driven by their `PageSetting` trees, for both global
  (non-project) and project pages. They support columns, column sizing,
  sorting, grouping with group counts, paging, the filter side panel, filter
  presets, and per-user layout saving with **Revert Page**.
- Create, edit, delete (send to Trash), and revive records. Detail pages are
  simple and server-rendered.

**Non-goals (for now)**

- Pixel-level or DOM-level parity. The real app's private endpoints
  (`/crud/requests`, `/autocomplete/query`, `/update/updates`,
  `/preferences/set_page_overlay_settings`) are out of scope.
- Every page type and widget. Section 10 lists them all as a roadmap.
- A JavaScript build step or framework.

## 2. Ground rules

- **Data access goes through the public API layer.** Server handlers and
  browser JavaScript both use only `shotgun_api3` methods: `read`
  (find/find_one), `create`, `update`, `delete`, `revive`, `batch`,
  `summarize`, `schema_*_read`, `query_display_name_cache` (`text_search`),
  `nav_expand`, `nav_search`, `follow`, and `get_session_token`. Each call goes
  through the same dispatcher as `/api3/json`, as the signed-in caller, so the
  UI gets fake-sg's permissions, faults, retirement cascades, and event logs
  for free. Building the UI on the API also tests fake-sg.
- **Exceptions are listed explicitly** (section 5.4). Each one is something
  the real web app does that the public API cannot do.
- **The server renders the HTML.** The only JavaScript is vanilla
  (no framework, no bundler). It powers the grid, the filter panel, and the
  header menus' type-ahead.
- **Use the real site's URL shapes** for navigation (`/user/login`,
  `/page/{id}`, `/detail/{Type}/{id}`, ...). This keeps existing behavior
  working: fake-sg already redirects unauthenticated web requests to
  `/user/login?return_path=...`. Frontend tests can also use the same URLs
  against fake-sg and a real site. UI-only endpoints and assets go under
  `/fake-sg/`.

---

## 3. What the real site does (observed)

### 3.1 Page

`Page` has these fields: `name`, `page_type`, `entity_type`, `project`,
`ui_category`, `folder`, `default_type`, `shared`, `system_owned`, `admin`,
`description`, `tags`, `current_user_favorite`,
`last_accessed_by_current_user`, `accesses_by_current_user`, `last_accessed`,
`hits_last_month`, and the audit fields. Reading the computed
`current_user_can_see` field in a multi-record `find` fails on the real server
with `CRUD ERROR #10`, though `find_one` works.

**Creating Pages through the API** (verified with `create`):

- `page_type`, `ui_category`, and `default_type` are read-only: passing one
  faults with `Page.page_type is read only` (and so on).
- `entity_type` is editable on create only. `update` faults with
  `Page.entity_type is editable on create only:` plus the Ruby `pp` of
  `{"field_name" => "entity_type", "value" => ...}`.
- `entity_type` is required in practice. Without it, `create` faults with
  `API create() CRUD ERROR #6: Create failed for [Page]: The entity type [] does
  not have a default entity query page to use as a template. Please contact
  Shotgun Support.` An unknown type faults with the usual `Invalid field
  value ... is not a valid entity type. Valid entity types: ...` text.
- A created Page gets `page_type: canvas`, `ui_category: reports`,
  `system_owned: false`, `admin: false`, `default_type: null`, `folder: null`,
  and `name` defaults to `New Report`. `shared` defaults to false without a
  project and true with one.
- **Every created Page gets one global PageSetting automatically.** Its tree is
  a copy of the "Default Layouts->{Type}" List page (`ui_category: defaults`,
  `default_type: canvas`). Types without one (PageHit, for example) get a
  generic tree whose grid columns are `code, image, sg_status_list, tank_type,
  entity, version_number`. When the Page has a project, every
  EntityQueryPage in the copy (including nested, embedded ones) has the
  project condition of its `top_level_project_filter` group replaced by
  `{"path":"project","relation":"is","values":[{"name":...,"type":"Project","id":N,"valid":"valid","uuid":...}],"active":"true"}`.
  Only queries over entity types with a single-entity `project` field are
  changed (PageHit, HumanUser, and Project bodies are not, but their embedded
  EventLogEntry, Task, and Note queries are). A query without a project
  condition gets a new first group holding it.
- An explicit `shared: false` is overridden to true on a project Page. An
  explicit null or blank `name` stays empty. PageSettings are named
  `PageSetting_{id}`.
- Creating a **Project** on the reference site also creates its project Pages
  (Assets, Sequences, ...).

So `global_page` and `project_default` can be built entirely on the public
API.

`ui_category` decides where a page appears:

| ui_category | Meaning |
| --- | --- |
| `project` | Project pages such as Shots, Assets, and Tasks, one per entity type. Linked from the project nav bar. |
| `reports` | Global pages (Home, Inbox, My Tasks, Media Center, All Event Logs) and per-project Overview and Media. |
| `global_report` | Non-project entity grids: Pages, People, Projects, Departments, Bookings, Steps, Contracts, and any created by `global_page`. |
| `defaults` | The "Default Layouts->{Entity}" templates: List (`default_type: canvas`), Detail (`detail`), and Form (`new_entity`). |
| `app` | Per-project detail and stream-detail layouts, plus app panes. |
| `trash` | One "Trash - {Entities}" grid per type. |
| `admin` | Admin pages. |

The most common page types are `canvas` (grids and dashboards), `detail`,
`stream_detail`, `media_center`, `project_overview`, and `focus`. About 30
other single-purpose app pages exist (home, inbox, my_tasks, permissions,
site_prefs, and so on).

### 3.2 PageSetting: one global tree, plus optional per-user patches

- **Global setting**: `user` is null and `settings_json` holds the whole
  widget tree, `{type, settings, children}`. Each Page has one.
- **User setting**: `user` is a HumanUser and `settings_json` is a **list of
  patches**, `[{"spec_path": "body", "settings": {...}}, ...]`. `spec_path`
  is a `|`-separated path of child names from the root, such as `body`,
  `body|thumb_content`, or `layout_0|row_2|child_8|child`. An empty string
  means the root. Each patch's `settings` are merged into that node's
  `settings`. The web app keeps at most one per (page, user), but the API
  allows duplicates of both kinds.
- **Observed live:**
  - Clicking a column header to sort immediately **created** the user's
    PageSetting:
    `[{"spec_path":"body","settings":{"sorts":[{"column":"description","direction":"asc"}]}}]`.
  - Grouping then **updated that same record in place**, adding `grouping`
    and `group_settings`.
  - The page title then showed a **Modified** badge, and the page menu said
    "This page has unsaved layout changes."
  - Sorts, grouping, and filters land on the `body` (EntityQueryPage) node,
    not on the grid node.
- **Revert Page hard-deletes** the user's PageSetting. The record is gone,
  not retired, and the page reloads with `?layout=Default`. The public API
  cannot do this: `delete` on a PageSetting faults with "doesn't respond to
  retirement", which fake-sg already matches.
- **Save Page** merges the user's patches into the existing global
  PageSetting **in place** (same record id), hard-deletes the user
  PageSetting, and touches the Page's `updated_at`/`updated_by`. It does not
  move a selected page filter into `page_saved_filters`.
- The **Modified** badge appears whenever a user PageSetting exists, even one
  holding `[]`; it does not compare against the global tree.
- **API typing quirk.** The schema says `settings_json` is `text`, but it
  behaves as a JSON document:
  - `find` returns **decoded JSON** (a dict for global trees, a list for user
    patches, or any JSON scalar).
  - `create`/`update` accept **only a String or nil**. An integer, dict, or
    list faults with `API update() PageSetting.settings_json expected
    [String, NilClass] data type(s) but got Array:` plus the Ruby `pp` of the
    value. A string that is not JSON faults with `API update() CRUD ERROR #5:
    Update failed for [PageSetting.settings_json]: not a number or other value
    (after ) at line 1, column 1 [parse.c:470] in '<value>`.
  - Any JSON document is accepted, scalars included (`"5"` stores 5). An
    empty string stores null.
  - `update` returns the value **re-serialized as compact JSON text**
    (`{"a":[1,2]}`, or `"null"` for an empty string); `create` and `batch`
    create return the decoded value.
  - Filters on `settings_json` (`contains`, `is` null, `is_not` null) are
    **ignored**: every query returns every row.
  - Junk values (a scalar, or duplicate globals) make the real web app show
    "Page not found" for that page.
- Many PageSettings have a null `page`. They appear to be left over from Pages
  that were later deleted.

### 3.3 The widget tree of an entity grid page

```
SG.Widget.Canvas.Page                        (root)
├─ detail_pane   SG.Widget.EntityPane.Wrapper
├─ title         SG.Widget.PageTitle
└─ body          SG.Widget.EntityQuery.EntityQueryPage   ← query state
   ├─ list_content     SG.Widget.NewGrid                  ← list mode (MVP)
   │   └─ step_N         SG.Widget.PivotGrid              ← pipeline-step pivot columns
   ├─ thumb_content    SG.Widget.ThumbnailGrid
   ├─ card_content     SG.Widget.EntityCardList → EntityCard → Fields/Thumbnail/Notes/Tabs…
   ├─ calendar_content SG.Widget.Calendar
   ├─ sched_content    SG.Widget.EntityQuery.GanttWrapper → NewGantt + NewGrid
   └─ browser_content  SG.Widget.MasterDetail
```

`EntityQueryPage.settings.mode` picks the visible child. In global trees it
was `list` almost everywhere; `thumb`, `browser`, `card`, `version_card`, and
`grouped_notes` were rare. EntityQueryPages also appear nested inside cards
and tabs as embedded queries, which are out of scope for the MVP.

Canvas pages with several layouts keep
`settings.layouts = [{name, display_name, allowed_permission_group_codes,
denied_permission_group_codes}]` and `selected_layout`. Each layout name is a
child of the root, either `body` or `layout_N` (a `Canvas.Body` holding
`Canvas.Row`s of `Canvas.Wrapper` widgets). Dashboards (Home, Overview) use
these.

### 3.4 EntityQueryPage settings (query state)

| Key | Shape and notes |
| --- | --- |
| `entity_type` | The grid's entity type. |
| `mode` | `list`, `thumb`, `card`, `browser`, `calendar`, `sched`, ... |
| `filters` | A filter tree (3.6). Its first group is the **project context group** (`top_level_project_filter: true`). On global pages it is `project is null` with `active: "false"`; on project pages it is `project is {Project}` with `active: "true"`. The second group holds the page's own conditions. When a page-saved filter is selected, `filters` also carries `filter_name`, `selected`, and `filter_id`. |
| `sorts` | `[{column, direction}]`. Columns may be dotted. |
| `grouping` | `[{column, method, direction}]`, or `false` to disable. Methods seen: `exact` and `week`. Docs and menus imply others for dates and numbers. |
| `group_settings` | Group open/closed state, e.g. `{"Active": "open"}`. |
| `filter_panel_open` | Boolean. |
| `filter_panel_main_entity_type_settings` | Side filter panel state (3.7). |
| `server_side_filters` | Named built-in filters, e.g. `"my_notes"`. |
| `get_filters_from_context`, `parent_entity_filters`, `context_entity_token`, `embedded` | Used by embedded or context queries. |
| `formatting_rules` | Row and cell colouring rules. |
| `pivot_grouping`, `pivot_sorts`, `pivot_filters`, `pivot_group_settings` | State for the `step_N` pivot columns. |
| `show_toolbar`, `show_mode_buttons`, `show_toolbar_buttons`, `empty_message`, `latest_version_checkbox_state`, `group_by_versions` | Toolbar and empty-state options. |

### 3.5 NewGrid settings (list mode)

| Key | Notes |
| --- | --- |
| `columns` | Ordered field names. These are plain fields; dotted paths (`entity.Task.entity`) and connection paths (`playlists.PlaylistVersionConnection.sg_sort_order`) are rare. `step_N` names a pipeline-step pivot column (`step_0` is "ALL TASKS"; otherwise N is a `Step` id). |
| `column_widths` | `{column: px}`. |
| `column_display_names` | Header text overrides. |
| `wrapped_columns`, `wrap_all_columns`, `wrap_column_header_text` | Text wrapping. |
| `records_per_page` | Usually 50. |
| `enable_paging` | Paging on or off. |
| `summaries` + `summary_state` | Column summary row. Types seen: `status_percentage`, `record_count`, `sum`, `none`. `summary_state` is `hidden` or shown. |
| `detail_link_columns`, `column_header_colors`, `column_display_modes`, `show_empty_groups_columns`, `open_pod`, `extra_css` | Cosmetic and behavioral options. |
| `sorts` | Sometimes duplicated from the query. The query's `sorts` wins. |

### 3.6 Filter tree format (UI format, not the API format)

```json
{"logical_operator": "and", "conditions": [
  {"logical_operator": "and", "top_level_project_filter": true, "conditions": [
     {"path": "project", "relation": "is", "values": [null], "active": "false"}]},
  {"logical_operator": "and", "conditions": [
     {"logical_operator": "and", "qb_condition_subgroup": true, "conditions": [
        {"path": "sg_status_list", "relation": "is", "values": ["fin"], "active": "true"}]}]}]}
```

- A condition is `{path, relation, values, active}`. `active` may be
  `"true"`, `"false"`, `true`, or `false`; inactive conditions are skipped.
- A group may have `negate: true`.
- Relations seen: `is`, `is_not`, `in_last` (values `[4, "WEEK"]`),
  `contains`, `in_calendar_week` (`[0]`), and `type_is` (`["Asset"]`). The UI
  can build any relation the API supports.
- Special values:
  - `{"type": "HumanUser", "id": 0, "valid": "logged_in_user_token", "name": "Me"}`
  - `{"type": "Entity", "id": 0, "valid": "parent_entity_token", "name": "Current Entity"}`
  - Entity values carry `valid` and `uuid` keys, which can be ignored.
- **Converting to API filters**: a group becomes
  `{"filter_operator": "all"|"any", "filters": [...]}` and a condition becomes
  `[path, relation, *values]` (for `is`/`is_not`, `values[0]`). Drop inactive
  conditions and empty groups. Substitute the caller for
  `logged_in_user_token` and the context entity for `parent_entity_token`. A
  `negate` group needs De Morgan's law: flip `all`/`any` and invert each
  relation. Any relation with no inverse is reported as unsupported, never
  silently dropped.

### 3.7 Filter side panel

Observed on the global Assets grid:

- **Facet sections** ("Type", "Status", "Shots"). Each lists the top values by
  count with checkboxes, then "Show more...", then a type-ahead
  ("Enter Type"). The fields come from the panel's `fields` setting when it
  is set. Otherwise the web app uses **hard-coded per-entity defaults** that
  are not stored anywhere: Shot shows Sequence, Status, Assets; Asset shows
  Type, Status, Shots; Version shows one-click filters ("Streamable in
  Web/RV", "Playable Local Media in RV", "Playable Web and Local Media in RV")
  then Status, Link, Artist. Status values show their display name and code,
  e.g. "Final (fin)".
- **Checked values are OR'd within a facet and AND'd across facets.** They are
  saved into the user patch as
  `filter_panel_main_entity_type_settings.panel_filters`:

  ```json
  {"logical_operator":"and","conditions":[
     {"logical_operator":"or","conditions":[{"path":"sg_asset_type","relation":"is","values":["Character"]}]},
     {"logical_operator":"or","conditions":[{"path":"sg_status_list","relation":"is","values":["fin"]}]}]}
  ```

  `filter_states` (`{field: "open"|"closed"}`) saves which sections are
  expanded.
- **Facet counts respect the other facets but not their own.** With Type and
  Status both checked, the Type counts were filtered by Status and the Status
  counts by Type, while every value of each facet stayed visible. The
  toolbar's Filter button shows the number of active conditions, and the
  panel header says "No filters applied" or offers "Clear all filters".
- **"[+] New Saved Filter"** opens a query builder: a name, an optional
  project row, "Find {Entities} which match all/any of the following
  conditions", condition rows, nested groups, Preview, and Create. It refuses
  to save without at least one active condition. The new filter is stored in
  the **page settings**: the query's `filters` gets `filter_name`,
  `selected: true`, and `filter_id: "0"` (a string), and it is listed at the
  top of the panel. Creating a **second** one moves the previous filter into
  `filter_panel_main_entity_type_settings.page_saved_filters` (a list of
  `{filter_id, filter_name, selected: false, logical_operator, conditions}`),
  adding `user_disabled_project_filter: true` to its inactive project
  condition, and the new one becomes `filters`.
- **"My {Entity} Filters"** (the **+** on that section) uses the same builder
  but creates a **`SavedFilter`** record: `code` is the name, `entity_type`
  is set, `filters` holds the filter tree, and `created_by` is the user. These
  are per user, reusable on every page of that entity type, and editable and
  deletable through the public API.
- A `SavedFilter` with `filters: null` (left by an API test) broke the real
  site's filter panel with a JavaScript error. Our UI must tolerate nulls.
- "More Filters" lets the user add more facet fields.

### 3.8 Grid behavior

- **Toolbar**: view-mode buttons, "Add {Entity}" (with a dropdown), Sort,
  Group, Fields, More, Pipeline, "Search {Entities}..." (a quick text filter),
  and Filter.
- **Column header**: clicking toggles sort. The right-click menu has Sort
  Ascending, Sort Descending, Advanced Sorting..., Wrap Text, Group, Summary,
  Format, Insert Column, Pin Column, Configure Field..., and Hide Column.
- **Fields menu**: searchable checkboxes for every field, plus "Configure
  Columns...". Sub-sections list pipeline Steps, linked pipelines, audit
  fields, and "LINKED FIELDS" submenus for adding dotted columns through
  single-entity links.
- **Group menu**: "Advanced Grouping..." and "Ungroup", then every groupable
  field (with audit and linked sections). Group header rows show the value,
  `(shown of total)` such as `wtg (50 of 271)`, and per-column summaries.
- **More menu**: Edit Selected..., Add Note to Selected..., Add Task to
  Selected..., Duplicate Selected, Copy CSV, Import, Export CSV, Follow and
  Unfollow, Wrap Text, Format All Rows, Show Page (Column) Summaries, and
  **Send Selected {Entity} to Trash**.
- **Footer**: `1 - 50 of 375 Shots`, a page-size selector, and page arrows.
- **Rows**: the name column links to `/detail/{Type}/{id}`, entity values
  link to their own detail pages, and the thumbnail cell offers "Upload
  Thumbnail".

### 3.9 Header, Pages menu, search, and navigation

- **Header**: logo (`/user/home`), Inbox, My Tasks, Media, Projects ▾, All
  Pages ▾, People (`/page/global_page?entity_type=HumanUser`), Apps ▾, a
  "Search Site..." box, a **+** (create) button, and the user menu.
- **All Pages ▾** has two tabs and a search icon:
  - *My Pages*: Favorites (`current_user_favorite`), Recently Viewed
    (`last_accessed_by_current_user`), and My Personal Pages (`shared: false`,
    created by me).
  - *All Pages*: Recent Projects and **Global Pages**. Global Pages was
    exactly the `Page` read `project is null and ui_category is "reports"`,
    showing All Event Logs, Home, Inbox, and My Tasks.
  - **Page search** (type to search) is the display-name search on `Page`.
    The public API equivalent is
    `text_search(q, {"Page": []})`. Every search term must match the page name
    or its context link:
    - Project pages get `links: ["Page", "<project name>"]`, shown as
      `Shots (Demo: Animation)`.
    - **Project-less pages get `links: ["Page", "Global"]`**, so
      `Shots Global` finds exactly the global Shots page, shown as
      `Shots (Global)`.
    - A Page with a `folder` adds it to the link: `Global / {folder}`.
    - Only the `reports`, `project`, and `global_report` categories were
      returned. `defaults`, `app`, `trash`, and `admin` pages never were.
- **Search Site...** is the same display-name search across all entity types,
  with each result's link context (e.g. a Task shows its Shot). Each match
  carries `project_id` and `status`. It offers "See All Results". Every
  matching record on the reference site belonged to one project, so whether
  the search is scoped to the current project could not be told apart from
  an unscoped search; fake-sg searches unscoped (the API default) and
  `menus.js` can pass `project_ids` later if needed.
- **Projects ▾**: RECENT projects (linking to
  `/page/project_default?entity_type=Task&project_id=N`), "View All
  Projects" (`/projects`), and "New Project...".
- **Project nav bar**: Project Details, then one link per tracked entity type
  (`/page/project_default?entity_type=X&project_id=N`), Media, Other ▾,
  Project Pages ▾, and Project Actions ▾. fake-sg's `nav.rs` and the project's
  tracking settings already describe these entries.
- **Page menu** (the page icon next to the title): Design Page, Analyze Page
  Performance, **Revert Page**, **Save Page**, Save Page As..., Use as Another
  User, Set as my Home Page, API export toggle, Rename Page..., Page Stats...,
  Page Settings History..., and Delete Page. Revert and Save are disabled
  until the page is modified.

### 3.10 URLs

| URL | Behavior |
| --- | --- |
| `GET/POST /user/login?return_path=` | Login form with fields `user[login]`, `user[password]`, `csrf_token`, `return_hash`, `ignore_browser_check`. |
| `/page/{id}` | Renders a Page. `?layout=Default` is added after Revert. |
| `/page/global_page?entity_type=X` | **Finds or creates** the `global_report` Page with `project: null` for X and redirects to `/page/{id}`. An existing one is reused (HumanUser → "People"). Otherwise it creates one named with the type's plural display name ("Shots", "Versions", "Page Hits"), `shared: true`, `system_owned: false`, whose global PageSetting copies the "Default Layouts->X" List tree (the same template API `create` uses). An unknown type returns 400 with `{"status":"error","error":"Invalid entity type"}`. |
| `/page/project_default?entity_type=X&project_id=N` | Redirects to that project's `project` page for X, **creating it when missing** (e.g. "Cuts", `ui_category: project`, `shared: true`, project set, template with the project condition filled in). An unknown type returns the same 400 JSON. |
| `/detail/{Type}/{id}` | Entity detail page. The real site uses `stream_detail`/`detail` layouts. |
| `/projects` | Projects grid. |
| `/user/home` | Home. |

Visiting a page also updates its access statistics
(`accesses_by_current_user`, `last_accessed_by_current_user`, `hits_last_month`,
and PageHit rows).

---

## 4. Compatibility fixes to make first

These are public-API gaps the UI depends on. Fixes 1–3 and 5 are done, with the
`page_settings_queries` capture replayed by
`python_tests/test_standard_mutations.py`.

1. **`PageSetting.settings_json` typing** (3.2): reads return decoded JSON;
   writes accept only a JSON string or null and fault like the real server;
   `update` returns compact JSON text; filters on the field are ignored.
2. **`text_search` on project-less Pages** returns `links: ["Page", "Global"]`,
   matches terms against `Global`, and returns only the `reports`, `project`,
   and `global_report` categories (`src/shotgun_api/text_search.rs` currently
   gives no link to project-less Pages).
3. **API Page creation** (3.1): read-only `page_type`/`ui_category`/
   `default_type`, create-only `entity_type`, the "no default entity query
   page" fault, the creation defaults, and the automatic global PageSetting
   copied from the Default Layouts template (with the project condition
   filled in for project Pages).
4. **Bulk reads of `Page.current_user_can_see`** fail on the real server.
   Record this, but don't build on it.
5. Add a capture section (`--section page_settings_queries`) to
   `scripts/capture_shotgun_queries.py`. It should cover settings_json reads,
   writes, and faults, Page `text_search` with `Global`, and `SavedFilter`
   create/update/delete with tree-shaped `filters`. Use disposable Pages that
   it deletes afterward. Store placeholders, never site names.

## 5. Architecture

### 5.1 Modules

```
src/web_ui.rs                 router, shared layout (header, menus), static assets
src/web_ui/session.rs         /user/login, /user/logout, cookie helpers
src/web_ui/rpc.rs             in-process API calls as the session caller + JS bridge endpoint
src/web_ui/page_settings.rs   load a Page's global tree, apply user patches, save/revert
src/web_ui/filters.rs         UI filter tree → API filters (tokens, negation, inactive)
src/web_ui/pages.rs           /page/{id}, global_page, project_default, Pages menu data
src/web_ui/entity.rs          detail, create form, trash/revive views
src/web_ui/static/            ui.css, grid.js, filter_panel.js, menus.js (include_str!)
```

- **HTML generation**: add the small `maud` crate. It builds HTML at compile
  time and escapes output automatically, which is safer than string
  formatting.
- **Router**: merge `web_ui::routes()` into `lib.rs::app`, beside
  `shotgun_api::routes`. The UI is always on (no users yet, no opt-out flag).
- **Sessions**: login authenticates with the same code path as
  `get_session_token` (`identity`), issues a token with
  `identity::issue_session`, and sets `_session_id` as an `HttpOnly`,
  `SameSite=Lax` cookie. Existing `require_session` and `WebCaller` then work
  for every UI route unchanged. With authentication off, any password works,
  as for the API.

### 5.2 Calling the API in-process

Factor the body of `json_rpc` into one function that takes a caller instead of
credentials:

```rust
pub(crate) async fn call_as(caller: &identity::Caller, method: &str, params: Value, ctx: &RpcContext)
    -> Result<Value, RpcFault>
```

`/api3/json` keeps doing authentication, then the argument-fault rerun, then
`call_as`. UI handlers call `call_as` directly with the `WebCaller`, so both
paths share one implementation.

### 5.3 The browser's bridge

`POST /fake-sg/api` receives `{"method_name": "read", "params": {...}}`,
authenticates by the session cookie, and forwards to `call_as`. The result is
the same JSON shape `/api3/json` returns (`{"results": ...}` or a fault), so
the JavaScript speaks `shotgun_api3`'s protocol without ever handling a token.
The endpoint should require a custom header (e.g. `X-Fake-SG: 1`) as
lightweight CSRF protection.

### 5.4 Operations the public API cannot do

| Operation | Why it needs an exception | Plan |
| --- | --- | --- |
| Login and logout cookies | Web-only. | Uses `identity`; same rules as `get_session_token`. |
| **Revert Page** | The real site hard-deletes the user PageSetting; API `delete` faults. | A UI endpoint deletes the caller's own `(page, user)` PageSetting row in one statement. It can never touch global or other users' rows. |
| **`global_page`/`project_default` creating a Page** | API `create` makes the Page and its template PageSetting (fix 4.3), but always with `ui_category: reports`, which is read-only. | API `create` (name, `entity_type`, `project`, `shared: true`), then one internal statement that sets `ui_category` to `global_report` or `project`. fake-sg doesn't create project Pages with each Project, so `project_default` must create missing ones. |
| **Save Page** | Merges into the global tree, then hard-deletes the user patch. | Global `update` through the API with the merged tree, then the Revert path. Who may save was not verified; start with admins (`admin_ui_access`) only. |
| Page hit/access tracking | Done by the web app on page load. | Reuse the project-access tracking already in fake-sg; write `PageHit` through the API where allowed. |

Everything else (Page lists, PageSetting reads and creates/updates,
SavedFilter CRUD, entity CRUD, revive, summaries, search) goes through the
API.

### 5.5 Building a page's effective settings

1. Read the global PageSetting (`user is null`) and the caller's
   (`user is me`) for the Page through the API.
2. Deep-copy the global tree and, for each patch, walk `spec_path` (split on
   `|`, `""` = root) through `children`. Shallow-merge `patch.settings` into
   that node's `settings`; this matched every patch seen. Ignore patches whose
   path is missing, rather than failing.
3. Record whether a user patch exists, which drives the **Modified** badge
   and enables Revert.
4. When the user changes something, the grid sends
   `{spec_path, settings: {changed keys}}`. The server merges it into the
   caller's patch list (replacing the keys at the same `spec_path`), then
   `create`s or `update`s the user PageSetting with a JSON string.

---

## 6. MVP routes

| Route | Purpose |
| --- | --- |
| `GET /user/login`, `POST /user/login` | Login form; on success, redirect to `return_path` or `/user/home`. |
| `GET /user/logout` | Clear the cookie and expire the session. |
| `GET /user/home` | Simple home: favorite and recent pages, recent projects. |
| `GET /projects` | Projects grid (the global `Projects` page if present, else a built-in default). |
| `GET /page/{id}` | Render a Page. Grids for `canvas` pages whose root has an EntityQueryPage `body`; otherwise a "not supported yet" panel that names the `page_type` and widget types and links to the raw settings. |
| `GET /page/global_page?entity_type=X` | Find or create (5.4), then redirect. |
| `GET /page/project_default?entity_type=X&project_id=N` | Redirect to the project page for X; error page if none exists. |
| `GET /detail/{Type}/{id}` | Simple detail page: header fields, every readable field, edit form, Delete/Revive, links. |
| `GET /new/{Type}?project_id=N` | Create form from the schema's editable fields; `project` is pre-filled from context. |
| `POST /fake-sg/api` | Browser bridge to the API (5.3). |
| `POST /fake-sg/page/{id}/settings` | Merge one `{spec_path, settings}` patch into the caller's PageSetting. |
| `POST /fake-sg/page/{id}/revert` | Delete the caller's PageSetting (5.4). |
| `GET /fake-sg/menu/pages?q=` | Pages menu data: My Pages groups, Global Pages, and search through `text_search`. |
| `GET /fake-sg/static/*` | CSS and JS. |

`GET /` keeps returning `Server running`; existing tests depend on it. The
header logo points at `/user/home`.

## 7. Header (MVP priority)

- Server-rendered on every UI page:
  - Logo → home.
  - **Projects ▾**: recent projects by `last_accessed_by_current_user`, plus
    all projects.
  - **Pages ▾** (7.1).
  - **People** → `global_page?entity_type=HumanUser`.
  - **Search site** box.
  - **+ Create** menu listing entity types.
  - User menu: name, Log out.
- In a project, a second bar comes from the project's tracking settings
  through `nav_expand`, with Project Details and one link per entity type.
- **Site search**: `menus.js` debounces typing (~200 ms), calls
  `query_display_name_cache` through the bridge over every visible entity
  type, and groups results by type. Each row shows the name, link context,
  and status, and opens `/detail/{Type}/{id}`. In a project, it passes
  `project_ids: [current]` (mirroring what we observed; to confirm).
  Enter opens a full results page.

### 7.1 Pages menu

- *My Pages*: Favorites, Recently Viewed, and My Personal Pages, each a
  `read` on Page (3.9).
- *All Pages*: Recent Projects and Global Pages
  (`project is null and ui_category is "reports"`, plus `global_report` pages
  so global grids are reachable without searching).
- **Search box**: `text_search(q, {"Page": []})`, rendered as
  `Name (Project)` or `Name (Global)`. Typing `Shots Global` lists the global
  Shots page. This depends on fix 4.2.
- A ☆ next to each page title toggles `current_user_favorite` through
  `update`, which fake-sg's `user_state.rs` already handles.

## 8. The grid (`grid.js`)

The server renders the page shell: header, title, Modified badge, page menu,
toolbar, empty grid, and filter panel container. The effective settings go in
a `<script type="application/json">` block along with the entity schema
(fields, types, display names, valid values, status display names). The grid
then fetches and renders rows itself.

### 8.1 State

The client keeps the same keys the settings use, so saving is a direct
mapping:

- query (`body`): `filters`, `sorts`, `grouping`, `group_settings`,
  `filter_panel_open`, `filter_panel_main_entity_type_settings`
- grid (`body|list_content`): `columns`, `column_widths`,
  `column_display_names`, `wrapped_columns`, `records_per_page`, `summaries`,
  `summary_state`

Every change sends one patch per changed node to
`/fake-sg/page/{id}/settings`, debounced (~500 ms) and coalesced, and shows
the **Modified** badge. **Revert Page** calls the revert endpoint and reloads.

### 8.2 Data

- **Filters** combine the page `filters` (converted per 3.6, with the project
  context group active only on project pages), the panel's `panel_filters`,
  the selected page or personal saved filter, and the quick-search box (as a
  `name contains` condition on the entity's display-name field).
- **Rows**: `read` with `fields` = the visible columns plus `id`. Ordering
  puts grouping columns first, then the sorts. Paging uses
  `paging: {current_page, entities_per_page: records_per_page}`. The total
  comes from `summarize` with a `record_count` on `id`.
- **Group counts**: `summarize` with `grouping: [{field, type: "exact"}]` gives
  each group's total. Header rows show `value (shown of total)`. `week` and
  other date groupings come later, unless fake-sg's `summarize` already
  supports them.
- **Column summaries** (roadmap): `summarize` with the matching types
  (`status_percentage`, `sum`, `count`, ...).

### 8.3 Rendering and interactions (MVP)

- Header row: click to sort (shift-click adds a secondary sort); drag the
  right edge to resize; drag the header to reorder.
- Header right-click menu: Sort Ascending, Sort Descending, Group by this
  field, Hide Column, Wrap Text.
- **Fields** menu: searchable list of the schema's fields with checkboxes,
  plus a "Linked fields" submenu for each single-entity link, which adds
  `link.Type.field` columns.
- **Group** menu: same field list, plus Ungroup.
- Cell display by data type:
  - text and number as text; dates formatted
  - status lists as a colored pill (display name on hover)
  - single and multi-entity values as links to their detail pages
  - checkbox, color, URL, and image (thumbnail URL or placeholder)
  - unsupported types as a raw value with a muted style
- Group headers that collapse and expand (saved in `group_settings`).
  Footer: `1 - 50 of N {Entities}`, page size, and page arrows.
- Row selection with checkboxes. Toolbar **"Add {Entity}"** goes to the
  create form with the page's project.
- **More** menu: Send Selected to Trash (a `batch` of `delete` requests, with
  a confirm dialog), Export CSV (client-side from the loaded rows), and Show
  Summaries (roadmap).
- Inline editing: double-click a cell to get an editor by type, then
  `update`. Phase 2.
- `step_N` columns: placeholder cells marked "pipeline columns not supported
  yet" until phase 3.

## 9. Filter panel (`filter_panel.js`)

- Docked on the right and toggled by the Filter button; saves
  `filter_panel_open`.
- **Facets**:
  - Fields are taken from `fields` when set; otherwise a status field, then
    list and single-entity columns shown in the grid, up to three.
    "More Filters" adds others; its choices are saved in `fields` and
    `filter_states`.
  - Values and counts come from `summarize` grouped by the facet field, with
    every filter **except that facet's own selection** (3.7). Show the top 5
    and "Show more...", with a type-ahead over the full grouping (for entity
    fields, display names come from the grouped values).
  - The (blank) bucket maps to `is null`.
- **Checking a value** rebuilds `panel_filters` (OR within a facet, AND across
  facets), saves it into the user patch, and reloads rows and the other
  facets' counts. The button badge counts active conditions, with a "Clear
  all filters" action.
- **Presets**:
  - *Page filters* (`page_saved_filters` plus the selected one in `filters`):
    list, select, and deselect. "[+] New Saved Filter" opens the builder;
    Create stores it in the page settings like the real site
    (`filter_name`, `selected`, `filter_id`).
  - *My {Entity} Filters*: `SavedFilter` records for
    `entity_type = X, created_by = me`, read through the API. Selecting one
    applies its `filters`. **+** opens the builder and `create`s a
    SavedFilter; rename and delete through `update`/`delete`. Null `filters`
    are ignored.
- **Query builder** (a server-rendered template with a small amount of JS):
  - Name, all/any, condition rows of field → relation → value editor,
    nested groups, Preview (runs the query), Create.
  - Relations offered per data type come from fake-sg's own
    supported-operator table (`read/filter.rs`) so the UI never offers a
    filter the server will fault.
  - Value editors: text, number, date, status and list selectors, and an
    entity picker using `text_search`.
  - At least one active condition is required, as on the real site.

## 10. Create, delete, revive

- **Create**: `/new/{Type}` lists the schema's editable fields, using the
  "Default Layouts->{Entity} Form" `NewEntityWidget.defaults` when present.
  It submits through `create` (server-side) and redirects to the new detail
  page, or back to the grid. Faults are shown inline exactly as the API
  returns them.
- **Delete**: the detail page button and grid "Send to Trash" call `delete`.
  fake-sg already handles the cascades.
- **Trash**: `/page/{id}` for `trash` pages, or
  `/fake-sg/trash/{Type}` when there is none, reads with
  `return_only: "retired"`, sorted by `updated_at desc` like the real "Trash -
  Shots" layout, with a **Revive** action per row (`revive`).
  The detail page of a retired record offers Revive.

## 11. Milestones

1. **Compatibility prerequisites** (section 4), with capture fixtures and
   tests.
2. **Skeleton**:
   - `maud`, the `web_ui` module, static assets, layout
   - login and logout, `call_as` refactor and bridge, header without menus
   - HTTP tests: login cookie, redirect to login with `return_path`, bridge
     faults match `/api3/json`
3. **Pages**:
   - effective settings (merge and patch)
   - `/page/{id}` shell, `global_page`, `project_default`
   - Pages menu with search (`Shots Global`), favorites, recents
   - Tests: patch merge unit tests (Rust), `global_page` find-or-create, menu
     contents
4. **Grid MVP**:
   - rows, sort, columns (show/hide/resize/reorder), paging, grouping with
     counts
   - saving user patches, Modified badge, Revert
   - Tests: Python HTTP tests that save settings through the endpoints and
     read the PageSetting back through `shotgun_api3` (shape identical to
     3.2), then revert (row gone, global untouched)
5. **Filter panel**:
   - facets with counts, panel_filters, quick search
   - query builder, page presets, SavedFilter presets
   - Tests: UI-format to API filter conversion in Rust unit tests (tokens,
     negate, inactive, nested), and SavedFilter round trips
6. **CRUD**:
   - create form, detail page with edit, delete, trash view, revive
   - Tests: HTTP tests per flow, including retired records and cascades
7. **Polish**:
   - site search results page, project nav bar, CSV export
   - documentation: README section, AGENTS.md layout entries, and a
     `UNOFFICIAL_APIS.md`-style table of the UI routes

Browser end-to-end tests (Playwright or similar) are optional and can come
after milestone 5. Every Python test drives fake-sg over HTTP, as the
existing suite does.

## 12. Roadmap for all PageSetting display types

Priority: **MVP** (in the milestones above), **P2** (next), **P3** (later), or
**—** (no plan).

| page_type / root widget | What it is | Priority | Approach |
| --- | --- | --- | --- |
| `canvas` with `EntityQueryPage` body, `mode: list` (`NewGrid`) | Entity grids: project, global_report, trash, defaults List | **MVP** | Sections 8 and 9. |
| ↳ `step_N` `PivotGrid` columns | Pipeline-step task columns | P2 | One `read` of Tasks for visible rows per Step, rendered as sub-columns with `pivot_*` settings. |
| ↳ `mode: thumb` (`ThumbnailGrid`) | Thumbnail wall | P2 | Same query; image cards sized by `thumb_size`. |
| ↳ `mode: card` (`EntityCardList`/`EntityCard`) | Cards with Fields, Thumbnail, Notes, Tabs | P3 | Render `Fields`, `Thumbnail`, `EntityCardTitle`; leave nested queries for later. |
| ↳ `mode: browser` (`MasterDetail`) | List plus detail pane | P3 | Grid on the left, detail page in an iframe-free partial on the right. |
| ↳ `mode: calendar` (`Calendar`) | Date calendar | P3 | Month grid from `date_fields`. |
| ↳ `mode: sched` (`GanttWrapper`/`NewGantt`) | Gantt | P3 | Read-only bars from start and due dates. |
| ↳ `formatting_rules`, `summaries`, `column_header_colors` | Formatting | P2 | CSS classes from rules; summaries through `summarize`. |
| `canvas` with `layouts` (`Canvas.Body`/`Row`/`Wrapper`) | Dashboards (Home, Overview) | P2 | Render rows and columns of wrappers; each wrapper's child widget uses this table, and unknown widgets get a placeholder. Pick the layout with `selected_layout` and permission groups. |
| ↳ `Graph` widgets | Charts | P3 | `summarize` grouped data, simple SVG bars and pies. |
| ↳ `Iframe` | Embedded URL | P2 | `<iframe src=url>`. |
| ↳ `Countdown`, `Divider` | Decoration | P3 | Trivial. |
| `detail` (`DetailPageBody` → `EntityCard`/`NewFields`/`Tabs`) | Classic detail layout | P2 | Show `field_properties` (labels, summaries) instead of every field; tabs of embedded queries reuse the grid. |
| `stream_detail` (`StreamDetail`) | Modern detail: header fields, Activity / Info / Notes / History tabs | P2 | `header_fields`, `entity_detail_field_properties`, `tab_order`. Activity uses `activity_stream`; Notes use `note_thread_contents`, both already implemented. |
| `focus` / `focus_task_chain` (`EntityQueryPage` root) | Focused grids | P2 | Root-level EntityQueryPage, so the grid works with a different root path. |
| `project_overview` (`ProjectOverviewPage`) | Project overview | P2 | Project fields from `info_field_properties`, plus nav links. |
| `projects` | Projects thumbnail page | P2 | Thumbnail mode over Project. |
| `my_tasks` (`MyTasks`) | My Tasks | P2 | Task grid filtered to `task_assignees is Me`, with its `filter_panel_settings`. |
| `inbox` (`Inbox`) | Inbox | P3 | Notes addressed to me, using the `NoteThread` RPC. |
| `media_center*`, `review_app_versions_tray`, `notes_app*` | Media and review apps | — | Out of scope (media playback). |
| `permissions`, `script_permissions`, `site_prefs` | Admin | P3 | Already served as data endpoints (`UNOFFICIAL_APIS.md`); a simple form UI later. |
| `work_schedule`, `res_plan`, `resource_planning_app`, `project_timeline_app` | Scheduling apps | P3 | `work_schedule_read`/`update` exist; read-only views first. |
| `account_settings`, `home`, `search`, `user_interesting`, `global_interesting`, `new_features`, `whats_new`, `manage_apps`, `create_download`, `archived_data`, `error`, `project_ui_visibility` | Misc | P3 / — | Simple server-rendered equivalents where useful (account: name/password; search: full results page). |
| `new_entity` default_type (`NewEntityWidget`) | Create form layout | MVP-lite | Use `defaults`; fields from the schema. |

## 13. Open questions and unverified items

Resolved on the reference site: Save Page semantics, API Page creation,
`global_page` naming and templates, `project_default` creation, default facet
fields, page saved-filter storage, and the Modified badge (sections 3.1–3.10).
Still open:

- **Who may Save Page** (only the admin account was tried) and whether
  `global_page` requires admin rights.
- **Site search scoping** to the current project (3.9): the reference data
  could not tell scoped and unscoped searches apart.
- The template copy's project substitution was checked only on the standard
  Default Layouts trees; customized templates may hold other shapes.

## Research notes

- The research was done on a reference site through `shotgun_api3` (all
  Pages, PageSettings, and SavedFilters) and its web UI.
- **Changes left on the reference site** (disposable, by permission):
  probe Pages created through `create`, `global_page`, and
  `project_default`, with their PageSettings; saved layouts and page saved
  filters on the probe Shots and Assets pages; a `SavedFilter` probe; and one
  probe Page whose junk `settings_json` values made it unviewable.
- No site names, addresses, or records are included here.
