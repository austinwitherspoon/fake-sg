"""Shared fixtures for the integration tests.

``snapshot`` and ``rest_snapshot`` load the tracked synthetic reference snapshots. ``client`` starts
a module-scoped server on a small synthetic site whose rows the captured
queries and mutations expect; modules that need a different site define their
own ``client`` fixture, which overrides this one. ``permission_clients`` copies
that site and adds synthetic human and script callers with editable roles.
"""

import json
import pickle
import sqlite3
from pathlib import Path

import pytest
from shotgun_api3 import Shotgun

from permission_catalog import write_permission_catalog
from synthetic_site import GENERATED_CODE_LABELS


@pytest.fixture(scope="module")
def snapshot():
    """Load the tracked, trusted synthetic query snapshot."""
    path = Path(__file__).parent / "test_data" / "shotgun_queries.pkl"
    with path.open("rb") as stream:
        return pickle.load(stream)


@pytest.fixture(scope="module")
def rest_snapshot():
    """Load the tracked, trusted synthetic REST reference snapshot."""
    path = Path(__file__).parent / "test_data" / "shotgun_rest_queries.pkl"
    with path.open("rb") as stream:
        return pickle.load(stream)


@pytest.fixture(scope="module")
def client(snapshot, tmp_path_factory):
    """Start a server with the synthetic asset rows used by the captured queries."""
    from fake_sg import start_server

    path = tmp_path_factory.mktemp("find") / "data.sqlite"
    with sqlite3.connect(path) as database:
        database.executescript("""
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
            INSERT INTO _fake_sg_site_preferences VALUES ('hours_per_day', 8), ('workday_rules_complete', 1);
            CREATE TABLE _fake_sg_global_workday_rules (
                day_of_week INTEGER NOT NULL, working INTEGER NOT NULL,
                start_date TEXT, end_date TEXT, precedence INTEGER NOT NULL,
                description TEXT
            );
            INSERT INTO _fake_sg_global_workday_rules VALUES
                (0, 0, NULL, NULL, 0, NULL), (1, 1, NULL, NULL, 0, NULL),
                (2, 1, NULL, NULL, 0, NULL), (3, 1, NULL, NULL, 0, NULL),
                (4, 1, NULL, NULL, 0, NULL), (5, 1, NULL, NULL, 0, NULL),
                (6, 0, NULL, NULL, 0, NULL);
            CREATE TABLE Asset (
                id INTEGER PRIMARY KEY, code TEXT, sg_fake_sg_checkbox INTEGER,
                sg_fake_sg_number INTEGER,
                sg_fake_sg_text TEXT,
                sg_fake_sg_float REAL,
                sg_fake_sg_currency REAL,
                sg_fake_sg_duration INTEGER,
                sg_fake_sg_percent REAL,
                sg_fake_sg_timecode INTEGER,
                sg_fake_sg_list TEXT,
                sg_status_list TEXT,
                image TEXT,
                sg_fake_sg_date TEXT,
                sg_fake_sg_date_time TEXT,
                project__type TEXT, project__id INTEGER
            );
            CREATE TABLE Shot (
                id INTEGER PRIMARY KEY, code TEXT, cached_display_name TEXT,
                project__type TEXT, project__id INTEGER
            );
            CREATE TABLE AssetShotConnection (
                id INTEGER PRIMARY KEY, asset__type TEXT, asset__id INTEGER,
                shot__type TEXT, shot__id INTEGER
            );
            CREATE TABLE AssetSiblingConnection (
                id INTEGER PRIMARY KEY, source__type TEXT, source__id INTEGER,
                target__type TEXT, target__id INTEGER
            );
            CREATE TABLE Project (id INTEGER PRIMARY KEY, code TEXT, cached_display_name TEXT, archived INTEGER);
            CREATE TABLE Department (id INTEGER PRIMARY KEY, color TEXT, name TEXT, code TEXT, cached_display_name TEXT);
            CREATE TABLE Step (id INTEGER PRIMARY KEY, color TEXT);
            CREATE TABLE ActionMenuItem (id INTEGER PRIMARY KEY, title TEXT, entity_type TEXT);
            CREATE TABLE SavedFilter (id INTEGER PRIMARY KEY, code TEXT, entity_type TEXT, filters TEXT);
            INSERT INTO Department (id, color) VALUES (1, NULL);
            INSERT INTO Step VALUES (1, NULL);
            CREATE TABLE Task (
                id INTEGER PRIMARY KEY, content TEXT, entity__type TEXT, entity__id INTEGER,
                project__type TEXT, project__id INTEGER,
                milestone INTEGER, start_date TEXT, due_date TEXT, duration INTEGER,
                splits TEXT, split_durations TEXT, cached_display_name TEXT
            );
            CREATE TABLE TaskAssigneeConnection (
                id INTEGER PRIMARY KEY, source__type TEXT, source__id INTEGER,
                target__type TEXT, target__id INTEGER
            );
            CREATE TABLE AttachmentLinkConnection (
                id INTEGER PRIMARY KEY, source__type TEXT, source__id INTEGER,
                target__type TEXT, target__id INTEGER
            );
            CREATE TABLE Version (
                id INTEGER PRIMARY KEY, code TEXT, entity__type TEXT, entity__id INTEGER,
                project__type TEXT, project__id INTEGER, cached_display_name TEXT
            );
            CREATE TABLE Note (
                id INTEGER PRIMARY KEY, subject TEXT, project__type TEXT, project__id INTEGER,
                cached_display_name TEXT
            );
            CREATE TABLE Reply (
                id INTEGER PRIMARY KEY, content TEXT, entity__type TEXT, entity__id INTEGER
            );
            CREATE TABLE NoteLink (
                id INTEGER PRIMARY KEY, source__type TEXT, source__id INTEGER,
                target__type TEXT, target__id INTEGER
            );
            CREATE TABLE GroupEntity (id INTEGER PRIMARY KEY, code TEXT, cached_display_name TEXT);
            ALTER TABLE GroupEntity RENAME TO "Group";
            CREATE TABLE TaskTemplate (id INTEGER PRIMARY KEY, code TEXT, description TEXT, cached_display_name TEXT);
            CREATE TABLE HumanUser (
                id INTEGER PRIMARY KEY, cached_display_name TEXT,
                name TEXT, firstname TEXT, lastname TEXT, updated_at TEXT
            );
            CREATE TABLE NoteAddressing (
                id INTEGER PRIMARY KEY, source__type TEXT, source__id INTEGER,
                target__type TEXT, target__id INTEGER
            );
            CREATE TABLE Tag (id INTEGER PRIMARY KEY, cached_display_name TEXT, name TEXT);
            CREATE TABLE Tagging (
                id INTEGER PRIMARY KEY, source__type TEXT, source__id INTEGER,
                target__type TEXT, target__id INTEGER
            );
            INSERT INTO _fake_sg_entities (name, official_schema) VALUES ('Asset', '{}');
            INSERT INTO _fake_sg_entities (name, official_schema)
                VALUES ('Shot', '{}'), ('Task', '{}'), ('Version', '{}');
            INSERT INTO _fake_sg_entities (name, official_schema) VALUES ('AssetShotConnection', '{}');
            INSERT INTO _fake_sg_entities (name, official_schema) VALUES ('AssetSiblingConnection', NULL);
            INSERT INTO _fake_sg_entities (name, official_schema) VALUES ('TaskAssigneeConnection', NULL);
            INSERT INTO _fake_sg_entities (name, official_schema) VALUES ('AttachmentLinkConnection', NULL);
            INSERT INTO _fake_sg_entities (name, official_schema) VALUES ('Project', '{}');
            INSERT INTO _fake_sg_entities (name, official_schema) VALUES ('Department', '{}'), ('Step', '{}');
            INSERT INTO _fake_sg_entities (name, official_schema) VALUES ('ActionMenuItem', '{}');
            INSERT INTO _fake_sg_entities (name, official_schema) VALUES ('SavedFilter', '{}');
            INSERT INTO _fake_sg_entities (name, official_schema)
                VALUES ('Note', '{}'), ('NoteLink', NULL);
            INSERT INTO _fake_sg_entities (name, official_schema) VALUES ('Reply', '{}');
            INSERT INTO _fake_sg_entities (name, official_schema)
                VALUES ('Group', '{}'), ('TaskTemplate', '{}'), ('HumanUser', '{}'), ('NoteAddressing', NULL);
            INSERT INTO _fake_sg_entities (name, official_schema)
                VALUES ('Tag', '{}'), ('Tagging', NULL);
            INSERT INTO _fake_sg_display_columns
                (entity_type, name, data_type, value_column, entity_type_column, entity_id_column)
                VALUES ('Asset', 'id', 'number', 'id', NULL, NULL),
                       ('Asset', 'code', 'text', 'code', NULL, NULL),
                       ('Asset', 'sg_fake_sg_checkbox', 'checkbox', 'sg_fake_sg_checkbox', NULL, NULL),
                       ('Asset', 'sg_fake_sg_number', 'number', 'sg_fake_sg_number', NULL, NULL),
                       ('Asset', 'sg_fake_sg_text', 'text', 'sg_fake_sg_text', NULL, NULL),
                       ('Asset', 'sg_fake_sg_float', 'float', 'sg_fake_sg_float', NULL, NULL),
                       ('Asset', 'sg_fake_sg_currency', 'currency', 'sg_fake_sg_currency', NULL, NULL),
                       ('Asset', 'sg_fake_sg_duration', 'duration', 'sg_fake_sg_duration', NULL, NULL),
                       ('Asset', 'sg_fake_sg_percent', 'percent', 'sg_fake_sg_percent', NULL, NULL),
                       ('Asset', 'sg_fake_sg_timecode', 'timecode', 'sg_fake_sg_timecode', NULL, NULL),
                       ('Asset', 'sg_fake_sg_list', 'list', 'sg_fake_sg_list', NULL, NULL),
                       ('Asset', 'sg_status_list', 'status_list', 'sg_status_list', NULL, NULL),
                       ('Asset', 'image', 'image', 'image', NULL, NULL),
                       ('Asset', 'sg_fake_sg_date', 'date', 'sg_fake_sg_date', NULL, NULL),
                       ('Asset', 'sg_fake_sg_date_time', 'date_time', 'sg_fake_sg_date_time', NULL, NULL),
                       ('Asset', 'sg_fake_sg_entity', 'entity', NULL, 'sg_fake_sg_entity__type', 'sg_fake_sg_entity__id'),
                       ('Asset', 'project', 'entity', NULL, 'project__type', 'project__id');
            INSERT INTO _fake_sg_display_columns
                (entity_type, name, data_type, value_column, entity_type_column, entity_id_column)
                VALUES ('Shot', 'id', 'number', 'id', NULL, NULL),
                       ('Shot', 'code', 'text', 'code', NULL, NULL),
                       ('Shot', 'cached_display_name', 'text', 'cached_display_name', NULL, NULL),
                       ('Shot', 'project', 'entity', NULL, 'project__type', 'project__id'),
                       ('AssetShotConnection', 'asset', 'entity', NULL, 'asset__type', 'asset__id'),
                       ('AssetShotConnection', 'shot', 'entity', NULL, 'shot__type', 'shot__id'),
                       ('AssetSiblingConnection', 'source', 'entity', NULL, 'source__type', 'source__id'),
                       ('AssetSiblingConnection', 'target', 'entity', NULL, 'target__type', 'target__id'),
                       ('Project', 'code', 'text', 'code', NULL, NULL),
                       ('Project', 'cached_display_name', 'text', 'cached_display_name', NULL, NULL),
                       ('Project', 'archived', 'checkbox', 'archived', NULL, NULL),
                       ('Task', 'id', 'number', 'id', NULL, NULL),
                       ('Task', 'content', 'text', 'content', NULL, NULL),
                       ('Task', 'cached_display_name', 'text', 'cached_display_name', NULL, NULL),
                       ('Task', 'entity', 'entity', NULL, 'entity__type', 'entity__id'),
                       ('Task', 'project', 'entity', NULL, 'project__type', 'project__id'),
                       ('Task', 'milestone', 'checkbox', 'milestone', NULL, NULL),
                       ('Task', 'start_date', 'date', 'start_date', NULL, NULL),
                       ('Task', 'due_date', 'date', 'due_date', NULL, NULL),
                       ('Task', 'duration', 'duration', 'duration', NULL, NULL),
                       ('Task', 'splits', 'serializable', 'splits', NULL, NULL),
                       ('Task', 'split_durations', 'serializable', 'split_durations', NULL, NULL),
                       ('Version', 'code', 'text', 'code', NULL, NULL),
                       ('Version', 'cached_display_name', 'text', 'cached_display_name', NULL, NULL),
                       ('Version', 'entity', 'entity', NULL, 'entity__type', 'entity__id'),
                       ('Version', 'project', 'entity', NULL, 'project__type', 'project__id');
            INSERT INTO _fake_sg_display_columns
                (entity_type, name, data_type, official_schema, inferred_schema)
                VALUES ('Asset', 'shots', 'multi_entity', '{"properties":{"valid_types":{"value":["Shot"]}}}',
                    '{"through_join_entity_type":"AssetShotConnection","fake_sg_source_field":"asset","fake_sg_target_field":"shot"}'),
                       ('Shot', 'assets', 'multi_entity', '{"properties":{"valid_types":{"value":["Asset"]}}}',
                    '{"through_join_entity_type":"AssetShotConnection","fake_sg_source_field":"shot","fake_sg_target_field":"asset"}'),
                       ('Task', 'task_assignees', 'multi_entity', '{"properties":{"valid_types":{"value":["HumanUser"]}}}',
                    '{"through_join_entity_type":"TaskAssigneeConnection","fake_sg_source_field":"source","fake_sg_target_field":"target"}');
            INSERT INTO _fake_sg_display_columns
                (entity_type, name, data_type, entity_type_column, entity_id_column)
                VALUES ('TaskAssigneeConnection', 'source', 'entity', 'source__type', 'source__id'),
                       ('TaskAssigneeConnection', 'target', 'entity', 'target__type', 'target__id');
            INSERT INTO _fake_sg_display_columns
                (entity_type, name, data_type, entity_type_column, entity_id_column)
                VALUES ('AttachmentLinkConnection', 'source', 'entity', 'source__type', 'source__id'),
                       ('AttachmentLinkConnection', 'target', 'entity', 'target__type', 'target__id');
            INSERT INTO _fake_sg_display_columns
                (entity_type, name, data_type, official_schema, javascript_schema, inferred_schema)
                VALUES ('Asset', 'siblings', 'multi_entity',
                    '{"properties":{"valid_types":{"value":["Asset"]}}}',
                    '{"inverse_association":"Asset.siblings"}',
                    '{"through_join_entity_type":"AssetSiblingConnection","fake_sg_source_field":"source","fake_sg_target_field":"target"}');
            INSERT INTO _fake_sg_display_columns
                (entity_type, name, data_type, official_schema, javascript_schema)
                VALUES ('Asset', 'sg_assets', 'multi_entity',
                    '{"properties":{"valid_types":{"value":["Asset"]}}}',
                    '{"reverse_of":{"entity_type_name":"Asset","name":"sg_fake_sg_entity"}}'),
                       ('Shot', 'sg_assets', 'multi_entity',
                    '{"properties":{"valid_types":{"value":["Asset"]}}}',
                    '{"reverse_of":{"entity_type_name":"Asset","name":"sg_fake_sg_entity"}}');
            UPDATE _fake_sg_display_columns
                SET official_schema = '{"editable":{"value":false}}',
                    javascript_schema = '{"create_only":true}'
                WHERE entity_type = 'AssetShotConnection' AND name IN ('asset', 'shot');
            UPDATE _fake_sg_display_columns
                SET official_schema = '{"properties":{"valid_types":{"value":["Asset","Shot"]}}}'
                WHERE entity_type = 'Asset' AND name = 'sg_fake_sg_entity';
            INSERT INTO _fake_sg_display_columns
                (entity_type, name, data_type, value_column, entity_type_column, entity_id_column)
                VALUES ('Note', 'id', 'number', 'id', NULL, NULL),
                       ('Note', 'subject', 'text', 'subject', NULL, NULL),
                       ('Note', 'cached_display_name', 'text', 'cached_display_name', NULL, NULL),
                       ('Note', 'project', 'entity', NULL, 'project__type', 'project__id'),
                       ('Note', 'note_links', 'multi_entity', NULL, NULL, NULL),
                       ('NoteLink', 'source', 'entity', NULL, 'source__type', 'source__id'),
                       ('NoteLink', 'target', 'entity', NULL, 'target__type', 'target__id'),
                       ('Reply', 'content', 'text', 'content', NULL, NULL),
                       ('Reply', 'entity', 'entity', NULL, 'entity__type', 'entity__id');
            INSERT INTO _fake_sg_display_columns
                (entity_type, name, data_type, value_column, entity_type_column, entity_id_column)
                VALUES ('Group', 'code', 'text', 'code', NULL, NULL),
                       ('Group', 'cached_display_name', 'text', 'cached_display_name', NULL, NULL),
                       ('TaskTemplate', 'code', 'text', 'code', NULL, NULL),
                       ('TaskTemplate', 'description', 'text', 'description', NULL, NULL),
                       ('TaskTemplate', 'cached_display_name', 'text', 'cached_display_name', NULL, NULL),
                       ('HumanUser', 'cached_display_name', 'text', 'cached_display_name', NULL, NULL),
                       ('HumanUser', 'name', 'text', 'name', NULL, NULL),
                       ('HumanUser', 'firstname', 'text', 'firstname', NULL, NULL),
                       ('HumanUser', 'lastname', 'text', 'lastname', NULL, NULL),
                       ('HumanUser', 'updated_at', 'date_time', 'updated_at', NULL, NULL),
                       ('Note', 'addressings_to', 'multi_entity', NULL, NULL, NULL),
                       ('NoteAddressing', 'source', 'entity', NULL, 'source__type', 'source__id'),
                       ('NoteAddressing', 'target', 'entity', NULL, 'target__type', 'target__id');
            INSERT INTO _fake_sg_display_columns
                (entity_type, name, data_type, value_column, entity_type_column, entity_id_column)
                VALUES ('Tag', 'cached_display_name', 'text', 'cached_display_name', NULL, NULL),
                       ('Tag', 'name', 'text', 'name', NULL, NULL),
                       ('Asset', 'tags', 'multi_entity', NULL, NULL, NULL),
                       ('Tagging', 'source', 'entity', NULL, 'source__type', 'source__id'),
                       ('Tagging', 'target', 'entity', NULL, 'target__type', 'target__id');
            UPDATE _fake_sg_display_columns
                SET official_schema = '{"properties":{"valid_types":{"value":["Asset","Shot","Version","Sequence","Department","Booking","Contract"]}}}',
                    inferred_schema = '{"through_join_entity_type":"NoteLink",
                        "fake_sg_source_field":"source","fake_sg_target_field":"target"}'
                WHERE entity_type = 'Note' AND name = 'note_links';
            INSERT INTO _fake_sg_display_columns
                (entity_type, name, data_type, official_schema, inferred_schema)
                VALUES ('Asset', 'notes', 'multi_entity',
                    '{"properties":{"valid_types":{"value":["Note"]}}}',
                    '{"through_join_entity_type":"NoteLink",
                        "fake_sg_source_field":"target","fake_sg_target_field":"source"}');
            UPDATE _fake_sg_display_columns
                SET official_schema = '{"properties":{"valid_types":{"value":["Group","HumanUser"]}}}',
                    inferred_schema = '{"through_join_entity_type":"NoteAddressing",
                        "fake_sg_source_field":"source","fake_sg_target_field":"target"}'
                WHERE entity_type = 'Note' AND name = 'addressings_to';
            UPDATE _fake_sg_display_columns
                SET official_schema = '{"properties":{"valid_types":{"value":["Tag"]}}}',
                    inferred_schema = '{"through_join_entity_type":"Tagging",
                        "fake_sg_source_field":"source","fake_sg_target_field":"target"}'
                WHERE entity_type = 'Asset' AND name = 'tags';
            UPDATE _fake_sg_display_columns
                SET official_schema = '{"properties":{"valid_types":{"value":["Asset","Shot","Sequence"]}}}'
                WHERE entity_type = 'Task' AND name = 'entity';
            UPDATE _fake_sg_display_columns
                SET official_schema = '{"editable":{"value":true},"mandatory":{"value":true}}'
                WHERE entity_type = 'HumanUser' AND name = 'name';
            UPDATE _fake_sg_display_columns
                SET official_schema = '{"editable":{"value":true},"mandatory":{"value":true}}'
                WHERE entity_type = 'Note' AND name = 'subject';
        """)
        for operation in snapshot["seed"]["operations"]:
            if operation["method"] != "create" or operation.get("entity_type") != "Asset":
                continue
            data = operation["data"]
            project = data["project"]
            database.execute(
                "INSERT INTO Asset VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                (operation["id"], data["code"], data.get("sg_fake_sg_checkbox"),
                 data.get("sg_fake_sg_number"),
                 data.get("sg_fake_sg_text") or None,
                 data.get("sg_fake_sg_float"),
                 data.get("sg_fake_sg_currency"),
                 data.get("sg_fake_sg_duration"),
                 data.get("sg_fake_sg_percent"),
                 data.get("sg_fake_sg_timecode"),
                 data.get("sg_fake_sg_list"),
                 data.get("sg_status_list"),
                 "synthetic-thumbnail" if operation["key"] == "asset_alpha" else None,
                 data.get("sg_fake_sg_date"),
                 data["sg_fake_sg_date_time"].strftime("%Y-%m-%dT%H:%M:%SZ")
                 if data.get("sg_fake_sg_date_time") else None,
                 project["type"], project["id"]),
            )
        database.execute("ALTER TABLE Asset ADD COLUMN sg_fake_sg_entity__type TEXT")
        database.execute("ALTER TABLE Asset ADD COLUMN sg_fake_sg_entity__id INTEGER")
        database.execute("ALTER TABLE Asset ADD COLUMN sg_creative_brief TEXT")
        database.execute("ALTER TABLE Asset ADD COLUMN filmstrip_image TEXT")
        database.execute(
            "INSERT INTO _fake_sg_display_columns "
            "(entity_type, name, data_type, value_column) VALUES ('Asset', 'filmstrip_image', 'image', 'filmstrip_image')"
        )
        database.execute("ALTER TABLE Task ADD COLUMN color TEXT")
        database.execute("ALTER TABLE Task ADD COLUMN step__type TEXT")
        database.execute("ALTER TABLE Task ADD COLUMN step__id INTEGER")
        database.execute("ALTER TABLE Step ADD COLUMN entity_type TEXT")
        database.execute("ALTER TABLE Note ADD COLUMN meta TEXT")
        database.execute(
            "INSERT INTO _fake_sg_display_columns "
            "(entity_type, name, data_type, entity_type_column, entity_id_column) "
            "VALUES ('Task', 'step', 'entity', 'step__type', 'step__id')"
        )
        database.execute("ALTER TABLE Project ADD COLUMN color TEXT")
        database.execute("ALTER TABLE Project ADD COLUMN name TEXT")
        database.execute("ALTER TABLE Project ADD COLUMN sg_description TEXT")
        database.execute("ALTER TABLE Project ADD COLUMN tracking_settings TEXT")
        for kind, field in (
            ("Project", "is_template"), ("Asset", "sg_keep"), ("Task", "pinned"),
            ("Task", "dependency_violation"), ("Version", "flagged"), ("Note", "client_note"),
        ):
            database.execute(f'ALTER TABLE "{kind}" ADD COLUMN "{field}" INTEGER')
            database.execute(
                "INSERT INTO _fake_sg_display_columns "
                "(entity_type, name, data_type, value_column, official_schema) VALUES (?, ?, 'checkbox', ?, '{}')",
                (kind, field, field),
            )
        database.execute(
            "UPDATE _fake_sg_display_columns SET official_schema = '{}' "
            "WHERE entity_type = 'Project' AND name = 'archived'"
        )
        database.execute(
            "INSERT INTO _fake_sg_display_columns (entity_type, name, data_type, value_column) "
            "VALUES ('Asset', 'sg_creative_brief', 'url', 'sg_creative_brief'), "
            "('Task', 'color', 'color', 'color'), ('Project', 'color', 'color', 'color'), "
            "('Department', 'color', 'color', 'color'), ('Step', 'color', 'color', 'color'), "
            "('Step', 'entity_type', 'entity_type', 'entity_type'), "
            "('Note', 'meta', 'jsonb', 'meta'), "
            "('Department', 'name', 'text', 'name'), "
            "('Department', 'code', 'text', 'code'), "
            "('Department', 'cached_display_name', 'text', 'cached_display_name'), "
            "('ActionMenuItem', 'title', 'text', 'title'), "
            "('ActionMenuItem', 'entity_type', 'entity_type', 'entity_type'), "
            "('Project', 'name', 'text', 'name'), "
            "('Project', 'sg_description', 'text', 'sg_description'), "
            "('Project', 'tracking_settings', 'serializable', 'tracking_settings'), "
            "('SavedFilter', 'code', 'text', 'code'), ('SavedFilter', 'entity_type', 'text', 'entity_type'), "
            "('SavedFilter', 'filters', 'serializable', 'filters')"
        )
        database.execute("ALTER TABLE Asset ADD COLUMN cached_display_name TEXT")
        database.execute("UPDATE Asset SET cached_display_name = code")
        database.execute(
            "INSERT INTO _fake_sg_display_columns (entity_type, name, data_type, value_column) "
            "VALUES ('Asset', 'cached_display_name', 'text', 'cached_display_name')"
        )
        for operation in snapshot["seed"]["operations"]:
            if operation["method"] == "update" and operation.get("entity_type") == "Asset" and "tags" in operation["data"]:
                for target in operation["data"]["tags"]:
                    database.execute(
                        "INSERT INTO Tagging (source__type, source__id, target__type, target__id) "
                        "VALUES (?, ?, ?, ?)",
                        ("Asset", operation["id"], target["type"], target["id"]),
                    )
            if operation["method"] != "create":
                continue
            data = operation["data"]
            if operation.get("entity_type") == "Shot" and operation.get("key") == "shot":
                database.execute(
                    "INSERT INTO Shot VALUES (?, ?, ?, ?, ?)",
                    (operation["id"], data["code"], data["code"],
                     data["project"]["type"], data["project"]["id"]),
                )
            elif operation.get("entity_type") == "Project":
                database.execute(
                    "INSERT INTO Project (id, code, name, cached_display_name, archived) VALUES (?, ?, ?, ?, ?)",
                    (operation["id"], data["code"], data["name"], data["name"], 0),
                )
            elif operation.get("entity_type") == "Task" and operation.get("key") in {"task_0", "task_1", "task_2"}:
                target = data["entity"]
                project = data["project"]
                database.execute(
                    "INSERT INTO Task (id, content, entity__type, entity__id, project__type, project__id) "
                    "VALUES (?, ?, ?, ?, ?, ?)",
                    (operation["id"], data["content"], target["type"] if target else None,
                     target["id"] if target else None, project["type"], project["id"]),
                )
            elif operation.get("entity_type") == "Note" and operation.get("key") in {"note_0", "note_1", "note_2", "note_3"}:
                project = data["project"]
                database.execute(
                    "INSERT INTO Note (id, subject, project__type, project__id) VALUES (?, ?, ?, ?)",
                    (operation["id"], data["subject"], project["type"], project["id"]),
                )
                for target in data["note_links"]:
                    database.execute(
                        "INSERT INTO NoteLink (source__type, source__id, target__type, target__id) "
                        "VALUES (?, ?, ?, ?)",
                        ("Note", operation["id"], target["type"], target["id"]),
                    )
                for target in data["addressings_to"]:
                    database.execute(
                        "INSERT INTO NoteAddressing (source__type, source__id, target__type, target__id) "
                        "VALUES (?, ?, ?, ?)",
                        ("Note", operation["id"], target["type"], target["id"]),
                    )
            elif operation.get("entity_type") == "Group" and operation.get("key") == "group":
                database.execute('INSERT INTO "Group" VALUES (?, ?, ?)', (operation["id"], data["code"], data["code"]))
            elif operation.get("entity_type") == "HumanUser" and operation.get("key") in {"recipient", "second_recipient"}:
                database.execute(
                    "INSERT INTO HumanUser (id, cached_display_name) VALUES (?, ?)",
                    (operation["id"], f'{data["firstname"]} {data["lastname"]}'),
                )
            elif operation.get("entity_type") == "Tag":
                database.execute(
                    "INSERT INTO Tag (id, cached_display_name, name) VALUES (?, ?, ?)",
                    (operation["id"], data["name"], data["name"]),
                )
        mutation_shot = snapshot["seed"]["mutation_shot"]
        secondary = snapshot["seed"]["entities"]["secondary_project"]
        database.execute(
            "INSERT INTO Shot VALUES (?, ?, ?, ?, ?)",
            (mutation_shot["id"], "mutation target", "mutation target", secondary["type"], secondary["id"]),
        )
        create_result = snapshot["mutations"][0]["result"]
        for field in ("sg_fake_sg_checkbox", "sg_status_list"):
            metadata = {
                "editable": {"value": True},
                "properties": {"default_value": {"value": create_result[field]}},
            }
            if field == "sg_status_list":
                metadata["properties"]["valid_values"] = {"value": ["wtg", "ip", "fin"]}
            database.execute(
                "UPDATE _fake_sg_display_columns SET official_schema = ? WHERE entity_type = 'Asset' AND name = ?",
                (json.dumps(metadata), field),
            )
        database.execute(
            "UPDATE _fake_sg_display_columns SET official_schema = ? WHERE entity_type = 'Asset' AND name = 'sg_fake_sg_list'",
            (json.dumps({"properties": {"valid_values": {"value": ["Alpha", "Beta", "Gamma"]}}}),),
        )
        database.execute(
            "UPDATE _fake_sg_display_columns SET javascript_schema = ? "
            "WHERE entity_type = 'Asset' AND name IN ('sg_fake_sg_float', 'sg_fake_sg_currency')",
            (json.dumps({"field_type": "dynamic"}),),
        )
        database.execute(
            "UPDATE _fake_sg_display_columns SET official_schema = ? "
            "WHERE (entity_type = 'Asset' AND name = 'id') OR "
            "(entity_type = 'Task' AND name = 'split_durations')",
            (json.dumps({"editable": {"value": False}}),),
        )
        retired = snapshot["seed"]["entities"]["asset_retired"]["id"]
        database.execute("INSERT INTO _fake_sg_retired_entities VALUES ('Asset', ?)", (retired,))
        for kind in ("Asset", "Task", "Version"):
            for name in ("created_at", "updated_at"):
                database.execute(f'ALTER TABLE "{kind}" ADD COLUMN "{name}" TEXT')
                database.execute(
                    "INSERT INTO _fake_sg_display_columns (entity_type, name, data_type, value_column) "
                    "VALUES (?, ?, 'date_time', ?)", (kind, name, name),
                )
        for kind in (
            "Sequence", "Episode", "Playlist", "PublishedFile", "Composition", "Cut", "CutItem",
            "Level", "MocapPass", "MocapSetup", "MocapTake", "MocapTakeRange",
            "Performer", "Routine", "TimeLog", "WorkDayRule", "Booking", "Contract", "Attachment", "LocalStorage",
            "FilesystemLocation", "PipelineConfiguration",
        ):
            database.execute(
                f'CREATE TABLE "{kind}" (id INTEGER PRIMARY KEY, code TEXT, '
                'project__type TEXT, project__id INTEGER)'
            )
            database.execute(
                "INSERT INTO _fake_sg_entities (name, official_schema) VALUES (?, '{}')", (kind,),
            )
            database.execute(
                "INSERT INTO _fake_sg_display_columns "
                "(entity_type, name, data_type, value_column, entity_type_column, entity_id_column) "
                "VALUES (?, 'code', 'text', 'code', NULL, NULL), "
                "(?, 'project', 'entity', NULL, 'project__type', 'project__id')", (kind, kind),
            )
            if kind in GENERATED_CODE_LABELS or kind in (
                "Booking", "Contract", "TimeLog", "Attachment", "FilesystemLocation", "PipelineConfiguration",
            ):
                database.execute(f'ALTER TABLE "{kind}" ADD COLUMN cached_display_name TEXT')
                database.execute(
                    "INSERT INTO _fake_sg_display_columns "
                    "(entity_type, name, data_type, value_column) "
                    "VALUES (?, 'cached_display_name', 'text', 'cached_display_name')", (kind,)
                )
            if kind == "Booking":
                for field, data_type in (("vacation", "checkbox"), ("start_date", "date"), ("end_date", "date")):
                    sql_type = "INTEGER" if data_type == "checkbox" else "TEXT"
                    database.execute(f'ALTER TABLE Booking ADD COLUMN "{field}" {sql_type}')
                    database.execute(
                        "INSERT INTO _fake_sg_display_columns "
                        "(entity_type, name, data_type, value_column, official_schema) VALUES ('Booking', ?, ?, ?, '{}')",
                        (field, data_type, field),
                    )
            if kind == "TimeLog":
                database.execute('ALTER TABLE TimeLog ADD COLUMN date TEXT')
                database.execute('ALTER TABLE TimeLog ADD COLUMN duration INTEGER')
                database.execute('ALTER TABLE TimeLog ADD COLUMN user__type TEXT')
                database.execute('ALTER TABLE TimeLog ADD COLUMN user__id INTEGER')
                database.execute(
                    "INSERT INTO _fake_sg_display_columns "
                    "(entity_type, name, data_type, value_column, official_schema) VALUES "
                    "('TimeLog', 'date', 'date', 'date', '{}'), "
                    "('TimeLog', 'duration', 'duration', 'duration', "
                    "'{\"editable\":{\"value\":true},\"properties\":{\"default_value\":{\"value\":0}}}')"
                )
                database.execute(
                    "INSERT INTO _fake_sg_display_columns "
                    "(entity_type, name, data_type, entity_type_column, entity_id_column, official_schema) "
                    "VALUES ('TimeLog', 'user', 'entity', 'user__type', 'user__id', "
                    "'{\"properties\":{\"valid_types\":{\"value\":[\"HumanUser\"]}}}')"
                )
            if kind == "Contract":
                database.execute('ALTER TABLE "Contract" ADD COLUMN user__type TEXT')
                database.execute('ALTER TABLE "Contract" ADD COLUMN user__id INTEGER')
                database.execute('ALTER TABLE "Contract" ADD COLUMN start_date TEXT')
                database.execute('ALTER TABLE "Contract" ADD COLUMN end_date TEXT')
                database.execute(
                    "INSERT INTO _fake_sg_display_columns "
                    "(entity_type, name, data_type, entity_type_column, entity_id_column) "
                    "VALUES ('Contract', 'user', 'entity', 'user__type', 'user__id')"
                )
                database.execute(
                    "INSERT INTO _fake_sg_display_columns "
                    "(entity_type, name, data_type, value_column) "
                    "VALUES ('Contract', 'start_date', 'date', 'start_date'), "
                    "('Contract', 'end_date', 'date', 'end_date')"
                )
            if kind == "WorkDayRule":
                database.execute('ALTER TABLE "WorkDayRule" ADD COLUMN user__type TEXT')
                database.execute('ALTER TABLE "WorkDayRule" ADD COLUMN user__id INTEGER')
                for name, data_type in (
                    ("day_of_week", "number"), ("working", "checkbox"),
                    ("start_date", "date"), ("end_date", "date"), ("precedence", "number"),
                    ("description", "text"), ("cached_display_name", "text"),
                ):
                    sql_type = "TEXT" if data_type in ("date", "text") else "INTEGER"
                    database.execute(f'ALTER TABLE "WorkDayRule" ADD COLUMN "{name}" {sql_type}')
                    database.execute(
                        "INSERT INTO _fake_sg_display_columns "
                        "(entity_type, name, data_type, value_column) VALUES ('WorkDayRule', ?, ?, ?)",
                        (name, data_type, name),
                    )
                database.execute(
                    "INSERT INTO _fake_sg_display_columns "
                    "(entity_type, name, data_type, entity_type_column, entity_id_column) "
                    "VALUES ('WorkDayRule', 'user', 'entity', 'user__type', 'user__id')"
                )
            elif kind == "Attachment":
                database.execute('ALTER TABLE "Attachment" ADD COLUMN this_file TEXT')
                database.execute('ALTER TABLE "Attachment" ADD COLUMN file_size INTEGER')
                database.execute('ALTER TABLE "Attachment" ADD COLUMN created_at TEXT')
                database.execute('ALTER TABLE "Attachment" ADD COLUMN local_storage__type TEXT')
                database.execute('ALTER TABLE "Attachment" ADD COLUMN local_storage__id INTEGER')
                database.execute(
                    "INSERT INTO _fake_sg_display_columns "
                    "(entity_type, name, data_type, value_column) "
                    "VALUES ('Attachment', 'this_file', 'url', 'this_file'), "
                    "('Attachment', 'file_size', 'number', 'file_size'), "
                    "('Attachment', 'created_at', 'date_time', 'created_at')"
                )
                database.execute(
                    "INSERT INTO _fake_sg_display_columns "
                    "(entity_type, name, data_type, entity_type_column, entity_id_column) "
                    "VALUES ('Attachment', 'local_storage', 'entity', 'local_storage__type', 'local_storage__id')"
                )
                database.execute(
                    "INSERT INTO _fake_sg_display_columns "
                    "(entity_type, name, data_type, official_schema, inferred_schema) "
                    "VALUES ('Attachment', 'attachment_links', 'multi_entity', "
                    "'{\"properties\":{\"valid_types\":{\"value\":[\"Asset\"]}}}', "
                    "'{\"through_join_entity_type\":\"AttachmentLinkConnection\","
                    "\"fake_sg_source_field\":\"source\",\"fake_sg_target_field\":\"target\"}')"
                )
                database.execute(
                    "INSERT INTO _fake_sg_display_columns "
                    "(entity_type, name, data_type, official_schema, inferred_schema) "
                    "VALUES ('Attachment', 'tags', 'multi_entity', "
                    "'{\"properties\":{\"valid_types\":{\"value\":[\"Tag\"]}}}', "
                    "'{\"through_join_entity_type\":\"Tagging\","
                    "\"fake_sg_source_field\":\"source\",\"fake_sg_target_field\":\"target\"}')"
                )
            elif kind == "LocalStorage":
                database.execute('ALTER TABLE "LocalStorage" ADD COLUMN cached_display_name TEXT')
                database.execute(
                    "INSERT INTO _fake_sg_display_columns "
                    "(entity_type, name, data_type, value_column) "
                    "VALUES ('LocalStorage', 'cached_display_name', 'text', 'cached_display_name')"
                )
                for name in ("linux_path", "mac_path", "windows_path"):
                    database.execute(f'ALTER TABLE "LocalStorage" ADD COLUMN "{name}" TEXT')
                    database.execute(
                        "INSERT INTO _fake_sg_display_columns "
                        "(entity_type, name, data_type, value_column) VALUES ('LocalStorage', ?, 'text', ?)",
                        (name, name),
                    )
        database.execute('ALTER TABLE "HumanUser" ADD COLUMN login TEXT')
        database.execute(
            "INSERT INTO _fake_sg_display_columns (entity_type, name, data_type, value_column) "
            "VALUES ('HumanUser', 'login', 'text', 'login')"
        )
        database.execute('ALTER TABLE "Task" ADD COLUMN task_template__type TEXT')
        database.execute('ALTER TABLE "Task" ADD COLUMN task_template__id INTEGER')
        database.execute(
            "INSERT INTO _fake_sg_display_columns "
            "(entity_type, name, data_type, entity_type_column, entity_id_column, official_schema) "
            "VALUES ('Task', 'task_template', 'entity', 'task_template__type', 'task_template__id', "
            "'{\"properties\":{\"valid_types\":{\"value\":[\"TaskTemplate\"]}}}')"
        )
        for kind in ("EventLogEntry", "PageHit", "PageSetting"):
            database.execute(f'CREATE TABLE "{kind}" (id INTEGER PRIMARY KEY)')
            database.execute(f'INSERT INTO "{kind}" (id) VALUES (1)')
            database.execute(
                "INSERT INTO _fake_sg_entities (name, official_schema, javascript_schema) "
                "VALUES (?, '{}', '{\"retireable\":false}')",
                (kind,),
            )
            database.execute(
                "INSERT INTO _fake_sg_display_columns (entity_type, name, data_type, value_column) "
                "VALUES (?, 'id', 'number', 'id')",
                (kind,),
            )
        database.execute('ALTER TABLE "EventLogEntry" ADD COLUMN event_type TEXT')
        database.execute(
            "INSERT INTO _fake_sg_display_columns (entity_type, name, data_type, value_column) "
            "VALUES ('EventLogEntry', 'event_type', 'text', 'event_type')"
        )
        database.execute('CREATE TABLE "PublishedFileType" (id INTEGER PRIMARY KEY, code TEXT)')
        database.execute(
            "INSERT INTO _fake_sg_entities (name, official_schema) VALUES ('PublishedFileType', '{}')"
        )
        database.execute(
            "INSERT INTO _fake_sg_display_columns (entity_type, name, data_type, value_column) "
            "VALUES ('PublishedFileType', 'id', 'number', 'id'), ('PublishedFileType', 'code', 'text', 'code')"
        )
        database.execute(
            'CREATE TABLE "Page" (id INTEGER PRIMARY KEY, name TEXT, entity_type TEXT, '
            'project__type TEXT, project__id INTEGER)'
        )
        database.execute("INSERT INTO _fake_sg_entities (name, official_schema) VALUES ('Page', '{}')")
        database.execute(
            "INSERT INTO _fake_sg_display_columns "
            "(entity_type, name, data_type, value_column, entity_type_column, entity_id_column) "
            "VALUES ('Page', 'id', 'number', 'id', NULL, NULL), "
            "('Page', 'name', 'text', 'name', NULL, NULL), "
            "('Page', 'entity_type', 'entity_type', 'entity_type', NULL, NULL), "
            "('Page', 'project', 'entity', NULL, 'project__type', 'project__id')"
        )
        for conn, left_field, left_type, right_field, right_type, host_field in (
            ("TaskDependency", "task", "Task", "dependent_task", "Task", "upstream_tasks"),
            ("PublishedFileDependency", "published_file", "PublishedFile", "dependent_published_file", "PublishedFile", "upstream_published_files"),
            ("PlaylistVersionConnection", "playlist", "Playlist", "version", "Version", "versions"),
            ("CutVersionConnection", "cut", "Cut", "version", "Version", "versions"),
            ("GroupUserConnection", "group", "Group", "user", "HumanUser", "users"),
            ("ProjectUserConnection", "project", "Project", "user", "HumanUser", "users"),
            ("Shot_sg_vendor_groups_Connection", "shot", "Shot", "group", "Group", "sg_vendor_groups"),
            ("AssetEpisodeConnection", "asset", "Asset", "episode", "Episode", "episodes"),
        ):
            database.execute(
                f'CREATE TABLE "{conn}" (id INTEGER PRIMARY KEY, '
                f'"{left_field}__type" TEXT, "{left_field}__id" INTEGER, '
                f'"{right_field}__type" TEXT, "{right_field}__id" INTEGER)'
            )
            database.execute(
                "INSERT INTO _fake_sg_entities (name, official_schema) VALUES (?, '{}')", (conn,)
            )
            database.execute(
                "INSERT INTO _fake_sg_display_columns "
                "(entity_type, name, data_type, entity_type_column, entity_id_column, official_schema) "
                "VALUES (?, ?, 'entity', ?, ?, ?), (?, ?, 'entity', ?, ?, ?)",
                (
                    conn, left_field, f"{left_field}__type", f"{left_field}__id",
                    json.dumps({"properties": {"valid_types": {"value": [left_type]}}}),
                    conn, right_field, f"{right_field}__type", f"{right_field}__id",
                    json.dumps({"properties": {"valid_types": {"value": [right_type]}}}),
                ),
            )
            database.execute(
                "INSERT INTO _fake_sg_display_columns "
                "(entity_type, name, data_type, official_schema, inferred_schema) "
                "VALUES (?, ?, 'multi_entity', ?, ?)",
                (
                    left_type, host_field,
                    json.dumps({"properties": {"valid_types": {"value": [right_type]}}}),
                    json.dumps({
                        "through_join_entity_type": conn,
                        "fake_sg_source_field": left_field,
                        "fake_sg_target_field": right_field,
                    }),
                ),
            )
        # Shotgun lists valid entity types in its JavaScript schema order.
        database.execute(
            "UPDATE _fake_sg_entities SET javascript_position = rowid WHERE official_schema IS NOT NULL"
        )
    port = start_server(str(path))
    shotgun = Shotgun(
        f"http://127.0.0.1:{port}", login="test", password="test",
        convert_datetimes_to_utc=False,
    )
    shotgun._fake_sg_test_database = path
    yield shotgun
    shotgun.close()


@pytest.fixture
def permission_clients(client, tmp_path):
    """Create isolated human and script callers with synthetic cloned read rules."""
    from fake_sg import start_server

    path = tmp_path / "permissions.sqlite"
    with sqlite3.connect(client._fake_sg_test_database) as source, sqlite3.connect(path) as database:
        source.backup(database)
        database.executescript("""
            ALTER TABLE HumanUser ADD COLUMN permission_rule_set__type TEXT;
            ALTER TABLE HumanUser ADD COLUMN permission_rule_set__id INTEGER;
            ALTER TABLE HumanUser ADD COLUMN department__type TEXT;
            ALTER TABLE HumanUser ADD COLUMN department__id INTEGER;
            INSERT INTO _fake_sg_display_columns
                (entity_type, name, data_type, entity_type_column, entity_id_column)
                VALUES ('HumanUser', 'permission_rule_set', 'entity',
                        'permission_rule_set__type', 'permission_rule_set__id'),
                       ('HumanUser', 'department', 'entity', 'department__type', 'department__id');
            CREATE TABLE ApiUser (id INTEGER PRIMARY KEY, firstname TEXT,
                                  permission_rule_set__type TEXT, permission_rule_set__id INTEGER);
            INSERT INTO _fake_sg_entities (name, official_schema) VALUES ('ApiUser', '{}');
            INSERT INTO _fake_sg_display_columns
                (entity_type, name, data_type, value_column, entity_type_column, entity_id_column)
                VALUES ('ApiUser', 'firstname', 'text', 'firstname', NULL, NULL),
                       ('ApiUser', 'permission_rule_set', 'entity', NULL,
                        'permission_rule_set__type', 'permission_rule_set__id');
            CREATE TABLE ApiUserProjectConnection (
                id INTEGER PRIMARY KEY, user__type TEXT, user__id INTEGER,
                project__type TEXT, project__id INTEGER
            );
            INSERT INTO _fake_sg_entities (name, official_schema) VALUES ('ApiUserProjectConnection', NULL);
            INSERT INTO _fake_sg_display_columns
                (entity_type, name, data_type, entity_type_column, entity_id_column)
                VALUES ('ApiUserProjectConnection', 'user', 'entity', 'user__type', 'user__id'),
                       ('ApiUserProjectConnection', 'project', 'entity', 'project__type', 'project__id');
            INSERT INTO _fake_sg_display_columns
                (entity_type, name, data_type, official_schema, inferred_schema)
                VALUES ('HumanUser', 'projects', 'multi_entity',
                        '{"properties":{"valid_types":{"value":["Project"]}}}',
                        '{"through_join_entity_type":"ProjectUserConnection",
                          "fake_sg_source_field":"user","fake_sg_target_field":"project"}'),
                       ('ApiUser', 'projects', 'multi_entity',
                        '{"properties":{"valid_types":{"value":["Project"]}}}',
                        '{"through_join_entity_type":"ApiUserProjectConnection",
                          "fake_sg_source_field":"user","fake_sg_target_field":"project"}');
            INSERT INTO HumanUser (id, login, cached_display_name, permission_rule_set__type,
                                   permission_rule_set__id)
                VALUES (9000001, 'permission-human', 'Synthetic human', 'PermissionRuleSet', 1),
                       (9000003, 'permission-other', 'Synthetic other', 'PermissionRuleSet', 1);
            INSERT INTO Department (id, name) VALUES
                (9000029, 'synthetic-first-department'), (9000030, 'synthetic-second-department');
            UPDATE HumanUser SET department__type = 'Department', department__id = 9000029
                WHERE id = 9000001;
            UPDATE HumanUser SET department__type = 'Department', department__id = 9000030
                WHERE id = 9000003;
            INSERT INTO ApiUser VALUES (9000002, 'permission-script', 'PermissionRuleSet', 2);
            ALTER TABLE Asset ADD COLUMN description TEXT;
            INSERT INTO _fake_sg_display_columns (entity_type, name, data_type, value_column, official_schema)
                VALUES ('Asset', 'description', 'text', 'description', '{}');
            ALTER TABLE Asset ADD COLUMN task_template__type TEXT;
            ALTER TABLE Asset ADD COLUMN task_template__id INTEGER;
            INSERT INTO _fake_sg_display_columns
                (entity_type, name, data_type, entity_type_column, entity_id_column, official_schema)
                VALUES ('Asset', 'task_template', 'entity', 'task_template__type', 'task_template__id',
                        '{"properties":{"valid_types":{"value":["TaskTemplate"]}}}');
            INSERT INTO Asset (id, code, sg_fake_sg_text)
                VALUES (9000011, 'synthetic-asset', 'match'),
                       (9000013, 'synthetic-other', 'other');
            INSERT INTO Asset (id, code, sg_fake_sg_text, sg_fake_sg_number)
                VALUES (9000031, 'synthetic-zero', 'token', 0),
                       (9000032, 'synthetic-human-id', 'token', 9000001),
                       (9000033, 'synthetic-script-id', 'token', 9000002);
            ALTER TABLE Asset ADD COLUMN created_by__type TEXT;
            ALTER TABLE Asset ADD COLUMN created_by__id INTEGER;
            INSERT INTO _fake_sg_display_columns
                (entity_type, name, data_type, entity_type_column, entity_id_column, official_schema)
                VALUES ('Asset', 'created_by', 'entity', 'created_by__type', 'created_by__id',
                        '{"properties":{"valid_types":{"value":["HumanUser","ApiUser"]}}}');
            UPDATE Asset SET created_by__type = 'HumanUser', created_by__id = 9000001 WHERE id = 9000011;
            UPDATE Asset SET created_by__type = 'ApiUser', created_by__id = 9000002 WHERE id = 9000013;
            UPDATE Asset SET description = 'before' WHERE id = 9000011;
            UPDATE Asset SET cached_display_name = code WHERE id IN (9000011, 9000013);
            UPDATE Asset SET sg_fake_sg_entity__type = 'Asset', sg_fake_sg_entity__id = 9000013
                WHERE id = 9000011;
            INSERT INTO Task (id, content, entity__type, entity__id)
                VALUES (9000012, 'synthetic-task', 'Asset', 9000011),
                       (9000014, 'synthetic-other-task', 'Asset', 9000013),
                       (9000018, 'synthetic-projectless-task', NULL, NULL);
            UPDATE Task SET cached_display_name = content WHERE id IN (9000012, 9000014);
            INSERT INTO Project (id, code, name, cached_display_name)
                VALUES (9000015, 'synthetic-project', 'synthetic-project', 'synthetic-project'),
                       (9000017, 'synthetic-other-project', 'synthetic-other-project', 'synthetic-other-project');
            UPDATE Asset SET project__type = 'Project', project__id = 9000015 WHERE id = 9000011;
            UPDATE Asset SET project__type = 'Project', project__id = 9000017 WHERE id = 9000013;
            UPDATE Task SET project__type = 'Project', project__id = 9000015 WHERE id = 9000012;
            UPDATE Task SET project__type = 'Project', project__id = 9000017 WHERE id = 9000014;
            INSERT INTO Version (id, code, project__type, project__id)
                VALUES (9000027, 'synthetic-assigned-version', 'Project', 9000015),
                       (9000028, 'synthetic-unassigned-version', 'Project', 9000017);
            INSERT INTO ProjectUserConnection
                (id, project__type, project__id, user__type, user__id)
                VALUES (9000016, 'Project', 9000015, 'HumanUser', 9000001),
                       (9000019, 'Project', 9000015, 'HumanUser', 9000003),
                       (9000020, 'Project', 9000017, 'HumanUser', 9000003);
            INSERT INTO ApiUserProjectConnection
                VALUES (9000021, 'ApiUser', 9000002, 'Project', 9000015);
            INSERT INTO Attachment (id, code, project__type, project__id)
                VALUES (9000022, 'synthetic-projectless-attachment', NULL, NULL),
                       (9000023, 'synthetic-assigned-attachment', 'Project', 9000015),
                       (9000024, 'synthetic-unassigned-attachment', 'Project', 9000017);
            INSERT INTO Note (id, subject) VALUES (9000025, 'synthetic-projectless-note');
            INSERT INTO WorkDayRule (id, project__type, project__id)
                VALUES (9000031, 'Project', 9000015),
                       (9000032, 'Project', 9000017),
                       (9000033, NULL, NULL);
            INSERT INTO Page (id, project__type, project__id)
                VALUES (9000034, NULL, NULL);
        """)
        for kind, role_id in (("HumanUser", 1), ("ApiUser", 2)):
            payload = {
                "permission_rule_sets": {
                    "synthetic": {
                        "set_id": role_id, "code": "synthetic", "display_name": "Synthetic role",
                        "rule_groups": [
                            {"rule_type": "see_entity", "rules": [
                                {"id": 10, "allow": True, "parameter_1": None},
                            ]},
                            {"rule_type": "see_field", "rules": [
                                {"id": 11, "allow": True, "parameter_1": None, "parameter_2": None},
                            ]},
                            {"rule_type": "create_entity", "rules": [
                                {"id": 12, "allow": True, "parameter_1": None},
                            ]},
                            {"rule_type": "retire_entity", "rules": [
                                {"id": 14, "allow": True, "parameter_1": None},
                            ]},
                            {"rule_type": "retire_entity_condition", "rules": []},
                            {"rule_type": "update_field", "rules": [
                                {"id": 13, "allow": True, "parameter_1": None,
                                 "parameter_2": None, "parameter_3": None},
                            ]},
                            {"rule_type": "update_field_condition", "rules": []},
                            {"rule_type": "see_entity_condition", "rules": []},
                            {"rule_type": "see_assigned_projects_only", "rules": []},
                            {"rule_type": "see_tasks_with_no_project", "rules": []},
                            {"rule_type": "see_notes_with_no_project", "rules": []},
                            {"rule_type": "set_permissions", "rules": [
                                {"id": 16, "allow": True, "parameter_1": None},
                            ]},
                            {"rule_type": "admin_ui_access", "rules": [
                                {"id": 17, "allow": True, "parameter_1": None},
                            ]},
                        ],
                    },
                },
                "reset_to_default": [],
            }
            write_permission_catalog(database, kind, payload)
    base_url = f"http://127.0.0.1:{start_server(str(path))}"
    human = Shotgun(base_url, login="permission-human", password="unchecked")
    script = Shotgun(base_url, script_name="permission-script", api_key="unchecked")
    yield {"HumanUser": human, "ApiUser": script}, path
    human.close()
    script.close()
