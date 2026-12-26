"""Integration tests for reading scalar, serializable, and computed Shotgun field types."""

import json
import sqlite3

import pytest
from shotgun_api3 import Shotgun


def _add_field(
    database,
    entity_type,
    name,
    data_type,
    value_column=None,
    entity_type_column=None,
    entity_id_column=None,
    official=None,
    javascript=None,
    inferred=None,
):
    """Insert one field metadata row into `_fake_sg_display_columns`."""
    if official is None:
        official = {
            "data_type": {"value": data_type},
            "editable": {"value": True},
            "properties": {},
        }
    database.execute(
        """
        INSERT INTO _fake_sg_display_columns (
            entity_type, name, data_type, value_column,
            entity_type_column, entity_id_column,
            official_schema, javascript_schema, inferred_schema
        ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
        """,
        (
            entity_type,
            name,
            data_type,
            value_column,
            entity_type_column,
            entity_id_column,
            json.dumps(official) if official is not None else None,
            json.dumps(javascript) if javascript is not None else None,
            json.dumps(inferred) if inferred is not None else None,
        ),
    )


def _create_database(path):
    """Build a self-contained SQLite database with all field types under test."""
    with sqlite3.connect(path) as db:
        db.executescript(
            """
            CREATE TABLE _fake_sg_entities (
                name TEXT PRIMARY KEY, official_schema TEXT,
                javascript_schema TEXT, inferred_schema TEXT,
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
            INSERT INTO _fake_sg_site_preferences VALUES ('hours_per_day', 8);

            CREATE TABLE Project (
                id INTEGER PRIMARY KEY,
                name TEXT,
                cached_display_name TEXT,
                archived INTEGER,
                tracking_settings TEXT
            );
            CREATE TABLE HumanUser (
                id INTEGER PRIMARY KEY,
                login TEXT,
                firstname TEXT,
                lastname TEXT,
                name TEXT,
                cached_display_name TEXT,
                password_proxy TEXT
            );
            CREATE TABLE ApiUser (
                id INTEGER PRIMARY KEY,
                firstname TEXT,
                cached_display_name TEXT
            );
            CREATE TABLE EventLogEntry (
                id INTEGER PRIMARY KEY,
                description TEXT,
                session_uuid TEXT,
                meta TEXT
            );
            CREATE TABLE Shot (
                id INTEGER PRIMARY KEY,
                code TEXT,
                cached_display_name TEXT,
                project__type TEXT,
                project__id INTEGER,
                sg_footage INTEGER
            );
            CREATE TABLE Note (
                id INTEGER PRIMARY KEY,
                subject TEXT,
                cached_display_name TEXT,
                sg_status_list TEXT,
                publish_status TEXT,
                project__type TEXT,
                project__id INTEGER,
                created_by__type TEXT,
                created_by__id INTEGER
            );
            CREATE TABLE NoteLinkConnection (
                id INTEGER PRIMARY KEY,
                note__type TEXT,
                note__id INTEGER,
                entity__type TEXT,
                entity__id INTEGER
            );
            CREATE TABLE TaskAssignment (
                id INTEGER PRIMARY KEY,
                task__type TEXT,
                task__id INTEGER,
                user__type TEXT,
                user__id INTEGER
            );
            CREATE TABLE Task (
                id INTEGER PRIMARY KEY,
                content TEXT,
                cached_display_name TEXT,
                sg_status_list TEXT,
                sg_description TEXT,
                system_task_type TEXT,
                duration INTEGER,
                workload_assignee_count INTEGER,
                start_date TEXT,
                due_date TEXT,
                project__type TEXT,
                project__id INTEGER,
                entity__type TEXT,
                entity__id INTEGER
            );
            CREATE TABLE Version (
                id INTEGER PRIMARY KEY,
                code TEXT,
                cached_display_name TEXT,
                project__type TEXT,
                project__id INTEGER,
                sg_task__type TEXT,
                sg_task__id INTEGER
            );
            """
        )

        for entity_name in [
            "Project",
            "HumanUser",
            "ApiUser",
            "EventLogEntry",
            "Shot",
            "Note",
            "NoteLinkConnection",
            "TaskAssignment",
            "Task",
            "Version",
        ]:
            db.execute(
                "INSERT INTO _fake_sg_entities (name, official_schema) VALUES (?, ?)",
                (entity_name, json.dumps({"name": {"value": entity_name}})),
            )

        # Project
        _add_field(db, "Project", "id", "number", "id")
        _add_field(db, "Project", "name", "text", "name")
        _add_field(db, "Project", "cached_display_name", "text", "cached_display_name")
        _add_field(db, "Project", "archived", "checkbox", "archived")
        _add_field(db, "Project", "tracking_settings", "serializable", "tracking_settings")

        # HumanUser & ApiUser
        _add_field(db, "HumanUser", "id", "number", "id")
        _add_field(db, "HumanUser", "login", "text", "login")
        _add_field(db, "HumanUser", "firstname", "text", "firstname")
        _add_field(db, "HumanUser", "lastname", "text", "lastname")
        _add_field(db, "HumanUser", "name", "text", "name")
        _add_field(db, "HumanUser", "cached_display_name", "text", "cached_display_name")
        _add_field(db, "HumanUser", "password_proxy", "password", "password_proxy")

        _add_field(db, "ApiUser", "id", "number", "id")
        _add_field(db, "ApiUser", "firstname", "text", "firstname")
        _add_field(db, "ApiUser", "cached_display_name", "text", "cached_display_name")

        # EventLogEntry
        _add_field(db, "EventLogEntry", "id", "number", "id")
        _add_field(db, "EventLogEntry", "description", "text", "description")
        _add_field(db, "EventLogEntry", "session_uuid", "uuid", "session_uuid")
        _add_field(db, "EventLogEntry", "meta", "serializable", "meta")

        # Shot
        _add_field(db, "Shot", "id", "number", "id")
        _add_field(db, "Shot", "code", "text", "code")
        _add_field(db, "Shot", "cached_display_name", "text", "cached_display_name")
        _add_field(
            db,
            "Shot",
            "project",
            "entity",
            entity_type_column="project__type",
            entity_id_column="project__id",
            official={
                "data_type": {"value": "entity"},
                "editable": {"value": True},
                "properties": {"valid_types": {"value": ["Project"]}},
            },
        )
        _add_field(db, "Shot", "sg_footage", "footage", "sg_footage")
        _add_field(
            db,
            "Shot",
            "step_0",
            "pivot_column",
            official={"data_type": {"value": "pivot_column"}, "editable": {"value": False}, "properties": {}},
            javascript={
                "data_type": "pivot_column",
                "query": {
                    "entity_type": "Task",
                    "filters": {
                        "logical_operator": "and",
                        "conditions": [
                            {
                                "path": "entity",
                                "relation": "is",
                                "values": [{"id": 0, "type": "Entity", "valid": "parent_entity_token"}],
                            }
                        ],
                    },
                },
            },
        )
        _add_field(
            db,
            "Shot",
            "open_notes_count",
            "summary",
            official={
                "data_type": {"value": "summary"},
                "editable": {"value": False},
                "properties": {
                    "summary_field": {"value": "id"},
                    "summary_default": {"value": "record_count"},
                    "query": {
                        "value": {
                            "entity_type": "Note",
                            "filters": {
                                "logical_operator": "and",
                                "conditions": [
                                    {
                                        "path": "note_links",
                                        "relation": "is",
                                        "values": [
                                            {"id": 0, "name": "Current Entity", "type": "Entity", "valid": "parent_entity_token"}
                                        ],
                                    },
                                    {
                                        "logical_operator": "or",
                                        "conditions": [
                                            {"path": "sg_status_list", "relation": "is", "values": ["opn"]},
                                            {"path": "sg_status_list", "relation": "is", "values": ["ip"]},
                                            {"path": "sg_status_list", "relation": "is", "values": ["rdy"]},
                                        ],
                                    },
                                ],
                            },
                        }
                    },
                },
            },
        )
        # Custom summary fields on Shot aggregating Task.duration
        task_query = {
            "entity_type": "Task",
            "filters": {
                "logical_operator": "and",
                "conditions": [
                    {
                        "path": "entity",
                        "relation": "is",
                        "values": [{"id": 0, "type": "Entity", "valid": "parent_entity_token"}],
                    }
                ],
            },
        }
        for name, mode in [
            ("task_duration_sum", "sum"),
            ("task_duration_avg", "avg"),
            ("task_duration_min", "min"),
            ("task_duration_max", "max"),
            ("task_duration_count", "count"),
        ]:
            _add_field(
                db,
                "Shot",
                name,
                "summary",
                official={
                    "data_type": {"value": "summary"},
                    "editable": {"value": False},
                    "properties": {
                        "summary_field": {"value": "duration"},
                        "summary_default": {"value": mode},
                        "query": {"value": task_query},
                    },
                },
            )

        # TaskAssignment
        _add_field(
            db,
            "Task",
            "task_assignees",
            "multi_entity",
            official={
                "data_type": {"value": "multi_entity"},
                "editable": {"value": True},
                "properties": {"valid_types": {"value": ["HumanUser"]}},
            },
            inferred={
                "through_join_entity_type": "TaskAssignment",
                "fake_sg_source_field": "task",
                "fake_sg_target_field": "user",
            },
        )
        _add_field(db, "TaskAssignment", "id", "number", "id")
        for side, target in (("task", "Task"), ("user", "HumanUser")):
            _add_field(
                db,
                "TaskAssignment",
                side,
                "entity",
                entity_type_column=f"{side}__type",
                entity_id_column=f"{side}__id",
                official={
                    "data_type": {"value": "entity"},
                    "editable": {"value": True},
                    "properties": {"valid_types": {"value": [target]}},
                },
            )

        # Note & NoteLinkConnection
        _add_field(db, "Note", "id", "number", "id")
        _add_field(db, "Note", "subject", "text", "subject")
        _add_field(db, "Note", "cached_display_name", "text", "cached_display_name")
        _add_field(
            db,
            "Note",
            "sg_status_list",
            "status_list",
            "sg_status_list",
            official={
                "data_type": {"value": "status_list"},
                "editable": {"value": True},
                "properties": {"valid_values": {"value": ["opn", "ip", "rdy", "clsd"]}},
            },
        )
        _add_field(db, "Note", "publish_status", "text", "publish_status")
        _add_field(
            db,
            "Note",
            "project",
            "entity",
            entity_type_column="project__type",
            entity_id_column="project__id",
            official={
                "data_type": {"value": "entity"},
                "editable": {"value": True},
                "properties": {"valid_types": {"value": ["Project"]}},
            },
        )
        _add_field(
            db,
            "Note",
            "created_by",
            "entity",
            entity_type_column="created_by__type",
            entity_id_column="created_by__id",
            official={
                "data_type": {"value": "entity"},
                "editable": {"value": True},
                "properties": {"valid_types": {"value": ["HumanUser", "ApiUser"]}},
            },
        )
        _add_field(
            db,
            "Note",
            "note_links",
            "multi_entity",
            official={
                "data_type": {"value": "multi_entity"},
                "editable": {"value": True},
                "properties": {"valid_types": {"value": ["Shot", "Task"]}},
            },
            inferred={
                "through_join_entity_type": "NoteLinkConnection",
                "fake_sg_source_field": "note",
                "fake_sg_target_field": "entity",
            },
        )
        _add_field(db, "NoteLinkConnection", "id", "number", "id")
        _add_field(
            db,
            "NoteLinkConnection",
            "note",
            "entity",
            entity_type_column="note__type",
            entity_id_column="note__id",
            official={
                "data_type": {"value": "entity"},
                "editable": {"value": True},
                "properties": {"valid_types": {"value": ["Note"]}},
            },
        )
        _add_field(
            db,
            "NoteLinkConnection",
            "entity",
            "entity",
            entity_type_column="entity__type",
            entity_id_column="entity__id",
            official={
                "data_type": {"value": "entity"},
                "editable": {"value": True},
                "properties": {"valid_types": {"value": ["Shot", "Task"]}},
            },
        )

        # Task (with built-in and custom calculated fields)
        _add_field(db, "Task", "id", "number", "id")
        _add_field(db, "Task", "content", "text", "content")
        _add_field(db, "Task", "cached_display_name", "text", "cached_display_name")
        _add_field(
            db,
            "Task",
            "sg_status_list",
            "status_list",
            "sg_status_list",
            official={
                "data_type": {"value": "status_list"},
                "editable": {"value": True},
                "properties": {"valid_values": {"value": ["wtg", "ip", "fin"]}},
            },
        )
        _add_field(db, "Task", "sg_description", "text", "sg_description")
        _add_field(db, "Task", "system_task_type", "system_task_type", "system_task_type")
        _add_field(db, "Task", "duration", "duration", "duration")
        _add_field(db, "Task", "workload_assignee_count", "number", "workload_assignee_count")
        _add_field(db, "Task", "start_date", "date", "start_date")
        _add_field(db, "Task", "due_date", "date", "due_date")
        _add_field(
            db,
            "Task",
            "project",
            "entity",
            entity_type_column="project__type",
            entity_id_column="project__id",
            official={
                "data_type": {"value": "entity"},
                "editable": {"value": True},
                "properties": {"valid_types": {"value": ["Project"]}},
            },
        )
        _add_field(
            db,
            "Task",
            "entity",
            "entity",
            entity_type_column="entity__type",
            entity_id_column="entity__id",
            official={
                "data_type": {"value": "entity"},
                "editable": {"value": True},
                "properties": {"valid_types": {"value": ["Shot"]}},
            },
        )

        calculated_specs = [
            ("workload", "{duration}", "duration"),
            ("workload_per_day", "to_days({workload})/ceiling(to_days({duration}))", "float"),
            ("workload_per_day_per_assignee", "{workload_per_day}/{workload_assignee_count}", "float"),
            ("calc_to_weeks", "TO_WEEKS({duration})", "float"),
            ("calc_to_hours", "TO_HOURS({duration})", "float"),
            ("calc_to_minutes", "TO_MINUTES({duration})", "float"),
            ("calc_to_seconds", "TO_SECONDS({duration})", "float"),
            ("calc_to_duration", "TO_DURATION(5)", "duration"),
            ("calc_dur_div", "{duration} / 480", "duration"),
            ("calc_dur_plus_num_bad", "{duration} + 60", "duration"),
            ("calc_if_logic", 'IF(AND({workload_assignee_count} > 0, NOT(IS_EMPTY({duration}))), "assigned", "open")', "text"),
            ("calc_text_ops", 'CONCAT(UPPER(LEFT({content}, 2)), "-", LOWER(RIGHT({content}, 2)), ":", FIXED(LEN({content}), 0))', "text"),
            ("calc_mid", "MID({content}, 2, 3)", "text"),
            ("calc_fixed_commas", "FIXED(1234.567, 2)", "text"),
            ("calc_date_diff", "{due_date} - {start_date}", "float"),
            ("calc_date_add", "{start_date} + 5", "date"),
            ("calc_networkdays", "NETWORKDAYS({start_date}, {due_date})", "duration"),
            ("calc_mod", "MOD(10, 3)", "number"),
            ("calc_floor", "FLOOR(TO_DAYS({duration}))", "number"),
            ("calc_invalid", "UNKNOWN_FUNC(1)", "float"),
        ]
        for fname, formula, renderer in calculated_specs:
            _add_field(
                db,
                "Task",
                fname,
                "calculated",
                official={
                    "data_type": {"value": "calculated"},
                    "editable": {"value": False},
                    "properties": {
                        "calculated_function": {"value": formula},
                        "renderer": {"value": renderer},
                    },
                },
            )

        # Version
        _add_field(db, "Version", "id", "number", "id")
        _add_field(db, "Version", "code", "text", "code")
        _add_field(db, "Version", "cached_display_name", "text", "cached_display_name")
        _add_field(
            db,
            "Version",
            "project",
            "entity",
            entity_type_column="project__type",
            entity_id_column="project__id",
            official={
                "data_type": {"value": "entity"},
                "editable": {"value": True},
                "properties": {"valid_types": {"value": ["Project"]}},
            },
        )
        _add_field(
            db,
            "Version",
            "sg_task",
            "entity",
            entity_type_column="sg_task__type",
            entity_id_column="sg_task__id",
            official={
                "data_type": {"value": "entity"},
                "editable": {"value": True},
                "properties": {"valid_types": {"value": ["Task"]}},
            },
        )

        # Seed rows
        db.execute(
            "INSERT INTO Project VALUES (1, 'Demo', 'Demo', 0, ?)",
            (json.dumps({"navchains": {"Shot": "Shot.code"}}),),
        )
        db.execute("INSERT INTO HumanUser VALUES (10, 'alice', 'Alice', '', 'Alice', 'Alice', '*******')")
        db.execute("INSERT INTO HumanUser VALUES (11, 'bob', 'Bob', '', 'Bob', 'Bob', NULL)")
        db.execute("INSERT INTO HumanUser VALUES (12, 'retired', 'Retired', '', 'Retired', 'Retired', NULL)")
        db.execute("INSERT INTO _fake_sg_retired_entities VALUES ('HumanUser', 12)")
        db.execute("INSERT INTO ApiUser VALUES (20, 'script', 'script')")

        db.execute(
            "INSERT INTO EventLogEntry VALUES (1, 'ev1', '567b687c-def7-11df-9e1e-00304898dbee', ?)",
            (json.dumps({"entity_id": 100, "attribute_name": "code"}),),
        )
        db.execute("INSERT INTO EventLogEntry VALUES (2, 'ev2', NULL, NULL)")
        db.execute("INSERT INTO EventLogEntry VALUES (3, 'ev3', 'abc-123', 'plain-text-meta')")

        db.execute("INSERT INTO Shot VALUES (100, 'SH010', 'SH010', 'Project', 1, 165)")
        db.execute("INSERT INTO Shot VALUES (101, 'SH020', 'SH020', 'Project', 1, NULL)")

        # Notes for Shot 100: 2 open ('opn', 'ip'), 1 closed ('clsd'), 1 draft ('opn'), 1 retired ('rdy')
        db.execute("INSERT INTO Note VALUES (200, 'Open 1', 'Open 1', 'opn', 'published', 'Project', 1, 'HumanUser', 10)")
        db.execute("INSERT INTO Note VALUES (201, 'In Prog', 'In Prog', 'ip', 'published', 'Project', 1, 'ApiUser', 20)")
        db.execute("INSERT INTO Note VALUES (202, 'Closed', 'Closed', 'clsd', 'published', 'Project', 1, 'HumanUser', 12)")
        db.execute("INSERT INTO Note VALUES (203, 'Draft', 'Draft', 'opn', 'draft', 'Project', 1, 'HumanUser', 10)")
        db.execute("INSERT INTO Note VALUES (204, 'Retired', 'Retired', 'rdy', 'published', 'Project', 1, 'HumanUser', 10)")
        db.execute("INSERT INTO _fake_sg_retired_entities VALUES ('Note', 204)")
        for idx, note_id in enumerate([200, 201, 202, 203, 204], start=1):
            db.execute("INSERT INTO NoteLinkConnection VALUES (?, 'Note', ?, 'Shot', 100)", (idx, note_id))

        # Tasks
        db.execute(
            "INSERT INTO Task VALUES (300, 'Model', 'Model', 'ip', NULL, 'standard', 4200, 0, '2016-01-06', '2016-01-18', 'Project', 1, 'Shot', 100)"
        )
        db.execute(
            "INSERT INTO Task VALUES (301, 'Anim', 'Anim', 'ip', 'desc', 'review', 2400, 1, '2016-01-03', '2016-01-07', 'Project', 1, 'Shot', 100)"
        )
        db.execute(
            "INSERT INTO Task VALUES (302, 'Zero', 'Zero', 'wtg', NULL, NULL, 0, 1, NULL, NULL, 'Project', 1, 'Shot', 100)"
        )
        db.execute(
            "INSERT INTO Task VALUES (303, 'Empty', 'Empty', 'wtg', NULL, NULL, NULL, 0, NULL, NULL, 'Project', 1, NULL, NULL)"
        )
        db.execute("INSERT INTO TaskAssignment VALUES (1, 'Task', 301, 'HumanUser', 10)")
        db.execute("INSERT INTO TaskAssignment VALUES (2, 'Task', 302, 'HumanUser', 10)")

        # Versions
        db.execute("INSERT INTO Version VALUES (400, 'v001', 'v001', 'Project', 1, 'Task', 300)")
        db.execute("INSERT INTO Version VALUES (401, 'v002', 'v002', 'Project', 1, 'Task', 301)")
        db.execute("INSERT INTO Version VALUES (402, 'v003', 'v003', 'Project', 1, NULL, NULL)")


@pytest.fixture
def sg_client(tmp_path):
    """Start a fresh fake-sg server on a synthetic database for each test."""
    from fake_sg import start_server

    db_path = tmp_path / "reading.sqlite"
    _create_database(db_path)
    port = start_server(str(db_path)).port
    return Shotgun(f"http://127.0.0.1:{port}", login="alice", password="pw")


def test_password_fields_always_masked(sg_client):
    """Verify password fields return seven asterisks directly and on active dotted targets."""
    users = sg_client.find("HumanUser", [], ["login", "password_proxy"])
    assert users == [
        {"type": "HumanUser", "id": 10, "login": "alice", "password_proxy": "*******"},
        {"type": "HumanUser", "id": 11, "login": "bob", "password_proxy": "*******"},
    ]
    created = sg_client.create("HumanUser", {"login": "newuser", "name": "New"}, ["password_proxy"])
    assert created["password_proxy"] == "*******"

    retired = sg_client.find("HumanUser", [], ["password_proxy"], retired_only=True)
    assert retired == [{"type": "HumanUser", "id": 12, "password_proxy": "*******"}]

    notes = sg_client.find("Note", [], ["created_by.HumanUser.password_proxy"])
    assert notes == [
        {"type": "Note", "id": 200, "created_by.HumanUser.password_proxy": "*******"},
        {"type": "Note", "id": 201, "created_by.HumanUser.password_proxy": None},
        {"type": "Note", "id": 202, "created_by.HumanUser.password_proxy": None},
    ]


def test_uuid_serializable_footage_and_system_task_type(sg_client):
    """Verify uuid, serializable, footage, and system_task_type fields return stored values."""
    events = sg_client.find("EventLogEntry", [], ["session_uuid", "meta"])
    assert events == [
        {
            "type": "EventLogEntry",
            "id": 1,
            "session_uuid": "567b687c-def7-11df-9e1e-00304898dbee",
            "meta": {"entity_id": 100, "attribute_name": "code"},
        },
        {"type": "EventLogEntry", "id": 2, "session_uuid": None, "meta": None},
        {"type": "EventLogEntry", "id": 3, "session_uuid": "abc-123", "meta": "plain-text-meta"},
    ]

    shots = sg_client.find("Shot", [], ["sg_footage", "project.Project.tracking_settings"])
    assert shots == [
        {
            "type": "Shot",
            "id": 100,
            "sg_footage": "10-05",
            "project.Project.tracking_settings": {"navchains": {"Shot": "Shot.code"}},
        },
        {
            "type": "Shot",
            "id": 101,
            "sg_footage": None,
            "project.Project.tracking_settings": {"navchains": {"Shot": "Shot.code"}},
        },
    ]

    tasks = sg_client.find(
        "Task",
        [["id", "in", [300, 301, 303]]],
        ["system_task_type", "entity.Shot.sg_footage"],
    )
    assert tasks == [
        {"type": "Task", "id": 300, "system_task_type": "standard", "entity.Shot.sg_footage": "10-05"},
        {"type": "Task", "id": 301, "system_task_type": "review", "entity.Shot.sg_footage": "10-05"},
        {"type": "Task", "id": 303, "system_task_type": None, "entity.Shot.sg_footage": None},
    ]


def test_pivot_columns_return_none_without_storage(sg_client):
    """Verify pivot_column fields return None directly and across dotted paths."""
    shots = sg_client.find("Shot", [], ["step_0"])
    assert shots == [
        {"type": "Shot", "id": 100, "step_0": None},
        {"type": "Shot", "id": 101, "step_0": None},
    ]
    tasks = sg_client.find("Task", [["id", "in", [300, 303]]], ["entity.Shot.step_0"])
    assert tasks == [
        {"type": "Task", "id": 300, "entity.Shot.step_0": None},
        {"type": "Task", "id": 303, "entity.Shot.step_0": None},
    ]


def test_summary_fields_recompute_dynamically(sg_client):
    """Verify summary fields compute live aggregates and reflect mutations immediately."""
    shots = sg_client.find(
        "Shot",
        [],
        [
            "open_notes_count",
            "task_duration_sum",
            "task_duration_avg",
            "task_duration_min",
            "task_duration_max",
            "task_duration_count",
        ],
    )
    assert shots == [
        {
            "type": "Shot",
            "id": 100,
            "open_notes_count": 2,
            "task_duration_sum": 6600,
            "task_duration_avg": 2200.0,
            "task_duration_min": 0,
            "task_duration_max": 4200,
            "task_duration_count": 3,
        },
        {
            "type": "Shot",
            "id": 101,
            "open_notes_count": 0,
            "task_duration_sum": None,
            "task_duration_avg": None,
            "task_duration_min": None,
            "task_duration_max": None,
            "task_duration_count": 0,
        },
    ]

    # Creating, updating, deleting, and reviving a Note immediately updates open_notes_count.
    note = sg_client.create(
        "Note",
        {
            "project": {"type": "Project", "id": 1},
            "note_links": [{"type": "Shot", "id": 100}],
            "sg_status_list": "rdy",
            "subject": "Live note",
        },
    )
    assert sg_client.find_one("Shot", [["id", "is", 100]], ["open_notes_count"])["open_notes_count"] == 3

    sg_client.update("Note", note["id"], {"sg_status_list": "clsd"})
    assert sg_client.find_one("Shot", [["id", "is", 100]], ["open_notes_count"])["open_notes_count"] == 2

    sg_client.update("Note", note["id"], {"sg_status_list": "opn"})
    assert sg_client.find_one("Shot", [["id", "is", 100]], ["open_notes_count"])["open_notes_count"] == 3

    sg_client.delete("Note", note["id"])
    assert sg_client.find_one("Shot", [["id", "is", 100]], ["open_notes_count"])["open_notes_count"] == 2

    sg_client.revive("Note", note["id"])
    assert sg_client.find_one("Shot", [["id", "is", 100]], ["open_notes_count"])["open_notes_count"] == 3

    # Dotted summary read and ignored ordering match Shotgun.
    tasks = sg_client.find("Task", [["id", "in", [300, 303]]], ["entity.Shot.open_notes_count"])
    assert tasks == [
        {"type": "Task", "id": 300, "entity.Shot.open_notes_count": 3},
        {"type": "Task", "id": 303, "entity.Shot.open_notes_count": None},
    ]
    ordered = sg_client.find(
        "Shot",
        [],
        ["open_notes_count"],
        order=[{"field_name": "open_notes_count", "direction": "asc"}],
    )
    assert [row["id"] for row in ordered] == [100, 101]


def test_calculated_fields_and_formulas(sg_client):
    """Verify built-in and custom calculated fields compute dynamically with Shotgun semantics."""
    tasks = sg_client.find(
        "Task",
        [],
        ["workload", "workload_per_day", "workload_per_day_per_assignee"],
    )
    assert tasks == [
        {"type": "Task", "id": 300, "workload": 4200, "workload_per_day": 0.972222, "workload_per_day_per_assignee": None},
        {"type": "Task", "id": 301, "workload": 2400, "workload_per_day": 1.0, "workload_per_day_per_assignee": 1.0},
        {"type": "Task", "id": 302, "workload": 0, "workload_per_day": None, "workload_per_day_per_assignee": None},
        {"type": "Task", "id": 303, "workload": None, "workload_per_day": None, "workload_per_day_per_assignee": None},
    ]

    # Updating duration immediately recalculates dependent calculated fields.
    sg_client.update("Task", 301, {"duration": 3600})
    updated = sg_client.find_one(
        "Task",
        [["id", "is", 301]],
        ["workload", "workload_per_day", "workload_per_day_per_assignee"],
    )
    assert updated["workload"] == 3600
    assert updated["workload_per_day"] == 0.9375
    assert updated["workload_per_day_per_assignee"] == 0.9375

    # Verify custom formula functions, type checking, and null handling.
    row = sg_client.find_one(
        "Task",
        [["id", "is", 300]],
        [
            "calc_to_weeks",
            "calc_to_hours",
            "calc_to_minutes",
            "calc_to_seconds",
            "calc_to_duration",
            "calc_dur_div",
            "calc_dur_plus_num_bad",
            "calc_if_logic",
            "calc_text_ops",
            "calc_mid",
            "calc_fixed_commas",
            "calc_date_diff",
            "calc_date_add",
            "calc_networkdays",
            "calc_mod",
            "calc_floor",
            "calc_invalid",
        ],
    )
    assert row["calc_to_weeks"] == 1.75
    assert row["calc_to_hours"] == 70.0
    assert row["calc_to_minutes"] == 4200.0
    assert row["calc_to_seconds"] == 252000.0
    assert row["calc_to_duration"] == 2400
    assert row["calc_dur_div"] == 8
    assert row["calc_dur_plus_num_bad"] is None
    assert row["calc_if_logic"] == "open"
    assert row["calc_text_ops"] == "MO-el:5"
    assert row["calc_mid"] == "ode"
    assert row["calc_fixed_commas"] == "1,234.57"
    assert row["calc_date_diff"] == 12.0
    assert row["calc_date_add"] == "2016-01-11"
    assert row["calc_networkdays"] == 4320
    assert row["calc_mod"] == 1.0
    assert row["calc_floor"] == 8.0
    assert row["calc_invalid"] is None

    # Task 301 has an assignee and non-empty duration, and 4 working days between 2016-01-03 and 2016-01-07.
    row301 = sg_client.find_one("Task", [["id", "is", 301]], ["calc_if_logic", "calc_networkdays"])
    assert row301["calc_if_logic"] == "assigned"
    assert row301["calc_networkdays"] == 1920

    # Dotted calculated reads and ordering by calculated fields.
    versions = sg_client.find("Version", [], ["sg_task.Task.workload", "sg_task.Task.workload_per_day"])
    assert versions == [
        {"type": "Version", "id": 400, "sg_task.Task.workload": 4200, "sg_task.Task.workload_per_day": 0.972222},
        {"type": "Version", "id": 401, "sg_task.Task.workload": 3600, "sg_task.Task.workload_per_day": 0.9375},
        {"type": "Version", "id": 402, "sg_task.Task.workload": None, "sg_task.Task.workload_per_day": None},
    ]

    asc = sg_client.find("Task", [], ["workload"], order=[{"field_name": "workload", "direction": "asc"}])
    assert [(r["id"], r["workload"]) for r in asc] == [(302, 0), (301, 3600), (300, 4200), (303, None)]

    desc = sg_client.find("Task", [], ["workload"], order=[{"field_name": "workload", "direction": "desc"}])
    assert [(r["id"], r["workload"]) for r in desc] == [(300, 4200), (301, 3600), (302, 0), (303, None)]

    # Combine calculated sorting with dotted single-entity sort paths (nulls last in both directions).
    proj = {"type": "Project", "id": 1}
    sh_b = sg_client.create("Shot", {"project": proj, "code": "calc_dot_B"})
    sh_a = sg_client.create("Shot", {"project": proj, "code": "calc_dot_A"})
    t_b1 = sg_client.create("Task", {"project": proj, "content": "t_b1", "entity": sh_b, "duration": 480})
    t_a1 = sg_client.create("Task", {"project": proj, "content": "t_a1", "entity": sh_a, "duration": 480})
    t_n1 = sg_client.create("Task", {"project": proj, "content": "t_n1", "duration": 480})
    t_b2 = sg_client.create("Task", {"project": proj, "content": "t_b2", "entity": sh_b, "duration": 960})
    t_a2 = sg_client.create("Task", {"project": proj, "content": "t_a2", "entity": sh_a, "duration": 960})
    t_bn = sg_client.create("Task", {"project": proj, "content": "t_bn", "entity": sh_b})
    t_an = sg_client.create("Task", {"project": proj, "content": "t_an", "entity": sh_a})
    tids = [t["id"] for t in (t_b1, t_a1, t_n1, t_b2, t_a2, t_bn, t_an)]
    try:
        rows = sg_client.find(
            "Task",
            [["id", "in", tids]],
            ["content"],
            order=[
                {"field_name": "workload", "direction": "asc"},
                {"field_name": "entity.Shot.code", "direction": "asc"},
            ],
        )
        assert [r["content"] for r in rows] == ["t_a1", "t_b1", "t_n1", "t_a2", "t_b2", "t_an", "t_bn"]

        rows = sg_client.find(
            "Task",
            [["id", "in", tids]],
            ["content"],
            order=[
                {"field_name": "workload", "direction": "asc"},
                {"field_name": "entity.Shot.code", "direction": "desc"},
            ],
        )
        assert [r["content"] for r in rows] == ["t_b1", "t_a1", "t_n1", "t_b2", "t_a2", "t_bn", "t_an"]

        rows = sg_client.find(
            "Task",
            [["id", "in", tids]],
            ["content"],
            order=[
                {"field_name": "workload", "direction": "desc"},
                {"field_name": "entity.Shot.code", "direction": "desc"},
            ],
        )
        assert [r["content"] for r in rows] == ["t_b2", "t_a2", "t_b1", "t_a1", "t_n1", "t_bn", "t_an"]

        rows = sg_client.find(
            "Task",
            [["id", "in", tids]],
            ["content"],
            order=[
                {"field_name": "entity.Shot.code", "direction": "desc"},
                {"field_name": "workload", "direction": "desc"},
            ],
        )
        assert [r["content"] for r in rows] == ["t_b2", "t_b1", "t_bn", "t_a2", "t_a1", "t_an", "t_n1"]
    finally:
        for tid in tids:
            sg_client.delete("Task", tid)
        sg_client.delete("Shot", sh_b["id"])
        sg_client.delete("Shot", sh_a["id"])


def test_uuid_filters_match_shotgun(sg_client):
    """Filter uuid fields with is, is_not, in, and not_in, matching Shotgun faults and NULL handling."""
    from shotgun_api3 import Fault

    target = "567b687c-def7-11df-9e1e-00304898dbee"
    other = "11111111-2222-3333-4444-555555555555"

    # Exact, uppercase, no-dash, and braced UUIDs all normalize and match row 1.
    for variant in (target, target.upper(), target.replace("-", ""), f"{{{target}}}"):
        rows = sg_client.find("EventLogEntry", [["session_uuid", "is", variant]], ["id"])
        assert [r["id"] for r in rows] == [1]

    # Empty string on is/is_not checks NULL vs non-NULL.
    assert [r["id"] for r in sg_client.find("EventLogEntry", [["session_uuid", "is", ""]], ["id"])] == [2]
    assert [r["id"] for r in sg_client.find("EventLogEntry", [["session_uuid", "is_not", ""]], ["id"])] == [1, 3]

    # is_not and not_in include NULL rows.
    assert [r["id"] for r in sg_client.find("EventLogEntry", [["session_uuid", "is_not", target.upper()]], ["id"])] == [2, 3]
    assert [r["id"] for r in sg_client.find("EventLogEntry", [["session_uuid", "in", [target.upper(), other]]], ["id"])] == [1]
    assert [r["id"] for r in sg_client.find("EventLogEntry", [["session_uuid", "not_in", [target]]], ["id"])] == [2, 3]

    # Reject None and non-string values with Shotgun's expected [String] fault.
    for rel, val in (("is", None), ("is_not", None), ("in", [None]), ("not_in", [target, None])):
        with pytest.raises(Fault) as err:
            sg_client.find("EventLogEntry", [["session_uuid", rel, val]], ["id"])
        assert str(err.value) == "API read() EventLogEntry.session_uuid expected [String] data type(s) but got NilClass:\nnil"

    with pytest.raises(Fault) as err:
        sg_client.find("EventLogEntry", [["session_uuid", "is", 123]], ["id"])
    assert str(err.value) == "API read() EventLogEntry.session_uuid expected [String] data type(s) but got Integer:\n123"

    # Reject invalid UUID syntax (including empty string in in/not_in and padded whitespace).
    for rel, val, bad in (
        ("is", "not-a-uuid", "not-a-uuid"),
        ("is_not", f" {target} ", f" {target} "),
        ("in", [""], ""),
        ("not_in", [target, ""], ""),
    ):
        with pytest.raises(Fault) as err:
            sg_client.find("EventLogEntry", [["session_uuid", rel, val]], ["id"])
        assert str(err.value) == (
            f'API read() CRUD ERROR #10: Please check your filters for possible invalid value, '
            f'invalid input syntax for type uuid: "{bad}". -- Read failed for entity type [EventLogEntry]'
        )

    # Reject unsupported relations with Shotgun's valid relations list.
    with pytest.raises(Fault) as err:
        sg_client.find("EventLogEntry", [["session_uuid", "contains", target]], ["id"])
    assert "EventLogEntry.session_uuid's 'uuid' data type doesn't support 'contains' 'relation':" in str(err.value)
    assert 'Valid relations:\n["is", "is_not", "in", "not_in"]' in str(err.value)

    # Raw RPC empty/multi-element array validation.
    def raw_read(cond):
        return sg_client._call_rpc("read", {
            "type": "EventLogEntry",
            "return_fields": ["id"],
            "return_only": "active",
            "filters": {"logical_operator": "and", "conditions": [cond]},
            "paging": {"entities_per_page": 20, "current_page": 1},
        })

    for rel in ("in", "not_in"):
        with pytest.raises(Fault) as err:
            raw_read({"path": "session_uuid", "relation": rel, "values": []})
        assert str(err.value) == f"API read() '{rel}' 'relation' expects at least a 1-element array:\n[]"

    for rel in ("is", "is_not"):
        with pytest.raises(Fault) as err:
            raw_read({"path": "session_uuid", "relation": rel, "values": [target, other]})
        assert f"API read() '{rel}' 'relation' expects a 1-element array:" in str(err.value)
