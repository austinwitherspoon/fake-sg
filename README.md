<p align="center">
  <img src="https://raw.githubusercontent.com/austinwitherspoon/fake-sg/main/.github/assets/banner.png" width="100%" alt="fake-sg: a better mockgun. 100% API compatibility with Shotgun for more accurate unit tests.">
</p>

# fake-sg

A better mockgun: a local test server for Shotgun / ShotGrid / Flow Production
Tracking (FlowPT), backed by SQLite and written in Rust.

Instead of replacing the Python `shotgun_api3` client, you point `shotgun_api3`
at `fake-sg` just like a real server.

> **Status:** `fake-sg` is a work in progress. See
> [COMPATIBILITY.md](COMPATIBILITY.md) for what currently works and known
> limitations.

## Why use fake-sg instead of mockgun?

Python's built-in `mockgun` is great for simple unit tests, but it breaks down
for realistic integration tests:

- **Shared server across processes:** `mockgun` only lives inside one Python
  process. `fake-sg` runs as a real web server, so multiple containers or
  processes can share the same test data (for example, a backend container and a
  frontend Playwright test).
- **Synced relationships:** `fake-sg` stores data in SQLite tables, including
  connection tables for many-to-many links. Updating a relationship from one
  side updates the other side too (such as a Project's `users` and each User's
  `projects`).
- **Closer to real Shotgun:** `fake-sg` aims to match real server behavior for
  dates, deep dotted field lookups (like `entity.Shot.project.Project.code`),
  and API methods, including Note threads, activity streams, project
  navigation, and configured Page CSV exports.

Not every Shotgun feature is implemented yet—check
[COMPATIBILITY.md](COMPATIBILITY.md) for current coverage.

## Quick start

### 1. Install

Released versions are on PyPI with prebuilt wheels for Linux (glibc and musl),
macOS, and Windows on x86_64 and arm64:

```sh
pip install fake-sg
```

This installs both the `fake_sg` Python module and the `fake-sg` command line
tool. The command is a native Rust executable and does not use Python, so you
can also download it on its own from the
[GitHub releases](https://github.com/austinwitherspoon/fake-sg/releases) page. The commands below use `cargo run --`;
with an installed release, run `fake-sg` instead.

To build from source, install:

- [Rust](https://www.rust-lang.org/tools/install) (with `cargo`)
- [uv](https://docs.astral.sh/uv/) (if you plan to use `fake-sg` from Python)

Build the Python package and set up the local environment:

```sh
uv sync
```

### 2. Clone a Shotgun schema (optional)

`fake-sg` works best with a SQLite database cloned from a real Shotgun site, so
it knows your entity types and fields. Without one, the server starts from a
bundled empty site with Shotgun's standard schema (see
[the empty default site](#the-empty-default-site)).

```sh
# Set SHOTGUN_SERVER, SHOTGUN_LOGIN, and SHOTGUN_PASSWORD in your environment.
cargo run -- clone-schema --output schema.sqlite
```

See [Cloning a Shotgun site](#cloning-a-shotgun-site) below for Python usage,
API-key auth, and copying data.

### 3. Start the server

#### From Python

```python
from fake_sg import start_server
from shotgun_api3 import Shotgun

server = start_server("schema.sqlite")  # Picks a free port (or pass port=3000)
sg = Shotgun(server.url, script_name="test", api_key="test")
```

`start_server` returns a `ServerInfo`:

- `url`: the base URL to give clients, such as `http://127.0.0.1:8080`.
- `port`: the port as an `int`.
- `file`: the absolute path of the SQLite file the server uses, or `None` when
  the site is in memory (`in_memory=True` or no database).
- `sg(...)`: a `shotgun_api3.Shotgun` for this server. It takes `Shotgun`'s
  arguments except `base_url`. With no credentials it logs in as `fake-sg` with
  password `fake-sg`, which works only while authentication is off.
  fake-sg does not depend on `shotgun_api3`; `sg()` raises `ImportError` if it is
  not installed.

```python
sg = start_server("schema.sqlite").sg()
```

If permission data was cloned, a copied user or script with a matching name
uses its assigned cloned role. With authentication off (the default), a login
or script name that matches no record gets full permissions, so schema-only
clones work with any credentials; see [Site permissions](#site-permissions).

By default the server accepts any password or script key for any login or
script name, so tests can connect without stored credentials. Pass
`authentication=True` (or `--authentication` on the command line) to require a
password or key that matches the salted hash stored for an active account:

```python
server = start_server("schema.sqlite", authentication=True)
sg = server.sg(login="alice", password="alice-pw")
```

Set passwords and keys through the API (`HumanUser.password_proxy` and
`ApiUser.salted_password`) or when cloning (see below). Either way,
`get_session_token()` creates a real session, stored in the database so servers
sharing it accept the same tokens; unknown or expired tokens are rejected.
Sessions expire after the site's `session_expiry` preference (24 hours by
default) without use. `sudo_as_login` acts as another user; with
authentication on, the caller's role must allow it and the target must be an
active user.

`start_server` starts the server in the background and returns once it is ready
to accept connections. The server shuts down automatically when Python exits
normally (forced exits like `os._exit` skip cleanup).

Uploaded files and thumbnails are stored in SQLite by default, with a 64 MiB
per-file limit. Pass `file_storage` to `start_server` (or `--file-storage` to
the CLI) to keep file bytes in that directory instead; SQLite retains metadata
only, and directory storage has no per-file size limit.

```python
server = start_server("schema.sqlite", file_storage="uploads")
```

Like the reference server, a site without subscription management,
`user_subscriptions_read()` and `user_subscriptions_create()` fail with
`Not Found`. Pass `user_subscriptions=True` (or `--user-subscriptions`) to store
subscriptions locally instead, as hashes keyed by user ID
(`{"42": "subscription name"}`) like Shotgun 8.91. The `{"users": [...]}` list
that `shotgun_api3` documents faults, as it does there.

Unit tests often want records with known IDs, so by default `create()` accepts
an `id` field and uses it when no record of that type, active or retired,
already has it; a used ID faults. Later generated IDs continue after the
highest one in use. The reference server rejects `id` on create as read only;
pass `create_with_ids=False` (or `--no-create-with-ids`) to do the same:

```python
shot = sg.create("Shot", {"id": 1000, "code": "sh010", "project": project})
strict = start_server("schema.sqlite", create_with_ids=False)
```

By default, mutations write directly to the on-disk SQLite file. Pass
`in_memory=True` to `start_server` (or `--in-memory` on the command line) to
load the on-disk database into an isolated, ephemeral in-memory copy instead.
This leaves the source file untouched, which is useful when unit tests reuse
one shared schema database and each test wants a fresh copy:

```python
server = start_server("schema.sqlite", in_memory=True)
```

#### The empty default site

Leave out the database to start from an empty site bundled with fake-sg. It has
Shotgun's standard schema and no records except statuses, default permission
roles and site preferences, and one script: `fake-sg` with key `secret`. The
server prints `No database provided, using an empty default server.` and keeps
the site in memory, so every start is empty and nothing is saved.

```python
server = start_server(authentication=True)
sg = server.sg(script_name="fake-sg", api_key="secret")
```

#### From the command line

```sh
cargo run  # Empty in-memory default site
cargo run -- schema.sqlite
cargo run -- schema.sqlite --in-memory  # Run against an ephemeral in-memory copy
cargo run -- schema.sqlite --authentication  # Check passwords and keys
cargo run -- schema.sqlite --file-storage uploads  # Store file bytes outside SQLite
cargo run -- schema.sqlite --user-subscriptions  # Store user subscriptions locally
cargo run -- schema.sqlite --no-create-with-ids  # Reject `id` on create, like Shotgun
```

This starts the server on port `3000`. Open <http://localhost:3000/> to confirm
it responds with `Server running`.

A database that is named but missing or invalid fails startup immediately. The server listens on `0.0.0.0` so containers and
other local tools can reach it. **This is a test server—do not expose it to
untrusted networks.**

### REST API

The REST API is available on the same port under `/api/v1.1`. Exchange
credentials for a bearer token, then send it with REST requests:

```python
import json
import os
from urllib.parse import urlencode
from urllib.request import Request, urlopen

base = "http://127.0.0.1:3000/api/v1.1"
form = urlencode({
    "grant_type": "password",
    "username": os.environ["SHOTGUN_LOGIN"],
    "password": os.environ["SHOTGUN_PASSWORD"],
}).encode()
token_request = Request(
    f"{base}/auth/access_token",
    data=form,
    headers={"Content-Type": "application/x-www-form-urlencoded"},
)
access_token = json.load(urlopen(token_request))["access_token"]
query = urlencode({"filter[name]": "Demo"})
request = Request(
    f"{base}/entity/projects?{query}",
    headers={"Authorization": f"Bearer {access_token}"},
)
print(json.load(urlopen(request))["data"])
```

The cloned `spec.json` and `spec.yaml` documents are available at
`/api/v1.1/spec.json` and `/api/v1.1/spec.yaml` when the source site provided
them.

## Cloning a Shotgun site

You can clone just the schema (plus `Status` records used by status fields,
and `PermissionRuleSet` records when the permission catalogs are cloned),
all API-visible records, or only selected entity types.

### From the command line

```sh
# Schema only (default)
cargo run -- clone-schema --output schema.sqlite

# Schema + all API-visible active records (excluding EventLogEntry, Page, PageHit, and PageSetting)
cargo run -- clone-schema --output all.sqlite --all-data

# Schema + all API-visible active records including EventLogEntry, Page, PageHit, and PageSetting
cargo run -- clone-schema --output everything.sqlite --all-data-for-real

# Schema + all active and retired records
cargo run -- clone-schema --output all-with-retired.sqlite --all-data --include-retired

# Schema + active records for specific entity types
cargo run -- clone-schema --output selected.sqlite --entity-type Project --entity-type HumanUser

# Copy records and download attachments and thumbnails into SQLite
cargo run -- clone-schema --output all.sqlite --all-data --download-files

# Or download file bytes into an empty directory
cargo run -- clone-schema --output all.sqlite --all-data --file-storage uploads

# Give every copied user and script a password, and one user its own
cargo run -- clone-schema --output all.sqlite --all-data \
    --account-password '*=test-password' --account-password alice=alice-pw
```

### From Python

```python
from fake_sg import clone_schema

# Schema only
clone_schema(server, "schema.sqlite", login=login, password=password)

# Using a script name and API key instead of a user login
clone_schema(server, "schema.sqlite", script_name=name, api_key=key)

# Copy all records
clone_schema(server, "all.sqlite", login=login, password=password, all_data=True)

# Copy records and download attachments, images, and filmstrips into SQLite
clone_schema(
    server, "with-files.sqlite", login=login, password=password,
    all_data=True, download_files=True,
)

# Store downloaded file bytes in an empty directory instead
clone_schema(
    server, "with-files.sqlite", login=login, password=password,
    all_data=True, file_storage="uploads",
)

# Copy only specific entity types
clone_schema(
    server,
    "selected.sqlite",
    login=login,
    password=password,
    entity_types=["Project", "HumanUser"],
)

# Store passwords for copied accounts ("*" means every user and script)
clone_schema(
    server,
    "all.sqlite",
    login=login,
    password=password,
    all_data=True,
    account_passwords={"*": "test-password", "alice": "alice-pw"},
)
```

### Credentials

Use either a user login or a script API key (not both):

- **User login:** `SHOTGUN_SERVER`, `SHOTGUN_LOGIN`, `SHOTGUN_PASSWORD`
- **Script key:** `SHOTGUN_SERVER`, `SHOTGUN_SCRIPT_NAME`, `SHOTGUN_API_KEY`
- **Sudo (optional):** `SHOTGUN_SUDO_AS_LOGIN` (or `--sudo-as-login` / `sudo_as_login=...`)

CLI flags (`--server`, `--login`, `--password`, `--script-name`, `--api-key`,
`--sudo-as-login`) are also available, but environment variables are recommended
so passwords don't end up in your shell history.

### Good to know

- **New file only:** The output path must not already exist. If cloning fails,
  no partial file is left behind.
- **Clone files:** File downloads are opt-in. `--download-files` or
  `download_files=True` stores up to 64 MiB per file in SQLite.
  `--file-storage DIR` or `file_storage=DIR` stores bytes in a new or empty
  directory without a size limit. These choices cannot be combined. Failed
  downloads are reported as warnings and keep the original source URLs.
- **Permissions:** Your account must be able to access both the standard Shotgun
  API and the web schema endpoint (`page/reload_schema`). Sites that enforce SSO
  or two-factor authentication may block password or script logins. The cloner
  also attempts to read both permission catalogs; it warns and leaves permission
  enforcement disabled if those endpoints are unavailable. Field-permission
  page summaries are cloned separately when available; failure warns without
  disabling the rules.
- **No redirects:** Use the site's final URL. Redirects are rejected so
  credentials aren't forwarded elsewhere.
- **Selected entity types:** `--all-data` and `--entity-type` (or `all_data` and
  `entity_types` in Python) cannot be combined. When copying selected types,
  links to uncopied records are dropped, and connections between copied types
  are included automatically.
- **What's inside the database:** The SQLite file has one table per entity type,
  plus internal tables for schema metadata, workday calendars, retired records,
  and relationships. This is `fake-sg`'s own local format, not an exact copy of
  Shotgun's internal database.
- **Account passwords:** Shotgun never returns real passwords or script keys,
  so copied users and scripts have none and can't log in to a server started
  with authentication. Use `--account-password ACCOUNT=PASSWORD` (repeatable) or
  `account_passwords={...}` to store salted hashes of replacement passwords.
  `ACCOUNT` is a `HumanUser` login (case-insensitive) or `ApiUser` script name;
  `*` covers every copied account, and named accounts take precedence. Names
  that match no copied account produce a warning.
- **Keep clones private:** Cloned databases can contain real project data,
  accounts, and site settings. Store them safely and never commit them to git.

## Site permissions

fake-sg enforces a cloned site's permission roles ("permission groups") for the
caller of each request, like the real server: entity, field, value-specific,
and conditional rules for reads, creates, updates, and retirement, assigned
projects, and the advanced rules that affect the API, such as `sudo`. The
exceptions are listed in [COMPATIBILITY.md](COMPATIBILITY.md).

1. **Clone them.** Every clone copies both permission catalogs (people and
   scripts), including the default templates, when the cloning account can
   read the permission pages. Otherwise cloning warns and permissions are not
   enforced. To enforce a role, its caller must exist as a record, so use
   `--all-data`, or include `HumanUser` and `ApiUser` when selecting entity
   types. `PermissionRuleSet` records are copied along with the catalogs, so
   callers keep their roles. With authentication off, a caller with no
   record skips permission checks entirely; with it on, unknown callers are
   rejected.
2. **Use them.** Permissions are enforced as soon as the server starts from a
   clone with catalogs. Connect as a copied user or script. Any password works
   unless you start the server with `authentication=True` and give accounts
   passwords (`account_passwords` when cloning, or through the API).
3. **Edit them.** Use the same web endpoints as the site's permission pages,
   with a session cookie from `get_session_token()` for a caller whose role
   allows `set_permissions` (such as `admin`). Edits apply to the next request.
   The endpoints and their change formats are documented in
   [UNOFFICIAL_APIS.md](UNOFFICIAL_APIS.md).

```python
import json
from urllib.parse import urlencode
from urllib.request import Request, urlopen

url = server.url  # server = start_server("schema.sqlite")
admin = server.sg(login="admin.user", password="any")  # A copied user with the admin role
changes = [{"permission_rule_set_code": "artist", "rule_type": "see", "entity_type": "Asset", "allow": False}]
request = Request(f"{url}/page/set_permissions", data=urlencode({"permission_changes": json.dumps(changes)}).encode())
request.add_header("Cookie", f"_session_id={admin.get_session_token()}")
urlopen(request)  # Artists can no longer read Assets.
```

Schema reads follow the caller's role too: a field's `editable` value is
`True` only when the field can be edited at all and the caller's role lets
them update it, as on the real server. Clones store the role-independent
value, so cloning as a read-only user still gives writable fields.

`/permissions/new_group` copies a role, and `/page/rename_permission_group`,
`/permissions/reset_group`, `/page/retire_permission_group`, and
`/page/delete_permission_rule` manage roles and rules.
`/permissions/data/HumanUser` returns every role and its rules.

## Editor support

The Python package includes type hints and docstrings for autocomplete and hover
help (for example, in VS Code with Pylance). Select this project's `.venv`
environment in your editor to enable them.

## Development & testing

Run the standard checks:

```sh
cargo fmt --check
cargo test
cargo clippy --all-targets -- -D warnings
uv run pytest python_tests
```

After changing Rust code, run `uv sync` to rebuild the Python extension (type
stubs are regenerated automatically during builds). To force a rebuild:

```sh
uv sync --reinstall-package fake-sg
```

Python builds also compile the `fake-sg` binary and stage it in the ignored
`fake_sg.data/scripts` directory, which places it in the wheel's scripts.

### Continuous integration and releases

`.github/workflows/ci.yml` runs formatting, all three clippy configurations,
`cargo test`, and pytest on Linux, macOS, and Windows for every pull request and
every push to `main`.

Pushing a tag such as `v1.0.0` runs `.github/workflows/release.yml`. The
version is never bumped in source control: `Cargo.toml` and `Cargo.lock` stay
at `0.0.0`, and the workflow stamps the tag's version into them with
`.github/scripts/set_version.py` before building (the Python package reads its
version from `Cargo.toml`). The workflow reruns CI, builds abi3 wheels (Python 3.10+) and standalone CLI
archives for every supported platform, smoke-tests each wheel's import and
`fake-sg` command, publishes the wheels and sdist to PyPI, and then creates a
GitHub release listing every wheel and binary with SHA-256 checksums. Tags with
a suffix such as `v1.0.0-rc.1` become GitHub prereleases. Run the workflow
manually to build everything without publishing.

PyPI publishing uses trusted publishing: configure the `fake-sg` project on
PyPI to trust this repository's `release.yml` workflow and `pypi` environment.

### Capturing reference queries from a real site

`scripts/capture_shotgun_queries.py` seeds a test site with synthetic records,
runs a suite of queries and updates against real Shotgun, and saves the results
to `python_tests/test_data/shotgun_queries.pkl` for compatibility testing.

Set your Shotgun credentials in your environment (or an ignored `.env` file),
then run:

```sh
uv run --script scripts/capture_shotgun_queries.py --api rpc
uv sync
uv run pytest python_tests
```

To recapture standalone sections such as `activity_queries`,
`navigation_queries`, `export_page_queries`, `authentication_queries`,
`permission_queries`, `subscription_queries`, `note_mutations`, or `entity_mutations`, keeping the rest
of the existing fixture, pass `--section` once for each:

```sh
uv run --script scripts/capture_shotgun_queries.py --api rpc --section task_dependency_mutations
```

The capture script also accepts `--api rest` or `--api both` (the default).
REST capture integration is still in progress; individual supported sections
can be captured separately with `--api rest --section <name>`, including the
REST-only `rest_protocol`, `rest_auth`, `rest_records`, `rest_uploads`,
`rest_schema`, and `rest_site` sections. The authentication capture requires
login/password credentials and records claim shapes, not claim values. Add `--slow` to wait
for an access token to expire and capture the expired-bearer response.
Seed-independent file and calendar sections, such as `uploaded_attachment`
and `work_schedule_api`, can also be recaptured with `--api rest --section`.
The `rest_entity_path_forms` and `rest_entity_link_mismatches` sections check
entity naming without saving the source schema or unrelated records.
`--custom-entities` also temporarily enables unused custom entity types for
path checks and restores their site preferences afterward.

- **Use a disposable test site only:** The script creates new test projects and
  adds custom fields to your site's schema.
- **Do not load untrusted pickle files:** Python pickles can execute arbitrary
  code. Only load this project's tracked fixture.
