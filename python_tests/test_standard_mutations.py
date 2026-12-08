"""Replay captured mutations and dotted-path queries on a standard-schema test server.

The schema comes from ``test_data/standard_schema.json``, a filtered export of
standard (non-custom) fields for common entity types made with
``scripts/export_test_schema.py``. The expected results come from
``capture_note_mutations``, ``capture_entity_mutations``,
``capture_task_dependency_mutations``, ``capture_dotted_queries``, and
``capture_field_type_mutations`` in the trusted reference snapshot, along with
summarize, text_search, and Page and PageSetting captures. The field type
capture also needs the synthetic Asset footage, timecode, and URL template
fields and the value fields the templates print, which are added here because
the fixture leaves out custom fields.
"""

import json
import sqlite3
from pathlib import Path

import pytest
from shotgun_api3 import Shotgun, ShotgunError

from scripts.capture_shotgun_queries import (
    FOOTAGE_FIELD, TIMECODE_FIELD, URL_TEMPLATE_LINK_NAME, URL_TEMPLATE_VALUE_FIELDS, URL_TEMPLATES,
    NoteMutationRecorder, capture_dotted_queries,
    capture_entity_mutations, capture_field_type_mutations, capture_note_mutations,
    capture_page_settings_queries, capture_summarize_queries, capture_task_dependency_mutations,
    capture_text_search_queries,
)

TEST_DATA = Path(__file__).parent / "test_data"
CALLER_LOGIN = "synthetic-note-author"

INTEGER_TYPES = {"checkbox", "number", "duration", "timecode", "footage"}
REAL_TYPES = {"float", "currency", "percent"}


def without_requests(steps: list) -> list:
    """Return captured steps without the ``request`` each one records.

    The capture stores the call behind each step so ``TEST_QUERIES.md`` can show
    it. Those inputs can hold the reference site's own record IDs, which a
    replay against fake-sg cannot reproduce, so replays compare only what the
    server returned.
    """
    return [
        {key: value for key, value in step.items() if key != "request"}
        if isinstance(step, dict) else step
        for step in steps
    ]


def metadata(value):
    """Serialize optional schema metadata the way cloned databases store it."""
    return None if value is None else json.dumps(value)


def custom_field(name: str, kind: str, default=None) -> dict:
    """Describe one editable synthetic Asset field the way the schema fixture does."""
    return {
        "name": name, "data_type": kind, "value_column": name,
        "entity_type_column": None, "entity_id_column": None,
        "official_schema": {
            "data_type": {"value": kind, "editable": False}, "editable": {"value": True, "editable": False},
            "entity_type": {"value": "Asset", "editable": False}, "name": {"value": name, "editable": True},
            "properties": {"default_value": {"value": default, "editable": False}},
        },
        "javascript_schema": {"data_type": kind, "entity_type": "Asset", "field_type": "dynamic", "name": name},
        "inferred_schema": None,
    }


def url_template_field(name: str, template: str, entity_type: str = "Asset") -> dict:
    """Describe a synthetic URL template field with the reference's metadata.

    The field stores no column. Its template lives only in the JavaScript
    schema, as on the reference site.
    """
    display_name = "Fake SG " + name.removeprefix("sg_fake_sg_")
    return {
        "name": name, "data_type": "url_template", "value_column": None,
        "entity_type_column": None, "entity_id_column": None,
        "official_schema": {
            "custom_metadata": {"editable": True, "value": ""},
            "data_type": {"editable": False, "value": "url_template"},
            "description": {"editable": True, "value": ""},
            "editable": {"editable": False, "value": False},
            "entity_type": {"editable": False, "value": entity_type},
            "mandatory": {"editable": False, "value": False},
            "name": {"editable": True, "value": display_name},
            "properties": {
                "default_value": {"editable": False, "value": None},
                "summary_default": {"editable": True, "value": "none"},
            },
            "ui_value_displayable": {"editable": False, "value": True},
            "unique": {"editable": False, "value": False},
            "visible": {"editable": True, "value": True},
        },
        "javascript_schema": {
            "configurable": True, "custom_metadata": None, "data_type": "url_template", "description": None,
            "display_name": display_name, "editor_properties": {}, "entity_type": entity_type,
            "field_type": "dynamic", "grid_column": True, "image_use_query": False, "is_aggregate": False,
            "is_derived": False, "name": name, "no_filtering": True, "no_grouping": True, "no_sorting": True,
            "no_summary": True, "read_only": True, "summary_default": "none",
            "url_template_link_name": URL_TEMPLATE_LINK_NAME, "url_template_template": template,
        },
        "inferred_schema": None,
    }


def build_database(
    path: Path, skip: frozenset[str] = frozenset(), extra_fields: dict[str, list[dict]] | None = None,
) -> None:
    """Create an empty schema database from the exported standard-field subset.

    ``skip`` leaves out entity types a test defines itself, such as a
    hand-built ``EventLogEntry``. ``extra_fields`` adds field descriptions,
    such as ``custom_field`` results, to the named entity types.
    """
    schema = json.loads((TEST_DATA / "standard_schema.json").read_text(encoding="utf-8"))
    schema = {name: entity for name, entity in schema.items() if name not in skip}
    for entity_type, fields in (extra_fields or {}).items():
        schema[entity_type]["fields"] += fields
    schema["Asset"]["fields"] += [
        custom_field(FOOTAGE_FIELD, "footage"), custom_field(TIMECODE_FIELD, "timecode"),
        *(custom_field(name, kind, False if kind == "checkbox" else None) for name, kind in URL_TEMPLATE_VALUE_FIELDS),
        *(url_template_field(name, template) for name, template in URL_TEMPLATES.items()),
    ]
    with sqlite3.connect(path) as database:
        database.executescript("""
            CREATE TABLE _fake_sg_entities (
                name TEXT PRIMARY KEY, official_schema TEXT, javascript_schema TEXT, inferred_schema TEXT,
                javascript_position INTEGER UNIQUE
            );
            CREATE TABLE _fake_sg_display_columns (
                entity_type TEXT NOT NULL, name TEXT NOT NULL, display_column_id INTEGER,
                data_type TEXT NOT NULL, display_name TEXT, description TEXT,
                value_column TEXT, entity_type_column TEXT, entity_id_column TEXT,
                official_schema TEXT, javascript_schema TEXT, inferred_schema TEXT,
                PRIMARY KEY (entity_type, name)
            );
            CREATE TABLE _fake_sg_retired_entities (
                entity_type TEXT NOT NULL, entity_id INTEGER NOT NULL,
                PRIMARY KEY (entity_type, entity_id)
            );
            CREATE TABLE _fake_sg_site_preferences (name TEXT PRIMARY KEY, value REAL NOT NULL);
            INSERT INTO _fake_sg_site_preferences VALUES ('hours_per_day', 8), ('workday_rules_complete', 1);
            CREATE TABLE _fake_sg_global_workday_rules (
                day_of_week INTEGER NOT NULL, working INTEGER NOT NULL,
                start_date TEXT, end_date TEXT, precedence INTEGER NOT NULL
            );
            INSERT INTO _fake_sg_global_workday_rules VALUES
                (0, 0, NULL, NULL, 0), (1, 1, NULL, NULL, 0), (2, 1, NULL, NULL, 0),
                (3, 1, NULL, NULL, 0), (4, 1, NULL, NULL, 0), (5, 1, NULL, NULL, 0),
                (6, 0, NULL, NULL, 0);
        """)
        for name, entity in schema.items():
            database.execute(
                "INSERT INTO _fake_sg_entities (name, official_schema, javascript_schema, inferred_schema, "
                "javascript_position) VALUES (?, ?, ?, ?, (SELECT count(*) FROM _fake_sg_entities))",
                (name, metadata(entity["official_schema"]), metadata(entity["javascript_schema"]),
                 metadata(entity["inferred_schema"])),
            )
            columns = {"id": "INTEGER PRIMARY KEY"}
            for field in entity["fields"]:
                database.execute(
                    "INSERT INTO _fake_sg_display_columns (entity_type, name, data_type, value_column, "
                    "entity_type_column, entity_id_column, official_schema, javascript_schema, inferred_schema) "
                    "VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
                    (name, field["name"], field["data_type"], field["value_column"],
                     field["entity_type_column"], field["entity_id_column"],
                     metadata(field["official_schema"]), metadata(field["javascript_schema"]),
                     metadata(field["inferred_schema"])),
                )
                if field["value_column"] and field["value_column"] != "id":
                    kind = field["data_type"]
                    columns[field["value_column"]] = (
                        "INTEGER" if kind in INTEGER_TYPES else "REAL" if kind in REAL_TYPES else "TEXT"
                    )
                if field["entity_type_column"]:
                    columns[field["entity_type_column"]] = "TEXT"
                    columns[field["entity_id_column"]] = "INTEGER"
            definitions = ", ".join(f'"{column}" {kind}' for column, kind in columns.items())
            database.execute(f'CREATE TABLE "{name}" ({definitions})')
        # Distinct ID ranges per type keep placeholders unambiguous, as on a real site.
        database.execute(
            "CREATE TABLE _fake_sg_id_sequences (entity_type TEXT PRIMARY KEY, last_id INTEGER NOT NULL)"
        )
        database.executemany(
            "INSERT INTO _fake_sg_id_sequences VALUES (?, ?)",
            [(name, 10000 * (index + 1)) for index, name in enumerate(sorted(schema))],
        )
        # The field type capture links new Status records to the stock "Active" icon.
        database.execute(
            "INSERT INTO \"Icon\" (id, name, cached_display_name, uuid) "
            "VALUES (1, 'Active', 'Active', '567b687c-def7-11df-9e1e-00304898dbee')"
        )
        database.execute(
            'INSERT INTO "HumanUser" (id, login, name, firstname, lastname, cached_display_name, sg_status_list) '
            "VALUES (900001, ?, 'Synthetic Author', 'Synthetic', 'Author', 'Synthetic Author', 'act')",
            (CALLER_LOGIN,),
        )


@pytest.fixture(scope="module")
def client(tmp_path_factory):
    """Start a server on the standard Note schema and connect as a known user."""
    from fake_sg import start_server

    path = tmp_path_factory.mktemp("notes") / "notes.sqlite"
    build_database(path)
    port = start_server(str(path))
    shotgun = Shotgun(
        f"http://127.0.0.1:{port}", login=CALLER_LOGIN, password="not-checked",
        convert_datetimes_to_utc=False,
    )
    yield shotgun
    shotgun.close()


def test_directory_storage_upload_and_download_round_trip(tmp_path) -> None:
    """Keep uploaded Attachment bytes outside SQLite and serve them back."""
    import fake_sg

    database = tmp_path / "files.sqlite"
    build_database(database)
    storage = tmp_path / "stored-files"
    port = fake_sg.start_server(str(database), file_storage=str(storage))
    shotgun = Shotgun(f"http://127.0.0.1:{port}", login=CALLER_LOGIN, password="unused")
    source = tmp_path / "source.txt"
    downloaded = tmp_path / "downloaded.txt"
    source.write_bytes(b"synthetic upload round trip")
    try:
        project = shotgun.create("Project", {"name": "Upload round trip"})
        attachment_id = shotgun.upload("Project", project["id"], str(source))
        attachment = {"type": "Attachment", "id": attachment_id}
        shotgun.download_attachment(attachment, file_path=str(downloaded))
        assert downloaded.read_bytes() == source.read_bytes()
        assert (storage / "attachments" / str(attachment_id)).read_bytes() == source.read_bytes()
        with sqlite3.connect(database) as db:
            assert db.execute(
                "SELECT contents FROM _fake_sg_uploads WHERE attachment_id = ?",
                (attachment_id,),
            ).fetchone()[0] == b""
    finally:
        shotgun.close()


@pytest.mark.parametrize("directory_storage", [False, True])
def test_file_storage_size_limit(tmp_path, directory_storage) -> None:
    """Reject oversized SQLite uploads while allowing the same file in directory mode."""
    import fake_sg

    database = tmp_path / "large-files.sqlite"
    build_database(database)
    storage = tmp_path / "large-storage"
    port = fake_sg.start_server(
        str(database),
        file_storage=str(storage) if directory_storage else None,
    )
    shotgun = Shotgun(f"http://127.0.0.1:{port}", login=CALLER_LOGIN, password="unused")
    project = shotgun.create("Project", {"name": "Large upload"})
    oversized = tmp_path / "large.bin"
    size = 64 * 1024 * 1024 + 1
    with oversized.open("wb") as stream:
        stream.seek(size - 1)
        stream.write(b"x")
    try:
        if directory_storage:
            attachment_id = shotgun.upload("Project", project["id"], str(oversized))
            stored = storage / "attachments" / str(attachment_id)
            assert stored.stat().st_size == size
        else:
            with pytest.raises(ShotgunError, match="64 MiB limit"):
                shotgun.upload("Project", project["id"], str(oversized))
            with sqlite3.connect(database) as db:
                assert db.execute("SELECT count(*) FROM Attachment").fetchone()[0] == 0
    finally:
        shotgun.close()


def test_note_mutation_reference_cases(client, snapshot):
    """Match every captured Note and Reply mutation, fault, and follow-up read."""
    expected = snapshot["note_mutations"]
    actual = capture_note_mutations(client, [])
    assert [step["label"] for step in actual] == [step["label"] for step in expected]
    for observed, reference in zip(actual, expected):
        assert observed == reference, reference["label"]


def test_entity_mutation_reference_cases(client, snapshot):
    """Match captured smart cut, publish status, per-user, lock, display-name, and Connection rules."""
    expected = snapshot["entity_mutations"]
    actual = capture_entity_mutations(client, [])
    assert [step["label"] for step in actual] == [step["label"] for step in expected]
    for observed, reference in zip(actual, expected):
        assert observed == reference, reference["label"]


def test_task_dependency_reference_cases(client, snapshot):
    """Match captured dependency loops, types, placement, pins, violations, splits, and key order."""
    expected = snapshot["task_dependency_mutations"]
    actual = capture_task_dependency_mutations(client, [])
    assert [step["label"] for step in actual] == [step["label"] for step in expected]
    for observed, reference in zip(actual, expected):
        assert observed == reference, reference["label"]


def test_field_type_mutation_reference_cases(client, snapshot):
    """Match captured footage, timecode, color, serializable, JSONB, and password behavior."""
    expected = snapshot["field_type_mutations"]
    actual = capture_field_type_mutations(client, [], create_fields=False)
    assert [step["label"] for step in actual] == [step["label"] for step in expected]
    for observed, reference in zip(actual, expected):
        assert observed == reference, reference["label"]


def test_dotted_query_reference_cases(client, snapshot):
    """Match captured dotted filters, returned fields, and faults through every link kind."""
    expected = snapshot["dotted_queries"]
    actual = capture_dotted_queries(client, [])
    assert [step["label"] for step in actual] == [step["label"] for step in expected]
    mismatches = [reference["label"] for observed, reference in zip(actual, expected) if observed != reference]
    assert not mismatches, mismatches
    for observed, reference in zip(actual, expected):
        assert observed == reference, reference["label"]


def test_summarize_reference_cases(client, snapshot):
    """Match captured summarize() aggregations, groupings, nested groupings, dotted fields, and faults."""
    expected = snapshot["summarize_queries"]
    actual = capture_summarize_queries(client, [])
    assert [step["label"] for step in actual] == [step["label"] for step in expected]
    for observed, reference in zip(actual, expected):
        assert observed == reference, reference["label"]


def test_text_search_reference_cases(client, snapshot):
    """Match captured text_search() matches, links, project scoping, filters, limits, and faults."""
    expected = snapshot["text_search_queries"]
    actual = capture_text_search_queries(client, [])
    assert [step["label"] for step in actual] == [step["label"] for step in expected]
    for observed, reference in zip(actual, expected):
        assert observed == reference, reference["label"]


def test_text_search_ignores_unknown_filter_fields(client):
    """Keep unknown ordinary and dotted fields from rejecting a text search."""
    baseline = client.text_search("unknown-filter-test", {"Asset": []})
    for field in ("sg_no_such_field", "project.Project.sg_no_such_field"):
        assert client.text_search(
            "unknown-filter-test", {"Asset": [[field, "is", "value"]]}
        ) == baseline


def test_page_settings_reference_cases(client, snapshot):
    """Match captured Page creation defaults and template PageSettings, settings_json
    typing and Oj parse faults, ignored settings_json filters, and Page search links."""
    expected = without_requests(snapshot["page_settings_queries"])
    actual = without_requests(capture_page_settings_queries(client, []))
    assert [step["label"] for step in actual] == [step["label"] for step in expected]
    for observed, reference in zip(actual, expected):
        assert observed == reference, reference["label"]


def test_page_search_categories_and_default_templates(tmp_path) -> None:
    """Search only browsable Page categories, and copy a "Default Layouts" List
    page's global tree into new Pages of its entity type.

    The reference site's searches never returned ``defaults``, ``app``,
    ``trash``, or ``admin`` Pages. Those Pages can't be created through the
    API, so they are inserted directly.
    """
    from fake_sg import start_server

    path = tmp_path / "pages.sqlite"
    build_database(path)
    template = {"type": "SG.Widget.Canvas.Page", "settings": {}, "children": {"body": {
        "type": "SG.Widget.EntityQuery.EntityQueryPage",
        "settings": {"entity_type": "Shot", "mode": "list", "filters": {"logical_operator": "and", "conditions": [
            {"logical_operator": "and", "top_level_project_filter": True, "conditions": [
                {"path": "project", "relation": "is", "values": [None], "active": "false",
                 "top_level_project_filter": True}]},
            {"logical_operator": "and", "conditions": []}]}},
        "children": {"list_content": {"type": "SG.Widget.NewGrid", "settings": {"columns": ["code"]}, "children": {}}},
    }}}
    with sqlite3.connect(path) as database:
        for page_id, category, default_type in [
            (1, "defaults", "canvas"), (2, "app", None), (3, "trash", None), (4, "admin", None),
            (5, "reports", None), (6, "project", None), (7, "global_report", None),
        ]:
            database.execute(
                "INSERT INTO Page (id, name, cached_display_name, ui_category, default_type, entity_type) "
                "VALUES (?, 'Searchable Shot', 'Searchable Shot', ?, ?, 'Shot')",
                (page_id, category, default_type),
            )
        database.execute(
            "INSERT INTO PageSetting (id, page__type, page__id, settings_json) VALUES (1, 'Page', 1, ?)",
            (json.dumps(template),),
        )
    shotgun = Shotgun(f"http://127.0.0.1:{start_server(str(path))}", login=CALLER_LOGIN, password="x")
    try:
        found = shotgun.text_search("searchable global", {"Page": []})["matches"]
        assert sorted(match["id"] for match in found) == [5, 6, 7]
        assert {tuple(match["links"]) for match in found} == {("Page", "Global")}

        project = shotgun.create("Project", {"name": "Template Project"})
        page = shotgun.create("Page", {"entity_type": "Shot", "project": project})
        settings = shotgun.find("PageSetting", [["page", "is", page]], ["settings_json", "user"])
        assert len(settings) == 1 and settings[0]["user"] is None
        tree = settings[0]["settings_json"]
        groups = tree["children"]["body"]["settings"]["filters"]["conditions"]
        assert groups[0]["top_level_project_filter"] is True
        condition = groups[0]["conditions"][0]
        assert list(condition) == ["path", "relation", "values", "active"]
        assert condition["active"] == "true"
        assert {key: condition["values"][0][key] for key in ("type", "id", "name", "valid")} == {
            "type": "Project", "id": project["id"], "name": "Template Project", "valid": "valid",
        }
        groups[0]["conditions"][0] = template["children"]["body"]["settings"]["filters"]["conditions"][0][
            "conditions"][0]
        assert tree == template
    finally:
        shotgun.close()


def test_create_result_key_order(client, snapshot):
    """List the new ID, requested fields, supplied fields, and type in source order."""
    expected = next(step for step in snapshot["note_mutations"] if step["label"] == "create_key_order")
    project = client.create("Project", {"name": "note key order"})
    try:
        note = client.create(
            "Note", {"content": "ordered", "project": project}, ["sg_status_list", "type", "id", "subject"],
        )
        assert list(note.keys()) == expected["result"]
        updated = client.update("Note", note["id"], {"note_links": [project]})
        assert list(updated.keys()) == ["type", "id", "note_links"]
        assert list(updated["note_links"][0].keys()) == ["name", "type", "id"]
        found = client.find_one("Note", [["id", "is", note["id"]]], ["note_links", "project"])
        assert list(found["note_links"][0].keys()) == ["id", "name", "type"]
        assert list(found["project"].keys()) == ["id", "name", "type"]
    finally:
        client.delete("Project", project["id"])


def test_valid_entity_type_list_uses_ruby_layout(client):
    """List every API entity type in byte order with Ruby's one-per-line layout."""
    with pytest.raises(Exception) as error:
        client.update("Note", 1, {"user": {"type": "Nope", "id": 1}})
    message = str(error.value)
    header, listing = message.split("Valid entity types:\n")
    assert header.startswith("API update() invalid/missing entity hash string 'type':\n{")
    names = json.loads((TEST_DATA / "standard_schema.json").read_text(encoding="utf-8"))
    rendered = sorted(name for name, entity in names.items() if entity["official_schema"] is not None)
    assert listing == "[" + ",\n ".join(f'"{name}"' for name in rendered) + "]"


def test_note_read_state_is_per_caller(client, tmp_path):
    """Keep each caller's read state separate and treat unknown callers as unread."""
    project = client.create("Project", {"name": "note read state"})
    try:
        note = client.create("Note", {"project": project, "subject": "read state"}, ["read_by_current_user"])
        assert note["read_by_current_user"] == "read"
        anonymous = Shotgun(client.base_url, login="unknown-reader", password="x", convert_datetimes_to_utc=False)
        try:
            found = anonymous.find_one("Note", [["id", "is", note["id"]]], ["read_by_current_user"])
            assert found["read_by_current_user"] == "unread"
        finally:
            anonymous.close()
    finally:
        client.delete("Project", project["id"])


def test_recorder_hides_caller_and_site_details():
    """Replace caller details, site IDs, times, and entity lists with placeholders."""
    recorder = NoteMutationRecorder(client=None)
    recorder.tokens[("Note", 41)] = "<Note#0>"
    recorder.caller = {"type": "HumanUser", "id": 7, "name": "Private Person"}
    message = (
        'Private Person {"type" => "Note", "id" => 41} id=7 id=99 '
        "0123456789abcdef0123456789abcdef\nValid entity types:\n[\"A\",\n \"B\"]"
    )
    assert recorder.normalize(message) == (
        '<caller name> {"type" => "Note", "id" => <Note#0>} id=<caller> id=<id> '
        "<uuid>\nValid entity types:\n<entity types>"
    )
    assert recorder.normalize({"type": "HumanUser", "id": 7, "name": "Private Person"}) == "<caller>"


def test_dotted_uuid_filters_on_status_icon(client):
    """Filter Status records through dotted icon.Icon.uuid paths with Shotgun's faults."""
    from shotgun_api3 import Fault

    icon = {"type": "Icon", "id": 1}
    icon_uuid = "567b687c-def7-11df-9e1e-00304898dbee"
    other_uuid = "11111111-2222-3333-4444-555555555555"
    status = client.create("Status", {"code": "duuid", "name": "Dotted UUID", "icon": icon})
    scope = [["id", "is", status["id"]]]
    try:
        assert client.find_one("Status", scope + [["icon.Icon.uuid", "is", icon_uuid.upper()]], ["id"])["id"] == status["id"]
        assert client.find_one("Status", scope + [["icon.Icon.uuid", "is_not", icon_uuid]], ["id"]) is None
        assert client.find_one("Status", scope + [["icon.Icon.uuid", "in", [icon_uuid, other_uuid]]], ["id"])["id"] == status["id"]
        assert client.find_one("Status", scope + [["icon.Icon.uuid", "not_in", [other_uuid]]], ["id"])["id"] == status["id"]

        with pytest.raises(Fault) as err:
            client.find("Status", scope + [["icon.Icon.uuid", "is", None]], ["id"])
        assert str(err.value) == "API read() Icon.uuid expected [String] data type(s) but got NilClass:\nnil"

        with pytest.raises(Fault) as err:
            client.find("Status", scope + [["icon.Icon.uuid", "is", "bad"]], ["id"])
        assert str(err.value) == (
            'API read() CRUD ERROR #10: Please check your filters for possible invalid value, '
            'invalid input syntax for type uuid: "bad". -- Read failed for entity type [Status]'
        )

        with pytest.raises(Fault) as err:
            client.find("Status", scope + [["icon.Icon.uuid", "contains", icon_uuid]], ["id"])
        assert "Icon.uuid's 'uuid' data type doesn't support 'contains' 'relation':" in str(err.value)
    finally:
        client.delete("Status", status["id"])


def test_status_code_validation_and_text_length_limits(client):
    """Enforce Status.code uniqueness/length and standard text column length limits."""
    from shotgun_api3 import Fault

    icon = {"type": "Icon", "id": 1}
    # Status.code length (6 chars, counting Unicode characters) and active/retired uniqueness.
    with pytest.raises(Fault) as err:
        client.create("Status", {"code": "1234567", "name": "Too Long", "icon": icon})
    assert str(err.value) == (
        "API create() CRUD ERROR #6: Create failed for [Status]: "
        "PG::StringDataRightTruncation: ERROR:  value too long for type character varying(6)\n"
    )

    with pytest.raises(Fault) as err:
        client.create("Status", {"code": "\u00e9234567", "name": "UTF8 Too Long", "icon": icon})
    assert "character varying(6)\n" in str(err.value)

    st_utf8 = client.create("Status", {"code": "\u00e923456", "name": "UTF8 Six", "icon": icon})
    st1 = client.create("Status", {"code": "u12345", "name": "Unique One", "icon": icon})
    try:
        # Case-insensitive duplicate against active Status.
        for dup in ("u12345", "U12345"):
            with pytest.raises(Fault) as err:
                client.create("Status", {"code": dup, "name": "Dup Active", "icon": icon})
            assert str(err.value) == (
                "API create() CRUD ERROR #6: Create failed for [Status]: "
                "Validation failed: The Short Code is already in use by an active or retired Status."
            )

        # Retire st1, then verify duplicate against retired Status is also rejected.
        client.delete("Status", st1["id"])
        for dup in ("u12345", "U12345"):
            with pytest.raises(Fault) as err:
                client.create("Status", {"code": dup, "name": "Dup Retired", "icon": icon})
            assert str(err.value) == (
                "API create() CRUD ERROR #6: Create failed for [Status]: "
                "Validation failed: The Short Code is already in use by an active or retired Status."
            )

        # Null and empty Status.code faults.
        with pytest.raises(Fault) as err:
            client.create("Status", {"code": None, "name": "Null Code", "icon": icon})
        assert str(err.value) == (
            "API create() CRUD ERROR #6: Invalid field value, update failed "
            "[5 - Update failed for [Status.code]: undefined method 'downcase' for nil]"
        )

        with pytest.raises(Fault) as err:
            client.create("Status", {"code": "", "name": "Empty Code", "icon": icon})
        assert str(err.value) == (
            "API create() CRUD ERROR #6: Create failed for [Status]: "
            "Cannot set identifier field to empty. (Status)"
        )

        # Status.name varchar(255) on create and update.
        with pytest.raises(Fault) as err:
            client.create("Status", {"code": "ok255", "name": "n" * 256, "icon": icon})
        assert "character varying(255)\n" in str(err.value)
        with pytest.raises(Fault) as err:
            client.update("Status", st_utf8["id"], {"name": "n" * 256})
        assert str(err.value) == "API update() CRUD ERROR #5: Update failed for [Status.name]: Value is too long."
    finally:
        client.delete("Status", st_utf8["id"])

    # ActiveRecord validates_length_of limits: Shot.code (100), Asset.code (100), HumanUser.login (80).
    project = client.create("Project", {"name": "length limits"})
    try:
        with pytest.raises(Fault) as err:
            client.create("Project", {"name": "p" * 101})
        assert str(err.value) == (
            "API create() CRUD ERROR #6: Create failed for [Project]: "
            "PG::StringDataRightTruncation: ERROR:  value too long for type character varying(100)\n"
        )
        with pytest.raises(Fault) as err:
            client.update("Project", project["id"], {"name": "p" * 101})
        assert str(err.value) == "API update() CRUD ERROR #5: Update failed for [Project.name]: Value is too long."

        shot = client.create("Shot", {"project": project, "code": "s" * 100})
        with pytest.raises(Fault) as err:
            client.create("Shot", {"project": project, "code": "s" * 101})
        assert str(err.value) == (
            "API create() CRUD ERROR #6: Create failed for [Shot]: "
            "Validation failed: Code is too long (maximum is 100 characters)"
        )
        with pytest.raises(Fault) as err:
            client.update("Shot", shot["id"], {"code": "s" * 101})
        assert str(err.value) == (
            "API update() CRUD ERROR #5: Update failed for [Shot.code]: "
            "Code is too long (maximum is 100 characters)"
        )

        # HumanUser login (80), firstname/lastname/name (40 per part), email (200).
        user = client.create("HumanUser", {"login": "l" * 80, "name": f"{'a' * 40} {'b' * 40}"})
        try:
            with pytest.raises(Fault) as err:
                client.create("HumanUser", {"login": "l" * 81})
            assert str(err.value) == (
                "API create() CRUD ERROR #6: Create failed for [HumanUser]: "
                "Validation failed: Login is too long (maximum is 80 characters)"
            )
            with pytest.raises(Fault) as err:
                client.update("HumanUser", user["id"], {"login": "l" * 81})
            assert str(err.value) == (
                "API update() CRUD ERROR #5: Update failed for [HumanUser.login]: "
                "Login is too long (maximum is 80 characters)"
            )
            with pytest.raises(Fault) as err:
                client.create("HumanUser", {"login": "short_login_41", "name": f"{'a' * 41} b"})
            assert "character varying(40)\n" in str(err.value)
            with pytest.raises(Fault) as err:
                client.update("HumanUser", user["id"], {"name": f"{'a' * 41} b"})
            assert str(err.value) == "API update() CRUD ERROR #5: Update failed for [HumanUser.name]: Value is too long."
            with pytest.raises(Fault) as err:
                client.update("HumanUser", user["id"], {"email": "e" * 201})
            assert str(err.value) == "API update() CRUD ERROR #5: Update failed for [HumanUser.email]: Value is too long."
        finally:
            client.delete("HumanUser", user["id"])
    finally:
        client.delete("Project", project["id"])


def test_writable_despite_schema_read_only(client, tmp_path):
    """Accept writes to fields Shotgun allows even though schema marks them read-only."""
    user = client.create(
        "HumanUser",
        {"login": "oxygen-writer", "firstname": "Oxy", "lastname": "Gen", "oxygen_user_id": "oxy-123"},
        ["oxygen_user_id"],
    )
    try:
        assert user["oxygen_user_id"] == "oxy-123"
        updated = client.update("HumanUser", user["id"], {"oxygen_user_id": "oxy-456"})
        assert updated["oxygen_user_id"] == "oxy-456"
        found = client.find_one("HumanUser", [["id", "is", user["id"]]], ["oxygen_user_id"])
        assert found["oxygen_user_id"] == "oxy-456"
    finally:
        client.delete("HumanUser", user["id"])

    # Verify TaskTemplate.entity_type and EventLogEntry fields are writable even when schema marks editable=false.
    import fake_sg

    db_path = tmp_path / "readonly_overrides.sqlite"
    with sqlite3.connect(db_path) as db:
        db.executescript("""
            CREATE TABLE _fake_sg_entities (
                name TEXT PRIMARY KEY, official_schema TEXT, javascript_schema TEXT, inferred_schema TEXT,
                javascript_position INTEGER UNIQUE
            );
            CREATE TABLE _fake_sg_display_columns (
                entity_type TEXT NOT NULL, name TEXT NOT NULL, display_column_id INTEGER,
                data_type TEXT NOT NULL, display_name TEXT, description TEXT,
                value_column TEXT, entity_type_column TEXT, entity_id_column TEXT,
                official_schema TEXT, javascript_schema TEXT, inferred_schema TEXT,
                PRIMARY KEY (entity_type, name)
            );
            CREATE TABLE _fake_sg_retired_entities (
                entity_type TEXT NOT NULL, entity_id INTEGER NOT NULL,
                PRIMARY KEY (entity_type, entity_id)
            );
            CREATE TABLE TaskTemplate (id INTEGER PRIMARY KEY, code TEXT, entity_type TEXT, cached_display_name TEXT);
            CREATE TABLE EventLogEntry (id INTEGER PRIMARY KEY, event_type TEXT, description TEXT, cached_display_name TEXT);
            CREATE TABLE Shot (id INTEGER PRIMARY KEY, code TEXT, cached_display_name TEXT);
            CREATE TABLE Asset (id INTEGER PRIMARY KEY, code TEXT, cached_display_name TEXT);
        """)
        for et in ("TaskTemplate", "EventLogEntry", "Shot", "Asset"):
            db.execute(
                "INSERT INTO _fake_sg_entities VALUES "
                "(?, '{}', '{}', NULL, (SELECT count(*) FROM _fake_sg_entities))",
                (et,),
            )
        ro_text = json.dumps({"data_type": {"value": "text"}, "editable": {"value": False}, "properties": {}})
        ro_et = json.dumps({"data_type": {"value": "entity_type"}, "editable": {"value": False}, "properties": {}})
        ed_text = json.dumps({"data_type": {"value": "text"}, "editable": {"value": True}, "properties": {}})
        db.executemany(
            "INSERT INTO _fake_sg_display_columns (entity_type, name, data_type, value_column, official_schema) VALUES (?, ?, ?, ?, ?)",
            [
                ("TaskTemplate", "code", "text", "code", ed_text),
                ("TaskTemplate", "entity_type", "entity_type", "entity_type", ro_et),
                ("TaskTemplate", "cached_display_name", "text", "cached_display_name", ro_text),
                ("EventLogEntry", "event_type", "text", "event_type", ro_text),
                ("EventLogEntry", "description", "text", "description", ro_text),
                ("EventLogEntry", "cached_display_name", "text", "cached_display_name", ro_text),
                ("Shot", "code", "text", "code", ed_text),
                ("Shot", "cached_display_name", "text", "cached_display_name", ro_text),
                ("Asset", "code", "text", "code", ed_text),
                ("Asset", "cached_display_name", "text", "cached_display_name", ro_text),
            ],
        )
    port = fake_sg.start_server(str(db_path))
    sg = Shotgun(f"http://127.0.0.1:{port}", script_name="test", api_key="key")
    try:
        tt = sg.create("TaskTemplate", {"code": "tt-entity-type", "entity_type": "Shot"}, ["entity_type"])
        assert tt["entity_type"] == "Shot"
        assert sg.update("TaskTemplate", tt["id"], {"entity_type": "Asset"})["entity_type"] == "Asset"
        ev = sg.create("EventLogEntry", {"event_type": "Custom_Event", "description": "hello"}, ["event_type", "description"])
        assert ev["event_type"] == "Custom_Event"
        assert ev["description"] == "hello"
    finally:
        sg.close()


def test_raw_create_missing_and_empty_fields(tmp_path) -> None:
    """Verify raw create requests with omitted or empty fields/return_fields match Shotgun."""
    import urllib.request
    import fake_sg

    db_path = tmp_path / "raw_create.sqlite"
    with sqlite3.connect(db_path) as db:
        db.executescript("""
            CREATE TABLE _fake_sg_entities (
                name TEXT PRIMARY KEY, official_schema TEXT, javascript_schema TEXT, inferred_schema TEXT,
                javascript_position INTEGER UNIQUE
            );
            CREATE TABLE _fake_sg_display_columns (
                entity_type TEXT NOT NULL, name TEXT NOT NULL, display_column_id INTEGER,
                data_type TEXT NOT NULL, display_name TEXT, description TEXT,
                value_column TEXT, entity_type_column TEXT, entity_id_column TEXT,
                official_schema TEXT, javascript_schema TEXT, inferred_schema TEXT,
                PRIMARY KEY (entity_type, name)
            );
            CREATE TABLE _fake_sg_retired_entities (
                entity_type TEXT NOT NULL, entity_id INTEGER NOT NULL,
                PRIMARY KEY (entity_type, entity_id)
            );
            CREATE TABLE Tag (id INTEGER PRIMARY KEY, name TEXT, cached_display_name TEXT);
            CREATE TABLE Asset (id INTEGER PRIMARY KEY, code TEXT, project_type TEXT, project_id INTEGER, cached_display_name TEXT);
            CREATE TABLE Project (id INTEGER PRIMARY KEY, name TEXT, cached_display_name TEXT);
        """)
        for et in ("Tag", "Asset", "Project"):
            db.execute(
                "INSERT INTO _fake_sg_entities VALUES "
                "(?, '{}', '{}', NULL, (SELECT count(*) FROM _fake_sg_entities))",
                (et,),
            )
        ed_text = json.dumps({"data_type": {"value": "text"}, "editable": {"value": True}, "properties": {}})
        ro_text = json.dumps({"data_type": {"value": "text"}, "editable": {"value": False}, "properties": {}})
        proj_link = json.dumps({
            "data_type": {"value": "entity"},
            "editable": {"value": True},
            "properties": {"valid_types": {"value": ["Project"]}},
        })
        db.executemany(
            "INSERT INTO _fake_sg_display_columns (entity_type, name, data_type, value_column, entity_type_column, entity_id_column, official_schema) VALUES (?, ?, ?, ?, ?, ?, ?)",
            [
                ("Tag", "name", "text", "name", None, None, ed_text),
                ("Tag", "cached_display_name", "text", "cached_display_name", None, None, ro_text),
                ("Asset", "code", "text", "code", None, None, ed_text),
                ("Asset", "project", "entity", None, "project_type", "project_id", proj_link),
                ("Asset", "cached_display_name", "text", "cached_display_name", None, None, ro_text),
                ("Project", "name", "text", "name", None, None, ed_text),
                ("Project", "cached_display_name", "text", "cached_display_name", None, None, ro_text),
            ],
        )

    port = fake_sg.start_server(str(db_path))

    def raw_rpc(method: str, params: object) -> dict:
        payload = {
            "method_name": method,
            "params": [{"script_name": "test", "script_key": "key"}, params],
        }
        req = urllib.request.Request(
            f"http://127.0.0.1:{port}/api3/json",
            data=json.dumps(payload).encode("utf-8"),
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        with urllib.request.urlopen(req) as resp:
            return json.loads(resp.read().decode("utf-8"))

    # Omitted fields key creates a Tag with default values.
    created = raw_rpc("create", {"type": "Tag", "return_fields": ["id", "name"]})
    assert "results" in created
    tag = created["results"]
    assert tag["type"] == "Tag"
    assert tag["name"] == f"New Tag {tag['id']}"

    # Omitted fields and omitted return_fields returns id and type.
    created_min = raw_rpc("create", {"type": "Tag"})
    assert created_min["results"] == {"id": tag["id"] + 1, "type": "Tag"}

    # Empty fields array and null fields still fault like Shotgun.
    empty_fields = raw_rpc("create", {"type": "Tag", "fields": [], "return_fields": ["id", "name"]})
    assert empty_fields["exception"] is True
    assert empty_fields["message"] == (
        "API create() invalid/missing array 'fields':\n"
        '{"type" => "Tag", "fields" => [], "return_fields" => ["id", "name"]}'
    )

    null_fields = raw_rpc("create", {"type": "Tag", "fields": None, "return_fields": ["id", "name"]})
    assert null_fields["exception"] is True
    assert null_fields["message"] == (
        "API create() invalid/missing array 'fields':\n"
        '{"type" => "Tag", "fields" => nil, "return_fields" => ["id", "name"]}'
    )

    # Empty or null return_fields faults like Shotgun.
    empty_rf = raw_rpc("create", {"type": "Tag", "return_fields": []})
    assert empty_rf["exception"] is True
    assert empty_rf["message"] == (
        "API create() invalid/missing array 'return_fields':\n"
        '{"type" => "Tag", "return_fields" => []}'
    )

    # Project-scoped create with omitted fields faults with nil attribute echo.
    asset_no_fields = raw_rpc("create", {"type": "Asset", "return_fields": ["id", "code"]})
    assert asset_no_fields["exception"] is True
    assert asset_no_fields["message"] == "API create() missing 'project' attribute:\nnil"

    # Batch create with omitted fields succeeds; empty fields faults.
    batch_ok = raw_rpc("batch", [{"request_type": "create", "type": "Tag", "return_fields": ["id", "name"]}])
    assert len(batch_ok["results"]) == 1
    batch_tag = batch_ok["results"][0]
    assert batch_tag["name"] == f"New Tag {batch_tag['id']}"

    batch_empty = raw_rpc(
        "batch",
        [{"request_type": "create", "type": "Tag", "fields": [], "return_fields": ["id", "name"]}],
    )
    assert batch_empty["exception"] is True
    assert "API create() invalid/missing array 'fields':" in batch_empty["message"]


def test_pivot_column_and_image_fault_text(tmp_path) -> None:
    """Verify pivot_column filter faults and image write faults match Shotgun's text."""
    import urllib.request
    from shotgun_api3 import Fault
    import fake_sg

    db_path = tmp_path / "fault_text.sqlite"
    with sqlite3.connect(db_path) as db:
        db.executescript("""
            CREATE TABLE _fake_sg_entities (
                name TEXT PRIMARY KEY, official_schema TEXT, javascript_schema TEXT, inferred_schema TEXT,
                javascript_position INTEGER UNIQUE
            );
            CREATE TABLE _fake_sg_display_columns (
                entity_type TEXT NOT NULL, name TEXT NOT NULL, display_column_id INTEGER,
                data_type TEXT NOT NULL, display_name TEXT, description TEXT,
                value_column TEXT, entity_type_column TEXT, entity_id_column TEXT,
                official_schema TEXT, javascript_schema TEXT, inferred_schema TEXT,
                PRIMARY KEY (entity_type, name)
            );
            CREATE TABLE _fake_sg_retired_entities (
                entity_type TEXT NOT NULL, entity_id INTEGER NOT NULL,
                PRIMARY KEY (entity_type, entity_id)
            );
            CREATE TABLE Project (id INTEGER PRIMARY KEY, name TEXT, cached_display_name TEXT);
            CREATE TABLE Asset (id INTEGER PRIMARY KEY, code TEXT, image TEXT, project_type TEXT, project_id INTEGER, cached_display_name TEXT);
            CREATE TABLE Task (id INTEGER PRIMARY KEY, content TEXT, entity_type TEXT, entity_id INTEGER, project_type TEXT, project_id INTEGER, cached_display_name TEXT);
            CREATE TABLE Attachment (id INTEGER PRIMARY KEY, name TEXT, cached_display_name TEXT);
            INSERT INTO Project VALUES (1, 'Proj', 'Proj');
            INSERT INTO Asset VALUES (1, 'Hero', 'http://example.com/a.jpg', 'Project', 1, 'Hero');
            INSERT INTO Task VALUES (1, 'Model', 'Asset', 1, 'Project', 1, 'Model');
        """)
        for et in ("Project", "Asset", "Task", "Attachment"):
            db.execute(
                "INSERT INTO _fake_sg_entities VALUES "
                "(?, '{}', '{}', NULL, (SELECT count(*) FROM _fake_sg_entities))",
                (et,),
            )
        ed_text = json.dumps({"data_type": {"value": "text"}, "editable": {"value": True}, "properties": {}})
        ro_text = json.dumps({"data_type": {"value": "text"}, "editable": {"value": False}, "properties": {}})
        ed_img = json.dumps({"data_type": {"value": "image"}, "editable": {"value": True}, "properties": {}})
        pivot = json.dumps({"data_type": {"value": "pivot_column"}, "editable": {"value": False}, "properties": {}})
        proj_link = json.dumps({
            "data_type": {"value": "entity"},
            "editable": {"value": True},
            "properties": {"valid_types": {"value": ["Project"]}},
        })
        entity_link = json.dumps({
            "data_type": {"value": "entity"},
            "editable": {"value": True},
            "properties": {"valid_types": {"value": ["Asset"]}},
        })
        db.executemany(
            "INSERT INTO _fake_sg_display_columns (entity_type, name, data_type, value_column, entity_type_column, entity_id_column, official_schema) VALUES (?, ?, ?, ?, ?, ?, ?)",
            [
                ("Project", "name", "text", "name", None, None, ed_text),
                ("Project", "cached_display_name", "text", "cached_display_name", None, None, ro_text),
                ("Asset", "code", "text", "code", None, None, ed_text),
                ("Asset", "image", "image", "image", None, None, ed_img),
                ("Asset", "step_0", "pivot_column", None, None, None, pivot),
                ("Asset", "project", "entity", None, "project_type", "project_id", proj_link),
                ("Asset", "cached_display_name", "text", "cached_display_name", None, None, ro_text),
                ("Task", "content", "text", "content", None, None, ed_text),
                ("Task", "entity", "entity", None, "entity_type", "entity_id", entity_link),
                ("Task", "project", "entity", None, "project_type", "project_id", proj_link),
                ("Task", "cached_display_name", "text", "cached_display_name", None, None, ro_text),
                ("Attachment", "name", "text", "name", None, None, ed_text),
                ("Attachment", "cached_display_name", "text", "cached_display_name", None, None, ro_text),
            ],
        )

    port = fake_sg.start_server(str(db_path))
    sg = Shotgun(f"http://127.0.0.1:{port}", script_name="test", api_key="key")
    try:
        # Direct and dotted pivot_column filters return Shotgun's exact fault.
        for etype, path in [("Asset", "step_0"), ("Task", "entity.Asset.step_0")]:
            with pytest.raises(Fault) as exc:
                sg.find(etype, [[path, "is", None]], ["id"])
            assert str(exc.value) == "API read() of data type 'pivot_column' not supported in API"

        def raw_update_image(val: object) -> dict:
            payload = {
                "method_name": "update",
                "params": [
                    {"script_name": "test", "script_key": "key"},
                    {"type": "Asset", "id": 1, "fields": [{"field_name": "image", "value": val}]},
                ],
            }
            req = urllib.request.Request(
                f"http://127.0.0.1:{port}/api3/json",
                data=json.dumps(payload).encode("utf-8"),
                headers={"Content-Type": "application/json"},
                method="POST",
            )
            with urllib.request.urlopen(req) as resp:
                return json.loads(resp.read().decode("utf-8"))

        # Writing non-hash to image field reports expected Hash/NilClass types.
        res = raw_update_image("http://example.com/a.png")
        assert res["exception"] is True
        assert "API update() Asset.image expected [Hash," in res["message"]
        assert 'data type(s) but got String:\n"http://example.com/a.png"' in res["message"]

        # Writing malformed entity hash to image field reports entity hash error.
        res = raw_update_image({})
        assert res["exception"] is True
        assert "API update() invalid/missing entity hash string 'type':" in res["message"]

        res = raw_update_image({"type": "Attachment", "id": "bad"})
        assert res["exception"] is True
        assert "API update() invalid/missing entity hash integer 'id':" in res["message"]

        # Writing a valid entity hash to image field reports Shotgun's unsupported write fault.
        res = raw_update_image({"type": "Attachment", "id": 999})
        assert res["exception"] is True
        assert (
            res["message"]
            == "API update(): Write access of the 'image' data type (Asset.image) not yet supported in API"
        )

        # Clearing image with None succeeds.
        updated = sg.update("Asset", 1, {"image": None})
        assert updated["image"] is None
    finally:
        sg.close()
