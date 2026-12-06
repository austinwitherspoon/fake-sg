"""Replay captured query cases against a small local SQLite-backed server."""

import base64
import json
import pickle
import sqlite3
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timedelta, timezone
from pathlib import Path
from urllib.error import HTTPError
from urllib.parse import urlencode
from urllib.request import HTTPRedirectHandler, Request, build_opener, urlopen

import pytest
from shotgun_api3 import Shotgun
from shotgun_api3.shotgun import Fault, ShotgunError, ShotgunFileDownloadError

from permission_catalog import read_permission_catalog, write_permission_catalog
from web_session import web_open


@pytest.fixture(scope="module")
def snapshot():
    """Load the tracked, trusted synthetic query snapshot."""
    path = Path(__file__).parent / "test_data" / "shotgun_queries.pkl"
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
def identity_clients(client, tmp_path):
    """Start an isolated server with synthetic human and script identities."""
    from fake_sg import start_server

    path = tmp_path / "identity.sqlite"
    with sqlite3.connect(client._fake_sg_test_database) as source, sqlite3.connect(path) as database:
        source.backup(database)
        human_id = database.execute("SELECT COALESCE(MAX(id), 0) + 1 FROM HumanUser").fetchone()[0]
        database.execute(
            "INSERT INTO HumanUser (id, cached_display_name, login) VALUES (?, ?, ?)",
            (human_id, "Synthetic human", "synthetic-human"),
        )
        database.execute(
            "CREATE TABLE ApiUser (id INTEGER PRIMARY KEY, firstname TEXT, cached_display_name TEXT)"
        )
        database.execute("INSERT INTO _fake_sg_entities (name, official_schema) VALUES ('ApiUser', '{}')")
        database.execute(
            "INSERT INTO _fake_sg_display_columns (entity_type, name, data_type, value_column) "
            "VALUES ('ApiUser', 'firstname', 'text', 'firstname'), "
            "('ApiUser', 'cached_display_name', 'text', 'cached_display_name')"
        )
        database.execute(
            "INSERT INTO ApiUser VALUES (1, 'synthetic-script', 'Synthetic script')"
        )
        for kind in ("Asset", "Task", "Version", "Attachment"):
            fields = ["created_by", "updated_by"]
            if kind == "Version":
                fields.append("user")
            for name in fields:
                database.execute(f'ALTER TABLE "{kind}" ADD COLUMN "{name}__type" TEXT')
                database.execute(f'ALTER TABLE "{kind}" ADD COLUMN "{name}__id" INTEGER')
                database.execute(
                    "INSERT INTO _fake_sg_display_columns "
                    "(entity_type, name, data_type, entity_type_column, entity_id_column, official_schema) "
                    "VALUES (?, ?, 'entity', ?, ?, ?)",
                    (kind, name, f"{name}__type", f"{name}__id",
                     '{"properties":{"valid_types":{"value":["HumanUser","ApiUser"]}}}'),
                )
    base_url = f"http://127.0.0.1:{start_server(str(path))}"
    human = Shotgun(base_url, login="synthetic-human", password="not-checked", convert_datetimes_to_utc=False)
    script = Shotgun(base_url, script_name="synthetic-script", api_key="not-checked", convert_datetimes_to_utc=False)
    yield human, script, {"type": "HumanUser", "id": human_id}, {"type": "ApiUser", "id": 1}, path
    human.close()
    script.close()


def assert_actor(value, actor):
    """Compare an entity link to a synthetic actor without depending on display names."""
    assert value is not None
    assert value["type"] == actor["type"]
    assert value["id"] == actor["id"]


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


def set_read_rules(path, kind, group_type, rules):
    """Replace synthetic rules in SQLite so subsequent reads see the role change."""
    with sqlite3.connect(path) as database:
        payload = read_permission_catalog(database, kind)
        groups = payload["permission_rule_sets"]["synthetic"]["rule_groups"]
        group = next((group for group in groups if group["rule_type"] == group_type), None)
        if group is None:
            group = {"rule_type": group_type}
            groups.append(group)
        group["rules"] = rules
        write_permission_catalog(database, kind, payload)


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_create_entity_permissions_and_batch_rollback(permission_clients, kind):
    """Match reference create denials, validation order, and atomic batches for both callers."""
    clients, path = permission_clients
    sg = clients[kind]
    project = {"type": "Project", "id": 9000015}
    data = {"project": project, "code": "permission-create"}
    set_read_rules(path, kind, "create_entity", [
        {"id": 12, "allow": True, "parameter_1": None},
        {"id": 42, "allow": False, "parameter_1": "Asset"},
    ])
    denial = (
        "API create() CRUD ERROR #7: Entity of type Asset cannot be created by this user. "
        "Rule: Synthetic role -- PermissionRule 42: DENY create_entity FOR entity_type => Asset"
    )
    with pytest.raises(Fault) as error:
        sg.create("Asset", data)
    assert str(error.value) == denial
    with pytest.raises(Fault, match="Asset.no_such_field doesn't exist"):
        sg.create("Asset", {**data, "no_such_field": 1})
    with pytest.raises(Fault, match="missing 'project' attribute"):
        sg.create("Asset", {"code": "permission-create"})

    set_read_rules(path, kind, "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None},
        {"id": 43, "allow": False, "parameter_1": "Asset"},
    ])
    with pytest.raises(Fault) as error:
        sg.create("Asset", data)
    assert str(error.value) == (
        "API create() CRUD ERROR #9: Entity of type Asset can not be accessed by this user. "
        "Rule: Synthetic role -- PermissionRule 43: DENY see_entity FOR entity_type => Asset"
    )
    set_read_rules(path, kind, "see_entity", [{"id": 10, "allow": True, "parameter_1": None}])
    set_read_rules(path, kind, "create_entity", [])
    with pytest.raises(Fault) as error:
        sg.create("Asset", data)
    assert str(error.value) == (
        "API create() CRUD ERROR #7: Entity of type Asset cannot be created by this user."
    )
    set_read_rules(path, kind, "create_entity", [
        {"id": 12, "allow": True, "parameter_1": None},
        {"id": 44, "allow": False, "parameter_1": "Shot"},
    ])
    set_read_rules(path, kind, "see_field", [
        {"id": 11, "allow": True, "parameter_1": None, "parameter_2": None},
        {"id": 45, "allow": False, "parameter_1": "Asset", "parameter_2": "code"},
    ])
    assert "code" not in sg.create("Asset", data)
    with pytest.raises(Fault) as error:
        sg.batch([
            {"request_type": "create", "entity_type": "Asset",
             "data": {"project": project, "code": "permission-batch-rollback"}},
            {"request_type": "create", "entity_type": "Shot",
             "data": {"project": project, "code": "permission-shot"}},
        ])
    assert str(error.value) == (
        "API batch() request with index 1 failed.  All requests rolled back.\n"
        "API create() CRUD ERROR #7: Entity of type Shot cannot be created by this user. "
        "Rule: Synthetic role -- PermissionRule 44: DENY create_entity FOR entity_type => Shot"
    )
    with sqlite3.connect(path) as database:
        assert database.execute(
            "SELECT count(*) FROM Asset WHERE code = ?", ("permission-batch-rollback",),
        ).fetchone()[0] == 0


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_url_attachment_side_effect_requires_create_permission(permission_clients, kind):
    """Enforce Attachment create permissions for URL fields on create and update."""
    clients, path = permission_clients
    sg = clients[kind]
    denied = [
        {"id": 12, "allow": True, "parameter_1": None},
        {"id": 54, "allow": False, "parameter_1": "Attachment"},
    ]
    set_read_rules(path, kind, "create_entity", denied)
    with pytest.raises(Fault) as error:
        sg.create("Asset", {
            "project": {"type": "Project", "id": 9000015},
            "code": "denied-url-attachment",
            "sg_creative_brief": {"url": "https://example.invalid/denied-create"},
        })
    assert str(error.value) == (
        "API create() CRUD ERROR #7: Entity of type Attachment cannot be created by this user. "
        "Rule: Synthetic role -- PermissionRule 54: DENY create_entity FOR entity_type => Attachment"
    )
    with sqlite3.connect(path) as database:
        assert database.execute(
            "SELECT count(*) FROM Asset WHERE code = 'denied-url-attachment'",
        ).fetchone()[0] == 0

    with pytest.raises(Fault, match="Entity of type Attachment cannot be created by this user"):
        sg.update("Asset", 9000011, {
            "sg_creative_brief": {"url": "https://example.invalid/denied-update"},
        })
    assert sg.find_one("Asset", [["id", "is", 9000011]], ["sg_creative_brief"])["sg_creative_brief"] is None

    set_read_rules(path, kind, "create_entity", [
        {"id": 12, "allow": True, "parameter_1": None},
        {"id": 54, "allow": True, "parameter_1": "Attachment"},
    ])
    set_read_rules(path, kind, "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None},
        {"id": 56, "allow": False, "parameter_1": "Attachment"},
    ])
    with pytest.raises(Fault, match="Entity of type Attachment can not be accessed"):
        sg.create("Asset", {
            "project": {"type": "Project", "id": 9000015},
            "code": "hidden-url-attachment",
            "sg_creative_brief": {"url": "https://example.invalid/hidden-create"},
        })

    set_read_rules(path, kind, "create_entity", [
        {"id": 12, "allow": True, "parameter_1": None},
        {"id": 55, "allow": True, "parameter_1": "Attachment"},
    ])
    set_read_rules(path, kind, "see_entity", [{"id": 10, "allow": True, "parameter_1": None}])
    created = sg.create("Asset", {
        "project": {"type": "Project", "id": 9000015},
        "code": "allowed-url-attachment",
        "sg_creative_brief": {"url": "https://example.invalid/allowed-create"},
    })
    assert created["sg_creative_brief"]["url"] == "https://example.invalid/allowed-create"
    assert sg.find("Attachment", [["attachment_links", "is", created]])


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_upload_permissions_match_upload_specific_rules(permission_clients, kind, tmp_path):
    """Keep upload, thumbnail, and upload-created records outside CRUD write checks."""
    clients, path = permission_clients
    sg = clients[kind]
    set_read_rules(path, kind, "update_field", [
        {"id": 13, "allow": True, "parameter_1": None, "parameter_2": None, "parameter_3": None},
        {"id": 57, "allow": False, "parameter_1": "Asset", "parameter_2": "image", "parameter_3": None},
        {"id": 58, "allow": False, "parameter_1": "Asset", "parameter_2": "filmstrip_image", "parameter_3": None},
        {"id": 59, "allow": False, "parameter_1": "Asset", "parameter_2": "sg_creative_brief", "parameter_3": None},
    ])
    set_read_rules(path, kind, "create_entity", [
        {"id": 12, "allow": True, "parameter_1": None},
        {"id": 60, "allow": False, "parameter_1": "Attachment"},
        {"id": 61, "allow": False, "parameter_1": "Tag"},
    ])
    image = tmp_path / "permission-thumbnail.png"
    image.write_bytes(base64.b64decode(
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=",
    ))
    uploaded_image = sg.upload_thumbnail("Asset", 9000011, str(image))
    uploaded_filmstrip = sg.upload_filmstrip_thumbnail("Asset", 9000011, str(image))
    assert uploaded_image > 0
    assert uploaded_filmstrip > 0

    text = tmp_path / "permission-upload.txt"
    text.write_bytes(b"synthetic permission upload")
    tag_name = f"permission-upload-{kind}"
    attachment_id = sg.upload(
        "Asset", 9000011, str(text), field_name="sg_creative_brief",
        display_name="permission upload", tag_list=tag_name,
    )
    saved = sg.find_one("Asset", [["id", "is", 9000011]], ["sg_creative_brief"])
    assert saved["sg_creative_brief"]["id"] == attachment_id
    attachment = sg.find_one("Attachment", [["id", "is", attachment_id]], ["tags"])
    assert [tag["name"] for tag in attachment["tags"]] == [tag_name]


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_create_result_ignores_record_visibility_condition(permission_clients, kind):
    """Return a newly created record even if its conditional read rule hides it."""
    clients, path = permission_clients
    sg = clients[kind]
    condition = {"path": "code", "relation": "is", "values": ["visible"]}
    set_read_rules(path, kind, "see_entity_condition", [{
        "id": 46, "allow": False, "parameter_1": "Asset",
        "retrieve_value": json.dumps(condition),
    }])
    created = sg.create("Asset", {
        "project": {"type": "Project", "id": 9000015},
        "code": "hidden-by-condition",
    })
    assert created["code"] == "hidden-by-condition"
    assert sg.find_one("Asset", [["id", "is", created["id"]]]) is None


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
@pytest.mark.parametrize(("entity", "field"), [
    ("Asset", "code"), ("Shot", "code"), ("Task", "content"), ("Version", "code"),
])
def test_create_requires_visible_project(permission_clients, kind, entity, field):
    """Match reference create faults for assigned, unassigned, and nonexistent projects."""
    clients, path = permission_clients
    sg = clients[kind]
    set_read_rules(path, kind, "see_assigned_projects_only", [
        {"id": 15, "allow": True, "parameter_1": None},
    ])
    assigned = {"type": "Project", "id": 9000015}
    unassigned = {"type": "Project", "id": 9000017}
    missing = {"type": "Project", "id": 999999999}
    assert sg.create(entity, {"project": assigned, field: "assigned-create"})["type"] == entity
    for project, code, message in [
        (unassigned, 13, "can not be accessed by this user"),
        (missing, 3, "does not exist"),
    ]:
        with pytest.raises(Fault) as error:
            sg.create(entity, {"project": project, field: "blocked-create"})
        assert str(error.value) == (
            f"API create() CRUD ERROR #{code}: Invalid project: project [{project['id']}] {message}."
        )


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_create_project_visibility_rules_and_batch_rollback(permission_clients, kind):
    """Honor project entity and conditional rules, and roll back denied batches."""
    clients, path = permission_clients
    sg = clients[kind]
    assigned = {"type": "Project", "id": 9000015}
    other = {"type": "Project", "id": 9000017}
    set_read_rules(path, kind, "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None},
        {"id": 47, "allow": False, "parameter_1": "Project"},
    ])
    with pytest.raises(Fault) as error:
        sg.create("Asset", {"project": assigned, "code": "hidden-project"})
    assert str(error.value) == (
        "API create() CRUD ERROR #13: Invalid project: project [9000015] "
        "can not be accessed by this user."
    )
    with pytest.raises(Fault) as error:
        sg.create("Episode", {
            "project": assigned, "code": "hidden-project-episode",
        })
    assert str(error.value) == (
        "API create() CRUD ERROR #13: Invalid project: project [9000015] "
        "can not be accessed by this user."
    )
    with pytest.raises(Fault) as error:
        sg.create("Note", {
            "project": assigned, "subject": "hidden-project-note",
        })
    assert str(error.value) == (
        "API create() CRUD ERROR #13: Invalid project: project [9000015] "
        "can not be accessed by this user."
    )
    with pytest.raises(Fault) as error:
        sg.create("Asset", {"project": {"type": "Project", "id": 999999999}, "code": "missing"})
    assert str(error.value) == (
        "API create() CRUD ERROR #3: Invalid project: project [999999999] does not exist."
    )
    set_read_rules(path, kind, "see_entity", [{"id": 10, "allow": True, "parameter_1": None}])
    condition = {"path": "name", "relation": "is", "values": ["synthetic-other-project"]}
    set_read_rules(path, kind, "see_entity_condition", [{
        "id": 48, "allow": False, "parameter_1": "Project",
        "retrieve_value": json.dumps(condition),
    }])
    assert sg.create("Asset", {"project": other, "code": "visible-project"})["type"] == "Asset"
    with pytest.raises(Fault) as error:
        sg.batch([
            {"request_type": "create", "entity_type": "Asset",
             "data": {"project": other, "code": "visible-project-rollback"}},
            {"request_type": "create", "entity_type": "Asset",
             "data": {"project": assigned, "code": "hidden-project"}},
        ])
    assert str(error.value) == (
        "API batch() request with index 1 failed.  All requests rolled back.\n"
        "API create() CRUD ERROR #13: Invalid project: project [9000015] "
        "can not be accessed by this user."
    )
    with sqlite3.connect(path) as database:
        assert database.execute(
            "SELECT count(*) FROM Asset WHERE code = ?", ("visible-project-rollback",),
        ).fetchone()[0] == 0


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_task_template_allows_projectless_task_with_hidden_project(permission_clients, kind):
    """Allow a projectless Task made from a TaskTemplate despite Project visibility denial."""
    clients, path = permission_clients
    sg = clients[kind]
    set_read_rules(path, kind, "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None},
        {"id": 47, "allow": False, "parameter_1": "Project"},
    ])
    template = sg.create("TaskTemplate", {"code": f"projectless-{kind}"})
    task = sg.create(
        "Task",
        {"content": f"projectless-{kind}", "task_template": template},
        return_fields=["project"],
    )
    assert task["project"] is None
    set_read_rules(path, kind, "retire_entity", [
        {"id": 14, "allow": True, "parameter_1": None},
        {"id": 55, "allow": False, "parameter_1": "Task"},
    ])
    with pytest.raises(Fault, match="Entity of type Task can not be deleted"):
        sg.delete("Task", task["id"])
    assert sg.delete("TaskTemplate", template["id"])
    assert sg.find_one("Task", [["id", "is", task["id"]]], retired_only=True)


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_create_with_retired_project_and_assignment_rule(permission_clients, kind):
    """Keep retired projects usable without assignment restrictions, as observed."""
    clients, path = permission_clients
    sg = clients[kind]
    project = {"type": "Project", "id": 9000017}
    with sqlite3.connect(path) as database:
        database.execute(
            "INSERT INTO _fake_sg_retired_entities VALUES ('Project', ?)", (project["id"],),
        )
    set_read_rules(path, kind, "see_assigned_projects_only", [
        {"id": 15, "allow": True, "parameter_1": None},
    ])
    with pytest.raises(Fault) as error:
        sg.create("Asset", {"project": project, "code": "retired-project"})
    assert str(error.value) == (
        "API create() CRUD ERROR #13: Invalid project: project [9000017] "
        "can not be accessed by this user."
    )
    set_read_rules(path, kind, "see_assigned_projects_only", [])
    assert sg.create("Asset", {"project": project, "code": "retired-project"})["type"] == "Asset"


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_simple_global_permissions_http(permission_clients, kind):
    """Return cloned advanced and app rules for each role type on GET and POST."""
    clients, path = permission_clients

    def urlopen(request):
        """Open a web page with the caller's session cookie."""
        return web_open(request, clients[kind])

    with sqlite3.connect(path) as database:
        payload = read_permission_catalog(database, kind)
        role = payload["permission_rule_sets"]["synthetic"]
        role["rule_groups"].append({"rule_type": "see_app", "rules": [
            {"id": 67, "allow": True, "parameter_1": "media_app"},
            {"id": 68, "allow": False, "parameter_1": "inbox_app"},
        ]})
        role["rule_groups"].append({"rule_type": "export_csv", "rules": [
            {"id": 69, "allow": True, "parameter_1": None},
        ]})
        advanced = [{"rule_type": "export_csv", "display_name": "export", "allow": False}]
        payload["advanced_permissions"] = {"synthetic": {"permissions": advanced}}
        advanced = [{**advanced[0], "allow": True}]
        write_permission_catalog(database, kind, payload)
    expected = [{
        "set_id": role["set_id"], "code": "synthetic", "display_name": "Synthetic role",
        "permissions": advanced, "see_app_permissions": [
            {"app_code": "inbox_app", "allow": False}, {"app_code": "media_app", "allow": True},
        ],
    }]
    base = clients[kind].base_url
    query = urlencode({"permission_rule_set_entity_type": kind})
    for request in (
        base + "/page/simple_global_permissions?" + query,
        Request(base + "/site/page/simple_global_permissions", data=query.encode()),
    ):
        with urlopen(request) as response:
            assert json.load(response) == expected
    if kind == "HumanUser":
        with urlopen(base + "/page/simple_global_permissions") as response:
            assert json.load(response) == expected
    with pytest.raises(HTTPError) as error:
        urlopen(base + "/page/simple_global_permissions?permission_rule_set_entity_type=Unknown")
    assert error.value.code == 400


NULL_PARAMETERS = {"parameter_2": None, "parameter_3": None, "parameter_4": None, "retrieve_value": None}


def test_get_permissions_http(permission_clients):
    """Return selected cloned rules in input order, including repeated IDs."""
    clients, path = permission_clients

    def urlopen(request):
        """Open a web page with the caller's session cookie."""
        return web_open(request, clients["HumanUser"])

    with sqlite3.connect(path) as database:
        for kind, rule_id in (("HumanUser", 9000101), ("ApiUser", 9000102)):
            payload = read_permission_catalog(database, kind)
            payload["permission_rule_sets"]["synthetic"]["rule_groups"].append({
                "rule_type": "synthetic_rule",
                "rules": [{"id": rule_id, "allow": False, "parameter_1": kind, "extra": "preserved"}],
            })
            write_permission_catalog(database, kind, payload)
    base = clients["HumanUser"].base_url
    ids = [9000102, 999999999, 9000101, 9000102]
    request = Request(base + "/site/page/get_permissions", data=urlencode({"ids": json.dumps(ids)}).encode())
    with urlopen(request) as response:
        assert json.load(response) == [
            {"id": 9000102, "allow": False, "parameter_1": "ApiUser", **NULL_PARAMETERS,
             "extra": "preserved", "rule_type": "synthetic_rule"},
            {"id": 9000101, "allow": False, "parameter_1": "HumanUser", **NULL_PARAMETERS,
             "extra": "preserved", "rule_type": "synthetic_rule"},
            {"id": 9000102, "allow": False, "parameter_1": "ApiUser", **NULL_PARAMETERS,
             "extra": "preserved", "rule_type": "synthetic_rule"},
        ]
    request = Request(base + "/page/get_permissions", data=urlencode({"ids": "1,2"}).encode())
    with pytest.raises(HTTPError) as error:
        urlopen(request)
    assert error.value.code == 400
    assert json.load(error.value) == {"status": "error", "error": "invalid ids"}
    request = Request(base + "/page/get_permissions", data=urlencode({"ids": "1"}).encode())
    with pytest.raises(HTTPError) as error:
        urlopen(request)
    assert error.value.code == 500


def test_set_entity_permissions_http(permission_clients):
    """Upsert entity checkbox rules and apply them to both caller types immediately."""
    clients, _ = permission_clients
    sg = clients["HumanUser"]
    base = sg.base_url

    def set_rule(rule_type, allow):
        """Send one entity checkbox change for the synthetic human role."""
        changes = [{
            "permission_rule_set_code": "synthetic",
            "rule_type": rule_type,
            "entity_type": "Asset",
            "allow": allow,
        }]
        request = Request(
            base + "/site/page/set_permissions",
            data=urlencode({"permission_changes": json.dumps(changes)}).encode(),
        )
        with web_open(request, sg) as response:
            return json.load(response)

    def asset_rule(stored_type):
        """Read the human role's stored rule of one type for Asset."""
        with web_open(base + "/permissions/data/HumanUser", sg) as response:
            role = json.load(response)["permission_rule_sets"]["synthetic"]
        return next(
            rule
            for group in role["rule_groups"]
            if group["rule_type"] == stored_type
            for rule in group["rules"]
            if rule["parameter_1"] == "Asset"
        )

    created = set_rule("see", False)
    # The response is the role as loaded before the request created its rule.
    assert [role["code"] for role in created] == ["synthetic"]
    assert set(created[0]) == {"set_id", "code", "display_name", "rule_groups"}
    assert all(
        rule["parameter_1"] != "Asset"
        for group in created[0]["rule_groups"]
        if group["rule_type"] == "see_entity"
        for rule in group["rules"]
    )
    denied = asset_rule("see_entity")
    with pytest.raises(Fault, match="Entity of type Asset can not be accessed"):
        sg.find_one("Asset", [["id", "is", 9000011]])
    assert clients["ApiUser"].find_one("Asset", [["id", "is", 9000011]])["id"] == 9000011

    updated = set_rule("see", True)
    # Rules updated in place appear with their new values and keep their IDs.
    assert {**denied, "allow": True} in next(
        group["rules"] for group in updated[0]["rule_groups"] if group["rule_type"] == "see_entity"
    )
    assert sg.find_one("Asset", [["id", "is", 9000011]])["id"] == 9000011

    project = {"type": "Project", "id": 9000015}
    set_rule("create", False)
    with pytest.raises(Fault, match="cannot be created by this user"):
        sg.create("Asset", {"project": project, "code": "blocked-by-web-rule"})
    set_rule("create", True)
    assert asset_rule("create_entity")["allow"] is True

    set_rule("retire", False)
    with pytest.raises(Fault, match="can not be deleted by this user"):
        sg.delete("Asset", 9000011)
    set_rule("retire", True)
    assert asset_rule("retire_entity")["allow"] is True


def test_set_permissions_rule_mapping_and_errors(permission_clients):
    """Map every observed change type to stored rules and match the source's errors."""
    clients, path = permission_clients
    sg = clients["HumanUser"]
    base = sg.base_url
    with sqlite3.connect(path) as database:
        payload = read_permission_catalog(database, "HumanUser")
        groups = payload["permission_rule_sets"]["synthetic"]["rule_groups"]
        groups.append({"rule_type": "see_app", "parameter_names": ["app_code"], "rules": [
            {"id": 60, "allow": True, "parameter_1": "media_app"},
        ]})
        groups.append({"rule_type": "see_admin_settings", "parameter_names": ["setting_code"],
                       "rules": [{"id": 61, "allow": False, "parameter_1": "trash"}]})
        groups.append({"rule_type": "import_csv", "parameter_names": ["entity_type"], "rules": []})
        groups.append({"rule_type": "update_field_condition", "rules": [
            {"id": 62, "allow": False, "parameter_1": "Task", "parameter_2": "sg_status_list",
             "retrieve_value": json.dumps({"logical_operator": "and", "conditions": [
                 {"path": "task_assignees", "relation": "is", "values": [0]}]})},
            {"id": 63, "allow": False, "parameter_1": "Note",
             "retrieve_value": json.dumps({"path": "user", "relation": "is", "values": [0]})},
        ]})
        payload["advanced_permissions"] = {"synthetic": {"permissions": [
            {"rule_type": "cannot_see_globalnav", "display_name": "hide global nav", "allow": False},
        ]}}
        write_permission_catalog(database, "HumanUser", payload)

    def send(*changes):
        """Send changes for the synthetic human role and return the JSON response."""
        changes = [{"permission_rule_set_code": "synthetic", **change} for change in changes]
        request = Request(base + "/page/set_permissions",
                          data=urlencode({"permission_changes": json.dumps(changes)}).encode())
        with web_open(request, sg) as response:
            return json.load(response)

    def stored(rule_type, *parameters):
        """Return the synthetic role's rule of a type with exactly these parameters, if any."""
        parameters = (*parameters, None, None, None)[:3]
        with web_open(base + "/permissions/data/HumanUser", sg) as response:
            role = json.load(response)["permission_rule_sets"]["synthetic"]
        matches = [
            rule
            for group in role["rule_groups"]
            if group["rule_type"] == rule_type
            for rule in group["rules"]
            if (rule["parameter_1"], rule["parameter_2"], rule["parameter_3"]) == parameters
        ]
        assert len(matches) <= 1
        return matches[0] if matches else None

    condition = {"path": "code", "relation": "is", "values": ["x"]}
    send(
        {"rule_type": "see_field", "entity_type": "Shot", "field_name": "description", "allow": True},
        {"rule_type": "see_field", "entity_type": "Shot", "field_name": "*"},
        {"rule_type": "see_field", "entity_type": "*", "field_name": "code", "allow": True},
        {"rule_type": "update_field", "entity_type": "Shot", "field_name": "sg_status_list",
         "field_value": "ip", "allow": False},
        {"rule_type": "update_field_generic", "entity_type": None, "allow": False},
        {"rule_type": "see_entity_condition", "entity_type": "Shot", "allow": True,
         "conditions": condition},
        {"rule_type": "retire_entity_condition", "entity_type": "*"},
        {"rule_type": "update_field_condition", "entity_type": "Shot", "field_name": "code",
         "field_value": "v", "conditions": condition},
        {"rule_type": "cannot_see_globalnav", "entity_type": "Shot", "allow": True},
        {"rule_type": "see_app", "app_code": "media_app", "allow": False},
        {"rule_type": "see_admin_settings", "setting_code": "trash", "allow": True},
        {"rule_type": "use_connected_workflow", "workflow_code": "wf", "allow": "true"},
    )
    assert stored("see_field", "Shot", "description")["allow"] is True
    # A missing or non-boolean `allow` stores a denial.
    assert stored("see_field", "Shot")["allow"] is False
    assert stored("see_field", None, "code")["allow"] is True
    assert stored("update_field", "Shot", "sg_status_list", "ip")["allow"] is False
    assert stored("update_field")["allow"] is False
    see_condition = stored("see_entity_condition", "Shot")
    assert see_condition["allow"] is False
    assert json.loads(see_condition["retrieve_value"]) == condition
    assert stored("retire_entity_condition")["retrieve_value"] == "null"
    assert stored("update_field_condition", "Shot", "code", "v")["allow"] is False
    assert stored("cannot_see_globalnav")["allow"] is True
    assert stored("see_app", "media_app")["id"] == 60
    assert stored("see_app", "media_app")["allow"] is False
    assert stored("see_admin_settings", "trash") == {
        "id": 61, "allow": True, "parameter_1": "trash", "parameter_2": None,
        "parameter_3": None, "parameter_4": None, "retrieve_value": None,
    }
    assert stored("use_connected_workflow", "wf")["allow"] is False

    # Upserting a condition replaces it in place.
    first_id = see_condition["id"]
    send({"rule_type": "see_entity_condition", "entity_type": "Shot", "conditions": {"path": "id"}})
    assert stored("see_entity_condition", "Shot") == {**see_condition, "retrieve_value": '{"path":"id"}'}
    assert stored("see_entity_condition", "Shot")["id"] == first_id

    # Status transitions rebuild the field's rules; field-level custom conditions are kept.
    send({"rule_type": "update_field_values", "entity_type": "Task", "field_name": "sg_status_list",
          "update_from": [None, "ip"], "update_to": ["fin", None]})
    custom = [{"path": "task_assignees", "relation": "is", "values": [0]}]
    sources = {"logical_operator": "or", "conditions": [
        {"path": "sg_status_list", "relation": "is", "values": [None]},
        {"path": "sg_status_list", "relation": "is", "values": ["ip"]},
    ]}
    system = {"path": "id", "relation": "is", "values": [-1], "system_field_update_deny_rule": True}
    assert stored("update_field", "Task", "sg_status_list")["allow"] is True
    assert json.loads(stored("update_field_condition", "Task", "sg_status_list")["retrieve_value"]) == {
        "logical_operator": "and", "conditions": [*custom, system],
    }
    for target in ("fin", "$BLANK$"):
        rule = stored("update_field_condition", "Task", "sg_status_list", target)
        assert json.loads(rule["retrieve_value"]) == {
            "logical_operator": "and", "conditions": [*custom, sources],
        }
    send({"rule_type": "update_field_values", "entity_type": "Task", "field_name": "sg_status_list",
          "update_from": ["ip"], "update_to": []})
    assert stored("update_field", "Task", "sg_status_list")["allow"] is False
    assert stored("update_field_condition", "Task", "sg_status_list", "fin") is None
    assert json.loads(stored("update_field_condition", "Task", "sg_status_list")["retrieve_value"]) == {
        "logical_operator": "and", "conditions": custom,
    }
    # An entity-wide condition joins only the target conditions.
    send({"rule_type": "update_field_values", "entity_type": "Note", "field_name": "sg_status_list",
          "update_from": ["opn"], "update_to": ["clsd"]})
    assert json.loads(stored("update_field_condition", "Note", "sg_status_list")["retrieve_value"]) == system
    assert json.loads(stored("update_field_condition", "Note", "sg_status_list", "clsd")["retrieve_value"]) == {
        "logical_operator": "and", "conditions": [
            {"path": "user", "relation": "is", "values": [0]},
            {"logical_operator": "or", "conditions": [
                {"path": "sg_status_list", "relation": "is", "values": ["opn"]}]},
        ],
    }
    # Transition rules are enforced by the API right away.
    with pytest.raises(Fault):
        sg.update("Note", 9000025, {"sg_status_list": "clsd"})

    assert send() == []
    for changes, message in [
        ([{"rule_type": "see", "entity_type": "*", "allow": True}], "Invalid rule type see"),
        ([{"rule_type": "create", "allow": True}], "Invalid rule type create"),
        ([{"rule_type": "bogus", "allow": True}], "Invalid rule type bogus"),
        ([{"rule_type": "see_field_condition", "entity_type": "Shot"}],
         "Invalid rule type see_field_condition"),
        # fake-sg refuses the null-entity condition that breaks the source's field page.
        ([{"rule_type": "update_field_condition", "entity_type": None, "field_name": "code",
           "conditions": {"path": "id", "relation": "is", "values": [1]}}],
         "Invalid rule type update_field_condition"),
        ([{"rule_type": "update_field_condition", "entity_type": "*", "conditions": None}],
         "Invalid rule type update_field_condition"),
        ([{"rule_type": "see_entity", "entity_type": "Shot", "allow": True}],
         "Invalid rule arguments: {}"),
        ([{"rule_type": "import_csv", "entity_type": "Shot", "allow": True}],
         "Invalid rule arguments: {}"),
        ([{"rule_type": "update_field_values", "entity_type": "Asset",
           "field_name": "sg_status_list", "update_from": None, "update_to": []}],
         "no implicit conversion of nil into Array"),
    ]:
        assert send(*changes) == {"error_message": message}

    def raw(value):
        """Send a raw `permission_changes` value."""
        request = Request(base + "/page/set_permissions",
                          data=urlencode({"permission_changes": value}).encode())
        with web_open(request, sg) as response:
            return json.load(response)

    assert raw('[{"rule_type": "see"}]') == {"error_message": "Invalid permission rule set code "}
    assert raw('["x"]') == {"error_message": "Invalid permission rule set code "}
    assert raw('{"a": 1}') == {"error_message": "no implicit conversion of String into Integer"}
    assert raw("not json") == {"error_message": "invalid permission_changes"}

    # Changes before an invalid one stay applied.
    assert send(
        {"rule_type": "see", "entity_type": "Sequence", "allow": False},
        {"rule_type": "bogus"},
    ) == {"error_message": "Invalid rule type bogus"}
    assert stored("see_entity", "Sequence")["allow"] is False


def test_role_management_pages(permission_clients):
    """Create, rename, reset, and retire roles and delete rules like the source's role pages."""
    from fake_sg import start_server

    _, original = permission_clients
    path = original.parent / "roles.sqlite"
    with sqlite3.connect(original) as source, sqlite3.connect(path) as database:
        source.backup(database)
        database.executescript("""
            CREATE TABLE PermissionRuleSet (
                id INTEGER PRIMARY KEY, code TEXT, display_name TEXT, cached_display_name TEXT,
                entity_type TEXT, description TEXT, parent_set__type TEXT, parent_set__id INTEGER
            );
            INSERT INTO _fake_sg_entities (name, official_schema) VALUES ('PermissionRuleSet', '{}');
            INSERT INTO _fake_sg_display_columns
                (entity_type, name, data_type, value_column, entity_type_column, entity_id_column)
                VALUES ('PermissionRuleSet', 'code', 'text', 'code', NULL, NULL),
                       ('PermissionRuleSet', 'display_name', 'text', 'display_name', NULL, NULL),
                       ('PermissionRuleSet', 'cached_display_name', 'text', 'cached_display_name', NULL, NULL),
                       ('PermissionRuleSet', 'entity_type', 'text', 'entity_type', NULL, NULL),
                       ('PermissionRuleSet', 'description', 'text', 'description', NULL, NULL),
                       ('PermissionRuleSet', 'parent_set', 'entity', NULL,
                        'parent_set__type', 'parent_set__id');
            INSERT INTO PermissionRuleSet (id, code, display_name, entity_type)
                VALUES (1, 'synthetic', 'Synthetic role', 'HumanUser'),
                       (2, 'synthetic', 'Synthetic role', 'ApiUser'),
                       (3, 'manager_system_default', 'Manager', 'HumanUser'),
                       (40, 'taken', 'Taken by a record', 'HumanUser');
            UPDATE PermissionRuleSet SET cached_display_name = display_name;
        """)
        payload = read_permission_catalog(database, "HumanUser")
        payload["reset_to_default"].append({
            "set_id": 3, "code": "manager_system_default", "display_name": "Manager",
            "rule_groups": [{"rule_type": "see_entity", "rules": [
                {"id": 30, "allow": False, "parameter_1": "Shot"},
                {"id": 31, "allow": True, "parameter_1": None},
                {"id": 32, "allow": True, "parameter_1": "Asset"},
                {"id": 33, "allow": False, "parameter_1": "Asset"},
            ]}],
        })
        write_permission_catalog(database, "HumanUser", payload)
    sg = Shotgun(f"http://127.0.0.1:{start_server(str(path))}", login="permission-human",
                 password="unchecked")
    base = sg.base_url

    def post(page, fields, expect=200):
        """Post a form to a role page; return the decoded JSON or text body."""
        request = Request(base + page, data=urlencode(fields).encode())
        try:
            with web_open(request, sg) as response:
                status, body = response.status, response.read().decode()
        except HTTPError as error:
            status, body = error.code, error.read().decode()
        assert status == expect, body
        try:
            return json.loads(body)
        except ValueError:
            return body

    def rule_ids(rule_set):
        """List a rule set's rule IDs in response order."""
        return [rule["id"] for group in rule_set["rule_groups"] for rule in group["rules"]]

    def record(set_id, retired=False):
        """Read a role's PermissionRuleSet record through the API."""
        fields = ["code", "display_name", "description", "parent_set", "entity_type"]
        found = sg.find("PermissionRuleSet", [["id", "is", set_id]], fields,
                        retired_only=retired)
        return found[0] if found else None

    def role_of(user):
        """Read a user's assigned role link."""
        value = sg.find_one("HumanUser", [["id", "is", user]], ["permission_rule_set"])
        return value["permission_rule_set"]

    created = post("/permissions/new_group", {
        "set_id": 1, "new_name": "A-B  Ünï (d/e)", "new_description": "about", "entity_type": "ApiUser",
    })
    template_ids = rule_ids(post("/permissions/new_group", {
        "set_id": 1, "new_name": "Probe", "entity_type": "HumanUser"})["rule_set"])
    assert list(created) == [
        "rule_set", "entity_permissions", "app_permissions", "advanced_admin_menu_items",
        "field_permissions", "advanced_permissions", "connected_workflow_permissions",
    ]
    rule_set = created["rule_set"]
    assert list(rule_set) == ["set_id", "code", "display_name", "description", "rule_groups",
                              "parent_set_id"]
    # The code keeps lowercase ASCII letters and digits; the caller type follows the template.
    assert rule_set["code"] == "a_b___n___d_e_"
    assert (rule_set["display_name"], rule_set["description"], rule_set["parent_set_id"]) == (
        "A-B  Ünï (d/e)", "about", 1)
    assert rule_set["set_id"] == 41
    assert len(rule_ids(rule_set)) == len(template_ids)
    assert min(rule_ids(rule_set)) > 31  # New IDs follow every stored rule.
    assert min(template_ids) > max(rule_ids(rule_set))
    assert created["advanced_permissions"]["code"] == "a_b___n___d_e_"
    assert record(41) == {
        "type": "PermissionRuleSet", "id": 41, "code": "a_b___n___d_e_",
        "display_name": "A-B  Ünï (d/e)", "description": "about",
        "parent_set": {"type": "PermissionRuleSet", "id": 1, "name": "Synthetic role"},
        "entity_type": "HumanUser",
    }
    # Taken codes, including record-only ones, get numbered suffixes.
    assert post("/permissions/new_group", {"set_id": 1, "new_name": "Probe"})["rule_set"]["code"] == "probe_1"
    assert post("/permissions/new_group", {"set_id": 1, "new_name": "Taken"})["rule_set"]["code"] == "taken_1"
    for fields, message in (
        ({"set_id": 999, "new_name": "x"}, "Invalid rule set id: 999"),
        ({"set_id": "abc", "new_name": "x"}, "Invalid rule set id: abc"),
        ({"new_name": "x"}, "Invalid rule set id: "),
        ({"set_id": 1, "new_name": ""}, "Role name can't be blank"),
    ):
        assert post("/permissions/new_group", fields, 400) == {"status": "error", "error": message}

    # Rename returns the escaped name; an empty description clears it, a missing one keeps it.
    assert post("/page/rename_permission_group",
                {"set_id": 41, "new_name": "Renamed <b>&", "new_description": "d2"}) == (
        "Renamed &lt;b&gt;&amp;")
    assert post("/page/rename_permission_group", {"set_id": 41, "new_name": "Again"}) == "Again"
    assert (record(41)["code"], record(41)["display_name"], record(41)["description"]) == (
        "a_b___n___d_e_", "Again", "d2")
    assert post("/page/rename_permission_group", {"set_id": "abc", "new_name": "x"}, 400) == {
        "status": "error", "error": "Invalid rule set id: abc"}

    # Reset copies another role's rules, templates included, under new IDs.
    reset = post("/permissions/reset_group", {
        "reset_permission_group_code": "a_b___n___d_e_",
        "copy_permission_group_code": "manager_system_default",
    })
    assert list(reset) == list(created)
    groups = {group["rule_type"]: group["rules"] for group in reset["rule_set"]["rule_groups"]}
    # Copies are numbered in listed order, denials before allows, like the source.
    assert [(rule["allow"], rule["parameter_1"]) for rule in groups["see_entity"]] == [
        (False, "Asset"), (True, "Asset"), (False, "Shot"), (True, None)]
    copied = [rule["id"] for rule in groups["see_entity"]]
    assert copied == sorted(copied) and min(copied) > 33
    assert all(not rules for rule_type, rules in groups.items() if rule_type != "see_entity")
    assert reset["rule_set"]["display_name"] == "Again"
    for fields, code in (
        ({"reset_permission_group_code": "nope", "copy_permission_group_code": "synthetic"}, "nope"),
        ({"reset_permission_group_code": "probe", "copy_permission_group_code": "nope"}, "nope"),
    ):
        assert post("/permissions/reset_group", fields, 400) == {
            "status": "error", "error": f"Invalid rule set code: {code}"}

    # The legacy pages need the admin role code as well as set_permissions.
    legacy = {"set_id": 1, "new_name": "Legacy"}
    denied = {"status": "error", "error": "User doesn't have permission to set permissions."}
    assert post("/page/new_permission_group", legacy, 400) == denied
    with sqlite3.connect(path) as database:
        database.execute("UPDATE _fake_sg_permission_roles SET code = 'admin' WHERE set_id = 1")
    assert list(post("/page/new_permission_group", legacy)) == [
        "set_id", "code", "display_name", "description", "rule_groups", "parent_set_id"]
    assert list(post("/page/reset_permission_group", {
        "reset_permission_group_code": "probe", "copy_permission_group_code": "admin",
    })) == ["set_id", "code", "display_name", "rule_groups"]

    # Rules are deleted in order; an unknown ID stops after earlier deletions.
    first, second, *rest = rule_ids(reset["rule_set"])
    assert post("/page/delete_permission_rule",
                {"permission_rule_ids": json.dumps([first, 99999999, second])}) == {
        "error_message": "Permission Rule not found"}
    with sqlite3.connect(path) as database:
        left = [row[0] for row in database.execute(
            "SELECT id FROM _fake_sg_permission_rules WHERE set_id = 41 ORDER BY id")]
    assert left == [second, *rest]
    for value, message in (
        ("[]", None),
        ("abc", "invalid permission_rule_ids"),
        (None, "invalid permission_rule_ids"),
        ('{"a": 1}', "undefined method 'to_i' for an instance of Array"),
        ("7", "undefined method 'each' for an instance of Integer"),
        ("[[1]]", "undefined method 'to_i' for an instance of Array"),
    ):
        fields = {} if value is None else {"permission_rule_ids": value}
        expected = {"success": "SUCCESS"} if message is None else {"error_message": message}
        assert post("/page/delete_permission_rule", fields) == expected

    # Retiring moves users to another role, or to none for -1, and can repeat.
    with sqlite3.connect(path) as database:
        database.execute("UPDATE HumanUser SET permission_rule_set__type = 'PermissionRuleSet', "
                         "permission_rule_set__id = 41 WHERE id = 9000003")
    assert post("/page/retire_permission_group", {"set_id": 41, "retarget_set_id": 999}, 400) == {
        "status": "error", "error": "Invalid rule set id: 999"}
    assert post("/page/retire_permission_group", {"set_id": 41}, 400) == {
        "status": "error", "error": "Invalid rule set id: "}
    probe = 42
    assert post("/page/retire_permission_group", {"set_id": 41, "retarget_set_id": probe}) == "SUCCESS"
    assert role_of(9000003)["id"] == probe
    assert record(41) is None and record(41, retired=True)["code"] == "a_b___n___d_e_"
    assert post("/page/retire_permission_group", {"set_id": 41, "retarget_set_id": -1}) == "SUCCESS"
    assert post("/page/retire_permission_group", {"set_id": probe, "retarget_set_id": -1}) == "SUCCESS"
    assert role_of(9000003) is None
    assert post("/page/retire_permission_group", {"set_id": 999, "retarget_set_id": -1}, 400) == {
        "status": "error", "error": "Invalid rule set id: 999"}
    with web_open(base + "/permissions/data/HumanUser", sg) as response:
        codes = set(json.load(response)["permission_rule_sets"])
    assert "probe" not in codes and "a_b___n___d_e_" not in codes and "probe_1" in codes
    sg.close()


def test_update_prefs_permissions_payload(permission_clients):
    """Apply the preference page's entity checkbox payload with the source's quirks."""
    clients, _ = permission_clients
    sg = clients["HumanUser"]
    base = sg.base_url

    def send(payload, **prefs):
        """Post update_prefs with a permissions payload; return the status and body."""
        fields = {"pref_type": "site", **prefs}
        fields["permissions"] = payload if isinstance(payload, str) else json.dumps(payload)
        request = Request(base + "/preferences/update_prefs", data=urlencode(fields).encode())
        try:
            with web_open(request, sg) as response:
                return response.status, response.read().decode()
        except HTTPError as error:
            return error.code, error.read().decode()

    def entity_rules():
        """Map the synthetic human role's entity rules to their allow values."""
        with web_open(base + "/permissions/data/HumanUser", sg) as response:
            role = json.load(response)["permission_rule_sets"]["synthetic"]
        return {
            (group["rule_type"], rule["parameter_1"]): rule["allow"]
            for group in role["rule_groups"]
            if group["rule_type"] in ("see_entity", "create_entity", "retire_entity", "update_field")
            for rule in group["rules"]
            if rule.get("parameter_2") is None
        }

    assert send({"Shot": {
        "see": [["synthetic", False]], "create": [["synthetic", "true"]],
        "retire": [["synthetic", 1]], "update_field_generic": [["synthetic", "yes"]],
        "see_field": [["synthetic", True]],
    }}) == (200, " ")
    rules = entity_rules()
    assert (rules[("see_entity", "Shot")], rules[("create_entity", "Shot")],
            rules[("retire_entity", "Shot")], rules[("update_field", "Shot")]) == (
        False, True, True, False)
    # Code-to-value objects work like entry lists, and "*" is stored literally.
    assert send({"*": {"see": {"synthetic": False}}, "Scene": {"see": [["synthetic", True, "x"]]}}) == (
        200, " ")
    rules = entity_rules()
    assert rules[("see_entity", "*")] is False and rules[("see_entity", "Scene")] is True
    assert rules[("see_entity", None)] is True
    # Failures keep earlier entries and skip later ones and the preferences.
    status, _ = send({"Sequence": {"see": [["synthetic", False], ["unknown", False],
                                           ["synthetic", True]]}},
                     hours_per_day="5")
    assert status == 500
    assert entity_rules()[("see_entity", "Sequence")] is False
    assert sg.preferences_read(["hours_per_day"]).get("hours_per_day") != 5
    for payload in ([1], "null", "", {"Level": [1]}, {"Level": {"see": ["synthetic"]}},
                    {"Level": {"see": [["synthetic"]]}}, {"Level": {"see": [["synthetic", None]]}},
                    {"Level": {"see": [["synthetic", ""]]}}, {"Level": {"see": [[1, True]]}}):
        assert send(payload)[0] == 500, payload
    assert ("see_entity", "Level") not in entity_rules()
    assert send("abc") == (400, json.dumps({"status": "error", "error": "Invalid JSON in parameter(s)"},
                                           separators=(",", ":")))
    assert send({}) == (200, " ")
    # The API enforces the edited rules on the next request.
    assert sg.find("Asset", [["id", "is", 9000011]], ["code"])
    assert send({"Asset": {"see": [["synthetic", False]]}}) == (200, " ")
    with pytest.raises(Fault):
        sg.find("Asset", [["id", "is", 9000011]], ["code"])


def test_permissions_for_entity_type_http(permission_clients):
    """Return human-role summaries derived from the rules and reject unknown types."""
    clients, path = permission_clients

    def urlopen(request):
        """Open a web page with the caller's session cookie."""
        return web_open(request, clients["HumanUser"])

    with sqlite3.connect(path) as database:
        payload = read_permission_catalog(database, "HumanUser")
        payload["entity_permissions"] = {
            "synthetic": [{"entity_type": "Asset", "display_name": "Asset", "permissions": {}}],
        }
        write_permission_catalog(database, "HumanUser", payload)
    base = clients["HumanUser"].base_url
    request = Request(base + "/site/page/permissions_for_entity_type", data=urlencode({"entity_type": "Asset"}).encode())
    with urlopen(request) as response:
        assert json.load(response) == [{
            "set_id": 1, "code": "synthetic", "display_name": "Synthetic role",
            "see": True, "create": True, "retire": True, "update_field_generic": True,
        }]
    request = Request(base + "/page/permissions_for_entity_type", data=urlencode({"entity_type": "NoSuchEntity"}).encode())
    with pytest.raises(HTTPError) as error:
        urlopen(request)
    assert error.value.code == 400
    assert json.load(error.value) == {
        "status": "error",
        "error": "Invalid entity type or user doesn't have permission. NoSuchEntity",
    }


def test_permission_summaries_follow_rule_edits(permission_clients):
    """Recompute /permissions/data summaries from the current rules, as the source does.

    The cloned layout (listed entity types, apps, and advanced rule types) is
    kept, while values, role identity, and admin menu items come from the rules.
    """
    clients, path = permission_clients
    sg = clients["HumanUser"]
    base = sg.base_url
    with sqlite3.connect(path) as database:
        payload = read_permission_catalog(database, "HumanUser")
        groups = payload["permission_rule_sets"]["synthetic"]["rule_groups"]
        groups += [
            {"rule_type": "see_admin_settings", "rules": [
                {"id": 31, "allow": True, "parameter_1": "trash"},
                {"id": 30, "allow": False, "parameter_1": "people"},
            ]},
            {"rule_type": "see_app", "rules": [
                {"id": 32, "allow": False, "parameter_1": "media_app"},
                {"id": 33, "allow": True, "parameter_1": "inbox_app"},
            ]},
            {"rule_type": "export_csv", "rules": [{"id": 34, "allow": True, "parameter_1": None}]},
        ]
        update = next(group for group in groups if group["rule_type"] == "update_field")
        update["rules"] += [
            {"id": 36, "allow": False, "parameter_1": "Asset", "parameter_2": "sg_status_list",
             "parameter_3": "$BLANK$"},
            {"id": 35, "allow": False, "parameter_1": "Asset", "parameter_2": "code"},
            {"id": 37, "allow": True, "parameter_1": None, "parameter_2": "description"},
        ]
        groups.append({"rule_type": "see_entity_condition", "rules": [
            {"id": 38, "allow": True, "parameter_1": "Asset", "retrieve_value": "{}"},
        ]})
        layout = {"set_id": 99, "code": "stale", "display_name": "Stale"}
        advanced = [
            {"rule_type": "export_csv", "display_name": "export records", "allow": False},
            {"rule_type": "save_shared_page", "display_name": "save shared pages", "allow": True,
             "restricted": False},
        ]
        payload |= {
            "entity_permissions": {"gone": [
                {"entity_type": "Asset", "display_name": "Asset", "permissions": {}},
                {"entity_type": "Phase", "display_name": "Phase", "permissions": {}},
            ]},
            "connected_workflow_permissions": {
                "gone": {**layout, "use_connected_workflow_permissions": []},
            },
            "app_permissions": {"gone": {
                "crew": {**layout, "permissions": advanced, "booking_permissions": {}},
                "project_timeline": {**layout, "phase_permissions": {}, "see_app_permissions": []},
            }},
            "advanced_permissions": {"gone": {**layout, "permissions": advanced}},
            "advanced_admin_menu_items": {"gone": []},
        }
        write_permission_catalog(database, "HumanUser", payload)

    def data():
        """Read the human permission page as the test caller."""
        with web_open(base + "/permissions/data/HumanUser", sg) as response:
            return json.load(response)

    role = {"set_id": 1, "code": "synthetic", "display_name": "Synthetic role"}
    plain = {"see": True, "create": True, "retire": True, "update_field_generic": True}
    restricted = {"update_field_generic_restricted": "special_rules"}
    asset = {
        **role, **plain, "see_restricted": "special_rules", **restricted,
        "update_field_generic_exceptions": {
            "allow": ["description"], "deny": ["code", "sg_status_list (blank)"],
        },
    }
    phase = {
        **role, **plain, **restricted,
        "update_field_generic_exceptions": {"allow": ["description"], "deny": []},
    }
    flags = [
        {"rule_type": "export_csv", "display_name": "export records", "allow": True},
        {"rule_type": "save_shared_page", "display_name": "save shared pages", "allow": False,
         "restricted": False},
    ]
    apps = [{"app_code": "inbox_app", "allow": True}, {"app_code": "media_app", "allow": False}]
    page = data()
    assert page["entity_permissions"] == {"synthetic": [
        {"entity_type": "Asset", "display_name": "Asset", "permissions": asset},
        {"entity_type": "Phase", "display_name": "Phase", "permissions": phase},
    ]}
    assert page["connected_workflow_permissions"] == {
        "synthetic": {**role, "use_connected_workflow_permissions": []},
    }
    assert page["app_permissions"] == {"synthetic": {
        "crew": {**role, "permissions": flags, "booking_permissions": {**role, **plain, **restricted,
            "update_field_generic_exceptions": {"allow": ["description"], "deny": []}}},
        "project_timeline": {**role, "phase_permissions": phase, "see_app_permissions": apps},
    }}
    assert page["advanced_permissions"] == {"synthetic": {**role, "permissions": flags}}
    assert page["advanced_admin_menu_items"] == {"synthetic": [
        {"setting_code": "people", "allow": False}, {"setting_code": "trash", "allow": True},
    ]}

    changes = [{"permission_rule_set_code": "synthetic", "rule_type": "see",
                "entity_type": "Asset", "allow": False}]
    request = Request(base + "/page/set_permissions",
                      data=urlencode({"permission_changes": json.dumps(changes)}).encode())
    with web_open(request, sg) as response:
        assert response.status == 200
    summary = data()["entity_permissions"]["synthetic"][0]["permissions"]
    assert summary["see"] is False
    request = Request(base + "/page/permissions_for_entity_type",
                      data=urlencode({"entity_type": "Asset"}).encode())
    with web_open(request, sg) as response:
        assert json.load(response) == [summary]

    # Entity names follow display_name_<entity> preferences, sorted like the source.
    with sqlite3.connect(path) as database:
        database.executescript("""
            CREATE TABLE IF NOT EXISTS _fake_sg_site_preferences_data (
                key TEXT PRIMARY KEY, entry_json TEXT NOT NULL);
            INSERT OR REPLACE INTO _fake_sg_site_preferences_data VALUES
                ('display_name_asset', '{"value": "Zebra Prop", "default_value": "Asset"}');
        """)
    assert [(entry["entity_type"], entry["display_name"])
            for entry in data()["entity_permissions"]["synthetic"]] == [
        ("Phase", "Phase"), ("Asset", "Zebra Prop")]


def test_field_permission_summaries_follow_rules_and_schema(permission_clients):
    """Recompute /permissions/fields_data from the role's rules and the current schema.

    The cloned layout lists the fields; values follow the rules as the source
    computes them, removed fields disappear, and new fields are inserted in
    display-name order. A role without its own layout uses another role's.
    """
    clients, path = permission_clients
    sg = clients["HumanUser"]
    base = sg.base_url
    sg.schema_field_create("Asset", "text", "Bravo")

    def field(field_id, name, display_name, **extra):
        """A cloned layout entry with stale permission values."""
        return {"field_id": field_id, "name": name, "display_name": display_name,
                "see": False, "update": False, **extra}

    layout = {
        "Asset": [
            field(1, "code", "Code"),
            field(2, "created_at", "Date Created", update_restricted="read_only"),
            field(3, "description", "Description"),
            field(4, "sg_removed", "Removed"),
            field(5, "sg_status_list", "Status", update_to=[], update_from=[]),
        ],
        "Project": [field(6, "current_user_favorite", "Favorite"), field(7, "name", "Name")],
    }
    with sqlite3.connect(path) as database:
        database.execute(
            "CREATE TABLE _fake_sg_permission_fields (entity_type TEXT PRIMARY KEY, payload TEXT NOT NULL)"
        )
        database.execute(
            "INSERT INTO _fake_sg_permission_fields VALUES ('HumanUser', ?)",
            (json.dumps({"cloned_elsewhere": layout}),),
        )
        payload = read_permission_catalog(database, "HumanUser")
        groups = payload["permission_rule_sets"]["synthetic"]["rule_groups"]
        next(group for group in groups if group["rule_type"] == "see_entity")["rules"] += [
            {"id": 40, "allow": False, "parameter_1": "Project"},
        ]
        next(group for group in groups if group["rule_type"] == "see_field")["rules"] += [
            {"id": 41, "allow": False, "parameter_1": "Asset", "parameter_2": "description"},
        ]
        next(group for group in groups if group["rule_type"] == "update_field")["rules"] += [
            {"id": 43, "allow": False, "parameter_1": "Asset", "parameter_2": "code",
             "parameter_3": "$BLANK$"},
            {"id": 44, "allow": False, "parameter_1": "Project"},
        ]
        transition = {"logical_operator": "or", "conditions": [
            {"path": "sg_status_list", "relation": "is", "values": ["wtg"]},
            {"path": "sg_status_list", "relation": "is", "values": [None]},
        ]}
        groups.append({"rule_type": "update_field_condition", "rules": [
            {"id": 45, "allow": False, "parameter_1": "Asset", "parameter_2": "sg_status_list",
             "parameter_3": "ip", "retrieve_value": json.dumps(transition)},
            {"id": 46, "allow": False, "parameter_1": "Asset", "parameter_2": "sg_status_list",
             "retrieve_value": json.dumps({"values": [-1], "relation": "is",
                                           "system_field_update_deny_rule": True, "path": "id"})},
            {"id": 47, "allow": False, "parameter_1": "Asset", "parameter_2": "description",
             "retrieve_value": json.dumps({"path": "id", "relation": "is", "values": [0]})},
        ]})
        write_permission_catalog(database, "HumanUser", payload)

    with web_open(base + "/permissions/fields_data/HumanUser?rs_ids%5B%5D=1", sg) as response:
        data = json.load(response)
    bravo = next(item for item in sg.schema_field_read("Asset") if item.startswith("sg_bravo"))
    hidden = {"see_restricted": "entity_type_not_visible"}
    assert data == {"synthetic": {
        "Asset": [
            {"field_id": None, "name": bravo, "display_name": "Bravo", "see": True, "update": True},
            {"field_id": 1, "name": "code", "display_name": "Code", "see": True, "update": False,
             "update_restricted": "special_rules",
             "update_exceptions": {"allow": [], "deny": ["code (blank)"]}},
            {"field_id": 2, "name": "created_at", "display_name": "Date Created", "see": True,
             "update": False, "update_restricted": "read_only"},
            {"field_id": 3, "name": "description", "display_name": "Description", "see": False,
             "update": True, "update_restricted": "special_rules"},
            # Schema fields the synthetic layout lacks, without display names.
            {"field_id": None, "name": "sg_assets", "display_name": "sg_assets", "see": True,
             "update": True},
            {"field_id": None, "name": "siblings", "display_name": "siblings", "see": True,
             "update": True},
            {"field_id": 5, "name": "sg_status_list", "display_name": "Status", "see": True,
             "update_to": ["ip"], "update_from": ["wtg", None], "update": True},
        ],
        # The synthetic schema has no Project.current_user_favorite, so it is dropped.
        "Project": [
            {"field_id": 7, "name": "name", "display_name": "Name", "see": True, **hidden,
             "update": False, "update_restricted": "entity_type_not_visible"},
        ],
    }}


class NoRedirect(HTTPRedirectHandler):
    """Report redirects as errors so tests can inspect them."""

    def redirect_request(self, *args, **kwargs):
        """Refuse to follow the redirect."""
        return None


def test_attachment_downloads_check_the_session_caller(permission_clients, tmp_path):
    """Check a session cookie's caller on file downloads, with the source's responses."""
    clients, path = permission_clients
    sg = clients["HumanUser"]
    base = sg.base_url
    upload = tmp_path / "notes.txt"
    upload.write_bytes(b"synthetic contents")
    attachment_id = sg.upload("Asset", 9000011, str(upload))

    def fetch(attachment, cookie=True):
        """Download an Attachment by ID, with or without the caller's session; return status and body."""
        request = Request(f"{base}/file_serve/attachment/{attachment}")
        if cookie is True:
            request.add_header("Cookie", f"_session_id={sg.get_session_token()}")
        elif cookie:
            request.add_header("Cookie", cookie)
        try:
            with build_opener(NoRedirect).open(request) as response:
                return response.status, response.read()
        except HTTPError as error:
            return error.code, error.read()

    assert fetch(attachment_id) == (200, b"synthetic contents")
    assert sg.download_attachment(attachment_id) == b"synthetic contents"
    cookie_handler = sg.get_auth_cookie_handler()
    cookies = {cookie.name: cookie.value for cookie in cookie_handler.cookiejar}
    assert cookies == {"_session_id": sg.get_session_token()}
    with build_opener(cookie_handler).open(f"{base}/file_serve/attachment/{attachment_id}") as response:
        assert response.status == 200
        assert response.read() == b"synthetic contents"
    assert fetch(99999999) == (404, b"ERROR: Attachment not found.")
    # A visible Attachment without stored bytes, like a cloned one.
    assert fetch(9000022) == (404, b"File not found")
    status, _ = fetch(attachment_id, "_session_id=not-a-session")
    assert status == 302
    set_read_rules(path, "HumanUser", "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None},
        {"id": 18, "allow": False, "parameter_1": "Attachment"},
    ])
    assert fetch(attachment_id) == (403, b"User does not have permission to view Attachment.")
    # shotgun_api3 never sends its cookie to a server on an explicit port, so
    # requests without one are served without a caller check.
    assert fetch(attachment_id, cookie=None) == (200, b"synthetic contents")
    assert sg.download_attachment(attachment_id) == b"synthetic contents"
    set_read_rules(path, "HumanUser", "see_entity", [{"id": 10, "allow": True, "parameter_1": None}])
    set_read_rules(path, "HumanUser", "see_entity_condition", [
        {"id": 19, "allow": False, "parameter_1": "Attachment",
         "retrieve_value": json.dumps({"path": "id", "relation": "is", "values": [0]})},
    ])
    assert fetch(attachment_id)[0] == 403
    set_read_rules(path, "HumanUser", "see_entity_condition", [])
    sg.delete("Attachment", attachment_id)
    assert fetch(attachment_id) == (404, b"Attachment deleted.")
    assert fetch(attachment_id, cookie=None) == (404, b"Attachment deleted.")


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_schema_field_and_work_schedule_permissions(permission_clients, kind):
    """Check DisplayColumn rules for schema edits and WorkDayRule creation for schedules."""
    clients, path = permission_clients
    sg = clients[kind]
    allow_all = {"id": 12, "allow": True, "parameter_1": None}
    field = sg.schema_field_create("Asset", "text", "Permission Probe")
    assert sg.schema_field_update("Asset", field, {"description": "allowed"})
    assert sg.work_schedule_update("2026-01-05", False, user={"type": "HumanUser", "id": 9000001})
    set_read_rules(path, kind, "create_entity", [
        allow_all, {"id": 40, "allow": False, "parameter_1": "DisplayColumn"},
        {"id": 44, "allow": False, "parameter_1": "WorkDayRule"},
    ])
    with pytest.raises(Fault, match=r"^API schema_field_create\(\) RuntimeError: "
                                    r"User doesn't have permission to create a Field$"):
        sg.schema_field_create("Asset", "text", "Permission Refused")
    assert "sg_permission_refused" not in sg.schema_field_read("Asset")
    with pytest.raises(Fault, match=r"^Entity of type WorkDayRule cannot be created by this user\.$"):
        sg.work_schedule_update("2026-01-05", False, user={"type": "HumanUser", "id": 9000001})
    # A field-specific rule doesn't govern schema updates; the generic one does.
    set_read_rules(path, kind, "update_field", [
        {"id": 13, "allow": True, "parameter_1": None, "parameter_2": None, "parameter_3": None},
        {"id": 41, "allow": True, "parameter_1": "DisplayColumn", "parameter_2": "description",
         "parameter_3": None},
        {"id": 42, "allow": False, "parameter_1": "DisplayColumn", "parameter_2": None,
         "parameter_3": None},
    ])
    with pytest.raises(Fault, match=r"^API schema_field_update\(\) RuntimeError: "
                                    r"User doesn't have permission to configure Field properties\.$"):
        sg.schema_field_update("Asset", field, {"description": "refused"})
    set_read_rules(path, kind, "retire_entity", [
        {"id": 14, "allow": True, "parameter_1": None},
        {"id": 43, "allow": False, "parameter_1": "DisplayColumn"},
    ])
    with pytest.raises(Fault, match=r"^API schema_field_delete\(\) RuntimeError: "
                                    r"User doesn't have permission to retire a Field$"):
        sg.schema_field_delete("Asset", field)
    assert sg.schema_field_read("Asset", field)[field]["description"]["value"] == "allowed"


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_follow_checks_the_followers_visibility(permission_clients, kind):
    """Refuse follows of records the follower can't see, whoever calls, like the source."""
    clients, path = permission_clients
    sg = clients[kind]
    follower = {"type": "HumanUser", "id": 9000003}
    asset = {"type": "Asset", "id": 9000011}
    with pytest.raises(Fault, match=r"^API follow\(\) entity not found: Asset 9000003$"):
        sg.follow(follower, {"type": "Asset", "id": 99999999})
    assert sg.follow(follower, asset)["followed"] is True
    # The follower's role (the human role) decides, not the caller's.
    set_read_rules(path, "HumanUser", "see_entity_condition", [
        {"id": 50, "allow": False, "parameter_1": "Asset",
         "retrieve_value": json.dumps({"path": "id", "relation": "is", "values": [0]})},
    ])
    with pytest.raises(Fault) as error:
        sg.follow(follower, {"type": "Asset", "id": 9000013})
    assert str(error.value) == "API follow() HumanUser 9000003 doesn't have permission to see  "
    # Unfollowing has no check.
    assert sg.unfollow(follower, asset)["unfollowed"] is True


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_same_level_rule_conflicts_deny(permission_clients, kind):
    """Let the denial win between equally specific allow and deny rules, as the source does."""
    clients, path = permission_clients
    sg = clients[kind]
    set_read_rules(path, kind, "update_field", [
        {"id": 13, "allow": True, "parameter_1": None, "parameter_2": None, "parameter_3": None},
        {"id": 45, "allow": True, "parameter_1": "Asset", "parameter_2": "description",
         "parameter_3": None},
        {"id": 46, "allow": False, "parameter_1": "Asset", "parameter_2": "description",
         "parameter_3": None},
    ])
    with pytest.raises(Fault) as error:
        sg.update("Asset", 9000011, {"description": "conflict"})
    assert str(error.value).startswith(
        "API update() CRUD ERROR #4: The field is not editable for this user: [Asset.description]. "
        "Rule: Synthetic role -- PermissionRule 46: DENY update_field FOR entity_type => Asset, "
        "field_name => description"
    )
    assert sg.update("Asset", 9000011, {"code": "synthetic-asset"})["code"] == "synthetic-asset"
    set_read_rules(path, kind, "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None},
        {"id": 47, "allow": True, "parameter_1": "Asset"},
        {"id": 48, "allow": False, "parameter_1": "Asset"},
    ])
    with pytest.raises(Fault, match="PermissionRule 48: DENY see_entity"):
        sg.find("Asset", [], ["code"])


def test_page_visibility_follows_current_user_can_see(permission_clients):
    """Expand the source's Page condition on its computed current_user_can_see field."""
    from fake_sg import start_server

    _, original = permission_clients
    path = original.parent / "pages.sqlite"
    with sqlite3.connect(original) as source, sqlite3.connect(path) as database:
        source.backup(database)
        database.executescript("""
            ALTER TABLE Page ADD COLUMN admin INTEGER;
            INSERT INTO _fake_sg_display_columns (entity_type, name, data_type, value_column)
                VALUES ('Page', 'admin', 'checkbox', 'admin');
            CREATE TABLE IF NOT EXISTS _fake_sg_site_preferences_data (
                key TEXT PRIMARY KEY, entry_json TEXT NOT NULL);
            INSERT OR REPLACE INTO _fake_sg_site_preferences_data VALUES
                ('use_shots', '{"value": "no", "default_value": "yes"}');
            INSERT INTO Page (id, name, entity_type, admin) VALUES
                (9000040, 'synthetic-asset-page', 'Asset', 0),
                (9000041, 'synthetic-admin-page', 'Asset', 1),
                (9000042, 'synthetic-hidden-type-page', 'Task', 0),
                (9000043, 'synthetic-disabled-type-page', 'Shot', 0),
                (9000044, 'synthetic-untyped-page', NULL, NULL);
        """)
    set_read_rules(path, "HumanUser", "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None}, {"id": 51, "allow": False, "parameter_1": "Task"},
    ])
    set_read_rules(path, "HumanUser", "see_entity_condition", [
        {"id": 52, "allow": False, "parameter_1": "Page",
         "retrieve_value": '{"values":[true],"relation":"is","path":"current_user_can_see"}'},
    ])
    set_read_rules(path, "HumanUser", "admin_ui_access", [])
    sg = Shotgun(f"http://127.0.0.1:{start_server(str(path))}", login="permission-human",
                 password="unchecked")

    def visible():
        """List the synthetic Pages the caller can see."""
        return sorted(page["id"] for page in sg.find("Page", [["id", "greater_than", 9000039]], ["id"]))

    # Admin pages, hidden or disabled entity types, and nothing else are hidden.
    assert visible() == [9000040, 9000044]
    set_read_rules(path, "HumanUser", "admin_ui_access", [{"id": 17, "allow": True, "parameter_1": None}])
    assert visible() == [9000040, 9000041, 9000044]
    sg.close()


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_update_condition_precedence_and_connection_side_effects(permission_clients, kind):
    """Match the source's mix of field rules and entity- and field-level update conditions."""
    clients, path = permission_clients
    sg = clients[kind]
    never = json.dumps({"path": "id", "relation": "is", "values": [0]}, separators=(",", ":"))
    always = json.dumps({"path": "id", "relation": "is_not", "values": [0]}, separators=(",", ":"))
    playlist = sg.create("Playlist", {"code": "synthetic-playlist",
                                      "project": {"type": "Project", "id": 9000015}})
    version = {"type": "Version", "id": 9000027}

    def condition(rule_id, field, raw):
        """Build a stored conditional update rule for Asset."""
        return {"id": rule_id, "allow": False, "parameter_1": "Asset", "parameter_2": field,
                "parameter_3": None, "retrieve_value": raw}

    def refused(field, value):
        """Return the fault text of a refused Asset update."""
        with pytest.raises(Fault) as error:
            sg.update("Asset", 9000011, {field: value})
        return str(error.value)

    prefix = "API update() CRUD ERROR #4: The field is not editable for this user: "
    set_read_rules(path, kind, "update_field", [
        {"id": 13, "allow": True, "parameter_1": None, "parameter_2": None, "parameter_3": None},
        {"id": 61, "allow": True, "parameter_1": "Asset", "parameter_2": "code", "parameter_3": None},
    ])
    # An entity-level condition applies even to a field with its own allow rule.
    set_read_rules(path, kind, "update_field_condition", [condition(60, None, never)])
    assert refused("code", "x") == (
        f"{prefix}[Asset.code]. Rule: Synthetic role -- PermissionRule 60: update_field_condition "
        f"FOR entity_type => Asset, field_name => , field_value => .  RULE: {never}"
    )
    # A field-level condition replaces the entity-level one for its field.
    set_read_rules(path, kind, "update_field_condition", [
        condition(60, None, never), condition(62, "code", always),
    ])
    assert sg.update("Asset", 9000011, {"code": "synthetic-asset"})["code"] == "synthetic-asset"
    set_read_rules(path, kind, "update_field_condition", [
        condition(60, None, always), condition(62, "code", never),
    ])
    assert "PermissionRule 62: update_field_condition" in refused("code", "x")
    # An explicit denial is reported before any condition.
    set_read_rules(path, kind, "update_field", [
        {"id": 13, "allow": True, "parameter_1": None, "parameter_2": None, "parameter_3": None},
        {"id": 63, "allow": False, "parameter_1": "Asset", "parameter_2": "description",
         "parameter_3": None},
    ])
    assert "PermissionRule 63: DENY update_field" in refused("description", "x")
    # Multi-entity updates ignore the Connection's own rules and the other side's update rules.
    set_read_rules(path, kind, "create_entity", [
        {"id": 12, "allow": True, "parameter_1": None},
        {"id": 64, "allow": False, "parameter_1": "PlaylistVersionConnection"},
    ])
    set_read_rules(path, kind, "retire_entity", [
        {"id": 14, "allow": True, "parameter_1": None},
        {"id": 65, "allow": False, "parameter_1": "PlaylistVersionConnection"},
    ])
    set_read_rules(path, kind, "update_field", [
        {"id": 13, "allow": True, "parameter_1": None, "parameter_2": None, "parameter_3": None},
        {"id": 66, "allow": False, "parameter_1": "Version", "parameter_2": None, "parameter_3": None},
    ])
    assert sg.update("Playlist", playlist["id"], {"versions": [version]})["versions"][0]["id"] == 9000027
    assert sg.update("Playlist", playlist["id"], {"versions": []})["versions"] == []


def test_web_pages_require_a_session(permission_clients):
    """Redirect requests without a valid session cookie to the login page, like the source."""
    clients, _ = permission_clients
    base = clients["HumanUser"].base_url
    opener = build_opener(NoRedirect)
    host = base.removeprefix("http://")
    for path, return_path in (
        ("/permissions/data/HumanUser", "%2Fpermissions%2Fdata"),
        ("/permissions/fields_data/HumanUser?rs_ids[]=8", "%2Fpermissions%2Ffields_data%3Frs_ids%5B%5D%3D8"),
        ("/page/simple_global_permissions", "%2Fpage%2Fsimple_global_permissions"),
        ("/preferences/get_prefs", "%2Fpreferences%2Fget_prefs"),
    ):
        for cookie in (None, "_session_id=not-a-session"):
            request = Request(base + path)
            if cookie:
                request.add_header("Cookie", cookie)
            with pytest.raises(HTTPError) as error:
                opener.open(request)
            location = f"http://{host}/user/login?return_path={return_path}"
            assert error.value.code == 302
            assert error.value.headers["Location"] == location
            assert error.value.read().decode() == (
                f'<html><body>You are being <a href="{location}">redirected</a>.</body></html>'
            )


@pytest.mark.parametrize(("method", "path", "expected"), [
    *(("GET", path, (405, b"Method 'GET' is not allowed.")) for path in (
        "/page/get_permissions", "/page/set_permissions", "/page/permissions_for_entity_type",
        "/page/delete_permission_rule", "/page/new_permission_group", "/page/rename_permission_group",
        "/page/reset_permission_group", "/page/retire_permission_group", "/preferences/update_prefs",
    )),
    ("POST", "/permissions/data/HumanUser", (404, b"")),
    ("POST", "/permissions/fields_data/HumanUser?rs_ids[]=1", (404, b"")),
    ("GET", "/permissions/new_group", (302, "/page/index")),
    ("GET", "/permissions/reset_group", (302, "/page/index")),
])
def test_web_pages_reject_other_methods(permission_clients, method, path, expected):
    """Answer the wrong method on each web page as the source does.

    `/page` routes name the method, `/permissions` reads are not found, and the
    `/permissions` role pages redirect to the home page.
    """
    clients, _ = permission_clients
    sg = clients["HumanUser"]
    request = Request(sg.base_url + path, data=b"" if method == "POST" else None, method=method)
    request.add_header("Cookie", f"_session_id={sg.get_session_token()}")
    with pytest.raises(HTTPError) as error:
        build_opener(NoRedirect).open(request)
    status, body = expected
    assert error.value.code == status
    if status == 302:
        assert error.value.headers["Location"].endswith(body)
    else:
        assert error.value.read() == body


def test_get_permissions_bare_integer_is_a_server_error(permission_clients):
    """Fail a bare integer `ids` value with HTTP 500, as the source does."""
    clients, _ = permission_clients
    sg = clients["HumanUser"]
    request = Request(sg.base_url + "/page/get_permissions", data=b"ids=5")
    with pytest.raises(HTTPError) as error:
        web_open(request, sg)
    assert error.value.code == 500


def test_web_pages_check_the_session_callers_role(permission_clients):
    """Refuse role edits and site preferences to callers whose role lacks the governing rule."""
    clients, path = permission_clients
    sg = clients["HumanUser"]
    base = sg.base_url
    change = urlencode({
        "permission_changes": json.dumps([]), "csrf_token": "ignored-like-the-source",
    }).encode()
    with web_open(Request(base + "/page/set_permissions", data=change), sg) as response:
        assert json.load(response) == []
    set_read_rules(path, "HumanUser", "set_permissions", [])
    set_read_rules(path, "HumanUser", "admin_ui_access", [{"id": 17, "allow": False, "parameter_1": None}])
    with web_open(Request(base + "/page/set_permissions", data=change), sg) as response:
        assert json.load(response) == {"error_message": "User doesn't have permission to set permissions."}
    opener = build_opener(NoRedirect)
    request = Request(base + "/preferences/get_prefs")
    request.add_header("Cookie", f"_session_id={sg.get_session_token()}")
    with pytest.raises(HTTPError) as error:
        opener.open(request)
    assert error.value.code == 302
    assert error.value.headers["Location"].endswith(
        "/page/bad_request?json=true&warning%5Bmessage%5D=ERROR%3A+User+does+not+have+permission+to+"
        "access+site+preferences.&warning%5Bmessage_type%5D=page_forbidden"
    )
    update = Request(base + "/preferences/update_prefs", data=b"pref_type=site")
    with pytest.raises(HTTPError) as error:
        web_open(update, sg)
    assert error.value.code == 401
    assert error.value.read() == b" "
    # Other methods: /page routes name the method, /permissions routes are not found.
    with pytest.raises(HTTPError) as error:
        web_open(base + "/page/set_permissions", sg)
    assert (error.value.code, error.value.read()) == (405, b"Method 'GET' is not allowed.")
    with pytest.raises(HTTPError) as error:
        web_open(Request(base + "/permissions/data/HumanUser", data=b""), sg)
    assert error.value.code == 404


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_schema_read_ignores_entity_and_field_visibility_rules(permission_clients, kind):
    """Keep schema metadata visible despite entity, field, and project rules."""
    clients, path = permission_clients
    sg = clients[kind]
    entity_before = sg.schema_entity_read()["Asset"]
    field_before = sg.schema_field_read("Asset", "description")
    assert "description" in field_before
    set_read_rules(path, kind, "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None},
        {"id": 65, "allow": False, "parameter_1": "Asset"},
    ])
    set_read_rules(path, kind, "see_field", [
        {"id": 11, "allow": True, "parameter_1": None, "parameter_2": None},
        {"id": 66, "allow": False, "parameter_1": "Asset", "parameter_2": "description"},
    ])
    set_read_rules(path, kind, "see_assigned_projects_only", [
        {"id": 64, "allow": True, "parameter_1": None},
    ])
    assert sg.schema_entity_read()["Asset"] == entity_before
    assert sg.schema_field_read("Asset", "description") == field_before
    assert "description" in sg.schema_field_read("Asset")


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_multilink_summary_and_search_permissions(permission_clients, kind):
    """Keep hidden project members in summary groups but do not search their names."""
    clients, path = permission_clients
    sg = clients[kind]
    project = [["id", "is", 9000015]]
    set_read_rules(path, kind, "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None},
        {"id": 67, "allow": False, "parameter_1": "HumanUser"},
    ])
    set_read_rules(path, kind, "see_assigned_projects_only", [
        {"id": 64, "allow": True, "parameter_1": None},
    ])
    grouped = sg.summarize(
        "Project", project, [{"field": "id", "type": "record_count"}],
        grouping=[{"field": "users", "type": "exact", "direction": "asc"}],
    )["groups"]
    assert {group["group_value"][0]["id"] for group in grouped} == {9000001, 9000003}
    assert all(group["group_name"] == "" for group in grouped)
    assert all(
        group["group_value"][0]["name"] == ""
        and group["group_value"][0]["valid"] == "valid"
        for group in grouped
    )
    assert sg.text_search("Synthetic human", {"Project": project})["matches"] == []


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_summary_and_search_permissions(permission_clients, kind):
    """Match observed summary and search entity, field, and record visibility."""
    clients, path = permission_clients
    sg = clients[kind]
    scope = [["id", "is", 9000011]]
    summaries = [{"field": "id", "type": "record_count"}]
    assert sg.summarize("Asset", scope, summaries)["summaries"]["id"] == 1
    assert len(sg.text_search("synthetic-asset", {"Asset": scope})["matches"]) == 1

    set_read_rules(path, kind, "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None},
        {"id": 61, "allow": False, "parameter_1": "Asset"},
    ])
    with pytest.raises(Fault) as error:
        sg.summarize("Asset", scope, summaries)
    assert str(error.value) == (
        "Entity of type Asset can not be accessed by this user. "
        "Rule: Synthetic role -- PermissionRule 61: DENY see_entity FOR entity_type => Asset"
    )
    assert sg.text_search("synthetic-asset", {"Asset": scope})["matches"] == []
    linked_search = sg.text_search("synthetic-asset", {"Task": [["id", "is", 9000012]]})
    assert len(linked_search["matches"]) == 1
    task_scope = [["id", "is", 9000012]]
    grouping = [{"field": "entity", "type": "exact", "direction": "asc"}]
    grouped = sg.summarize("Task", task_scope, summaries, grouping=grouping)
    assert grouped["groups"][0]["group_name"] == ""
    assert grouped["groups"][0]["group_value"] == {
        "type": "Asset", "id": 9000011, "name": "", "valid": "valid",
    }
    assert sg.summarize("Task", task_scope, [
        {"field": "entity.Asset.code", "type": "count"},
    ])["summaries"]["entity.Asset.code"] == 1

    set_read_rules(path, kind, "see_entity", [{"id": 10, "allow": True, "parameter_1": None}])
    set_read_rules(path, kind, "see_field", [
        {"id": 11, "allow": True, "parameter_1": None, "parameter_2": None},
        {"id": 62, "allow": False, "parameter_1": "Asset", "parameter_2": "description"},
    ])
    assert sg.summarize("Asset", scope, [{"field": "description", "type": "count"}]) == {
        "summaries": {}, "groups": [],
    }
    assert sg.summarize("Asset", scope, summaries, grouping=[
        {"field": "description", "type": "exact", "direction": "asc"},
    ]) == {"summaries": {"id": 1}, "groups": []}
    filtered = scope + [["description", "is", "not present"]]
    assert sg.summarize("Asset", filtered, summaries)["summaries"]["id"] == 1
    assert sg.text_search("synthetic-asset", {"Asset": filtered})["matches"] == []
    assert sg.summarize("Task", task_scope, [
        {"field": "entity.Asset.description", "type": "count"},
    ])["summaries"] == {}

    set_read_rules(path, kind, "see_field", [{"id": 11, "allow": True, "parameter_1": None}])
    set_read_rules(path, kind, "see_entity_condition", [{
        "id": 63, "allow": False, "parameter_1": "Asset",
        "retrieve_value": json.dumps({"path": "id", "relation": "is", "values": [-1]}),
    }])
    assert sg.summarize("Asset", scope, summaries)["summaries"]["id"] == 0
    assert sg.text_search("synthetic-asset", {"Asset": scope})["matches"] == []
    assert len(sg.text_search("synthetic-asset", {"Task": [["id", "is", 9000012]]})["matches"]) == 1
    grouped = sg.summarize("Task", task_scope, summaries, grouping=grouping)
    assert grouped["groups"][0]["group_value"]["name"] == ""
    set_read_rules(path, kind, "see_entity_condition", [])
    set_read_rules(path, kind, "see_assigned_projects_only", [
        {"id": 64, "allow": True, "parameter_1": None},
    ])
    unassigned = [["id", "is", 9000013]]
    assert sg.summarize("Asset", unassigned, summaries)["summaries"]["id"] == 0
    assert sg.text_search("synthetic-other", {"Asset": unassigned})["matches"] == []
    assert sg.summarize("Asset", scope, summaries)["summaries"]["id"] == 1
    assert len(sg.text_search("synthetic-asset", {"Asset": scope})["matches"]) == 1


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_retirement_permissions_and_batch_rollback(permission_clients, kind):
    """Apply observed retirement, visibility, and conditional rules to both callers."""
    clients, path = permission_clients
    sg = clients[kind]
    asset_id = 9000011
    generic = {"id": 14, "allow": True, "parameter_1": None}
    denied = {"id": 55, "allow": False, "parameter_1": "Asset"}
    set_read_rules(path, kind, "retire_entity", [generic, denied])
    for method, verb in (("delete", "deleted"), ("revive", "revived")):
        with pytest.raises(Fault) as error:
            getattr(sg, method)("Asset", asset_id)
        assert str(error.value) == (
            f"API {method}() CRUD ERROR #4: Entity of type Asset can not be {verb} by this user. "
            "Rule: Synthetic role -- PermissionRule 55: DENY retire_entity FOR entity_type => Asset"
        )
    with pytest.raises(Fault, match="with id=999999999 does not exist"):
        sg.delete("Asset", 999999999)
    with pytest.raises(Fault) as error:
        sg.batch([
            {"request_type": "update", "entity_type": "Asset", "entity_id": asset_id,
             "data": {"code": "rolled-back"}},
            {"request_type": "delete", "entity_type": "Asset", "entity_id": asset_id},
        ])
    assert str(error.value).startswith("API batch() request with index 1 failed.  All requests rolled back.")
    assert sg.find_one("Asset", [["id", "is", asset_id]], ["code"])["code"] == "synthetic-asset"
    set_read_rules(path, kind, "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None},
        {"id": 56, "allow": False, "parameter_1": "Asset"},
    ])
    with pytest.raises(Fault) as error:
        sg.delete("Asset", asset_id)
    assert str(error.value) == (
        "API delete() CRUD ERROR #7: Entity of type Asset can not be accessed by this user. "
        "Rule: Synthetic role -- PermissionRule 56: DENY see_entity FOR entity_type => Asset"
    )
    set_read_rules(path, kind, "see_entity", [{"id": 10, "allow": True, "parameter_1": None}])
    condition = {"path": "code", "relation": "is", "values": ["synthetic-asset"]}
    raw = json.dumps(condition, separators=(",", ":"))
    set_read_rules(path, kind, "retire_entity_condition", [{
        "id": 57, "allow": False, "parameter_1": "Asset", "retrieve_value": raw,
    }])
    with pytest.raises(Fault, match="DENY retire_entity"):
        sg.delete("Asset", asset_id)
    set_read_rules(path, kind, "retire_entity", [generic])
    assert sg.delete("Asset", asset_id)
    assert sg.revive("Asset", asset_id)
    sg.update("Asset", asset_id, {"code": "nonmatching"})
    with pytest.raises(Fault) as error:
        sg.delete("Asset", asset_id)
    assert str(error.value) == (
        f"API delete() CRUD ERROR #4.1: Entity Asset {asset_id} can not be deleted by this user. "
        "Rule: Synthetic role -- PermissionRule 57: retire_entity_condition FOR entity_type => Asset.  "
        f"RULE: {raw}"
    )
    set_read_rules(path, kind, "retire_entity_condition", [])
    assert sg.delete("Asset", asset_id)
    set_read_rules(path, kind, "retire_entity_condition", [{
        "id": 57, "allow": False, "parameter_1": "Asset", "retrieve_value": raw,
    }])
    with pytest.raises(Fault, match=r"revive\(\) CRUD ERROR #4\.1"):
        sg.revive("Asset", asset_id)
    set_read_rules(path, kind, "retire_entity_condition", [])
    assert sg.revive("Asset", asset_id)
    set_read_rules(path, kind, "see_entity_condition", [{
        "id": 58, "allow": False, "parameter_1": "Asset", "retrieve_value": raw,
    }])
    set_read_rules(path, kind, "retire_entity", [generic, denied])
    with pytest.raises(Fault) as error:
        sg.delete("Asset", asset_id)
    assert str(error.value) == "API delete() CRUD ERROR #181: Entity can not be accessed by this user."
    set_read_rules(path, kind, "see_entity_condition", [])
    set_read_rules(path, kind, "retire_entity", [generic])
    assert sg.delete("Asset", asset_id)
    set_read_rules(path, kind, "see_entity_condition", [{
        "id": 58, "allow": False, "parameter_1": "Asset", "retrieve_value": raw,
    }])
    with pytest.raises(Fault) as error:
        sg.revive("Asset", asset_id)
    assert str(error.value) == "API revive() CRUD ERROR #1801: Entity can not be accessed by this user."
    set_read_rules(path, kind, "see_entity_condition", [])
    assert sg.revive("Asset", asset_id)
    set_read_rules(path, kind, "retire_entity", [])
    with pytest.raises(Fault) as error:
        sg.delete("Asset", asset_id)
    assert str(error.value) == (
        "API delete() CRUD ERROR #4: Entity of type Asset can not be deleted by this user."
    )


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_project_retirement_cascade_ignores_child_retirement_rule(permission_clients, kind):
    """Retiring a Project cascades to its Asset even when Asset retirement is denied."""
    clients, path = permission_clients
    sg = clients[kind]
    project = sg.create("Project", {
        "name": f"permission cascade {kind}",
        "code": f"permission-cascade-{kind}",
    })
    asset = sg.create("Asset", {
        "project": project,
        "code": f"permission-cascade-{kind}",
    })
    set_read_rules(path, kind, "retire_entity", [
        {"id": 14, "allow": True, "parameter_1": None},
        {"id": 55, "allow": False, "parameter_1": "Asset"},
    ])
    with pytest.raises(Fault, match="Entity of type Asset can not be deleted"):
        sg.delete("Asset", asset["id"])
    assert sg.delete("Project", project["id"])
    assert sg.find_one("Asset", [["id", "is", asset["id"]]], retired_only=True)


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_asset_retirement_cascade_ignores_child_retirement_rules(permission_clients, kind):
    """Cascade Asset retirement through Task, Version, Note, and Reply despite child denials."""
    clients, path = permission_clients
    sg = clients[kind]
    project = {"type": "Project", "id": 9000015}
    asset = sg.create("Asset", {"project": project, "code": f"cascade-permission-{kind}"})
    task = sg.create("Task", {
        "project": project, "content": f"cascade-permission-{kind}", "entity": asset,
    })
    version = sg.create("Version", {
        "project": project, "code": f"cascade-permission-{kind}", "entity": asset,
    })
    note = sg.create("Note", {
        "project": project, "subject": f"cascade-permission-{kind}", "note_links": [asset],
    })
    reply = sg.create("Reply", {"entity": note, "content": f"cascade-permission-{kind}"})
    set_read_rules(path, kind, "retire_entity", [
        {"id": 14, "allow": True, "parameter_1": None},
        {"id": 55, "allow": False, "parameter_1": "Task"},
        {"id": 56, "allow": False, "parameter_1": "Version"},
        {"id": 57, "allow": False, "parameter_1": "Note"},
        {"id": 58, "allow": False, "parameter_1": "Reply"},
    ])
    with pytest.raises(Fault, match="Entity of type Task can not be deleted"):
        sg.delete("Task", task["id"])
    assert sg.delete("Asset", asset["id"])
    for entity, record in (
        ("Task", task), ("Version", version), ("Note", note), ("Reply", reply),
    ):
        assert sg.find_one(entity, [["id", "is", record["id"]]], retired_only=True)


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_create_toolkit_events_allows_toolkit_event_log_entries(permission_clients, kind):
    """Let `create_toolkit_events` create `Toolkit_` events that `create_entity` denies.

    The reference allowed `Toolkit_` events (case-sensitive, including in
    batches) when only that rule allowed them, refused every event when neither
    rule did, and allowed every event when `create_entity` did.
    """
    clients, path = permission_clients
    sg = clients[kind]
    denial = (
        "API create() CRUD ERROR #7: Entity of type EventLogEntry cannot be created by this user. "
        "Rule: Synthetic role -- PermissionRule 43: DENY create_entity FOR entity_type => EventLogEntry"
    )
    set_read_rules(path, kind, "create_entity", [
        {"id": 12, "allow": True, "parameter_1": None},
        {"id": 43, "allow": False, "parameter_1": "EventLogEntry"},
    ])

    def create(event_type):
        """Create one event and return its type, or the fault text."""
        try:
            return sg.create("EventLogEntry", {"event_type": event_type})["event_type"]
        except Fault as error:
            return str(error)

    set_read_rules(path, kind, "create_toolkit_events", [{"id": 44, "allow": True, "parameter_1": None}])
    assert create("Toolkit_App_Startup") == "Toolkit_App_Startup"
    assert create("toolkit_lower") == denial
    assert create("Probe_Custom_Event") == denial
    batch = sg.batch([{"request_type": "create", "entity_type": "EventLogEntry",
                       "data": {"event_type": "Toolkit_Batch"}}])
    assert batch[0]["event_type"] == "Toolkit_Batch"
    set_read_rules(path, kind, "create_toolkit_events", [{"id": 44, "allow": False, "parameter_1": None}])
    assert create("Toolkit_App_Startup") == denial
    set_read_rules(path, kind, "create_entity", [{"id": 12, "allow": True, "parameter_1": None}])
    assert create("Probe_Custom_Event") == "Probe_Custom_Event"


def tag_ids(path, name):
    """Return active Tag IDs with a name, read straight from SQLite to bypass permissions."""
    with sqlite3.connect(path) as database:
        return [row[0] for row in database.execute(
            "SELECT id FROM Tag WHERE lower(name) = lower(?) AND id NOT IN "
            "(SELECT entity_id FROM _fake_sg_retired_entities WHERE entity_type = 'Tag')",
            (name,),
        )]


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_tag_list_creates_tags_despite_tag_rules(permission_clients, kind):
    """Create and reuse `tag_list` Tags even when the caller can't create or edit Tags.

    The reference created new Tags and reused existing ones case-insensitively,
    in standalone writes and batches, while the caller was denied creating Tags,
    updating `Tag.name`, and seeing `Tag.name`. Updating `Asset.tags` is denied
    only on update; the create ignores that rule, like other update rules.
    """
    clients, path = permission_clients
    sg = clients[kind]
    project = {"type": "Project", "id": 9000015}
    existing = sg.create("Tag", {"name": f"existing-{kind}"})
    set_read_rules(path, kind, "create_entity", [
        {"id": 12, "allow": True, "parameter_1": None},
        {"id": 61, "allow": False, "parameter_1": "Tag"},
    ])
    set_read_rules(path, kind, "update_field", [
        {"id": 13, "allow": True, "parameter_1": None, "parameter_2": None, "parameter_3": None},
        {"id": 62, "allow": False, "parameter_1": "Tag", "parameter_2": "name", "parameter_3": None},
        {"id": 63, "allow": False, "parameter_1": "Asset", "parameter_2": "tags", "parameter_3": None},
    ])
    set_read_rules(path, kind, "see_field", [
        {"id": 11, "allow": True, "parameter_1": None, "parameter_2": None},
        {"id": 64, "allow": False, "parameter_1": "Tag", "parameter_2": "name"},
    ])
    with pytest.raises(Fault, match="Entity of type Tag cannot be created"):
        sg.create("Tag", {"name": f"direct-{kind}"})

    created = sg.create("Asset", {
        "code": "tagged", "project": project, "tag_list": [f"new-{kind}", f"EXISTING-{kind}"],
    })
    # The stored name is returned; the reference's order for several names wasn't checked.
    assert sorted(created["tag_list"]) == [f"existing-{kind}", f"new-{kind}"]
    assert len(tag_ids(path, f"new-{kind}")) == 1
    assert tag_ids(path, f"existing-{kind}") == [existing["id"]]
    batch = sg.batch([{"request_type": "create", "entity_type": "Asset",
                       "data": {"code": "tagged", "project": project, "tag_list": [f"batch-{kind}"]}}])
    assert batch[0]["tag_list"] == [f"batch-{kind}"]

    with pytest.raises(Fault) as error:
        sg.update("Asset", created["id"], {"tag_list": [f"refused-{kind}"]})
    assert str(error.value) == (
        "API update() CRUD ERROR #4: The field is not editable for this user: [Asset.tags]. "
        "Rule: Synthetic role -- PermissionRule 63: DENY update_field FOR entity_type => Asset, "
        "field_name => tags, field_value => "
    )
    # The Tag made before the denial is kept, as on the reference.
    assert len(tag_ids(path, f"refused-{kind}")) == 1

    set_read_rules(path, kind, "see_field", [
        {"id": 11, "allow": True, "parameter_1": None, "parameter_2": None},
        {"id": 65, "allow": False, "parameter_1": "Asset", "parameter_2": "tags"},
    ])
    hidden = sg.create("Asset", {"code": "tagged", "project": project, "tag_list": [f"hidden-{kind}"]})
    assert "tag_list" not in hidden
    assert len(tag_ids(path, f"hidden-{kind}")) == 1


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_tag_list_tags_outlive_failed_standalone_writes(permission_clients, kind):
    """Keep Tags that `tag_list` made when the rest of a standalone write faults.

    The reference kept them after unknown fields, wrong value types, invalid
    projects, and create denials, but rolled them back with a failed batch.
    """
    clients, path = permission_clients
    sg = clients[kind]
    project = {"type": "Project", "id": 9000015}

    def refused(name, **data):
        """Create an Asset with one new tag that must fault, and count that tag's records."""
        with pytest.raises(Fault):
            sg.create("Asset", {"code": "tagged", "project": project, "tag_list": [name], **data})
        return len(tag_ids(path, name))

    assert refused(f"unknown-{kind}", sg_no_such_field=1) == 1
    assert refused(f"type-{kind}", code=5) == 1
    assert refused(f"project-{kind}", project={"type": "Project", "id": 99999999}) == 1
    with pytest.raises(Fault, match=r"request with index 1 failed"):
        sg.batch([
            {"request_type": "create", "entity_type": "Asset",
             "data": {"code": "tagged", "project": project, "tag_list": [f"batch-{kind}"]}},
            {"request_type": "create", "entity_type": "Asset", "data": {"code": 5}},
        ])
    assert tag_ids(path, f"batch-{kind}") == []
    set_read_rules(path, kind, "create_entity", [
        {"id": 12, "allow": True, "parameter_1": None},
        {"id": 42, "allow": False, "parameter_1": "Asset"},
    ])
    assert refused(f"denied-{kind}") == 1


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
@pytest.mark.parametrize("hidden_by", ["rule", "condition"])
def test_multi_entity_links_to_hidden_records_are_not_legal(permission_clients, kind, hidden_by):
    """Refuse multi-entity links to records the caller can't see, like missing records.

    The reference faulted direct `tags` links, `tag_list` names, and `add`
    updates to hidden Tags (keeping a Tag that `tag_list` had just made), but
    accepted an empty list. Single-entity links to hidden records were stored;
    the create result showed them as `None` and the update result echoed them.
    """
    clients, path = permission_clients
    sg = clients[kind]
    project = {"type": "Project", "id": 9000015}
    tag = sg.create("Tag", {"name": f"hidden-{kind}-{hidden_by}"})
    never = json.dumps({"path": "id", "relation": "is", "values": [0]})
    if hidden_by == "rule":
        set_read_rules(path, kind, "see_entity", [
            {"id": 10, "allow": True, "parameter_1": None},
            {"id": 66, "allow": False, "parameter_1": "Tag"},
            {"id": 67, "allow": False, "parameter_1": "Shot"},
        ])
    else:
        set_read_rules(path, kind, "see_entity_condition", [
            {"id": 66, "allow": False, "parameter_1": "Tag", "retrieve_value": never},
            {"id": 67, "allow": False, "parameter_1": "Shot", "retrieve_value": never},
        ])
    create_fault = ("API create() CRUD ERROR #6: Invalid field value, update failed "
                    "[5 - Update failed for [Asset.tags]: Value is not legal.]")
    update_fault = "API update() CRUD ERROR #5: Update failed for [Asset.tags]: Value is not legal."

    def fault_text(call):
        """Return the fault a call raises."""
        with pytest.raises(Fault) as error:
            call()
        return str(error.value)

    assert fault_text(lambda: sg.create("Asset", {"code": "x", "project": project, "tags": [tag]})) == create_fault
    assert fault_text(lambda: sg.update("Asset", 9000011, {"tags": [tag]})) == update_fault
    assert fault_text(lambda: sg.update(
        "Asset", 9000011, {"tags": [tag]}, multi_entity_update_modes={"tags": "add"},
    )) == update_fault
    assert fault_text(lambda: sg.update("Asset", 9000011, {"tag_list": [tag["name"]]})) == update_fault
    new_name = f"new-{kind}-{hidden_by}"
    assert fault_text(lambda: sg.create(
        "Asset", {"code": "x", "project": project, "tag_list": [new_name]},
    )) == create_fault
    assert len(tag_ids(path, new_name)) == 1
    assert sg.create("Asset", {"code": "x", "project": project, "tags": []})["tags"] == []

    with sqlite3.connect(path) as database:
        shot_id = database.execute(
            "INSERT INTO Shot (code, project__type, project__id) VALUES ('hidden', 'Project', 9000015)"
        ).lastrowid
    shot = {"type": "Shot", "id": shot_id}
    task = sg.create("Task", {"content": "linked", "project": project, "entity": shot})
    assert task["entity"] is None
    updated = sg.update("Task", task["id"], {"entity": shot})
    assert (updated["entity"]["type"], updated["entity"]["id"]) == ("Shot", shot_id)
    with sqlite3.connect(path) as database:
        assert database.execute(
            "SELECT entity__type, entity__id FROM Task WHERE id = ?", (task["id"],)
        ).fetchone() == ("Shot", shot_id)


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_other_retirement_cascades_ignore_child_retirement_rules(permission_clients, kind):
    """Cascade and restore Shot, Sequence, Version, Note, Playlist, Task, and Asset children despite denials.

    The reference retired and revived every child below while the caller was
    denied retiring the child types.
    """
    clients, path = permission_clients
    sg = clients[kind]
    project = {"type": "Project", "id": 9000015}
    shot = sg.create("Shot", {"project": project, "code": "cascade rules shot"})
    sequence = sg.create("Sequence", {"project": project, "code": "cascade rules sequence"})
    version = sg.create("Version", {"project": project, "code": "cascade rules", "entity": shot})
    playlist = sg.create("Playlist", {"project": project, "code": "cascade rules", "versions": [version]})
    first = sg.create("Task", {"project": project, "content": "cascade first", "entity": shot})
    second = sg.create("Task", {
        "project": project, "content": "cascade second", "entity": shot, "upstream_tasks": [first],
    })
    note = sg.create("Note", {"project": project, "subject": "cascade rules", "note_links": [version]})
    reply = sg.create("Reply", {"entity": note, "content": "cascade rules"})
    asset = sg.create("Asset", {"project": project, "code": "cascade rules", "shots": [shot]})
    sequence_task = sg.create("Task", {"project": project, "content": "sequence", "entity": sequence})
    connection = sg.find_one("PlaylistVersionConnection", [["playlist", "is", playlist]])
    dependency = sg.find_one("TaskDependency", [["task", "is", second]])
    asset_shot = sg.find_one("AssetShotConnection", [["asset", "is", asset]])
    assert connection and dependency and asset_shot
    cases = [
        ("Note", note, [("Reply", reply)]),
        ("Version", version, [("Note", note), ("Reply", reply)]),
        ("Playlist", playlist, [("PlaylistVersionConnection", connection)]),
        ("Task", first, [("TaskDependency", dependency)]),
        ("Asset", asset, [("AssetShotConnection", asset_shot)]),
        ("Sequence", sequence, [("Task", sequence_task)]),
        ("Shot", shot, [("Task", first), ("Task", second), ("Version", version)]),
    ]
    for parent_kind, parent, children in cases:
        denied = sorted({child_kind for child_kind, _ in children})
        set_read_rules(path, kind, "retire_entity", [
            {"id": 14, "allow": True, "parameter_1": None},
            *({"id": 60 + index, "allow": False, "parameter_1": child_kind}
              for index, child_kind in enumerate(denied)),
        ])
        with pytest.raises(Fault, match=f"Entity of type {denied[0]} can not be deleted"):
            sg.delete(denied[0], next(child["id"] for child_kind, child in children if child_kind == denied[0]))
        assert sg.delete(parent_kind, parent["id"]), parent_kind
        for child_kind, child in children:
            assert sg.find_one(child_kind, [["id", "is", child["id"]]], retired_only=True), (
                parent_kind, child_kind,
            )
        assert sg.revive(parent_kind, parent["id"]), parent_kind
        for child_kind, child in children:
            assert sg.find_one(child_kind, [["id", "is", child["id"]]]), (parent_kind, child_kind)


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_update_project_visibility(permission_clients, kind):
    """Match reference updates moving records into inaccessible projects."""
    clients, path = permission_clients
    sg = clients[kind]
    assigned = {"type": "Project", "id": 9000015}
    unassigned = {"type": "Project", "id": 9000017}
    set_read_rules(path, kind, "see_assigned_projects_only", [
        {"id": 15, "allow": True, "parameter_1": None},
    ])
    with pytest.raises(Fault, match=r"CRUD ERROR #18: Entity can not be accessed"):
        sg.update("Asset", 9000013, {"description": "blocked"})
    with pytest.raises(Fault) as error:
        sg.batch([
            {"request_type": "update", "entity_type": "Asset", "entity_id": 9000011,
             "data": {"project": unassigned}},
            {"request_type": "update", "entity_type": "Asset", "entity_id": 9000011,
             "data": {"description": "blocked"}},
        ])
    assert str(error.value) == (
        "API batch() request with index 1 failed.  All requests rolled back.\n"
        "API update() CRUD ERROR #18: Entity can not be accessed by this user."
    )
    with sqlite3.connect(path) as database:
        assert database.execute(
            "SELECT project__id FROM Asset WHERE id = 9000011",
        ).fetchone()[0] == assigned["id"]
    result = sg.update("Asset", 9000011, {"project": unassigned})
    assert result["project"]["id"] == unassigned["id"]
    assert sg.find_one("Asset", [["id", "is", 9000011]]) is None
    with sqlite3.connect(path) as database:
        assert database.execute(
            "SELECT project__id FROM Asset WHERE id = 9000011",
        ).fetchone()[0] == unassigned["id"]
        database.execute("UPDATE Asset SET project__id = ? WHERE id = 9000011", (assigned["id"],))
    set_read_rules(path, kind, "see_assigned_projects_only", [])
    note = sg.create("Note", {
        "project": assigned, "subject": f"hidden project update {kind}",
    })
    episode = sg.create("Episode", {
        "project": assigned, "code": f"hidden project update {kind}",
    })
    set_read_rules(path, kind, "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None},
        {"id": 47, "allow": False, "parameter_1": "Project"},
    ])
    result = sg.update("Asset", 9000011, {"project": unassigned})
    assert result["project"]["id"] == unassigned["id"]
    assert sg.update("Asset", 9000011, {"description": "allowed"})["description"] == "allowed"
    for entity, record in (("Note", note), ("Episode", episode)):
        result = sg.update(entity, record["id"], {"project": unassigned})
        assert result["project"]["id"] == unassigned["id"]
        assert sg.find_one(entity, [["id", "is", record["id"]]], ["project"])["project"] is None
    with pytest.raises(Fault, match=r"CRUD ERROR #5: Update failed for \[Asset\.project\]: Value is not legal"):
        sg.update("Asset", 9000011, {"project": {"type": "Project", "id": -1}})
    set_read_rules(path, kind, "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None},
        {"id": 48, "allow": False, "parameter_1": "Asset"},
    ])
    hidden_asset = {"type": "Asset", "id": 9000013}
    for _ in range(2):
        assert sg.update("Task", 9000012, {"entity": hidden_asset})["entity"]["id"] == hidden_asset["id"]
    assert sg.find_one("Task", [["id", "is", 9000012]], ["entity"])["entity"] is None
    result = sg.create(
        "Task", {"project": assigned, "entity": hidden_asset, "content": "hidden-link-create"},
        return_fields=["entity"],
    )
    assert result["entity"] is None


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_hidden_task_assignee_write_permissions(permission_clients, kind):
    """Reject explicit inaccessible assignees on create, set, and remove."""
    clients, path = permission_clients
    sg = clients[kind]
    target = {"type": "HumanUser", "id": 9000003}
    sg.update("Task", 9000012, {"task_assignees": [target]})
    set_read_rules(path, kind, "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None},
        {"id": 47, "allow": False, "parameter_1": "HumanUser"},
    ])
    message = "Update failed for [Task.task_assignees]: Value is not legal."
    for mode in ("set", "remove"):
        with pytest.raises(Fault) as error:
            sg.update("Task", 9000012, {"task_assignees": [target]},
                      multi_entity_update_modes={"task_assignees": mode})
        assert str(error.value) == "API update() CRUD ERROR #5: " + message
    with pytest.raises(Fault) as error:
        sg.batch([
            {"request_type": "update", "entity_type": "Task", "entity_id": 9000012,
             "data": {"content": "rolled-back"}},
            {"request_type": "update", "entity_type": "Task", "entity_id": 9000012,
             "data": {"task_assignees": [target]}},
        ])
    assert str(error.value) == (
        "API batch() request with index 1 failed.  All requests rolled back.\n"
        "API update() CRUD ERROR #5: " + message
    )
    assert sg.find_one("Task", [["id", "is", 9000012]], ["content"])["content"] == "synthetic-task"
    with pytest.raises(Fault) as error:
        sg.create("Task", {
            "project": {"type": "Project", "id": 9000015},
            "content": "hidden-assignee-create", "task_assignees": [target],
        })
    assert str(error.value) == (
        "API create() CRUD ERROR #6: Invalid field value, update failed [5 - " + message + "]"
    )
    assert sg.update("Task", 9000012, {"task_assignees": []})["task_assignees"] == []
    set_read_rules(path, kind, "see_entity", [{"id": 10, "allow": True, "parameter_1": None}])
    set_read_rules(path, kind, "see_entity_condition", [{
        "id": 48, "allow": False, "parameter_1": "HumanUser",
        "retrieve_value": json.dumps({"path": "login", "relation": "is", "values": ["permission-human"]}),
    }])
    with pytest.raises(Fault) as error:
        sg.update("Task", 9000012, {"task_assignees": [target]})
    assert str(error.value) == "API update() CRUD ERROR #5: " + message
    assert sg.update("Task", 9000012, {
        "task_assignees": [{"type": "HumanUser", "id": 9000001}],
    })["task_assignees"][0]["id"] == 9000001


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_hidden_multi_entity_targets(permission_clients, kind):
    """Reject hidden multi-link targets on create and all update modes."""
    clients, path = permission_clients
    sg = clients[kind]
    project = {"type": "Project", "id": 9000015}
    asset = {"type": "Asset", "id": 9000011}
    shot_modes = {}
    note_modes = {}
    for mode in ("set", "add", "remove"):
        shot = sg.create("Shot", {"project": project, "code": f"multi-{mode}-{kind}"})
        note = sg.create("Note", {"project": project, "subject": f"multi-{mode}-{kind}"})
        if mode == "remove":
            sg.update("Shot", shot["id"], {"assets": [asset]})
            sg.update("Note", note["id"], {"note_links": [asset]})
        shot_modes[mode] = shot
        note_modes[mode] = note

    set_read_rules(path, kind, "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None},
        {"id": 57, "allow": False, "parameter_1": "Asset"},
    ])
    with pytest.raises(Fault, match=r"Invalid field value, update failed .*Shot\.assets"):
        sg.create("Shot", {"project": project, "code": "hidden-multi-create", "assets": [asset]})
    with pytest.raises(Fault, match=r"Invalid field value, update failed .*Note\.note_links"):
        sg.create("Note", {"project": project, "subject": "hidden-multi-create", "note_links": [asset]})

    for mode in ("set", "add", "remove"):
        with pytest.raises(Fault, match=rf"Update failed for \[Shot\.assets\]: Value is not legal"):
            sg.update(
                "Shot", shot_modes[mode]["id"], {"assets": [asset]},
                multi_entity_update_modes={"assets": mode},
            )
        with pytest.raises(Fault, match=rf"Update failed for \[Note\.note_links\]: Value is not legal"):
            sg.update(
                "Note", note_modes[mode]["id"], {"note_links": [asset]},
                multi_entity_update_modes={"note_links": mode},
            )

    assert sg.update("Shot", shot_modes["remove"]["id"], {"assets": []})["assets"] == []
    assert sg.update("Note", note_modes["remove"]["id"], {"note_links": []})["note_links"] == []
    with pytest.raises(Fault, match=r"Update failed for \[Shot\.assets\]: Value is not legal"):
        sg.batch([
            {"request_type": "update", "entity_type": "Shot",
             "entity_id": shot_modes["set"]["id"], "data": {"code": "rolled-back"}},
            {"request_type": "update", "entity_type": "Shot",
             "entity_id": shot_modes["set"]["id"], "data": {"assets": [asset]}},
        ])
    assert sg.find_one(
        "Shot", [["id", "is", shot_modes["set"]["id"]]], ["code"],
    )["code"] == f"multi-set-{kind}"


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_update_field_permissions_and_batch_rollback(permission_clients, kind):
    """Apply observed field denials to updates, but not to fields supplied on create."""
    clients, path = permission_clients
    sg = clients[kind]
    rules = [
        {"id": 13, "allow": True, "parameter_1": None, "parameter_2": None, "parameter_3": None},
        {"id": 49, "allow": False, "parameter_1": "Asset", "parameter_2": "description", "parameter_3": None},
    ]
    set_read_rules(path, kind, "update_field", rules)
    denial = (
        "API update() CRUD ERROR #4: The field is not editable for this user: [Asset.description]. "
        "Rule: Synthetic role -- PermissionRule 49: DENY update_field FOR "
        "entity_type => Asset, field_name => description, field_value => "
    )
    for value in ("after", "before"):
        with pytest.raises(Fault) as error:
            sg.update("Asset", 9000011, {"description": value})
        assert str(error.value) == denial
    with pytest.raises(Fault, match="Asset.no_such_field doesn't exist"):
        sg.update("Asset", 9000011, {"no_such_field": 1, "description": "after"})
    with pytest.raises(Fault, match="with id=999999999 does not exist"):
        sg.update("Asset", 999999999, {"description": "after"})
    created = sg.create("Asset", {
        "project": {"type": "Project", "id": 9000015},
        "code": "create-with-field-denial", "description": "allowed",
    })
    assert created["description"] == "allowed"
    with pytest.raises(Fault) as error:
        sg.batch([
            {"request_type": "update", "entity_type": "Asset", "entity_id": 9000011,
             "data": {"code": "rolled-back"}},
            {"request_type": "update", "entity_type": "Asset", "entity_id": 9000011,
             "data": {"description": "blocked"}},
        ])
    assert str(error.value) == (
        "API batch() request with index 1 failed.  All requests rolled back.\n" + denial
    )
    assert sg.find_one("Asset", [["id", "is", 9000011]], ["code"])["code"] == "synthetic-asset"
    set_read_rules(path, kind, "update_field", [
        rules[0],
        {"id": 50, "allow": False, "parameter_1": "Asset", "parameter_2": None, "parameter_3": None},
        {"id": 49, "allow": True, "parameter_1": "Asset", "parameter_2": "description", "parameter_3": None},
    ])
    assert sg.update("Asset", 9000011, {"description": "allowed"})["description"] == "allowed"
    with pytest.raises(Fault) as error:
        sg.update("Asset", 9000011, {"code": "blocked"})
    assert str(error.value).endswith(
        "PermissionRule 50: DENY update_field FOR entity_type => Asset, field_name => , field_value => "
    )
    set_read_rules(path, kind, "update_field", [])
    with pytest.raises(Fault) as error:
        sg.update("Asset", 9000011, {"description": "blocked"})
    assert str(error.value) == (
        "API update() CRUD ERROR #4: The field is not editable for this user: [Asset.description]."
    )


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_update_field_visibility_and_conditions(permission_clients, kind):
    """Check visibility before updates and field conditions in request order."""
    clients, path = permission_clients
    sg = clients[kind]
    condition = {"path": "code", "relation": "is", "values": ["synthetic-asset"]}
    raw = json.dumps(condition, separators=(",", ":"))
    set_read_rules(path, kind, "update_field_condition", [{
        "id": 51, "allow": False, "parameter_1": "Asset", "parameter_2": "description",
        "parameter_3": None, "retrieve_value": raw,
    }])
    assert sg.update("Asset", 9000011, {"description": "match"})["description"] == "match"
    with pytest.raises(Fault) as error:
        sg.update("Asset", 9000011, {"code": "nonmatch", "description": "blocked"})
    assert str(error.value) == (
        "API update() CRUD ERROR #4: The field is not editable for this user: [Asset.description]. "
        "Rule: Synthetic role -- PermissionRule 51: update_field_condition FOR "
        f"entity_type => Asset, field_name => description, field_value => .  RULE: {raw}"
    )
    assert sg.find_one("Asset", [["id", "is", 9000011]], ["code"])["code"] == "synthetic-asset"
    sg.update("Asset", 9000011, {"code": "nonmatch"})
    with pytest.raises(Fault):
        sg.update("Asset", 9000011, {"description": "blocked"})
    assert sg.update("Asset", 9000011, {"code": "synthetic-asset", "description": "allowed"})["description"] == "allowed"
    assert sg.update("Asset", 9000011, {"description": "allowed", "code": "nonmatch"})["code"] == "nonmatch"
    sg.update("Asset", 9000011, {"code": "synthetic-asset"})
    self_condition = {"path": "description", "relation": "is", "values": ["allowed"]}
    set_read_rules(path, kind, "update_field_condition", [{
        "id": 51, "allow": False, "parameter_1": "Asset", "parameter_2": "description",
        "parameter_3": None, "retrieve_value": json.dumps(self_condition, separators=(",", ":")),
    }])
    assert sg.update("Asset", 9000011, {"description": "changed"})["description"] == "changed"
    with pytest.raises(Fault):
        sg.update("Asset", 9000011, {"description": "allowed"})
    set_read_rules(path, kind, "see_field", [
        {"id": 11, "allow": True, "parameter_1": None, "parameter_2": None},
        {"id": 52, "allow": False, "parameter_1": "Asset", "parameter_2": "description"},
    ])
    with pytest.raises(Fault) as error:
        sg.update("Asset", 9000011, {"description": "hidden"})
    assert str(error.value) == (
        "API update() CRUD ERROR #2: Invalid field name: field [Asset.description] "
        "does not exist or user does not have access permission."
    )
    set_read_rules(path, kind, "see_field", [{"id": 11, "allow": True, "parameter_1": None, "parameter_2": None}])
    set_read_rules(path, kind, "see_entity_condition", [{
        "id": 53, "allow": False, "parameter_1": "Asset", "retrieve_value": raw,
    }])
    assert sg.update("Asset", 9000011, {"code": "nonmatch"})["code"] == "nonmatch"
    with pytest.raises(Fault) as error:
        sg.update("Asset", 9000011, {"code": "synthetic-asset"})
    assert str(error.value) == "API update() CRUD ERROR #18: Entity can not be accessed by this user."


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_update_status_value_permission(permission_clients, kind):
    """Apply status-specific update rules to the requested value, including unchanged values."""
    clients, path = permission_clients
    sg = clients[kind]
    with sqlite3.connect(path) as database:
        metadata = json.loads(database.execute(
            "SELECT official_schema FROM _fake_sg_display_columns "
            "WHERE entity_type = 'Asset' AND name = 'sg_status_list'",
        ).fetchone()[0])
    default_status = metadata["properties"]["default_value"]["value"]
    assert isinstance(default_status, str)
    with sqlite3.connect(path) as database:
        checkbox_metadata = json.loads(database.execute(
            "SELECT official_schema FROM _fake_sg_display_columns "
            "WHERE entity_type = 'Asset' AND name = 'sg_fake_sg_checkbox'",
        ).fetchone()[0])
    checkbox_default = checkbox_metadata["properties"]["default_value"]["value"]
    set_read_rules(path, kind, "update_field", [
        {"id": 13, "allow": True, "parameter_1": None, "parameter_2": None, "parameter_3": None},
        {"id": 61, "allow": False, "parameter_1": "Asset",
         "parameter_2": "sg_fake_sg_checkbox", "parameter_3": None},
    ])
    created_with_checkbox_default = sg.create("Asset", {
        "project": {"type": "Project", "id": 9000015},
        "code": "create-with-denied-checkbox-default",
    }, return_fields=["sg_fake_sg_checkbox"])
    assert created_with_checkbox_default["sg_fake_sg_checkbox"] == checkbox_default
    with pytest.raises(Fault):
        sg.update("Asset", created_with_checkbox_default["id"], {
            "sg_fake_sg_checkbox": checkbox_default,
        })

    set_read_rules(path, kind, "update_field", [
        {"id": 13, "allow": True, "parameter_1": None, "parameter_2": None, "parameter_3": None},
        {"id": 54, "allow": False, "parameter_1": "Asset", "parameter_2": "sg_status_list", "parameter_3": "ip"},
    ])
    with pytest.raises(Fault) as error:
        sg.update("Asset", 9000011, {"sg_status_list": "ip"})
    assert str(error.value).endswith(
        "PermissionRule 54: DENY update_field FOR entity_type => Asset, "
        "field_name => sg_status_list, field_value => ip"
    )
    sg.update("Asset", 9000011, {"sg_status_list": "fin"})
    created = sg.create("Asset", {
        "project": {"type": "Project", "id": 9000015}, "code": "status-create", "sg_status_list": "ip",
    })
    with pytest.raises(Fault):
        sg.update("Asset", created["id"], {"sg_status_list": "ip"})

    set_read_rules(path, kind, "update_field", [
        {"id": 13, "allow": True, "parameter_1": None, "parameter_2": None, "parameter_3": None},
        {"id": 62, "allow": False, "parameter_1": "Asset",
         "parameter_2": "sg_status_list", "parameter_3": default_status},
    ])
    created_with_default = sg.create("Asset", {
        "project": {"type": "Project", "id": 9000015},
        "code": "create-with-denied-default",
    }, return_fields=["sg_status_list"])
    assert created_with_default["sg_status_list"] == default_status
    with pytest.raises(Fault):
        sg.update("Asset", created_with_default["id"], {"sg_status_list": default_status})


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_update_status_transition_condition(permission_clients, kind):
    """Match transition conditions against the old status for human and script callers."""
    clients, path = permission_clients
    sg = clients[kind]
    condition = {"logical_operator": "or", "conditions": [
        {"path": "sg_status_list", "relation": "is", "values": ["wtg"]},
    ]}
    raw = json.dumps(condition, separators=(",", ":"))
    set_read_rules(path, kind, "update_field_condition", [
        {"id": 59, "allow": False, "parameter_1": "Asset", "parameter_2": "sg_status_list",
         "parameter_3": "ip", "retrieve_value": raw},
        {"id": 60, "allow": False, "parameter_1": "Asset", "parameter_2": "sg_status_list",
         "parameter_3": None, "retrieve_value": json.dumps({
             "path": "id", "relation": "is", "values": [-1], "system_field_update_deny_rule": True,
         }, separators=(",", ":"))},
    ])
    with sqlite3.connect(path) as database:
        database.execute("UPDATE Asset SET sg_status_list = 'wtg' WHERE id = 9000011")
    assert sg.update("Asset", 9000011, {"sg_status_list": "ip"})["sg_status_list"] == "ip"
    with pytest.raises(Fault):
        sg.update("Asset", 9000011, {"sg_status_list": "fin"})
    with sqlite3.connect(path) as database:
        database.execute("UPDATE Asset SET sg_status_list = 'fin' WHERE id = 9000011")
    with pytest.raises(Fault) as error:
        sg.update("Asset", 9000011, {"sg_status_list": "ip"})
    assert str(error.value).endswith(
        "PermissionRule 59: update_field_condition FOR entity_type => Asset, "
        f"field_name => sg_status_list, field_value => ip.  RULE: {raw}"
    )


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_read_permissions_on_entities_fields_and_dotted_paths(permission_clients, kind):
    """Match the reference site's entity denials, field omission, and dotted filters."""
    clients, path = permission_clients
    sg = clients[kind]
    asset_filter = [["id", "is", 9000011]]
    task_filter = [["id", "is", 9000012]]
    fields = ["entity", "entity.Asset.code", "entity.Asset.sg_fake_sg_text"]
    assert sg.find_one("Asset", asset_filter, ["code", "sg_fake_sg_text"])["sg_fake_sg_text"] == "match"

    set_read_rules(path, kind, "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None},
        {"id": 42, "allow": False, "parameter_1": "Asset"},
    ])
    with pytest.raises(Fault) as error:
        sg.find("Asset", asset_filter, ["code"])
    assert str(error.value) == (
        "API read() CRUD ERROR #1: Entity of type Asset can not be accessed by this user. "
        "Rule: Synthetic role -- PermissionRule 42: DENY see_entity FOR entity_type => Asset"
    )
    row = sg.find_one("Task", task_filter, fields)
    assert {field: row[field] for field in fields} == dict.fromkeys(fields)
    assert sg.find_one("Task", task_filter + [["entity.Asset.sg_fake_sg_text", "is", "match"]])
    assert not sg.find_one("Task", task_filter + [["entity.Asset.sg_fake_sg_text", "is", "not-match"]])

    set_read_rules(path, kind, "see_entity", [{"id": 10, "allow": True, "parameter_1": None}])
    set_read_rules(path, kind, "see_field", [
        {"id": 11, "allow": True, "parameter_1": None, "parameter_2": None},
        {"id": 43, "allow": False, "parameter_1": "Asset", "parameter_2": "sg_fake_sg_text"},
    ])
    assert "sg_fake_sg_text" not in sg.find_one("Asset", asset_filter, ["sg_fake_sg_text"])
    assert "entity.Asset.sg_fake_sg_text" not in sg.find_one("Task", task_filter, fields)
    assert sg.find_one("Asset", asset_filter + [["sg_fake_sg_text", "is", "not-match"]])
    assert sg.find_one("Task", task_filter + [["entity.Asset.sg_fake_sg_text", "is", "not-match"]])
    group = {"filter_operator": "any", "filters": [
        ["sg_fake_sg_text", "is", "match"], ["code", "is", "not-match"],
    ]}
    assert not sg.find_one("Asset", asset_filter + [group])
    set_read_rules(path, kind, "see_field", [
        {"id": 11, "allow": True, "parameter_1": None, "parameter_2": None},
        {"id": 43, "allow": False, "parameter_1": "Asset", "parameter_2": None},
        {"id": 44, "allow": True, "parameter_1": "Asset", "parameter_2": "sg_fake_sg_text"},
    ])
    result = sg.find_one("Asset", asset_filter, ["code", "sg_fake_sg_text"])
    assert "code" not in result and result["sg_fake_sg_text"] == "match"
    set_read_rules(path, kind, "see_field", [
        {"id": 11, "allow": True, "parameter_1": None, "parameter_2": None},
        {"id": 48, "allow": False, "parameter_1": "Task", "parameter_2": "entity"},
    ])
    row = sg.find_one("Task", task_filter, fields)
    assert all(field not in row for field in fields)
    assert sg.find_one("Task", task_filter + [["entity.Asset.sg_fake_sg_text", "is", "not-match"]])


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_read_permission_validation_precedence(permission_clients, kind):
    """Validate filters before permissions, but ignore deferred errors on hidden fields."""
    clients, path = permission_clients
    sg = clients[kind]
    base = [["id", "is", 9000011]]
    set_read_rules(path, kind, "see_field", [
        {"id": 11, "allow": True, "parameter_1": None, "parameter_2": None},
        {"id": 43, "allow": False, "parameter_1": "Asset", "parameter_2": "description"},
        {"id": 44, "allow": False, "parameter_1": "Asset", "parameter_2": "task_template"},
    ])
    with pytest.raises(Fault, match="doesn't support 'bad_operator'"):
        sg.find("Asset", base + [["description", "bad_operator", "x"]])
    with pytest.raises(Fault, match=r"expected \[String, NilClass\].*Integer"):
        sg.find("Asset", base + [["description", "contains", 123]])
    assert sg.find_one("Asset", base + [["description", "starts_with", None]])
    task = [["id", "is", 9000012]]
    assert sg.find_one("Task", task + [["entity.Asset.description", "starts_with", None]])
    with pytest.raises(Fault, match="doesn't support 'bad_operator'"):
        sg.find("Task", task + [["entity.Asset.description", "bad_operator", "x"]])
    assert sg.find_one("Asset", base + [["task_template", "in", [{"type": "Asset", "id": 9000011}]]])
    with pytest.raises(Fault, match=r"CRUD ERROR #10"):
        sg.find("Asset", base + [["description", "starts_with", None], ["code", "starts_with", None]])
    set_read_rules(path, kind, "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None},
        {"id": 42, "allow": False, "parameter_1": "Asset"},
    ])
    with pytest.raises(Fault, match="doesn't support 'bad_operator'"):
        sg.find("Asset", base + [["code", "bad_operator", "x"]])
    for filters in (
        [["code", "starts_with", None]],
        [["project", "in", [{"type": "Asset", "id": 9000011}]]],
    ):
        with pytest.raises(Fault, match=r"CRUD ERROR #1: Entity of type Asset can not be accessed"):
            sg.find("Asset", base + filters)


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_conditional_and_multi_link_visibility(permission_clients, kind):
    """Apply observed conditional visibility to records and linked results, not dotted filters."""
    clients, path = permission_clients
    sg = clients[kind]
    condition = {"path": "code", "relation": "is", "values": ["synthetic-asset"]}
    set_read_rules(path, kind, "see_entity_condition", [{
        "id": 44, "allow": False, "parameter_1": "Asset",
        "retrieve_value": json.dumps(condition),
    }])
    assert sg.find_one("Asset", [["id", "is", 9000011]])
    assert not sg.find_one("Asset", [["id", "is", 9000013]])
    visible = sg.find_one("Task", [["id", "is", 9000012]], ["entity", "entity.Asset.code"])
    hidden = sg.find_one("Task", [["id", "is", 9000014]], ["entity", "entity.Asset.code"])
    assert visible["entity"]["id"] == 9000011
    assert visible["entity.Asset.code"] == "synthetic-asset"
    assert hidden["entity"] is None
    assert hidden["entity.Asset.code"] is None
    assert sg.find_one("Task", [["id", "is", 9000014], ["entity.Asset.code", "is", "synthetic-other"]])

    set_read_rules(path, kind, "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None},
        {"id": 45, "allow": False, "parameter_1": "HumanUser"},
    ])
    assert sg.find_one("Project", [["id", "is", 9000015]], ["users"])["users"] == []


@pytest.mark.parametrize(("kind", "own", "other"), [
    ("HumanUser", 9000011, 9000013),
    ("ApiUser", 9000013, 9000011),
])
def test_current_user_condition_for_human_and_script(permission_clients, kind, own, other):
    """Resolve the reference token to either kind of actual caller."""
    clients, path = permission_clients
    condition = {
        "path": "created_by", "relation": "is",
        "values": [{"type": "HumanUser", "id": 0, "valid": "logged_in_user_token"}],
    }
    set_read_rules(path, kind, "see_entity_condition", [{
        "id": 44, "allow": False, "parameter_1": "Asset",
        "retrieve_value": json.dumps(condition),
    }])
    assert clients[kind].find_one("Asset", [["id", "is", own]])
    assert not clients[kind].find_one("Asset", [["id", "is", other]])


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_current_user_field_tokens_are_literal_in_single_links(permission_clients, kind):
    """Match the reference site's literal field-token IDs, including mixed values."""
    clients, path = permission_clients
    sg = clients[kind]
    projects_token = {
        "type": "HumanUser", "id": 0, "valid": "logged_in_user_token.projects",
        "name": "logged_in_user_token.projects",
    }
    cases = [
        ("is", [projects_token], [False, False]),
        ("is_not", [projects_token], [True, True]),
        ("in", [projects_token, {"type": "Project", "id": 9000017}], [False, True]),
        ("is", [{"type": "Project", "id": 9000017,
                 "valid": "logged_in_user_token.projects"}], [False, True]),
    ]
    for relation, values, expected in cases:
        condition = {"path": "project", "relation": relation, "values": values}
        set_read_rules(path, kind, "see_entity_condition", [{
            "id": 44, "allow": False, "parameter_1": "Asset",
            "retrieve_value": json.dumps(condition),
        }])
        assert [bool(sg.find_one("Asset", [["id", "is", entity_id]]))
                for entity_id in (9000011, 9000013)] == expected

    for task_id, expected in ((9000012, False), (9000014, True)):
        task_filter = [["id", "is", task_id]]
        row = sg.find_one("Task", task_filter, ["entity", "entity.Asset.code"])
        assert (row["entity"] is not None) == expected
        assert (row["entity.Asset.code"] is not None) == expected
        code = "synthetic-asset" if task_id == 9000012 else "synthetic-other"
        assert sg.find_one("Task", task_filter + [["entity.Asset.code", "is", code]])

    for relation, expected in (("is", False), ("is_not", True)):
        condition = {"path": "project", "relation": relation, "values": [projects_token]}
        set_read_rules(path, kind, "see_entity_condition", [{
            "id": 44, "allow": False, "parameter_1": "Attachment",
            "retrieve_value": json.dumps(condition),
        }])
        assert bool(sg.find_one("Attachment", [["id", "is", 9000022]])) == expected

    condition = {
        "path": "department", "relation": "is",
        "values": [{"type": "Department", "id": 9000030,
                    "valid": "logged_in_user_token.department"}],
    }
    set_read_rules(path, kind, "see_entity_condition", [{
        "id": 44, "allow": False, "parameter_1": "HumanUser",
        "retrieve_value": json.dumps(condition),
    }])
    assert not sg.find_one("HumanUser", [["id", "is", 9000001]])
    assert sg.find_one("HumanUser", [["id", "is", 9000003]])


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_current_user_field_tokens_are_literal_in_multi_links(permission_clients, kind):
    """Compare field tokens as literal values in positive, negative, and mixed multi-link rules."""
    clients, path = permission_clients
    sg = clients[kind]
    token = {"type": "HumanUser", "id": 0, "valid": "logged_in_user_token.projects"}
    positive = {"type": "HumanUser", "id": 9000001, "valid": token["valid"]}
    cases = [
        ("is", [token], [False, False]),
        ("is", [positive], [True, False]),
        ("is_not", [positive], [False, True]),
        ("in", [token, {"type": "HumanUser", "id": 9000001}], [True, False]),
        ("is", [{"type": "HumanUser", "id": 9000001,
                 "valid": "logged_in_user_token.groups"}], [True, False]),
        ("is", [{"type": "HumanUser", "id": 9000001,
                 "valid": "logged_in_user_token.id"}], [True, False]),
        ("is", [{"type": "HumanUser", "id": 9000001,
                 "valid": "logged_in_user_token.fake_sg_unrecognized"}], [True, False]),
    ]
    for relation, values, expected in cases:
        condition = {"path": "users", "relation": relation, "values": values}
        set_read_rules(path, kind, "see_entity_condition", [{
            "id": 44, "allow": False, "parameter_1": "Project",
            "retrieve_value": json.dumps(condition),
        }])
        assert [bool(sg.find_one("Project", [["id", "is", entity_id]]))
                for entity_id in (9000015, 9000017)] == expected


@pytest.mark.parametrize(("kind", "own_id", "other_id", "own_row", "other_row"), [
    ("HumanUser", 9000001, 9000002, 9000032, 9000033),
    ("ApiUser", 9000002, 9000001, 9000033, 9000032),
])
def test_current_user_id_token_in_numeric_conditions(permission_clients, kind, own_id, other_id, own_row, other_row):
    """Resolve a sole zero ID sentinel, but keep nonzero and multi-value inputs literal."""
    clients, path = permission_clients
    sg = clients[kind]
    cases = [
        ("is", [0], [False, True, False]),
        ("is_not", [0], [True, False, True]),
        ("in", [0], [False, True, False]),
        ("not_in", [0], [True, False, True]),
        ("is", [other_id], [False, False, True]),
        ("in", [0, other_id], [True, False, True]),
    ]
    for relation, values, expected in cases:
        numeric = {
            "path": "sg_fake_sg_number", "valid": "logged_in_user_token.id",
            "relation": relation, "values": values,
        }
        condition = {"logical_operator": "and", "conditions": [
            numeric, {"path": "sg_fake_sg_text", "relation": "is", "values": ["token"]},
        ]}
        set_read_rules(path, kind, "see_entity_condition", [{
            "id": 44, "allow": False, "parameter_1": "Asset",
            "retrieve_value": json.dumps(condition),
        }])
        assert [bool(sg.find_one("Asset", [["id", "is", entity_id]]))
                for entity_id in (9000031, own_row, other_row)] == expected

    condition = {"path": "id", "valid": "logged_in_user_token.id", "relation": "is", "values": [0]}
    set_read_rules(path, kind, "see_entity_condition", [{
        "id": 44, "allow": False, "parameter_1": "HumanUser",
        "retrieve_value": json.dumps(condition),
    }])
    assert bool(sg.find_one("HumanUser", [["id", "is", 9000001]])) == (own_id == 9000001)
    assert not sg.find_one("HumanUser", [["id", "is", 9000003]])


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_unverified_current_user_field_condition_fails_explicitly(permission_clients, kind):
    """Do not assume caller-field tokens on condition objects resolve like link values."""
    clients, path = permission_clients
    condition = {
        "path": "project", "relation": "is", "valid": "logged_in_user_token.groups",
        "values": [{"type": "HumanUser", "id": 0}],
    }
    set_read_rules(path, kind, "see_entity_condition", [{
        "id": 44, "allow": False, "parameter_1": "Asset",
        "retrieve_value": json.dumps(condition),
    }])
    with pytest.raises(Fault, match="current-user field token is not implemented"):
        clients[kind].find("Asset", [])


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_hidden_second_hop_is_null_but_still_filterable(permission_clients, kind):
    """Keep the first link while hiding a denied entity at the second hop."""
    clients, path = permission_clients
    sg = clients[kind]
    set_read_rules(path, kind, "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None},
        {"id": 47, "allow": False, "parameter_1": "Project"},
    ])
    filters = [["id", "is", 9000012]]
    row = sg.find_one("Task", filters, [
        "entity", "entity.Asset.code", "entity.Asset.project", "entity.Asset.project.Project.name",
    ])
    assert row["entity"]["id"] == 9000011
    assert row["entity.Asset.code"] == "synthetic-asset"
    assert row["entity.Asset.project"] is None
    assert row["entity.Asset.project.Project.name"] is None
    assert sg.find_one("Task", filters + [["entity.Asset.project.Project.name", "is", "synthetic-project"]])
    assert not sg.find_one("Task", filters + [["entity.Asset.project.Project.name", "is", "not-matching"]])


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_hidden_intermediate_field_is_omitted_and_filter_ignored(permission_clients, kind):
    """Omit a denied intermediate link and all returned or filtered paths through it."""
    clients, path = permission_clients
    sg = clients[kind]
    set_read_rules(path, kind, "see_field", [
        {"id": 11, "allow": True, "parameter_1": None, "parameter_2": None},
        {"id": 49, "allow": False, "parameter_1": "Asset", "parameter_2": "sg_fake_sg_entity"},
    ])
    filters = [["id", "is", 9000012]]
    fields = ["entity.Asset.sg_fake_sg_entity", "entity.Asset.sg_fake_sg_entity.Asset.code"]
    row = sg.find_one("Task", filters, fields)
    assert all(field not in row for field in fields)
    assert sg.find_one("Task", filters + [[fields[1], "is", "synthetic-other"]])
    assert sg.find_one("Task", filters + [[fields[1], "is", "not-matching"]])


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_hidden_field_is_ignored_when_sorting(permission_clients, kind):
    """Ignore a denied sort key while retaining allowed keys for both caller types."""
    clients, path = permission_clients
    set_read_rules(path, kind, "see_field", [
        {"id": 11, "allow": True, "parameter_1": None, "parameter_2": None},
        {"id": 50, "allow": False, "parameter_1": "Asset", "parameter_2": "code"},
    ])
    sg = clients[kind]
    filters = [["id", "in", [9000011, 9000013]]]
    denied = {"field_name": "code", "direction": "desc"}
    rows = sg.find("Asset", filters, ["code"], order=[denied])
    assert [row["id"] for row in rows] == [9000011, 9000013]
    assert all("code" not in row for row in rows)
    rows = sg.find("Asset", filters, order=[denied, {"field_name": "id", "direction": "desc"}])
    assert [row["id"] for row in rows] == [9000013, 9000011]


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_assigned_projects_limit_reads_and_linked_values(permission_clients, kind):
    """Apply the reference project's membership rules to direct and linked reads."""
    clients, path = permission_clients
    set_read_rules(path, kind, "see_assigned_projects_only", [
        {"id": 46, "allow": True, "parameter_1": None},
    ])
    sg = clients[kind]
    for entity in ("Project", "Asset", "Task", "Version"):
        ids = {"Project": (9000015, 9000017), "Asset": (9000011, 9000013),
               "Task": (9000012, 9000014), "Version": (9000027, 9000028)}[entity]
        assert sg.find_one(entity, [["id", "is", ids[0]]])
        assert not sg.find_one(entity, [["id", "is", ids[1]]])
    fields = ["sg_fake_sg_entity", "sg_fake_sg_entity.Asset.code"]
    row = sg.find_one("Asset", [["id", "is", 9000011]], fields)
    assert all(row[field] is None for field in fields)
    task = [["id", "is", 9000012]]
    path_field = "entity.Asset.sg_fake_sg_entity.Asset.code"
    assert sg.find_one("Task", task + [[path_field, "is", "synthetic-other"]])
    assert not sg.find_one("Task", task + [[path_field, "is", "not-matching"]])
    user = sg.find_one("HumanUser", [["id", "is", 9000003]], ["projects"])
    assert [project["id"] for project in user["projects"]] == [9000015]
    assert sg.find_one("Attachment", [["id", "is", 9000022]])
    assert sg.find_one("Attachment", [["id", "is", 9000023]])
    assert not sg.find_one("Attachment", [["id", "is", 9000024]])


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_projectless_task_and_note_rules(permission_clients, kind):
    """Apply projectless Task and Note behavior verified against the source."""
    clients, path = permission_clients
    set_read_rules(path, kind, "see_assigned_projects_only", [
        {"id": 46, "allow": True, "parameter_1": None},
    ])
    sg = clients[kind]
    assert not sg.find_one("Task", [["id", "is", 9000018]])
    assert not sg.find_one("Note", [["id", "is", 9000025]])
    set_read_rules(path, kind, "see_tasks_with_no_project", [
        {"id": 51, "allow": True, "parameter_1": None},
    ])
    assert sg.find_one("Task", [["id", "is", 9000018]])
    set_read_rules(path, kind, "see_notes_with_no_project", [
        {"id": 52, "allow": True, "parameter_1": None},
    ])
    assert not sg.find_one("Note", [["id", "is", 9000025]])
    assert sg.find_one("Page", [["id", "is", 9000034]])


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_assigned_project_rules_cover_other_project_entities(permission_clients, kind):
    """Filter other project-bearing entities while retaining observed projectless rows."""
    clients, path = permission_clients
    set_read_rules(path, kind, "see_assigned_projects_only", [
        {"id": 46, "allow": True, "parameter_1": None},
    ])
    sg = clients[kind]
    assert sg.find_one("WorkDayRule", [["id", "is", 9000031]])
    assert not sg.find_one("WorkDayRule", [["id", "is", 9000032]])
    assert sg.find_one("WorkDayRule", [["id", "is", 9000033]])


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_child_role_keeps_copied_read_rules(permission_clients, kind):
    """Keep the child's copied read rules when its parent role later changes."""
    clients, path = permission_clients
    with sqlite3.connect(path) as database:
        payload = read_permission_catalog(database, kind)
        parent = payload["permission_rule_sets"]["synthetic"]
        child = json.loads(json.dumps(parent))
        child_id = 3
        child["set_id"] = child_id
        child["display_name"] = "Copied child"
        payload["permission_rule_sets"]["copied_child"] = child
        next(group for group in parent["rule_groups"] if group["rule_type"] == "see_entity")[
            "rules"
        ] = [
            {"id": 10, "allow": True, "parameter_1": None},
            {"id": 68, "allow": False, "parameter_1": "Asset"},
        ]
        table = "HumanUser" if kind == "HumanUser" else "ApiUser"
        database.execute(
            f'UPDATE "{table}" SET permission_rule_set__id = ? WHERE id = ?',
            (child_id, 9000001 if kind == "HumanUser" else 9000002),
        )
        write_permission_catalog(database, kind, payload)
    assert clients[kind].find_one("Asset", [["id", "is", 9000011]])


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_assigned_project_conditions_combine_with_record_rules(permission_clients, kind):
    """Require both the assigned project and a matching visibility condition."""
    clients, path = permission_clients
    set_read_rules(path, kind, "see_assigned_projects_only", [
        {"id": 46, "allow": True, "parameter_1": None},
    ])
    set_read_rules(path, kind, "see_entity_condition", [{
        "id": 44, "allow": False, "parameter_1": "Asset",
        "retrieve_value": json.dumps({"path": "code", "relation": "is", "values": ["synthetic-other"]}),
    }])
    assert not clients[kind].find_one("Asset", [["id", "is", 9000011]])
    assert not clients[kind].find_one("Asset", [["id", "is", 9000013]])


@pytest.mark.parametrize(("kind", "connection"), [
    ("HumanUser", "ProjectUserConnection"), ("ApiUser", "ApiUserProjectConnection"),
])
def test_caller_without_project_membership_sees_only_projectless_records(permission_clients, kind, connection):
    """A caller with no assigned projects still sees a projectless attachment."""
    clients, path = permission_clients
    set_read_rules(path, kind, "see_assigned_projects_only", [
        {"id": 46, "allow": True, "parameter_1": None},
    ])
    with sqlite3.connect(path) as database:
        database.execute(f'DELETE FROM "{connection}" WHERE user__type = ?', (kind,))
    sg = clients[kind]
    assert not sg.find_one("Project", [["id", "is", 9000015]])
    assert not sg.find_one("Asset", [["id", "is", 9000011]])
    assert sg.find_one("Attachment", [["id", "is", 9000022]])


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_assigned_project_visibility_with_retired_records(permission_clients, kind):
    """Keep retired assets visible only while their assigned project is active."""
    clients, path = permission_clients
    set_read_rules(path, kind, "see_assigned_projects_only", [
        {"id": 46, "allow": True, "parameter_1": None},
    ])
    with sqlite3.connect(path) as database:
        database.execute("INSERT INTO _fake_sg_retired_entities VALUES ('Asset', 9000011)")
        database.execute("INSERT INTO _fake_sg_retired_entities VALUES ('Attachment', 9000022)")
    sg = clients[kind]
    assert sg.find_one("Asset", [["id", "is", 9000011]], retired_only=True)
    assert sg.find_one("Attachment", [["id", "is", 9000022]], retired_only=True)
    with sqlite3.connect(path) as database:
        database.execute("INSERT INTO _fake_sg_retired_entities VALUES ('Project', 9000015)")
    assert not sg.find_one("Project", [["id", "is", 9000015]], retired_only=True)
    assert not sg.find_one("Asset", [["id", "is", 9000011]], retired_only=True)


def test_missing_permission_caller_fails_explicitly(permission_clients):
    """Do not treat an unknown claimed caller as an unrestricted role."""
    clients, _ = permission_clients
    unknown = Shotgun(clients["HumanUser"].base_url, login="unknown-caller", password="unchecked")
    try:
        with pytest.raises(Fault, match="caller is not present in the cloned database"):
            unknown.find("Asset", [["id", "is", 9000011]])
    finally:
        unknown.close()


@pytest.mark.parametrize(
    "query_id",
    [f"checkbox/{relation}/{value}/{method}"
     for relation in ("is", "is_not")
     for value in ("true", "false")
     for method in ("find", "find_one")],
)
def test_checkbox_reference_queries(client, snapshot, query_id):
    """Match both find methods against the exact captured checkbox results."""
    query = next(row for row in snapshot["queries"] if row["query_id"] == query_id)
    assert getattr(client, query["method"])(**query["kwargs"]) == query["result"]


def test_number_reference_queries(client, snapshot):
    """Match all captured number results and exact unsupported-relation faults."""
    for query in snapshot["queries"]:
        if query["field_type"] != "number":
            continue
        if query["outcome"] == "error":
            with pytest.raises(Fault) as error:
                getattr(client, query["method"])(**query["kwargs"])
            assert str(error.value) == query["error"]["message"], query["query_id"]
        else:
            assert getattr(client, query["method"])(**query["kwargs"]) == query["result"], query["query_id"]


def test_text_reference_queries(client, snapshot):
    """Match captured case-insensitive and literal-wildcard text comparisons."""
    for query in snapshot["queries"]:
        if query["field_type"] == "text":
            assert getattr(client, query["method"])(**query["kwargs"]) == query["result"], query["query_id"]


def test_float_reference_queries(client, snapshot):
    """Match captured floating-point comparisons and null handling."""
    for query in snapshot["queries"]:
        if query["field_type"] == "float":
            assert getattr(client, query["method"])(**query["kwargs"]) == query["result"], query["query_id"]


def test_currency_reference_queries(client, snapshot):
    """Match captured currency results and exact unsupported-relation faults."""
    for query in snapshot["queries"]:
        if query["field_type"] != "currency":
            continue
        if query["outcome"] == "error":
            with pytest.raises(Fault) as error:
                getattr(client, query["method"])(**query["kwargs"])
            assert str(error.value) == query["error"]["message"], query["query_id"]
        else:
            assert getattr(client, query["method"])(**query["kwargs"]) == query["result"], query["query_id"]


def test_duration_reference_queries(client, snapshot):
    """Match captured duration comparisons and null handling."""
    for query in snapshot["queries"]:
        if query["field_type"] == "duration":
            assert getattr(client, query["method"])(**query["kwargs"]) == query["result"], query["query_id"]


def test_percent_reference_queries(client, snapshot):
    """Match captured percent comparisons and preserve integral result types."""
    for query in snapshot["queries"]:
        if query["field_type"] != "percent":
            continue
        actual = getattr(client, query["method"])(**query["kwargs"])
        assert actual == query["result"], query["query_id"]
        rows = actual if isinstance(actual, list) else [actual] if actual else []
        assert all(type(row["sg_fake_sg_percent"]) in (int, type(None)) for row in rows)


def test_timecode_reference_queries(client, snapshot):
    """Match captured integer timecodes rather than comparing their stored text lexically."""
    for query in snapshot["queries"]:
        if query["field_type"] == "timecode":
            assert getattr(client, query["method"])(**query["kwargs"]) == query["result"], query["query_id"]


def test_timecode_numeric_sort_and_dotted_values(client, snapshot):
    """Sort integer timecodes numerically and return them through dotted fields."""
    project = snapshot["seed"]["project"]
    alpha = snapshot["seed"]["entities"]["asset_alpha"]["id"]
    beta = snapshot["seed"]["entities"]["asset_beta"]["id"]
    task = None
    try:
        client.update("Asset", alpha, {"sg_fake_sg_timecode": 10})
        client.update("Asset", beta, {"sg_fake_sg_timecode": 2})
        rows = client.find(
            "Asset", [["id", "in", [alpha, beta]]], ["sg_fake_sg_timecode"],
            order=[{"field_name": "sg_fake_sg_timecode", "direction": "asc"}],
        )
        assert [row["sg_fake_sg_timecode"] for row in rows] == [2, 10]
        task = client.create("Task", {"project": project, "content": "timecode", "entity": {"type": "Asset", "id": alpha}})
        dotted = client.find_one(
            "Task", [["id", "is", task["id"]], ["entity.Asset.sg_fake_sg_timecode", "is", 10]],
            ["entity.Asset.sg_fake_sg_timecode"],
        )
        assert dotted["entity.Asset.sg_fake_sg_timecode"] == 10
    finally:
        if task:
            client.delete("Task", task["id"])
        client.update("Asset", alpha, {"sg_fake_sg_timecode": -10})
        client.update("Asset", beta, {"sg_fake_sg_timecode": 0})


def test_list_reference_queries(client, snapshot):
    """Match captured list comparisons and case-insensitive list values."""
    for query in snapshot["queries"]:
        if query["field_type"] == "list":
            assert getattr(client, query["method"])(**query["kwargs"]) == query["result"], query["query_id"]
    project = snapshot["seed"]["project"]
    rows = client.find("Asset", [["project", "is", project], ["sg_fake_sg_list", "is", "alpha"]])
    assert [row["id"] for row in rows] == [snapshot["seed"]["entities"]["asset_alpha"]["id"]]
    with pytest.raises(Fault):
        client.find("Asset", [["sg_fake_sg_list", "contains", "Alpha"]])


def test_status_list_reference_queries(client, snapshot):
    """Match captured status comparisons and case-insensitive status values."""
    for query in snapshot["queries"]:
        if query["field_type"] == "status_list":
            assert getattr(client, query["method"])(**query["kwargs"]) == query["result"], query["query_id"]
    project = snapshot["seed"]["project"]
    first_status = snapshot["seed"]["status_values"][0].upper()
    rows = client.find("Asset", [["project", "is", project], ["sg_status_list", "is", first_status]])
    assert [row["id"] for row in rows] == [snapshot["seed"]["entities"]["asset_alpha"]["id"]]


def test_image_presence_reference_queries(client, snapshot):
    """Match captured image presence filters without exposing thumbnail URLs."""
    for query in snapshot["queries"]:
        if query["field_type"] == "image":
            assert getattr(client, query["method"])(**query["kwargs"]) == query["result"], query["query_id"]


def test_absolute_date_reference_queries(client, snapshot):
    """Match captured absolute date comparisons without returning datetime objects."""
    for query in snapshot["queries"]:
        if query["field_type"] == "date" and query["operator"] in {
            "is", "is_not", "greater_than", "less_than", "between", "in", "not_in",
        }:
            assert getattr(client, query["method"])(**query["kwargs"]) == query["result"], query["query_id"]
    with pytest.raises(Fault, match="Invalid date format"):
        client.find("Asset", [["sg_fake_sg_date", "is", "2026-02-30"]])


def test_relative_date_filters(client):
    """Evaluate live date filters through the Python client, including nulls and offset signs."""
    today = datetime.now(timezone.utc).date()
    with sqlite3.connect(client._fake_sg_test_database) as database:
        rows = database.execute("SELECT id, sg_fake_sg_date FROM Asset ORDER BY id").fetchall()
        database.executemany(
            "UPDATE Asset SET sg_fake_sg_date = ? WHERE id = ?",
            [
                (today.isoformat(), rows[0][0]),
                ((today + timedelta(days=1)).isoformat(), rows[1][0]),
                (None, rows[2][0]),
            ],
        )
    try:
        current = client.find("Asset", [["sg_fake_sg_date", "in_calendar_day", 0]])
        next_day = client.find("Asset", [["sg_fake_sg_date", "in_calendar_day", 2]])
        outside = client.find("Asset", [["sg_fake_sg_date", "not_in_next", 0, "DAY"]])
        assert rows[0][0] in {item["id"] for item in current}
        assert rows[1][0] in {item["id"] for item in next_day}
        assert rows[2][0] in {item["id"] for item in outside}
    finally:
        with sqlite3.connect(client._fake_sg_test_database) as database:
            database.executemany(
                "UPDATE Asset SET sg_fake_sg_date = ? WHERE id = ?",
                [(value, entity_id) for entity_id, value in rows],
            )


def test_absolute_datetime_reference_queries(client, snapshot):
    """Match captured UTC datetime comparisons and Python datetime results."""
    for query in snapshot["queries"]:
        if query["field_type"] == "date_time" and query["operator"] in {
            "is", "is_not", "greater_than", "less_than", "between", "in", "not_in",
        }:
            assert getattr(client, query["method"])(**query["kwargs"]) == query["result"], query["query_id"]
    # Shotgun rolls hour 24 into the next day but rejects later hours.
    assert client.find("Asset", [["sg_fake_sg_date_time", "is", "2026-12-03T24:00:00Z"]]) == []
    with pytest.raises(Fault, match="^Invalid date time format: 2026-12-03T25:00:00Z. Correct format"):
        client.find("Asset", [["sg_fake_sg_date_time", "is", "2026-12-03T25:00:00Z"]])


def test_relative_datetime_filters(client):
    """Evaluate moving datetime windows through the Python client."""
    now = datetime.now(timezone.utc)
    with sqlite3.connect(client._fake_sg_test_database) as database:
        rows = database.execute("SELECT id, sg_fake_sg_date_time FROM Asset ORDER BY id").fetchall()
        database.executemany(
            "UPDATE Asset SET sg_fake_sg_date_time = ? WHERE id = ?",
            [
                ((now - timedelta(hours=1)).strftime("%Y-%m-%dT%H:%M:%SZ"), rows[0][0]),
                ((now + timedelta(hours=1)).strftime("%Y-%m-%dT%H:%M:%SZ"), rows[1][0]),
                (None, rows[2][0]),
            ],
        )
    try:
        past = client.find("Asset", [["sg_fake_sg_date_time", "in_last", 2, "HOUR"]])
        future = client.find("Asset", [["sg_fake_sg_date_time", "in_next", 2, "HOUR"]])
        outside = client.find("Asset", [["sg_fake_sg_date_time", "not_in_next", 2, "HOUR"]])
        assert rows[0][0] in {item["id"] for item in past}
        assert rows[1][0] in {item["id"] for item in future}
        assert rows[2][0] in {item["id"] for item in outside}
    finally:
        with sqlite3.connect(client._fake_sg_test_database) as database:
            database.executemany(
                "UPDATE Asset SET sg_fake_sg_date_time = ? WHERE id = ?",
                [(value, entity_id) for entity_id, value in rows],
            )


def test_calendar_week_filters(client):
    """Match Sunday-based date and datetime weeks, including multiweek offsets."""
    now = datetime.now(timezone.utc)
    sunday = now.date() - timedelta(days=(now.weekday() + 1) % 7)
    with sqlite3.connect(client._fake_sg_test_database) as database:
        rows = database.execute(
            "SELECT id, sg_fake_sg_date, sg_fake_sg_date_time FROM Asset ORDER BY id LIMIT 5"
        ).fetchall()
        dates = [sunday + timedelta(days=offset) for offset in (-14, -1, 0, 7, 20)]
        database.executemany(
            "UPDATE Asset SET sg_fake_sg_date = ?, sg_fake_sg_date_time = ? WHERE id = ?",
            [
                (day.isoformat(), f"{day.isoformat()}T23:59:59Z", row[0])
                for row, day in zip(rows, dates)
            ],
        )
    try:
        for field in ("sg_fake_sg_date", "sg_fake_sg_date_time"):
            for offset, indexes in (
                (-2, (0, 1)), (-1, (1,)), (0, (2,)), (1, (3,)), (2, (3, 4))
            ):
                filters = [
                    ["id", "in", [row[0] for row in rows]],
                    [field, "in_calendar_week", offset],
                ]
                result = client.find("Asset", filters)
                assert {item["id"] for item in result} == {rows[index][0] for index in indexes}
                assert client.find_one("Asset", filters)["id"] in {item["id"] for item in result}
    finally:
        with sqlite3.connect(client._fake_sg_test_database) as database:
            database.executemany(
                "UPDATE Asset SET sg_fake_sg_date = ?, sg_fake_sg_date_time = ? WHERE id = ?",
                [(date, timestamp, entity_id) for entity_id, date, timestamp in rows],
            )


def test_calendar_week_reference_queries(client, snapshot):
    """Replay captured calendar-week queries while their captured week is current."""
    captured = datetime.fromisoformat(snapshot["captured_at"]).astimezone(timezone.utc).date()
    today = datetime.now(timezone.utc).date()
    captured_week = captured - timedelta(days=(captured.weekday() + 1) % 7)
    current_week = today - timedelta(days=(today.weekday() + 1) % 7)
    if captured_week != current_week:
        pytest.skip("Calendar-week results depend on the capture week")
    for query in snapshot["queries"]:
        if query["field_type"] in {"date", "date_time"} and query["operator"] == "in_calendar_week":
            assert getattr(client, query["method"])(**query["kwargs"]) == query["result"], query["query_id"]


def test_entity_reference_queries(client, snapshot):
    """Match captured polymorphic links, names, nulls, and membership filters."""
    for query in snapshot["queries"]:
        if query["field_type"] == "entity":
            assert getattr(client, query["method"])(**query["kwargs"]) == query["result"], query["query_id"]


def test_multi_entity_reference_queries(client, snapshot):
    """Match captured connection-backed multi-entity filters and returned links."""
    for query in snapshot["queries"]:
        if query["field_type"] == "multi_entity":
            assert getattr(client, query["method"])(**query["kwargs"]) == query["result"], query["query_id"]


def test_addressing_reference_queries(client, snapshot):
    """Match captured polymorphic addressing links and exact relation faults."""
    for query in snapshot["queries"]:
        if query["field_type"] != "addressing":
            continue
        if query["outcome"] == "error":
            with pytest.raises(Fault) as error:
                getattr(client, query["method"])(**query["kwargs"])
            assert str(error.value) == query["error"]["message"], query["query_id"]
        else:
            assert getattr(client, query["method"])(**query["kwargs"]) == query["result"], query["query_id"]


def test_tag_reference_queries(client, snapshot):
    """Match captured tag links, including missing-tag membership behavior."""
    for query in snapshot["queries"]:
        if query["field_type"] == "tag_list":
            assert getattr(client, query["method"])(**query["kwargs"]) == query["result"], query["query_id"]
    project = snapshot["seed"]["project"]
    tag = snapshot["seed"]["entities"]["tag_alpha"]
    rows = client.find(
        "Asset", [["project", "is", project], ["tags", "in", [tag, {"type": "Tag", "id": -1}]]],
    )
    assert [row["id"] for row in rows] == [
        snapshot["seed"]["entities"]["asset_alpha"]["id"],
        snapshot["seed"]["entities"]["asset_gamma"]["id"],
    ]


def test_deep_single_entity_reference_queries(client, snapshot):
    """Match captured multi-hop single-entity paths, including missing links."""
    for query in snapshot["queries"]:
        if query["query_id"].startswith("deep/"):
            assert getattr(client, query["method"])(**query["kwargs"]) == query["result"], query["query_id"]
    # A type the link does not allow never matches, like an empty link.
    project = snapshot["seed"]["project"]
    scope = [["project", "is", project]]
    assert client.find("Task", scope + [["entity.Project.code", "is", "test"]]) == []
    assert len(client.find("Task", scope + [["entity.Project.code", "is", None]])) == 3


def test_dotted_multi_entity_filters(client, snapshot):
    """Match any linked target and negate only after testing all linked targets."""
    notes = snapshot["seed"]["entities"]
    ids = [notes[f"note_{index}"]["id"] for index in range(4)]
    for relation, value, expected in (
        ("contains", "Beta", [ids[1], ids[2]]),
        ("not_contains", "Beta", [ids[0], ids[3]]),
        ("is", None, [ids[0], ids[3]]),
        ("is_not", None, [ids[1], ids[2]]),
    ):
        rows = client.find(
            "Note", [["id", "in", ids], ["note_links.Shot.code", relation, value]],
        )
        assert [row["id"] for row in rows] == expected


def test_exclude_archived_projects(client, snapshot):
    """Match captured options and exclude archived projects without losing projectless entities."""
    for query in snapshot["queries"]:
        if query["query_id"].startswith("options/exclude_archived/"):
            assert getattr(client, query["method"])(**query["kwargs"]) == query["result"]
    project = snapshot["seed"]["entities"]["secondary_project"]["id"]
    try:
        with sqlite3.connect(client._fake_sg_test_database) as database:
            database.execute("UPDATE Project SET archived = 1 WHERE id = ?", (project,))
            database.execute(
                "INSERT INTO Asset (id, code, project__type, project__id) VALUES (-99999, 'archived', 'Project', ?)",
                (project,),
            )
        assert client.find_one("Asset", [["id", "is", -99999]]) is not None
        assert client.find_one("Asset", [["id", "is", -99999]], include_archived_projects=False) is None
        assert client.find_one("Project", [["id", "is", project]], include_archived_projects=False) is None
        recipient = snapshot["seed"]["entities"]["recipient"]["id"]
        assert client.find_one("HumanUser", [["id", "is", recipient]], include_archived_projects=False)["id"] == recipient
    finally:
        with sqlite3.connect(client._fake_sg_test_database) as database:
            database.execute("DELETE FROM Asset WHERE id = -99999")
            database.execute("UPDATE Project SET archived = 0 WHERE id = ?", (project,))


def test_invalid_reference_queries(client, snapshot):
    """Match captured error classes and exact messages for malformed queries."""
    for query in snapshot["queries"]:
        if not query["query_id"].startswith("invalid/"):
            continue
        with pytest.raises((Fault, ShotgunError)) as error:
            getattr(client, query["method"])(**query["kwargs"])
        assert type(error.value).__name__ == query["error"]["type"], query["query_id"]
        assert str(error.value) == query["error"]["message"], query["query_id"]


def test_mutation_reference_cases(client, snapshot):
    """Replay captured source mutations with the created entity ID remapped."""
    steps = snapshot["mutations"]
    first = steps[0]
    actual = client.create(**first["kwargs"])
    source_id = first["result"]["id"]
    entity_id = actual["id"]
    expected = dict(first["result"], id=entity_id)
    assert actual == expected
    try:
        for step in steps[1:]:
            kwargs = dict(step["kwargs"])
            if kwargs.get("entity_id") == source_id:
                kwargs["entity_id"] = entity_id
            if "requests" in kwargs:
                kwargs["requests"] = [
                    dict(request, entity_id=entity_id)
                    if request.get("entity_id") == source_id else request
                    for request in kwargs["requests"]
                ]
            if step["label"] in ("batch_after_failure", "batch_after_create_failure"):
                kwargs["filters"] = [["id", "is", entity_id]]
            if step["outcome"] == "error":
                with pytest.raises(Fault) as error:
                    getattr(client, step["method"])(**kwargs)
                expected_message = step["error"]["message"].replace(
                    f"id={source_id}", f"id={entity_id}"
                )
                assert str(error.value) == expected_message, step["label"]
            else:
                actual = getattr(client, step["method"])(**kwargs)
                expected = step["result"]
                if isinstance(expected, dict) and expected.get("id") == source_id:
                    expected = dict(expected, id=entity_id)
                elif isinstance(expected, list):
                    expected = [
                        dict(item, id=entity_id)
                        if isinstance(item, dict) and item.get("type") == "Asset"
                        and item.get("id") == source_id else item
                        for item in expected
                    ]
                assert actual == expected, step["label"]
    finally:
        client.delete("Asset", entity_id)


def test_mutation_default_reference_cases(client, snapshot):
    """Match captured default and explicit values for built-in checkbox and Task color fields."""
    for case in snapshot["mutation_defaults"]:
        entity = client.create(case["entity_type"], case["data"], return_fields=case["fields"])
        try:
            assert {field: entity[field] for field in case["fields"]} == case["values"]
        finally:
            client.delete(case["entity_type"], entity["id"])


def test_timelog_creation_defaults_and_project(identity_clients, snapshot):
    """Default omitted TimeLog fields while preserving explicit nulls and project rules."""
    human, _, actor, _, _ = identity_clients
    project = snapshot["seed"]["project"]
    before = datetime.now(timezone.utc).date()
    record = human.create("TimeLog", {"project": project}, return_fields=["date", "duration", "user"])
    after = datetime.now(timezone.utc).date()
    explicit = human.create("TimeLog", {
        "project": project, "date": None, "duration": None, "user": None,
    })
    try:
        assert record["date"] in (before.isoformat(), after.isoformat())
        assert record["duration"] == 0
        assert_actor(record["user"], actor)
        assert explicit["date"] is None and explicit["duration"] is None and explicit["user"] is None
        with pytest.raises(Fault, match="missing 'project' attribute"):
            human.create("TimeLog", {"duration": 3})
        with pytest.raises(Fault, match="Project entities must belong to a project"):
            human.update("TimeLog", record["id"], {"project": None})
        human.update("TimeLog", record["id"], {"date": None, "user": None})
        assert human.find_one("TimeLog", [["id", "is", record["id"]]], ["date", "user"])["date"] is None
    finally:
        human.delete("TimeLog", record["id"])
        human.delete("TimeLog", explicit["id"])


def test_claimed_user_and_script_attribution(identity_clients, snapshot):
    """Attribute creates and sessions to matching users without authenticating credentials."""
    from fake_sg import start_server
    from scripts.capture_shotgun_queries import capture_actor_mutations

    human, script, human_actor, script_actor, path = identity_clients
    project = snapshot["seed"]["project"]
    created = []
    sessions = []
    try:
        for caller, settings in (
            (human, {"login": "synthetic-human"}),
            (script, {"script_name": "synthetic-script"}),
        ):
            assert capture_actor_mutations(caller, snapshot["seed"], settings, []) == snapshot["actor_mutations"]
        for caller, actor in ((human, human_actor), (script, script_actor)):
            asset = caller.create(
                "Asset", {"project": project, "code": "actor create"},
                return_fields=["created_by", "updated_by"],
            )
            created.append(asset)
            assert_actor(asset["created_by"], actor)
            assert_actor(asset["updated_by"], actor)
            token_client = Shotgun(
                human.base_url, session_token=caller.get_session_token(),
                convert_datetimes_to_utc=False,
            )
            sessions.append(token_client)
            version = token_client.create(
                "Version", {"project": project, "code": "actor session"},
                return_fields=["created_by", "updated_by", "user"],
            )
            created.append(version)
            for name in ("created_by", "updated_by", "user"):
                assert_actor(version[name], actor)
        assert sessions[0].config.session_token != sessions[1].config.session_token
        version = script.create(
            "Version", {"project": project, "code": "explicit user", "user": None},
            return_fields=["user"],
        )
        created.append(version)
        assert version["user"] is None
        unknown = Shotgun(human.base_url, login="unknown", password="anything", convert_datetimes_to_utc=False)
        sessions.append(unknown)
        asset = unknown.create(
            "Asset", {"project": project, "code": "unknown actor"}, return_fields=["created_by", "updated_by"],
        )
        created.append(asset)
        assert asset["created_by"] is None and asset["updated_by"] is None
        upper_human = Shotgun(
            human.base_url, login="SYNTHETIC-HUMAN", password="anything", convert_datetimes_to_utc=False,
        )
        upper_script = Shotgun(
            human.base_url, script_name="SYNTHETIC-SCRIPT", api_key="anything", convert_datetimes_to_utc=False,
        )
        sessions.extend([upper_human, upper_script])
        for caller, expected in ((upper_human, human_actor), (upper_script, None)):
            entity = caller.create(
                "Asset", {"project": project, "code": "case actor"}, return_fields=["created_by"],
            )
            created.append(entity)
            if expected is None:
                assert entity["created_by"] is None
            else:
                assert_actor(entity["created_by"], expected)
        other_server = Shotgun(
            f"http://127.0.0.1:{start_server(str(path))}",
            session_token=human.get_session_token(), convert_datetimes_to_utc=False,
        )
        sessions.append(other_server)
        # Sessions live in the database, so every server sharing it accepts the token.
        entity = other_server.create(
            "Asset", {"project": project, "code": "shared session token"}, return_fields=["created_by"],
        )
        created.append(entity)
        assert_actor(entity["created_by"], human_actor)
        with sqlite3.connect(path) as database:
            duplicate_id = database.execute("SELECT MAX(id) + 1 FROM HumanUser").fetchone()[0]
            database.execute(
                "INSERT INTO HumanUser (id, cached_display_name, login) VALUES (?, ?, ?)",
                (duplicate_id, "Duplicate synthetic human", "synthetic-human"),
            )
        try:
            with pytest.raises(Fault, match="Caller identity matches more than one active user"):
                human.create("Asset", {"project": project, "code": "ambiguous actor"})
        finally:
            with sqlite3.connect(path) as database:
                database.execute("DELETE FROM HumanUser WHERE id = ?", (duplicate_id,))
    finally:
        for entity in reversed(created):
            human.delete(entity["type"], entity["id"])
        for caller in sessions:
            caller.close()


def test_claimed_identity_updates_cascades_and_batch_rollback(identity_clients, snapshot):
    """Preserve actor attribution through changes, retirement cascades, and failed batches."""
    human, script, human_actor, script_actor, _ = identity_clients
    project = snapshot["seed"]["project"]
    asset = human.create("Asset", {"project": project, "code": "actor cascade"})
    task = human.create("Task", {
        "project": project, "content": "actor cascade", "entity": {"type": "Asset", "id": asset["id"]},
    })

    def author(entity, retired=False):
        """Read the current updater in the requested retirement state."""
        row = human.find_one(
            entity["type"], [["id", "is", entity["id"]]], ["updated_by"], retired_only=retired,
        )
        return row["updated_by"]

    try:
        script.update("Asset", asset["id"], {"code": "actor cascade"})
        assert_actor(author(asset), human_actor)
        script.update("Asset", asset["id"], {"code": "actor changed"})
        assert_actor(author(asset), script_actor)
        human.update("Asset", asset["id"], {"code": "actor before batch"})
        with pytest.raises(Fault):
            script.batch([
                {"request_type": "update", "entity_type": "Asset", "entity_id": asset["id"],
                 "data": {"code": "rolled back actor"}},
                {"request_type": "create", "entity_type": "Asset",
                 "data": {"project": project, "code": "invalid", "sg_fake_sg_list": "not-valid"}},
            ])
        assert_actor(author(asset), human_actor)
        assert human.find_one("Asset", [["id", "is", asset["id"]]], ["code"])["code"] == "actor before batch"
        result = script.batch([
            {"request_type": "update", "entity_type": "Asset", "entity_id": asset["id"],
             "data": {"code": "actor committed batch"}},
            {"request_type": "create", "entity_type": "Version",
             "data": {"project": project, "code": "actor batch version"},
             "return_fields": ["created_by", "updated_by", "user"]},
        ])
        version = result[1]
        try:
            assert_actor(author(asset), script_actor)
            for name in ("created_by", "updated_by", "user"):
                assert_actor(version[name], script_actor)
        finally:
            human.delete("Version", version["id"])
        script.delete("Asset", asset["id"])
        assert_actor(author(asset, True), script_actor)
        assert_actor(author(task, True), script_actor)
        script.revive("Asset", asset["id"])
        assert_actor(author(asset), script_actor)
        assert_actor(author(task), script_actor)
    finally:
        human.delete("Task", task["id"])
        human.delete("Asset", asset["id"])


def test_claimed_identity_upload_side_effects(identity_clients, snapshot, tmp_path):
    """Attribute automatic Attachments and uploaded thumbnails to their caller."""
    human, script, human_actor, script_actor, _ = identity_clients
    project = snapshot["seed"]["project"]
    image = tmp_path / "actor.png"
    image.write_bytes(base64.b64decode(
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="
    ))
    asset = human.create("Asset", {"project": project, "code": "actor upload"})
    attachments = []
    try:
        script.update("Asset", asset["id"], {"sg_creative_brief": {"url": "https://example.invalid/actor"}})
        linked = human.find("Attachment", [["attachment_links", "is", asset]], ["created_by", "updated_by"])
        attachments.extend(linked)
        assert len(linked) == 1
        assert_actor(linked[0]["created_by"], script_actor)
        assert_actor(linked[0]["updated_by"], script_actor)
        human.update("Asset", asset["id"], {"code": "actor reset"})
        uploaded_id = script.upload("Asset", asset["id"], str(image))
        uploaded = human.find_one("Attachment", [["id", "is", uploaded_id]], ["created_by", "updated_by"])
        attachments.append(uploaded)
        assert_actor(uploaded["created_by"], script_actor)
        assert_actor(uploaded["updated_by"], script_actor)
        current = human.find_one("Asset", [["id", "is", asset["id"]]], ["updated_by"])
        assert_actor(current["updated_by"], human_actor)
        script.upload_thumbnail("Asset", asset["id"], str(image))
        current = human.find_one("Asset", [["id", "is", asset["id"]]], ["updated_by"])
        assert_actor(current["updated_by"], script_actor)
    finally:
        for attachment in attachments:
            human.delete("Attachment", attachment["id"])
        human.delete("Asset", asset["id"])


def test_relationship_mutation_reference_cases(client, snapshot):
    """Compare reverse links, connection uniqueness, and cascades with source observations."""
    from scripts.capture_shotgun_queries import capture_relationship_mutations

    actual = capture_relationship_mutations(client, snapshot["seed"], [])
    expected = snapshot["relationship_mutations"]
    actual_revive_error = actual.pop("duplicate_revive_error")
    expected_revive_error = expected["duplicate_revive_error"]
    assert expected_revive_error.startswith(actual_revive_error)
    assert actual == {key: value for key, value in expected.items() if key != "duplicate_revive_error"}


def test_multi_entity_update_modes(client, snapshot):
    """Reconcile multi-entity links while retaining unchanged connection metadata."""
    note_id = snapshot["seed"]["entities"]["note_0"]["id"]
    asset = snapshot["seed"]["entities"]["asset_alpha"]
    shot = snapshot["seed"]["entities"]["shot"]
    filters = [["id", "is", note_id]]
    with sqlite3.connect(client._fake_sg_test_database) as database:
        database.execute("ALTER TABLE NoteLink ADD COLUMN test_metadata TEXT")
        database.execute(
            "UPDATE NoteLink SET test_metadata = 'preserved' WHERE source__id = ? AND target__id = ?",
            (note_id, asset["id"]),
        )
    try:
        result = client.update("Note", note_id, {"note_links": [asset, shot]})
        assert {link["id"] for link in result["note_links"]} == {asset["id"], shot["id"]}
        client.update("Note", note_id, {"note_links": [shot]}, multi_entity_update_modes={"note_links": "add"})
        with sqlite3.connect(client._fake_sg_test_database) as database:
            assert database.execute(
                "SELECT test_metadata FROM NoteLink WHERE source__id = ? AND target__id = ?",
                (note_id, asset["id"]),
            ).fetchone() == ("preserved",)
            assert database.execute("SELECT COUNT(*) FROM NoteLink WHERE source__id = ?", (note_id,)).fetchone()[0] == 2
        client.update("Note", note_id, {"note_links": [shot]}, multi_entity_update_modes={"note_links": "remove"})
        assert [link["id"] for link in client.find_one("Note", filters, ["note_links"])["note_links"]] == [asset["id"]]
        with pytest.raises(Fault):
            client.update("Note", note_id, {"note_links": [{"type": "Shot", "id": -1}]})
    finally:
        try:
            client.update("Note", note_id, {"note_links": [asset]})
        finally:
            with sqlite3.connect(client._fake_sg_test_database) as database:
                database.execute("ALTER TABLE NoteLink DROP COLUMN test_metadata")


def test_relink_allocates_a_new_connection_id(client, snapshot):
    """Unlinking and relinking the latest connection must not reuse its identity."""
    project = snapshot["seed"]["project"]
    shot = client.create("Shot", {"project": project, "code": "connection identity"})
    asset = client.create("Asset", {"project": project, "code": "connection identity", "shots": [shot]})
    filters = [["asset", "is", asset], ["shot", "is", shot]]
    try:
        original = client.find_one("AssetShotConnection", filters, [])["id"]
        client.update("Asset", asset["id"], {"shots": []})
        client.update("Asset", asset["id"], {"shots": [shot]})
        replacement = client.find_one("AssetShotConnection", filters, [])["id"]
        assert replacement > original
    finally:
        client.delete("Asset", asset["id"])
        client.delete("Shot", shot["id"])


@pytest.mark.parametrize("retired_type", ["Shot", "Asset"])
def test_retired_connection_endpoints_hide_links_until_revived(client, snapshot, retired_type):
    """Retirement hides both relationship directions and the connection without deleting it."""
    project = snapshot["seed"]["project"]
    shot = client.create("Shot", {"project": project, "code": "retirement visibility"})
    asset = client.create("Asset", {"project": project, "code": "retirement visibility", "shots": [shot]})
    filters = [["asset", "is", asset], ["shot", "is", shot]]
    retired = shot if retired_type == "Shot" else asset
    try:
        original = client.find_one("AssetShotConnection", filters, [])["id"]
        assert client.delete(retired_type, retired["id"])
        asset_row = client.find_one("Asset", [["id", "is", asset["id"]]], ["shots"],
                                    retired_only=retired_type == "Asset")
        shot_row = client.find_one("Shot", [["id", "is", shot["id"]]], ["assets"],
                                   retired_only=retired_type == "Shot")
        assert asset_row["shots"] == []
        assert shot_row["assets"] == []
        assert client.find_one("AssetShotConnection", filters) is None
        assert client.find_one("AssetShotConnection", filters, retired_only=True) is None
        assert client.find_one("Asset", [["shots", "is", shot]]) is None
        assert client.find_one("Asset", [["shots.Shot.code", "is", "retirement visibility"]]) is None
        client.update("Asset", asset["id"], {"shots": []})
        if retired_type == "Shot":
            with pytest.raises(Fault, match="Value is not legal"):
                client.update("Asset", asset["id"], {"shots": [shot]},
                              multi_entity_update_modes={"shots": "remove"})
        assert client.revive(retired_type, retired["id"])
        assert client.find_one("AssetShotConnection", filters, [])["id"] == original
        assert client.find_one("Asset", [["id", "is", asset["id"]]], ["shots"])["shots"][0]["id"] == shot["id"]
    finally:
        client.revive(retired_type, retired["id"])
        client.delete("Asset", asset["id"])
        client.delete("Shot", shot["id"])


def test_direct_connection_uniqueness_and_revival(client, snapshot):
    """Direct connections can be replaced while retired but not revived over an active duplicate."""
    project = snapshot["seed"]["project"]
    shot = client.create("Shot", {"project": project, "code": "direct connection"})
    asset = client.create("Asset", {"project": project, "code": "direct connection"})
    first = second = None
    try:
        first = client.create("AssetShotConnection", {"asset": asset, "shot": shot})
        with pytest.raises(Fault, match="There is already a connection between the entities"):
            client.create("AssetShotConnection", {"asset": asset, "shot": shot})
        with pytest.raises(Fault, match="editable on create only"):
            client.update("AssetShotConnection", first["id"], {"shot": shot})
        assert client.delete("AssetShotConnection", first["id"])
        second = client.create("AssetShotConnection", {"asset": asset, "shot": shot})
        assert second["id"] != first["id"]
        with pytest.raises(Fault, match="non-unique value"):
            client.revive("AssetShotConnection", first["id"])
        assert client.delete("AssetShotConnection", second["id"])
        assert client.revive("AssetShotConnection", first["id"])
        links = client.find_one("Asset", [["id", "is", asset["id"]]], ["shots"])["shots"]
        assert [link["id"] for link in links] == [shot["id"]]
    finally:
        if first:
            client.delete("AssetShotConnection", first["id"])
        if second:
            client.delete("AssetShotConnection", second["id"])
        client.delete("Asset", asset["id"])
        client.delete("Shot", shot["id"])


def test_symmetric_connections_read_and_write_both_directions(client, snapshot):
    """Keep symmetric links bidirectional, unique, and removable from either end."""
    project = snapshot["seed"]["project"]
    assets = [
        client.create("Asset", {"project": project, "code": f"symmetric-{index}"})
        for index in range(3)
    ]
    first, second, third = assets
    try:
        client.update("Asset", first["id"], {"siblings": [second]})
        reverse = client.find_one("Asset", [["id", "is", second["id"]]], ["siblings"])
        assert [link["id"] for link in reverse["siblings"]] == [first["id"]]
        assert client.find_one("Asset", [["id", "is", second["id"]], ["siblings", "is", first]])
        assert client.find_one("Asset", [
            ["id", "is", second["id"]], ["siblings.Asset.code", "is", "symmetric-0"],
        ])
        client.update("Asset", second["id"], {"siblings": [first, third, second]})
        links = client.find_one("Asset", [["id", "is", second["id"]]], ["siblings"])["siblings"]
        assert {link["id"] for link in links} == {first["id"], second["id"], third["id"]}
        assert len(links) == 3
        client.update("Asset", first["id"], {"siblings": [second]},
                      multi_entity_update_modes={"siblings": "remove"})
        links = client.find_one("Asset", [["id", "is", second["id"]]], ["siblings"])["siblings"]
        assert {link["id"] for link in links} == {second["id"], third["id"]}
        with sqlite3.connect(client._fake_sg_test_database) as database:
            assert database.execute(
                "SELECT COUNT(*) FROM AssetSiblingConnection WHERE source__id = ? OR target__id = ?",
                (second["id"], second["id"]),
            ).fetchone()[0] == 2
    finally:
        for asset in assets:
            client.delete("Asset", asset["id"])


def test_single_entity_reverse_updates_and_polymorphic_owners(client, snapshot):
    """Reverse writes update the child reference and move it between allowed owner types."""
    project = snapshot["seed"]["project"]
    parent = client.create("Asset", {"project": project, "code": "reverse parent"})
    child = client.create("Asset", {"project": project, "code": "reverse child"})
    shot = client.create("Shot", {"project": project, "code": "reverse shot"})
    try:
        client.update("Asset", child["id"], {"sg_fake_sg_entity": parent})
        links = client.find_one("Asset", [["id", "is", parent["id"]]], ["sg_assets"])["sg_assets"]
        assert [link["id"] for link in links] == [child["id"]]
        assert client.find_one("Asset", [["id", "is", parent["id"]], ["sg_assets", "is", child]])
        assert client.find_one("Asset", [
            ["id", "is", parent["id"]], ["sg_assets.Asset.code", "is", "reverse child"],
        ])
        client.update("Shot", shot["id"], {"sg_assets": [child]})
        assert client.find_one("Asset", [["id", "is", child["id"]]], ["sg_fake_sg_entity"])["sg_fake_sg_entity"]["id"] == shot["id"]
        assert client.find_one("Asset", [["id", "is", parent["id"]]], ["sg_assets"])["sg_assets"] == []
        client.update("Shot", shot["id"], {"sg_assets": [child]},
                      multi_entity_update_modes={"sg_assets": "remove"})
        assert client.find_one("Asset", [["id", "is", child["id"]]], ["sg_fake_sg_entity"])["sg_fake_sg_entity"] is None
        client.update("Asset", parent["id"], {"sg_assets": [child]})
        assert client.delete("Asset", parent["id"])
        child_filters = [["id", "is", child["id"]]]
        child_row = client.find_one("Asset", child_filters,
                                    ["sg_fake_sg_entity", "sg_fake_sg_entity.Asset.code"])
        assert child_row["sg_fake_sg_entity"] is None
        assert child_row["sg_fake_sg_entity.Asset.code"] is None
        assert client.find_one("Asset", child_filters + [["sg_fake_sg_entity", "is", None]])
        assert client.find_one("Asset", child_filters + [["sg_fake_sg_entity", "is", parent]]) is None
        links = client.find_one("Asset", [["id", "is", parent["id"]]], ["sg_assets"],
                                retired_only=True)["sg_assets"]
        assert [link["id"] for link in links] == [child["id"]]
        client.update("Asset", parent["id"], {"sg_assets": []})
        assert client.find_one("Asset", [["id", "is", child["id"]]], ["sg_fake_sg_entity"])["sg_fake_sg_entity"] is None
    finally:
        client.revive("Asset", parent["id"])
        client.delete("Asset", parent["id"])
        client.delete("Asset", child["id"])
        client.delete("Shot", shot["id"])


def test_single_entity_rejects_retired_or_illegal_targets(client, snapshot):
    """Reject missing, retired, and incompatible targets without changing the stored link."""
    project = snapshot["seed"]["project"]
    parent = client.create("Asset", {"project": project, "code": "illegal target"})
    child = client.create("Asset", {"project": project, "code": "target validation"})
    try:
        client.delete("Asset", parent["id"])
        message = "API update() CRUD ERROR #5: Update failed for [Asset.sg_fake_sg_entity]: Value is not legal."
        for value in (parent, {"type": "Asset", "id": -1},
                      {"type": "Asset", "id": 99999999}, {"type": "HumanUser", "id": 1}):
            with pytest.raises(Fault) as error:
                client.update("Asset", child["id"], {"sg_fake_sg_entity": value})
            assert str(error.value) == message
        assert client.find_one("Asset", [["id", "is", child["id"]]], ["sg_fake_sg_entity"])["sg_fake_sg_entity"] is None
    finally:
        client.delete("Asset", child["id"])
        client.delete("Asset", parent["id"])


def test_asset_retirement_restores_only_automatically_retired_dependents(client, snapshot):
    """Cascade to dependent tasks, versions, and notes without reviving manual retirements."""
    project = snapshot["seed"]["project"]
    first = client.create("Asset", {"project": project, "code": "cascade first"})
    second = client.create("Asset", {"project": project, "code": "cascade second"})
    task = client.create("Task", {"project": project, "content": "cascade task", "entity": first})
    moved = client.create("Task", {"project": project, "content": "moved task", "entity": first})
    manual = client.create("Task", {"project": project, "content": "manual task", "entity": first})
    version = client.create("Version", {"project": project, "code": "cascade version", "entity": first})
    note = client.create("Note", {"project": project, "subject": "cascade note", "note_links": [first]})
    shared = client.create("Note", {"project": project, "subject": "shared note", "note_links": [first, second]})
    try:
        assert client.delete("Task", manual["id"])
        assert client.delete("Asset", first["id"])
        for kind, row in [("Task", task), ("Version", version), ("Note", note)]:
            assert client.find_one(kind, [["id", "is", row["id"]]]) is None
            assert client.find_one(kind, [["id", "is", row["id"]]], retired_only=True)
        client.update("Task", moved["id"], {"entity": second})
        assert client.find_one("Note", [["id", "is", shared["id"]]])
        assert client.revive("Asset", first["id"])
        for kind, row in [("Task", task), ("Version", version), ("Note", note)]:
            assert client.find_one(kind, [["id", "is", row["id"]]])
        assert client.find_one("Task", [["id", "is", manual["id"]]], retired_only=True)
        assert client.find_one("Task", [["id", "is", moved["id"]]], retired_only=True)
        assert client.delete("Asset", first["id"])
        assert client.delete("Asset", second["id"])
        assert client.find_one("Note", [["id", "is", shared["id"]]], retired_only=True)
        assert client.revive("Asset", first["id"])
        assert client.find_one("Note", [["id", "is", shared["id"]]])
    finally:
        client.revive("Asset", first["id"])
        client.revive("Asset", second["id"])
        for kind, row in [("Note", note), ("Note", shared), ("Task", task), ("Task", moved),
                          ("Task", manual), ("Version", version), ("Asset", first), ("Asset", second)]:
            client.delete(kind, row["id"])


def test_version_and_note_retirement_cascades_to_replies(client, snapshot):
    """Restore replies only when their parent Note automatically becomes active."""
    project = snapshot["seed"]["project"]
    asset = client.create("Asset", {"project": project, "code": "reply cascade"})
    first = client.create("Version", {"project": project, "code": "first", "entity": asset})
    second = client.create("Version", {"project": project, "code": "second"})
    note = client.create("Note", {"project": project, "subject": "shared", "note_links": [first, second]})
    reply = client.create("Reply", {"entity": note, "content": "active"})
    manual = client.create("Reply", {"entity": note, "content": "independently retired"})

    def is_retired(kind, row):
        """Check the retirement state without relying on hidden references."""
        return client.find_one(kind, [["id", "is", row["id"]]], retired_only=True) is not None

    try:
        assert client.delete("Reply", manual["id"])
        assert client.delete("Asset", asset["id"])
        assert is_retired("Version", first)
        assert not is_retired("Note", note)
        assert client.delete("Version", second["id"])
        assert is_retired("Note", note)
        assert is_retired("Reply", reply)
        assert client.revive("Asset", asset["id"])
        assert not is_retired("Note", note)
        assert not is_retired("Reply", reply)
        assert is_retired("Reply", manual)
        assert client.delete("Note", note["id"])
        assert is_retired("Reply", reply)
        assert client.revive("Note", note["id"])
        assert not is_retired("Reply", reply)
        assert is_retired("Reply", manual)
    finally:
        client.revive("Asset", asset["id"])
        client.revive("Version", second["id"])
        client.revive("Note", note["id"])
        for kind, row in [("Reply", reply), ("Reply", manual), ("Note", note),
                          ("Version", first), ("Version", second), ("Asset", asset)]:
            client.delete(kind, row["id"])


def test_note_reply_retirement_rolls_back_with_batch(client, snapshot):
    """A later batch fault rolls back cascaded Note and Reply retirements."""
    project = snapshot["seed"]["project"]
    version = client.create("Version", {"project": project, "code": "batch cascade"})
    note = client.create("Note", {"project": project, "subject": "batch", "note_links": [version]})
    reply = client.create("Reply", {"entity": note, "content": "batch"})
    try:
        with pytest.raises(Fault):
            client.batch([
                {"request_type": "delete", "entity_type": "Version", "entity_id": version["id"]},
                {"request_type": "delete", "entity_type": "Version", "entity_id": 2_000_000_000},
            ])
        for kind, row in [("Version", version), ("Note", note), ("Reply", reply)]:
            assert client.find_one(kind, [["id", "is", row["id"]]])
    finally:
        for kind, row in [("Reply", reply), ("Note", note), ("Version", version)]:
            client.delete(kind, row["id"])


def test_reply_deletion_requires_active_parent(client, snapshot):
    """Match delete faults for orphaned Replies while allowing revival and repeated delete."""
    project = snapshot["seed"]["project"]
    note = client.create("Note", {"project": project, "subject": "reply parent"})
    reply = client.create("Reply", {"content": "orphan"})
    message = (
        f"API delete() CRUD ERROR #10: Delete failed for [Reply with id={reply['id']}]: "
        "undefined method 'reflect_on_association' for class NilClass"
    )
    try:
        with pytest.raises(Fault) as error:
            client.delete("Reply", reply["id"])
        assert str(error.value) == message
        assert client.find_one("Reply", [["id", "is", reply["id"]]])
        with pytest.raises(Fault):
            client.batch([
                {"request_type": "update", "entity_type": "Note", "entity_id": note["id"],
                 "data": {"subject": "rolled back"}},
                {"request_type": "delete", "entity_type": "Reply", "entity_id": reply["id"]},
            ])
        assert client.find_one("Note", [["id", "is", note["id"]]], ["subject"])["subject"] == "reply parent"
        client.update("Reply", reply["id"], {"entity": note})
        assert client.delete("Reply", reply["id"])
        client.update("Reply", reply["id"], {"entity": None})
        assert client.delete("Reply", reply["id"]) is False
        assert client.revive("Reply", reply["id"])
        client.update("Reply", reply["id"], {"entity": note})
        assert client.delete("Note", note["id"])
        assert client.revive("Reply", reply["id"])
        with pytest.raises(Fault) as error:
            client.delete("Reply", reply["id"])
        assert str(error.value) == message
        assert client.revive("Note", note["id"])
        assert client.delete("Reply", reply["id"])
    finally:
        client.revive("Note", note["id"])
        client.update("Reply", reply["id"], {"entity": note})
        client.delete("Reply", reply["id"])
        client.delete("Note", note["id"])


@pytest.mark.parametrize("parent_kind", ["Asset", "Project"])
def test_nested_retirement_cascades_through_version_and_note(client, parent_kind):
    """Cascade an Asset or Project lifecycle through a Version, Note, and Reply."""
    project = client.create("Project", {"name": "nested retirement"})
    asset = client.create("Asset", {"project": project, "code": "nested retirement"})
    version = client.create("Version", {"project": project, "code": "nested", "entity": asset})
    note = client.create("Note", {"project": project, "subject": "nested", "note_links": [version]})
    reply = client.create("Reply", {"entity": note, "content": "nested"})
    parent = asset if parent_kind == "Asset" else project
    try:
        assert client.delete(parent_kind, parent["id"])
        for kind, row in [("Version", version), ("Note", note), ("Reply", reply)]:
            assert client.find_one(kind, [["id", "is", row["id"]]], retired_only=True)
        assert client.revive(parent_kind, parent["id"])
        for kind, row in [("Version", version), ("Note", note), ("Reply", reply)]:
            assert client.find_one(kind, [["id", "is", row["id"]]])
    finally:
        client.revive(parent_kind, parent["id"])
        for kind, row in [("Reply", reply), ("Note", note), ("Version", version),
                          ("Asset", asset), ("Project", project)]:
            client.delete(kind, row["id"])


def test_note_links_to_retired_tasks_block_automatic_retirement(client, snapshot):
    """Keep a Note active when a hidden, retired Task is still linked to it."""
    project = snapshot["seed"]["project"]
    asset = client.create("Asset", {"project": project, "code": "mixed links"})
    task = client.create("Task", {"project": project, "content": "mixed links"})
    note = client.create("Note", {"project": project, "subject": "mixed", "note_links": [asset, task]})
    try:
        assert client.delete("Task", task["id"])
        assert client.delete("Asset", asset["id"])
        assert client.find_one("Note", [["id", "is", note["id"]]])
    finally:
        client.revive("Task", task["id"])
        client.revive("Asset", asset["id"])
        for kind, row in [("Note", note), ("Task", task), ("Asset", asset)]:
            client.delete(kind, row["id"])


def test_sequence_note_retirement_respects_other_links(client, snapshot):
    """Retire Notes only after their linked Sequence and Asset are both retired."""
    project = snapshot["seed"]["project"]
    sequence = client.create("Sequence", {"project": project, "code": "mixed links"})
    asset = client.create("Asset", {"project": project, "code": "mixed links"})
    note = client.create("Note", {"project": project, "subject": "mixed", "note_links": [sequence, asset]})
    reply = client.create("Reply", {"entity": note, "content": "mixed"})
    try:
        assert client.delete("Sequence", sequence["id"])
        assert client.find_one("Note", [["id", "is", note["id"]]])
        assert client.delete("Asset", asset["id"])
        for child_kind, row in [("Note", note), ("Reply", reply)]:
            assert client.find_one(child_kind, [["id", "is", row["id"]]], retired_only=True)
        assert client.revive("Sequence", sequence["id"])
        for kind, row in [("Note", note), ("Reply", reply)]:
            assert client.find_one(kind, [["id", "is", row["id"]]])
    finally:
        client.revive("Sequence", sequence["id"])
        client.revive("Asset", asset["id"])
        for kind, row in [("Reply", reply), ("Note", note), ("Sequence", sequence), ("Asset", asset)]:
            client.delete(kind, row["id"])


def test_sequence_retirement_cascades_through_task_and_version(client, snapshot):
    """Restore Sequence dependents without reviving an independently retired Task."""
    project = snapshot["seed"]["project"]
    sequence = client.create("Sequence", {"project": project, "code": "sequence cascade"})
    task = client.create("Task", {"project": project, "content": "active", "entity": sequence})
    manual = client.create("Task", {"project": project, "content": "manual", "entity": sequence})
    version = client.create("Version", {"project": project, "code": "version", "entity": sequence})
    note = client.create("Note", {"project": project, "subject": "version", "note_links": [version]})
    reply = client.create("Reply", {"entity": note, "content": "version"})
    try:
        assert client.delete("Task", manual["id"])
        assert client.delete("Sequence", sequence["id"])
        for kind, row in [("Task", task), ("Version", version), ("Note", note), ("Reply", reply)]:
            assert client.find_one(kind, [["id", "is", row["id"]]], retired_only=True)
        assert client.revive("Sequence", sequence["id"])
        for kind, row in [("Task", task), ("Version", version), ("Note", note), ("Reply", reply)]:
            assert client.find_one(kind, [["id", "is", row["id"]]])
        assert client.find_one("Task", [["id", "is", manual["id"]]], retired_only=True)
    finally:
        client.revive("Sequence", sequence["id"])
        for kind, row in [("Reply", reply), ("Note", note), ("Version", version),
                          ("Task", task), ("Task", manual), ("Sequence", sequence)]:
            client.delete(kind, row["id"])


@pytest.mark.parametrize(("parent_kind", "retire_version"), [
    ("Episode", True), ("Playlist", False), ("Cut", False),
    ("MocapPass", True), ("Routine", True), ("Performer", True),
    ("PublishedFile", True), ("Composition", False), ("CutItem", False),
    ("Booking", False), ("TimeLog", False), ("Attachment", False),
    ("FilesystemLocation", True), ("PipelineConfiguration", True),
])
def test_additional_parent_retirement_cascades(client, snapshot, parent_kind, retire_version):
    """Apply observed Task, Version, and Note retirement rules and restore dependents."""
    project = snapshot["seed"]["project"]
    extra = {"start_date": "2031-02-04", "end_date": "2031-02-06"} if parent_kind == "Booking" else {}
    parent = client.create(parent_kind, {"project": project, "code": "cascade parent", **extra})
    task = client.create("Task", {"project": project, "content": "cascade", "entity": parent})
    version = client.create("Version", {"project": project, "code": "cascade", "entity": parent})
    note = client.create("Note", {"project": project, "subject": "cascade", "note_links": [parent]})
    try:
        assert client.delete(parent_kind, parent["id"])
        for kind, row in [("Task", task), ("Note", note)]:
            assert client.find_one(kind, [["id", "is", row["id"]]], retired_only=True)
        assert bool(client.find_one("Version", [["id", "is", version["id"]]], retired_only=True)) is retire_version
        assert client.revive(parent_kind, parent["id"])
        for kind, row in [("Task", task), ("Version", version), ("Note", note)]:
            assert client.find_one(kind, [["id", "is", row["id"]]])
    finally:
        client.revive(parent_kind, parent["id"])
        for kind, row in [("Note", note), ("Version", version), ("Task", task), (parent_kind, parent)]:
            client.delete(kind, row["id"])


@pytest.mark.parametrize(("parent_kind", "parent_data"), [
    ("Group", {"code": "cascade"}),
    ("HumanUser", {"name": "Cascade Parent"}),
    ("Department", {"name": "cascade"}),
    ("Tag", {"name": "cascade"}),
    ("Version", {"code": "cascade"}),
])
def test_nonproject_parent_retirement_cascades(client, snapshot, parent_kind, parent_data):
    """Retire linked Tasks and Notes, but not Versions, for additional parent types."""
    project = snapshot["seed"]["project"]
    if parent_kind == "Version":
        parent_data = {**parent_data, "project": project}
    parent = client.create(parent_kind, parent_data)
    task = client.create("Task", {"project": project, "content": "cascade", "entity": parent})
    version = client.create("Version", {"project": project, "code": "cascade", "entity": parent})
    note = client.create("Note", {"project": project, "subject": "cascade", "note_links": [parent]})
    try:
        assert client.delete(parent_kind, parent["id"])
        for kind, row in [("Task", task), ("Note", note)]:
            assert client.find_one(kind, [["id", "is", row["id"]]], retired_only=True)
        assert client.find_one("Version", [["id", "is", version["id"]]])
        assert client.revive(parent_kind, parent["id"])
        for kind, row in [("Task", task), ("Version", version), ("Note", note)]:
            assert client.find_one(kind, [["id", "is", row["id"]]])
    finally:
        client.revive(parent_kind, parent["id"])
        for kind, row in [("Note", note), ("Version", version), ("Task", task), (parent_kind, parent)]:
            client.delete(kind, row["id"])


@pytest.mark.parametrize("kind", ["Department", "Booking"])
def test_linked_owner_retirement_cascades_to_note_and_reply(client, snapshot, kind):
    """Retire linked Notes and Replies when an observed owner is retired."""
    project = snapshot["seed"]["project"]
    data = {"name": "synthetic retirement"} if kind == "Department" else {
        "project": project, "code": "synthetic retirement",
        "start_date": "2031-02-04", "end_date": "2031-02-06",
    }
    owner = client.create(kind, data)
    note = client.create("Note", {"project": project, "subject": "owner", "note_links": [owner]})
    reply = client.create("Reply", {"entity": note, "content": "owner"})
    try:
        assert client.delete(kind, owner["id"])
        for child_kind, row in [("Note", note), ("Reply", reply)]:
            assert client.find_one(child_kind, [["id", "is", row["id"]]], retired_only=True)
        assert client.revive(owner["type"], owner["id"])
        for child_kind, row in [("Note", note), ("Reply", reply)]:
            assert client.find_one(child_kind, [["id", "is", row["id"]]])
    finally:
        client.revive(owner["type"], owner["id"])
        for child_kind, row in [("Reply", reply), ("Note", note), (owner["type"], owner)]:
            client.delete(child_kind, row["id"])


@pytest.mark.parametrize("retire_user", [False, True])
def test_contract_retirement_cascades_to_task_and_version(client, snapshot, retire_user):
    """Retire and restore Contract-linked Tasks and Versions directly or through its user."""
    project = snapshot["seed"]["project"]
    user = client.create("HumanUser", {"name": "Contract Cascade"})
    contract = client.create("Contract", {"user": user, "start_date": "2031-02-04"})
    task = client.create("Task", {"project": project, "content": "cascade", "entity": contract})
    version = client.create("Version", {"project": project, "code": "cascade", "entity": contract})
    parent = user if retire_user else contract
    try:
        assert client.delete(parent["type"], parent["id"])
        for row in (task, version):
            assert client.find_one(row["type"], [["id", "is", row["id"]]], retired_only=True)
        assert client.revive(parent["type"], parent["id"])
        for row in (task, version):
            assert client.find_one(row["type"], [["id", "is", row["id"]]])
    finally:
        client.revive("HumanUser", user["id"])
        client.revive("Contract", contract["id"])
        for row in (version, task, contract, user):
            client.delete(row["type"], row["id"])


def test_contract_revival_requires_active_user_and_restores_notes(client, snapshot):
    """Keep the Contract and its dependents retired until its user can be revived."""
    project = snapshot["seed"]["project"]
    user = client.create("HumanUser", {"cached_display_name": "contract owner"})
    contract = client.create("Contract", {"code": "owned", "user": user, "start_date": "2031-02-01"})
    orphan = client.create("Contract", {"code": "ownerless"})
    note = client.create("Note", {"project": project, "subject": "contract", "note_links": [contract]})
    reply = client.create("Reply", {"entity": note, "content": "contract"})
    try:
        assert client.revive("Contract", orphan["id"]) is False
        assert client.delete("Contract", orphan["id"])
        with pytest.raises(Fault, match="undefined method 'retired\\?' for nil"):
            client.revive("Contract", orphan["id"])
        assert client.delete("Contract", contract["id"])
        assert client.delete("HumanUser", user["id"])
        with pytest.raises(Fault, match="Revive the user from the trash prior to reviving the contract"):
            client.revive("Contract", contract["id"])
        for kind, row in [("Contract", contract), ("Note", note), ("Reply", reply)]:
            assert client.find_one(kind, [["id", "is", row["id"]]], retired_only=True)
        assert client.revive("HumanUser", user["id"])
        assert client.revive("Contract", contract["id"])
        for kind, row in [("Contract", contract), ("Note", note), ("Reply", reply)]:
            assert client.find_one(kind, [["id", "is", row["id"]]])
    finally:
        client.revive("HumanUser", user["id"])
        for kind, row in [("Reply", reply), ("Note", note), ("Contract", contract),
                          ("Contract", orphan), ("HumanUser", user)]:
            client.delete(kind, row["id"])


def test_contract_date_validation_and_overlap_are_atomic(client):
    """Match source date boundaries, overlap checks, and failed revival rollback."""
    user = client.create("HumanUser", {"firstname": "Contract", "lastname": "Owner"})
    other = client.create("HumanUser", {"firstname": "Other", "lastname": "Owner"})
    contract = client.create("Contract", {
        "code": "baseline", "user": user, "start_date": "2031-02-10", "end_date": "2031-02-20",
    })
    other_contract = client.create("Contract", {
        "code": "other", "user": other, "start_date": "2031-02-15", "end_date": "2031-02-25",
    })
    before = client.create("Contract", {"code": "before", "user": user, "end_date": "2031-02-09"})
    after = client.create("Contract", {"code": "after", "user": user, "start_date": "2031-02-21"})
    replacement = None
    try:
        with pytest.raises(Fault, match="Either a Start Date or End Date is required"):
            client.create("Contract", {"code": "missing dates", "user": user})
        with pytest.raises(Fault, match="Start date must be before End date"):
            client.create("Contract", {"code": "reversed", "start_date": "2031-03-02", "end_date": "2031-03-01"})
        with pytest.raises(Fault, match="User has another contract with overlapping dates"):
            client.create("Contract", {
                "code": "boundary", "user": user, "start_date": "2031-02-20", "end_date": "2031-03-01",
            })
        with pytest.raises(Fault, match=r"Contract.end_date.*Start date must be before End date"):
            client.update("Contract", contract["id"], {"code": "changed", "end_date": "2031-02-01"})
        assert client.find_one("Contract", [["id", "is", contract["id"]]], ["code"])["code"] == "baseline"
        assert client.delete("Contract", contract["id"])
        replacement = client.create("Contract", {
            "code": "replacement", "user": user, "start_date": "2031-02-10", "end_date": "2031-02-20",
        })
        with pytest.raises(Fault, match="User has another contract with overlapping dates"):
            client.revive("Contract", contract["id"])
        assert client.find_one("Contract", [["id", "is", contract["id"]]], retired_only=True)
    finally:
        if replacement is not None:
            client.delete("Contract", replacement["id"])
        for kind, row in [("Contract", contract), ("Contract", other_contract), ("Contract", before), ("Contract", after),
                          ("HumanUser", user), ("HumanUser", other)]:
            client.delete(kind, row["id"])


def test_user_retirement_restores_only_automatic_contracts(client, snapshot):
    """Cascade through a user's Contracts without reviving an independent retirement."""
    project = snapshot["seed"]["project"]
    user = client.create("HumanUser", {"firstname": "Contract", "lastname": "Owner"})
    active = client.create("Contract", {
        "code": "active", "user": user, "start_date": "2031-02-01", "end_date": "2031-02-10",
    })
    manual = client.create("Contract", {
        "code": "manual", "user": user, "start_date": "2031-03-01", "end_date": "2031-03-10",
    })
    note = client.create("Note", {"project": project, "subject": "contract", "note_links": [active]})
    reply = client.create("Reply", {"entity": note, "content": "contract"})
    try:
        assert client.delete("Contract", manual["id"])
        assert client.delete("HumanUser", user["id"])
        for kind, row in [("Contract", active), ("Contract", manual), ("Note", note), ("Reply", reply)]:
            assert client.find_one(kind, [["id", "is", row["id"]]], retired_only=True)
        assert client.revive("HumanUser", user["id"])
        for kind, row in [("Contract", active), ("Note", note), ("Reply", reply)]:
            assert client.find_one(kind, [["id", "is", row["id"]]])
        assert client.find_one("Contract", [["id", "is", manual["id"]]], retired_only=True)
    finally:
        client.revive("HumanUser", user["id"])
        for kind, row in [("Reply", reply), ("Note", note), ("Contract", active),
                          ("Contract", manual), ("HumanUser", user)]:
            client.delete(kind, row["id"])


def test_user_retirement_recalculates_assigned_task_calendar(client, snapshot):
    """Recalculate a Task when an assignee's calendar disappears and returns."""
    project = snapshot["seed"]["project"]
    user = client.create("HumanUser", {"firstname": "Calendar", "lastname": "Owner"})
    rule = client.create("WorkDayRule", {
        "user": user, "day_of_week": 3, "working": False, "precedence": 1,
    })
    task = client.create("Task", {
        "project": project, "content": "assignee retirement",
        "start_date": "2031-02-03", "duration": 1440, "task_assignees": [user],
    }, return_fields=["due_date"])
    split = client.create("Task", {
        "project": project, "content": "split assignee retirement", "task_assignees": [user],
    })
    client.update("Task", split["id"], {"splits": [
        {"start": "2031-02-03", "end": "2031-02-06"},
        {"start": "2031-02-10", "end": "2031-02-11"},
    ]})
    try:
        assert task["due_date"] == "2031-02-06"
        with pytest.raises(Fault):
            client.batch([
                {"request_type": "delete", "entity_type": "HumanUser", "entity_id": user["id"]},
                {"request_type": "delete", "entity_type": "Task", "entity_id": 2_000_000_000},
            ])
        assert client.find_one("HumanUser", [["id", "is", user["id"]]])
        assert client.find_one("Task", [["id", "is", task["id"]]], ["due_date"])["due_date"] == "2031-02-06"
        assert client.delete("HumanUser", user["id"])
        row = client.find_one("Task", [["id", "is", task["id"]]], ["due_date", "task_assignees"])
        assert row["due_date"] == "2031-02-05" and row["task_assignees"] == []
        split_row = client.find_one("Task", [["id", "is", split["id"]]], ["splits", "split_durations"])
        assert split_row["splits"] == [
            {"start": "2031-02-03", "end": "2031-02-05"},
            {"start": "2031-02-07", "end": "2031-02-10"},
        ]
        assert split_row["split_durations"] == [3, 1, 2]
        assert client.revive("HumanUser", user["id"])
        row = client.find_one("Task", [["id", "is", task["id"]]], ["due_date", "task_assignees"])
        assert row["due_date"] == "2031-02-06"
        assert [assignee["id"] for assignee in row["task_assignees"]] == [user["id"]]
        split_row = client.find_one("Task", [["id", "is", split["id"]]], ["splits", "split_durations"])
        assert split_row["splits"] == [
            {"start": "2031-02-03", "end": "2031-02-06"},
            {"start": "2031-02-08", "end": "2031-02-11"},
        ]
        assert split_row["split_durations"] == [3, 1, 2]
    finally:
        client.revive("HumanUser", user["id"])
        client.delete("Task", split["id"])
        client.delete("Task", task["id"])
        client.delete("WorkDayRule", rule["id"])
        client.delete("HumanUser", user["id"])


def test_human_user_name_creation_and_updates(client):
    """Derive and synchronize names using source-observed precedence and defaults."""
    user = client.create(
        "HumanUser", {"firstname": " Synthetic ", "lastname": " Probe "},
        return_fields=["name", "cached_display_name"],
    )
    fallback = client.create("HumanUser", {"firstname": "First"}, return_fields=["name", "lastname"])
    fields = ["name", "firstname", "lastname", "cached_display_name", "updated_at"]
    try:
        assert user["name"] == user["cached_display_name"] == "Synthetic Probe"
        assert user["firstname"] == "Synthetic" and user["lastname"] == "Probe"
        suffix = fallback["lastname"].removeprefix("User ")
        assert len(suffix) == 10 and all(char in "0123456789abcdef" for char in suffix)
        assert fallback["name"] == f"First User {suffix}"
        client.update("HumanUser", user["id"], {
            "name": " Alpha   Beta Gamma ", "firstname": "ignored",
        })
        row = client.find_one("HumanUser", [["id", "is", user["id"]]], fields)
        assert (row["name"], row["firstname"], row["lastname"]) == ("Alpha   Beta Gamma", "Alpha Beta", "Gamma")
        assert row["cached_display_name"] == row["name"]
        client.update("HumanUser", user["id"], {"firstname": "", "lastname": ""})
        row = client.find_one("HumanUser", [["id", "is", user["id"]]], fields)
        assert row["name"] == f"Anonymous User #{user['id']}"
        assert row["firstname"] is None and row["lastname"] is None
        with sqlite3.connect(client._fake_sg_test_database) as database:
            database.execute("UPDATE HumanUser SET updated_at = '2000-01-01T00:00:00Z' WHERE id = ?", (user["id"],))
        client.update("HumanUser", user["id"], {"firstname": " ", "cached_display_name": "ignored"})
        assert client.find_one("HumanUser", [["id", "is", user["id"]]], fields)["updated_at"].year == 2000
        with pytest.raises(Fault, match="undefined method 'split' for nil"):
            client.update("HumanUser", user["id"], {"name": None})
        assert client.find_one("HumanUser", [["id", "is", user["id"]]], ["name"])["name"] == row["name"]
        with pytest.raises(Fault, match="undefined method 'split' for nil"):
            client.create("HumanUser", {"name": ""})
    finally:
        client.delete("HumanUser", user["id"])
        client.delete("HumanUser", fallback["id"])


def test_human_user_name_sanitization(client):
    """Sanitize name components while preserving source-supported Unicode characters."""
    user = client.create(
        "HumanUser", {"name": " Zo\u00eb_\u6771\u4eac \U0001f600 "},
        return_fields=["firstname", "lastname"],
    )
    try:
        assert (user["name"], user["firstname"], user["lastname"]) == ("Zo\u00eb-\u6771\u4eac -", "Zo\u00eb-\u6771\u4eac", "-")
        client.update("HumanUser", user["id"], {"firstname": " A\u2003B ", "lastname": "O'Neil"})
        row = client.find_one("HumanUser", [["id", "is", user["id"]]], ["name", "firstname", "lastname"])
        assert (row["name"], row["firstname"], row["lastname"]) == ("A-B O'Neil", "A-B", "O'Neil")
        client.update("HumanUser", user["id"], {"name": "\u00a0A\u0661\u00b2\u0345\u00a0"})
        row = client.find_one("HumanUser", [["id", "is", user["id"]]], ["name", "firstname", "lastname"])
        assert (row["name"], row["firstname"], row["lastname"]) == ("-A\u0661-\u0345-", "-A\u0661-\u0345-", None)
    finally:
        client.delete("HumanUser", user["id"])


def test_batch_atomicity(client, snapshot):
    """Apply ordered writes together and roll back all writes after a fault."""
    entity_id = snapshot["seed"]["entities"]["asset_beta"]["id"]
    filters = [["id", "is", entity_id]]
    before = client.find_one("Asset", filters, ["sg_fake_sg_text"])["sg_fake_sg_text"]
    try:
        results = client.batch([
            {"request_type": "update", "entity_type": "Asset", "entity_id": entity_id,
             "data": {"sg_fake_sg_text": "first"}},
            {"request_type": "update", "entity_type": "Asset", "entity_id": entity_id,
             "data": {"sg_fake_sg_text": "second"}},
        ])
        assert [result["sg_fake_sg_text"] for result in results] == ["first", "second"]
        with pytest.raises(Fault):
            client.batch([
                {"request_type": "update", "entity_type": "Asset", "entity_id": entity_id,
                 "data": {"sg_fake_sg_text": "rolled back"}},
                {"request_type": "update", "entity_type": "Asset", "entity_id": entity_id,
                 "data": {"sg_fake_sg_date": "2026-02-30"}},
            ])
        assert client.find_one("Asset", filters, ["sg_fake_sg_text"])["sg_fake_sg_text"] == "second"
    finally:
        client.update("Asset", entity_id, {"sg_fake_sg_text": before})


def test_batch_create_and_delete_rollback(client, snapshot):
    """A later fault rolls back earlier creates and deletes in the batch."""
    project = snapshot["seed"]["project"]
    entity_id = snapshot["seed"]["entities"]["asset_beta"]["id"]
    name = "batch rollback temporary asset"
    with pytest.raises(Fault):
        client.batch([
            {"request_type": "create", "entity_type": "Asset",
             "data": {"project": project, "code": name}},
            {"request_type": "delete", "entity_type": "Asset", "entity_id": entity_id},
            {"request_type": "update", "entity_type": "Asset", "entity_id": entity_id,
             "data": {"sg_fake_sg_date": "2026-02-30"}},
        ])
    assert client.find_one("Asset", [["code", "is", name]]) is None
    assert client.find_one("Asset", [["id", "is", entity_id]]) is not None


def test_failed_creates_consume_ids_without_committing_data(client, snapshot):
    """Keep source-style ID gaps after failed batches and individual creates."""
    project = snapshot["seed"]["project"]
    before = client.create("Asset", {"project": project, "code": "sequence before"})
    created = [before]
    try:
        with pytest.raises(Fault):
            client.create("Asset", {"code": "missing project"})
        with pytest.raises(Fault):
            client.batch([
                {"request_type": "create", "entity_type": "Asset",
                 "data": {"project": project, "code": "sequence rolled back"}},
                {"request_type": "update", "entity_type": "Asset", "entity_id": before["id"],
                 "data": {"sg_fake_sg_list": "invalid synthetic value"}},
            ])
        after = client.create("Asset", {"project": project, "code": "sequence after"})
        created.append(after)
        assert after["id"] == before["id"] + 2
        assert client.find_one("Asset", [["code", "is", "sequence rolled back"]]) is None
        with pytest.raises(Fault):
            client.create("Asset", {
                "project": project, "code": "invalid create", "sg_fake_sg_list": "invalid synthetic value",
            })
        last = client.create("Asset", {"project": project, "code": "sequence last"})
        created.append(last)
        assert last["id"] == after["id"] + 2
    finally:
        for entity in created:
            client.delete("Asset", entity["id"])


def test_concurrent_creates_have_distinct_ids(client, snapshot):
    """Concurrent clients allocate distinct IDs and retain every committed record."""
    project = snapshot["seed"]["project"]

    def create(index):
        """Create a record through a separate client for this worker."""
        worker = Shotgun(client.base_url, login="test", password="test",
                         convert_datetimes_to_utc=False)
        try:
            return worker.create("Asset", {"project": project, "code": f"concurrent-{index}"})
        finally:
            worker.close()

    created = []
    try:
        with ThreadPoolExecutor(max_workers=4) as executor:
            created = list(executor.map(create, range(8)))
        ids = [row["id"] for row in created]
        assert len(set(ids)) == len(ids)
        assert {row["id"] for row in client.find("Asset", [["id", "in", ids]])} == set(ids)
    finally:
        for row in created:
            client.delete("Asset", row["id"])


def test_create_scalar_entity(client, snapshot):
    """Create an entity with scalar and entity-link fields and return requested values."""
    project = snapshot["seed"]["project"]
    result = client.create(
        "Asset",
        {"project": project, "code": "created for testing", "sg_fake_sg_text": "hello"},
        return_fields=["sg_fake_sg_number"],
    )
    assert result["type"] == "Asset"
    assert result["id"] > 0
    assert result["code"] == "created for testing"
    assert result["sg_fake_sg_text"] == "hello"
    assert result["sg_fake_sg_number"] is None
    assert result["project"]["id"] == project["id"]
    assert client.find_one("Asset", [["id", "is", result["id"]]], ["code"])["code"] == "created for testing"
    assert client.delete("Asset", result["id"])


GENERATED_CODE_LABELS = {
    "Asset": "Asset", "Shot": "Shot", "Version": "Version",
    "Sequence": "Sequence", "Episode": "Episode", "Playlist": "Playlist",
    "Level": "Level", "Cut": "Cut", "CutItem": "Cut Item",
    "PublishedFile": "Published File", "Composition": "Composition", "Performer": "Performer",
    "MocapPass": "Mocap Pass", "MocapSetup": "Mocap Setup",
    "MocapTake": "Mocap Take", "MocapTakeRange": "Mocap Take Range",
    "Routine": "Mocap Routine",
    "FilesystemLocation": "FilesystemLocation", "PipelineConfiguration": "Pipeline Configuration",
}


@pytest.mark.parametrize("kind,identifier,label", [
    *((kind, "code", label) for kind, label in GENERATED_CODE_LABELS.items()),
    ("Task", "content", "Task"),
])
def test_omitted_identifiers_receive_source_style_defaults(client, snapshot, kind, identifier, label):
    """Generate an ID-based identifier when the source would supply one."""
    result = client.create(kind, {"project": snapshot["seed"]["project"]}, return_fields=[identifier])
    try:
        assert result[identifier] == f"New {label} {result['id']}"
        assert client.find_one(kind, [["id", "is", result["id"]]], [identifier])[identifier] == result[identifier]
    finally:
        client.delete(kind, result["id"])


@pytest.mark.parametrize("kind,identifier", [
    *((kind, "code") for kind in GENERATED_CODE_LABELS),
    ("Task", "content"),
])
def test_generated_identifier_display_names_follow_writes(client, snapshot, kind, identifier):
    """Keep identifier display names synchronized and ignore direct overrides."""
    project = snapshot["seed"]["project"]
    record = client.create(kind, {"project": project, identifier: "  synthetic  "},
                           return_fields=["cached_display_name"])
    try:
        assert record[identifier] == record["cached_display_name"] == "synthetic"
        client.update(kind, record["id"], {identifier: "renamed", "cached_display_name": "ignored"})
        values = client.find_one(kind, [["id", "is", record["id"]]], [identifier, "cached_display_name"])
        assert values[identifier] == values["cached_display_name"] == "renamed"
        client.update(kind, record["id"], {"cached_display_name": "ignored again"})
        assert client.find_one(kind, [["id", "is", record["id"]]], ["cached_display_name"])["cached_display_name"] == "renamed"
    finally:
        client.delete(kind, record["id"])


def test_empty_task_content_uses_placeholder_display(client, snapshot):
    """Keep the source's dash display name when Task content is empty."""
    project = snapshot["seed"]["project"]
    task = client.create("Task", {"project": project, "content": None}, return_fields=["cached_display_name"])
    try:
        assert task["content"] is None
        assert task["cached_display_name"] == "-"
        client.update("Task", task["id"], {"content": "named"})
        for value in (None, "", "   "):
            client.update("Task", task["id"], {"content": value})
            saved = client.find_one("Task", [["id", "is", task["id"]]], ["content", "cached_display_name"])
            assert saved["content"] is None and saved["cached_display_name"] == "-"
    finally:
        client.delete("Task", task["id"])


def test_note_display_name_tracks_optional_subject(client, snapshot):
    """Keep the Note display name empty without a subject and synchronized otherwise."""
    project = snapshot["seed"]["project"]
    note = client.create("Note", {"project": project}, return_fields=["subject", "cached_display_name"])
    try:
        assert note["subject"] is None and note["cached_display_name"] == ""
        client.update("Note", note["id"], {"subject": "  named  ", "cached_display_name": "ignored"})
        saved = client.find_one("Note", [["id", "is", note["id"]]], ["subject", "cached_display_name"])
        assert saved["subject"] == saved["cached_display_name"] == "named"
        for value in (None, "", "   "):
            client.update("Note", note["id"], {"subject": value})
            saved = client.find_one("Note", [["id", "is", note["id"]]], ["subject", "cached_display_name"])
            assert saved["subject"] is None and saved["cached_display_name"] == ""
        client.update("Note", note["id"], {"cached_display_name": "ignored"})
        assert client.find_one("Note", [["id", "is", note["id"]]], ["cached_display_name"])["cached_display_name"] == ""
    finally:
        client.delete("Note", note["id"])


@pytest.mark.parametrize("kind,identifier,other", [
    ("Project", "name", "sg_description"),
    ("Group", "code", "cached_display_name"),
    ("TaskTemplate", "code", "description"),
    ("Tag", "name", "cached_display_name"),
    ("Contract", "code", "cached_display_name"),
])
def test_sitewide_identifier_defaults_and_validation(client, kind, identifier, other):
    """Generate site-wide identifiers and keep their display names synchronized."""
    record = client.create(kind, {other: "synthetic input"}, return_fields=[identifier, "cached_display_name"])
    try:
        expected = f"New {kind} {record['id']}"
        assert record[identifier] == expected
        assert record["cached_display_name"] == expected
        for value in (None, "", "   "):
            with pytest.raises(Fault) as error:
                client.create(kind, {other: "synthetic input", identifier: value})
            assert str(error.value) == (
                f"API create() CRUD ERROR #6: Create failed for [{kind}]: "
                f"Cannot set identifier field to empty. ({kind})"
            )
            with pytest.raises(Fault) as error:
                client.update(kind, record["id"], {identifier: value})
            assert str(error.value) == (
                f"API update() CRUD ERROR #5: Update failed for [{kind}.{identifier}]: "
                f"Cannot set identifier field to empty. ({kind})"
            )
        client.update(kind, record["id"], {identifier: "renamed", "cached_display_name": "ignored"})
        values = client.find_one(kind, [["id", "is", record["id"]]], [identifier, "cached_display_name"])
        assert values[identifier] == values["cached_display_name"] == "renamed"
        client.update(kind, record["id"], {"cached_display_name": "ignored again"})
        assert client.find_one(kind, [["id", "is", record["id"]]], ["cached_display_name"])["cached_display_name"] == "renamed"
    finally:
        client.delete(kind, record["id"])


def test_tag_list_is_translated_before_the_request_is_checked(client):
    """Turn `tag_list` into `tags` links before any other check, as the reference does.

    The reference made the Tags and echoed the rewritten `tags` entry (with
    each Tag's name) when the entity type was unknown or had no `tags` field,
    made them for an update of a missing record, reported `tag_list` rather
    than `tags` in create results, and made none when one list item was not a
    string.
    """
    def tag(name):
        """Return the active Tag with a name, if any."""
        return client.find_one("Tag", [["name", "is", name]], ["name"])

    with pytest.raises(Fault) as error:
        client.create("Task", {"tag_list": ["tl-missing"]})
    made = tag("tl-missing")
    assert str(error.value) == (
        "API create() Task.tags doesn't exist:\n"
        f'{{"field_name" => "tags",\n "value" => [{{"type" => "Tag", "id" => {made["id"]}, '
        '"name" => "tl-missing"}]}'
    )
    with pytest.raises(Fault) as error:
        client.create("NoSuchEntity", {"tag_list": ["tl-unknown"]})
    made = tag("tl-unknown")
    assert str(error.value).startswith(
        "API create() invalid/missing string entity 'type':\n"
        '{"type" => "NoSuchEntity",\n "fields" =>\n  [{"field_name" => "tags",\n'
        f'    "value" => [{{"type" => "Tag", "id" => {made["id"]}, "name" => "tl-unknown"}}]}}],'
    )
    with pytest.raises(Fault, match=r"^API update\(\) CRUD ERROR #3: Entity of type \[Asset\] with id=99999999"):
        client.update("Asset", 99999999, {"tag_list": ["translated-missing-record"]})
    assert tag("translated-missing-record")
    with pytest.raises(Fault, match="Name List must be a string or array of strings"):
        client.create("Asset", {"code": "x", "tag_list": ["translated-before-bad", 5]})
    assert tag("translated-before-bad") is None

    existing = client.create("Tag", {"name": "Translated Stored Case"})
    project = client.find_one("Project", [], ["id"])
    created = client.create("Asset", {"code": "x", "project": project, "tag_list": "translated stored case"})
    assert created == {
        "id": created["id"], "code": "x", "project": created["project"],
        "tag_list": ["Translated Stored Case"], "type": "Asset",
    }
    updated = client.update("Asset", created["id"], {"tag_list": ["translated stored case"]})
    assert updated == {"type": "Asset", "id": created["id"], "tag_list": ["Translated Stored Case"]}
    client.delete("Asset", created["id"])
    client.delete("Tag", existing["id"])


def test_tag_names_are_unique_among_active_records(client):
    """Enforce case-insensitive uniqueness while allowing retired names to be reused."""
    first = client.create("Tag", {"name": "synthetic tag \u00c9"})
    other = client.create("Tag", {"name": "other synthetic tag"})
    replacement = None
    try:
        for value in ("synthetic tag \u00e9", " SYNTHETIC TAG \u00c9 "):
            with pytest.raises(Fault) as error:
                client.create("Tag", {"name": value})
            assert str(error.value) == (
                "API create() CRUD ERROR #61: Create failed for [Tag]: "
                "The value for the Tag Name field is required to be unique. <br> "
            )
        with pytest.raises(Fault) as error:
            client.update("Tag", other["id"], {"name": "SYNTHETIC TAG \u00c9"})
        assert str(error.value) == (
            "API update() CRUD ERROR #51: Update failed for [Tag.name]: "
            "The value for the Tag Name field is required to be unique. <br> "
        )
        assert client.find_one("Tag", [["id", "is", other["id"]]], ["name"])["name"] == "other synthetic tag"
        with pytest.raises(Fault):
            client.batch([
                {"request_type": "update", "entity_type": "Tag", "entity_id": other["id"],
                 "data": {"name": "temporary tag"}},
                {"request_type": "create", "entity_type": "Tag", "data": {"name": "SYNTHETIC TAG \u00c9"}},
            ])
        assert client.find_one("Tag", [["id", "is", other["id"]]], ["name"])["name"] == "other synthetic tag"
        client.delete("Tag", first["id"])
        replacement = client.create("Tag", {"name": "synthetic tag \u00e9"})
        with pytest.raises(Fault, match="Revive failed"):
            client.revive("Tag", first["id"])
        assert client.find_one("Tag", [["id", "is", first["id"]]], retired_only=True)
        client.delete("Tag", other["id"])
        client.update("Tag", other["id"], {"name": "synthetic tag \u00e9"})
        with pytest.raises(Fault, match="Revive failed"):
            client.revive("Tag", other["id"])
        client.delete("Tag", replacement["id"])
        assert client.revive("Tag", first["id"])
    finally:
        if replacement is not None:
            client.delete("Tag", replacement["id"])
        client.delete("Tag", first["id"])
        client.delete("Tag", other["id"])


def test_project_names_are_unique_among_active_records(client):
    """Keep Project names case-sensitive and reject conflicting revivals atomically."""
    project = client.create("Project", {"name": "synthetic unique project"})
    alternate = client.create("Project", {"name": "SYNTHETIC UNIQUE PROJECT"})
    task = client.create("Task", {"project": project, "content": "project uniqueness"})
    replacement = None
    try:
        with pytest.raises(Fault) as error:
            client.create("Project", {"name": " synthetic unique project "})
        assert str(error.value) == (
            "API create() CRUD ERROR #61: Create failed for [Project]: "
            "The value for the Project Name field is required to be unique. <br> "
        )
        with pytest.raises(Fault) as error:
            client.update("Project", alternate["id"], {"name": "synthetic unique project"})
        assert str(error.value) == (
            "API update() CRUD ERROR #51: Update failed for [Project.name]: "
            "The value for the Project Name field is required to be unique. <br> "
        )
        assert client.find_one("Project", [["id", "is", alternate["id"]]], ["name"])["name"] == "SYNTHETIC UNIQUE PROJECT"
        client.delete("Project", project["id"])
        replacement = client.create("Project", {"name": "synthetic unique project"})
        with pytest.raises(Fault) as error:
            client.revive("Project", project["id"])
        assert str(error.value) == (
            f"API revive() CRUD ERROR #10: Revive failed for [Project with id={project['id']}]: "
            "Can't revive the Project because the column 'Project Name' (name) has a non-unique value 'synthetic unique project'."
        )
        assert client.find_one("Project", [["id", "is", project["id"]]], retired_only=True)
        assert client.find_one("Task", [["id", "is", task["id"]]], retired_only=True)
        client.delete("Project", replacement["id"])
        assert client.revive("Project", project["id"])
        assert client.find_one("Task", [["id", "is", task["id"]]])
    finally:
        client.delete("Task", task["id"])
        if replacement is not None:
            client.delete("Project", replacement["id"])
        client.delete("Project", project["id"])
        client.delete("Project", alternate["id"])


def test_department_name_and_code_validation(client):
    """Require a Department name, generate its code, and derive its display name."""
    with pytest.raises(Fault, match="Cannot set identifier field to empty"):
        client.create("Department", {"code": "name is required"})
    record = client.create("Department", {"name": "synthetic department"}, return_fields=["code", "cached_display_name"])
    try:
        assert record["code"] == f"New Department {record['id']}"
        assert record["cached_display_name"] == "synthetic department"
        for field in ("name", "code"):
            for value in (None, "", "   "):
                with pytest.raises(Fault) as error:
                    client.update("Department", record["id"], {field: value})
                assert str(error.value) == (
                    f"API update() CRUD ERROR #5: Update failed for [Department.{field}]: "
                    "Cannot set identifier field to empty. (Department)"
                )
                data = {"name": "synthetic department", field: value}
                with pytest.raises(Fault, match="Cannot set identifier field to empty"):
                    client.create("Department", data)
        client.update("Department", record["id"], {"name": "renamed", "cached_display_name": "ignored"})
        values = client.find_one("Department", [["id", "is", record["id"]]], ["name", "code", "cached_display_name"])
        assert values["name"] == values["cached_display_name"] == "renamed"
        assert values["code"] == record["code"]
    finally:
        client.delete("Department", record["id"])


@pytest.mark.parametrize("kind", GENERATED_CODE_LABELS)
def test_explicit_empty_identifiers_are_rejected(client, snapshot, kind):
    """Reject explicit empty identifiers while keeping prior records unchanged."""
    project = snapshot["seed"]["project"]
    record = client.create(kind, {"project": project, "code": "existing identifier"})
    try:
        for value in (None, "", "   "):
            with pytest.raises(Fault) as error:
                client.update(kind, record["id"], {"code": value})
            assert str(error.value) == (
                f"API update() CRUD ERROR #5: Update failed for [{kind}.code]: "
                f"Cannot set identifier field to empty. ({kind})"
            )
            with pytest.raises(Fault) as error:
                client.create(kind, {"project": project, "code": value})
            assert str(error.value) == (
                f"API create() CRUD ERROR #6: Create failed for [{kind}]: "
                f"Cannot set identifier field to empty. ({kind})"
            )
        assert client.find_one(kind, [["id", "is", record["id"]]], ["code"])["code"] == "existing identifier"
    finally:
        client.delete(kind, record["id"])


@pytest.mark.parametrize("kind", [kind for kind in GENERATED_CODE_LABELS if kind != "PipelineConfiguration"])
def test_project_scoped_mutations_require_a_project(client, snapshot, kind):
    """Reject missing and removed projects without changing existing entities."""
    for data, expected in [
        ({"code": "probe"}, '[{"field_name" => "code", "value" => "probe"}]'),
        ({"code": "probe", "project": None},
         '[{"field_name" => "code", "value" => "probe"},\n {"field_name" => "project", "value" => nil}]'),
    ]:
        with pytest.raises(Fault) as error:
            client.create(kind, data)
        assert str(error.value) == f"API create() missing 'project' attribute:\n{expected}"
    record = client.create(kind, {"project": snapshot["seed"]["project"], "code": "project check"})
    try:
        with pytest.raises(Fault) as error:
            client.update(kind, record["id"], {"project": None})
        assert str(error.value) == (
            f"API update() CRUD ERROR #31: Update failed for [{kind}.project]. "
            "Project entities must belong to a project."
        )
        assert client.find_one(kind, [["id", "is", record["id"]]], ["project"])["project"]["id"] == snapshot["seed"]["project"]["id"]
    finally:
        client.delete(kind, record["id"])


def test_pipeline_configuration_project_is_optional(client, snapshot):
    """Allow PipelineConfigurations to be created and updated without a project."""
    record = client.create("PipelineConfiguration", {"code": "projectless"}, return_fields=["project"])
    try:
        assert record["project"] is None
        client.update("PipelineConfiguration", record["id"], {"project": snapshot["seed"]["project"]})
        assert client.update("PipelineConfiguration", record["id"], {"project": None})["project"] is None
    finally:
        client.delete("PipelineConfiguration", record["id"])


def test_booking_reference_mutations(client, snapshot):
    """Replay Booking creation, validation faults, and updates captured from the source."""
    from scripts.capture_shotgun_queries import capture_booking_mutations

    assert capture_booking_mutations(client, snapshot["seed"], []) == snapshot["booking_mutations"]


def test_parent_retirement_reference_mutations(client, snapshot):
    """Replay source-captured polymorphic parent retirement and revival."""
    from python_tests.test_standard_mutations import without_requests
    from scripts.capture_shotgun_queries import capture_parent_retirement_mutations

    actual = capture_parent_retirement_mutations(client, snapshot["seed"], [])
    assert without_requests(actual) == without_requests(snapshot["parent_retirement_mutations"])


def test_booking_create_and_update_validation(client, snapshot):
    """Enforce observed Booking creation rules without rejecting valid updates."""
    project = snapshot["seed"]["project"]
    dates = {"start_date": "2031-02-04", "end_date": "2031-02-06"}
    for data, message in [
        ({"vacation": False}, "API create() Invalid booking: a non-vacation booking must have a project"),
        ({"project": project, "vacation": True}, "API create() Invalid booking: a vacation booking may not have a project"),
        ({"project": project}, "API create() CRUD ERROR #6: Create failed for [Booking]: Invalid properties for new Booking: start_date is required."),
        ({"project": project, "start_date": dates["start_date"]}, "API create() CRUD ERROR #6: Create failed for [Booking]: Invalid properties for new Booking: end_date is required."),
        ({"project": project, "start_date": dates["end_date"], "end_date": dates["start_date"]},
         "API create() CRUD ERROR #6: Create failed for [Booking]: Invalid properties for new Booking: start_date must be before end_date."),
    ]:
        with pytest.raises(Fault) as error:
            client.create("Booking", data)
        assert str(error.value) == message
    records = [
        client.create("Booking", {"project": project, **dates}),
        client.create("Booking", {"vacation": True, **dates}),
        client.create("Booking", {"project": project, "start_date": dates["start_date"], "end_date": dates["start_date"]}),
    ]
    try:
        record = records[0]
        for field in ("start_date", "end_date"):
            with pytest.raises(Fault) as error:
                client.update("Booking", record["id"], {field: None})
            assert str(error.value) == (
                f"API update() CRUD ERROR #5: Update failed for [Booking.{field}]: "
                f"Invalid properties for new Booking: {field} is required."
            )
        client.update("Booking", record["id"], {"start_date": "2031-02-07"})
        client.update("Booking", record["id"], {"project": None})
        with pytest.raises(Fault):
            client.batch([
                {"request_type": "update", "entity_type": "Booking", "entity_id": record["id"],
                 "data": {"start_date": "2031-02-05"}},
                {"request_type": "update", "entity_type": "Booking", "entity_id": record["id"],
                 "data": {"end_date": None}},
            ])
        assert str(client.find_one("Booking", [["id", "is", record["id"]]], ["start_date"])["start_date"]) == "2031-02-07"
    finally:
        for record in records:
            client.delete("Booking", record["id"])


def test_text_mutation_normalization(client, snapshot):
    """Trim source-style text boundaries and turn blank values into null."""
    project = snapshot["seed"]["project"]
    record = client.create("Asset", {
        "project": project, "code": "  synthetic identifier  ", "sg_fake_sg_text": "\t text \n",
    })
    try:
        assert record["code"] == "synthetic identifier"
        assert record["sg_fake_sg_text"] == "text"
        for value, expected in (
            ("", None), (" \t\n", None), ("\x00", None), ("\u00a0", None),
            (" \u2003x\u2003 ", "\u2003x\u2003"), ("\x00x\x00", "x"),
        ):
            result = client.update("Asset", record["id"], {"sg_fake_sg_text": value})
            assert result["sg_fake_sg_text"] == expected
            assert client.find_one("Asset", [["id", "is", record["id"]]], ["sg_fake_sg_text"])["sg_fake_sg_text"] == expected
        for value in ("\x00", "\u2003"):
            with pytest.raises(Fault, match="Cannot set identifier field to empty"):
                client.update("Asset", record["id"], {"code": value})
    finally:
        client.delete("Asset", record["id"])


def test_update_scalars(client, snapshot):
    """Update scalar values atomically, including on retired entities."""
    entity_id = snapshot["seed"]["entities"]["asset_beta"]["id"]
    filters = [["id", "is", entity_id]]
    fields = ["code", "sg_fake_sg_text", "sg_fake_sg_date"]
    before = client.find_one("Asset", filters, fields)
    try:
        result = client.update("Asset", entity_id, {"code": "changed", "sg_fake_sg_text": "new"})
        assert result == {"type": "Asset", "id": entity_id, "code": "changed", "sg_fake_sg_text": "new"}
        with pytest.raises(Fault):
            client.update("Asset", entity_id, {"sg_fake_sg_text": "not saved", "sg_fake_sg_date": "2026-02-30"})
        assert client.find_one("Asset", filters, ["sg_fake_sg_text"])["sg_fake_sg_text"] == "new"
        assert client.delete("Asset", entity_id)
        assert client.update("Asset", entity_id, {"sg_fake_sg_text": None})["sg_fake_sg_text"] is None
        assert client.find_one("Asset", filters, ["sg_fake_sg_text"], retired_only=True)["sg_fake_sg_text"] is None
        assert client.revive("Asset", entity_id)
    finally:
        client.revive("Asset", entity_id)
        client.update("Asset", entity_id, {field: before[field] for field in fields})


def test_checkbox_update_rejects_non_booleans_atomically(client, snapshot):
    """Checkboxes reject null and numeric values without committing other updates."""
    entity_id = snapshot["seed"]["entities"]["asset_beta"]["id"]
    filters = [["id", "is", entity_id]]
    before = client.find_one("Asset", filters, ["sg_fake_sg_text", "sg_fake_sg_checkbox"])
    for value, type_name, rendered in [(None, "NilClass", "nil"), (0, "Integer", "0")]:
        with pytest.raises(Fault) as error:
            client.update("Asset", entity_id, {"sg_fake_sg_text": "not saved", "sg_fake_sg_checkbox": value})
        assert str(error.value) == (
            "API update() Asset.sg_fake_sg_checkbox expected [FalseClass, TrueClass] "
            f"data type(s) but got {type_name}:\n{rendered}"
        )
        assert client.find_one("Asset", filters, ["sg_fake_sg_text", "sg_fake_sg_checkbox"]) == before


def test_scalar_mutation_type_validation(client, snapshot):
    """Match source integer, float, and duration classes and roll back invalid writes."""
    project = snapshot["seed"]["project"]
    asset = client.create("Asset", {"project": project, "code": "scalar type test"})
    filters = [["id", "is", asset["id"]]]
    try:
        with pytest.raises(Fault, match=r"expected \[BigDecimal, Float, NilClass\]"):
            client.update("Asset", asset["id"], {"sg_fake_sg_text": "rolled back", "sg_fake_sg_float": 1})
        assert client.find_one("Asset", filters, ["sg_fake_sg_text"])["sg_fake_sg_text"] is None
        with pytest.raises(Fault, match=r"expected \[Integer, NilClass\]"):
            client.update("Asset", asset["id"], {"sg_fake_sg_percent": 1.5})
        with pytest.raises(Fault) as error:
            client.update("Asset", asset["id"], {"sg_status_list": "not-valid"})
        assert str(error.value) == (
            "API update() CRUD ERROR #5: Update failed for [Asset.sg_status_list]: "
            "'not-valid' is not a valid status. Valid statuses: 'wtg', 'ip', 'fin'."
        )
        assert client.update("Asset", asset["id"], {"sg_fake_sg_percent": 1})["sg_fake_sg_percent"] == 1
        assert client.update("Asset", asset["id"], {"sg_fake_sg_duration": -1.9})["sg_fake_sg_duration"] == -1
    finally:
        client.delete("Asset", asset["id"])


@pytest.mark.parametrize(("kind", "field", "value", "ruby_value"), [
    ("Asset", "id", 5, "5"),
    ("Task", "split_durations", [1, 2], "[1, 2]"),
])
def test_read_only_field_mutations_match_source_faults(client, snapshot, kind, field, value, ruby_value):
    """Reject read-only fields with the source's create and update fault shapes."""
    project = snapshot["seed"]["project"]
    data = {"project": project, "content" if kind == "Task" else "code": "read-only test"}
    record = client.create(kind, data)
    try:
        for operation in ("create", "update"):
            with pytest.raises(Fault) as error:
                if operation == "create":
                    client.create(kind, {**data, field: value})
                else:
                    client.update(kind, record["id"], {field: value})
            assert str(error.value) == (
                f"API {operation}() {kind}.{field} is read only:\n"
                f'{{"field_name" => "{field}", "value" => {ruby_value}}}'
            )
        assert client.find_one(kind, [["id", "is", record["id"]]])
    finally:
        client.delete(kind, record["id"])


@pytest.mark.parametrize("field, valid", [("sg_fake_sg_list", "Alpha"), ("sg_status_list", "ip")])
def test_list_mutations_clear_blank_values(client, snapshot, field, valid):
    """Blank list and status values clear the field without trimming nonblank values."""
    project = snapshot["seed"]["project"]
    asset = client.create("Asset", {"project": project, "code": "list blank test", field: "\u2003"})
    try:
        assert asset[field] is None
        assert client.update("Asset", asset["id"], {field: valid})[field] == valid
        assert client.update("Asset", asset["id"], {field: " \t"})[field] is None
        with pytest.raises(Fault):
            client.update("Asset", asset["id"], {field: f" {valid} "})
        with pytest.raises(Fault):
            client.update("Asset", asset["id"], {field: "\0"})
    finally:
        client.delete("Asset", asset["id"])


@pytest.mark.parametrize(("field", "detail"), [
    ("sg_fake_sg_list", "'invalid' is not a valid list value. Valid list values: 'Alpha', 'Beta', 'Gamma'."),
    ("sg_status_list", "'invalid' is not a valid status. Valid statuses: 'wtg', 'ip', 'fin'."),
])
def test_invalid_list_mutation_faults(client, snapshot, field, detail):
    """Return distinct source faults for create and update and roll back invalid writes."""
    project = snapshot["seed"]["project"]
    code = "invalid list creation"
    message = f"Update failed for [Asset.{field}]: {detail}"
    with pytest.raises(Fault) as error:
        client.create("Asset", {"project": project, "code": code, field: "invalid"})
    assert str(error.value) == (
        f"API create() CRUD ERROR #6: Invalid field value, update failed [5 - {message}]"
    )
    assert client.find_one("Asset", [["code", "is", code]]) is None

    asset = client.create("Asset", {"project": project, "code": "invalid list update"})
    try:
        with pytest.raises(Fault) as error:
            client.update("Asset", asset["id"], {"code": "not saved", field: "invalid"})
        assert str(error.value) == f"API update() CRUD ERROR #5: {message}"
        assert client.find_one("Asset", [["id", "is", asset["id"]]], ["code"])["code"] == asset["code"]
    finally:
        client.delete("Asset", asset["id"])


@pytest.mark.parametrize("field", [
    "sg_fake_sg_number", "sg_fake_sg_percent", "sg_fake_sg_duration", "sg_fake_sg_timecode",
])
def test_integer_mutations_enforce_source_storage_bounds(client, snapshot, field):
    """Reject values outside the source's signed 32-bit storage without partial writes."""
    project = snapshot["seed"]["project"]
    asset = client.create("Asset", {"project": project, "code": "integer bounds", field: 0})
    try:
        for value in (-(2**31), 2**31 - 1):
            assert client.update("Asset", asset["id"], {field: value})[field] == value
        for value in (-(2**31) - 1, 2**31):
            with pytest.raises(Fault) as error:
                client.update("Asset", asset["id"], {"sg_fake_sg_text": "rolled back", field: value})
            assert str(error.value) == f"API update() CRUD ERROR #5: Update failed for [Asset.{field}]: Invalid statement."
            with pytest.raises(Fault) as error:
                client.create("Asset", {"project": project, "code": "overflow", field: value})
            assert str(error.value) == (
                "API create() CRUD ERROR #6: Create failed for [Asset]: "
                "PG::NumericValueOutOfRange: ERROR:  integer out of range\n"
            )
        for value in (-(2**63) - 1, 2**63, 2**64):
            with pytest.raises(Fault) as error:
                client.update("Asset", asset["id"], {field: value})
            assert str(error.value) == (
                f"API update() CRUD ERROR #5: Update failed for [Asset.{field}]: "
                "            Provided value outside of the range of a signed 64bit integer.\n\n"
                "            PostgreSQL will treat the column type in question as a numeric.\n"
                "            This may result in a slow sequential scan due to a comparison\n"
                "            being performed between an integer or bigint value and a numeric value.\n\n"
                "            To allow for this potentially unwanted behavior, set\n"
                "            ActiveRecord::Base.raise_int_wider_than_64bit to false.\n"
            )
            with pytest.raises(Fault) as error:
                client.create("Asset", {"project": project, "code": "overflow", field: value})
            assert str(error.value) == (
                "API create() CRUD ERROR #6: Create failed for [Asset]: "
                "            Provided value outside of the range of a signed 64bit integer.\n"
            )
        assert client.find_one("Asset", [["id", "is", asset["id"]]], ["sg_fake_sg_text"])["sg_fake_sg_text"] is None
        if field == "sg_fake_sg_duration":
            assert client.update("Asset", asset["id"], {field: -2147483648.9})[field] == -(2**31)
            assert client.update("Asset", asset["id"], {field: 2147483647.9})[field] == 2**31 - 1
    finally:
        client.delete("Asset", asset["id"])


@pytest.mark.parametrize(("field", "input_value", "rounded", "same_value", "smaller"), [
    ("sg_fake_sg_float", 1.2345675, 1.234568, 1.2345684, 1.234567),
    ("sg_fake_sg_float", -0.0000005, -0.000001, -0.0000014, -0.000002),
    ("sg_fake_sg_currency", 1.005, 1.01, 1.014, 1.004),
    ("sg_fake_sg_currency", -2.675, -2.68, -2.684, -2.686),
])
def test_decimal_mutations_and_filters_use_source_precision(client, snapshot, field, input_value, rounded, same_value, smaller):
    """Round decimal writes and filter values to source precision, including half ties."""
    project = snapshot["seed"]["project"]
    asset = client.create("Asset", {"project": project, "code": "decimal precision", field: input_value})
    try:
        assert asset[field] == rounded
        filters = [["id", "is", asset["id"]]]
        assert client.find_one("Asset", filters + [[field, "is", same_value]])
        assert client.find_one("Asset", filters + [[field, "greater_than", smaller]])
        assert client.update("Asset", asset["id"], {field: input_value})[field] == rounded
    finally:
        client.delete("Asset", asset["id"])


@pytest.mark.parametrize(("field", "accepted", "overflow"), [
    ("sg_fake_sg_float", 999999999.9999994, 999999999.9999996),
    ("sg_fake_sg_currency", 9999999999999.99, 9999999999999.996),
])
def test_dynamic_decimal_mutations_enforce_source_bounds(client, snapshot, field, accepted, overflow):
    """Enforce observed dynamic decimal storage bounds after rounding."""
    project = snapshot["seed"]["project"]
    asset = client.create("Asset", {"project": project, "code": "decimal bounds", field: accepted})
    try:
        for value in (overflow, -overflow):
            with pytest.raises(Fault) as error:
                client.update("Asset", asset["id"], {field: value})
            assert str(error.value) == f"API update() CRUD ERROR #5: Update failed for [Asset.{field}]: Invalid statement."
            with pytest.raises(Fault) as error:
                client.create("Asset", {"project": project, "code": "overflow", field: value})
            assert str(error.value) == (
                "API create() CRUD ERROR #6: Create failed for [Asset]: "
                "PG::NumericValueOutOfRange: ERROR:  numeric field overflow\n"
            )
    finally:
        client.delete("Asset", asset["id"])


def test_datetime_mutations_normalize_to_utc(client, snapshot):
    """Return source-style update strings while storing normalized UTC datetimes."""
    project = snapshot["seed"]["project"]
    asset = client.create("Asset", {
        "project": project, "code": "datetime mutation test",
        "sg_fake_sg_date_time": "2026-02-01T04:30:45+02:30",
    })
    filters = [["id", "is", asset["id"]]]
    field = "sg_fake_sg_date_time"
    try:
        assert asset[field] == datetime(2026, 2, 1, 2, 0, 45)
        for value, expected in [
            ("2026-02-01T04:30:45+02:30", "2026-02-01 02:00:45 UTC"),
            ("2026-02-30T00:00:00Z", "2026-03-02 00:00:00 UTC"),
            ("2026-01-01T23:59:60Z", "2026-01-02 00:00:00 UTC"),
            ("2026-01-01T00:00:00-14:00", "2026-01-01 14:00:00 UTC"),
        ]:
            assert client.update("Asset", asset["id"], {field: value})[field] == expected
            actual = client.find_one("Asset", filters, [field])[field]
            assert actual == datetime.strptime(expected, "%Y-%m-%d %H:%M:%S UTC")
        for value in ("2026-01-01T24:01:00Z", "2026-01-01T00:00:00+25:00"):
            with pytest.raises(Fault, match="Invalid date time format"):
                client.update("Asset", asset["id"], {field: value})
        assert client.update("Asset", asset["id"], {field: None})[field] is None
    finally:
        client.delete("Asset", asset["id"])


def test_task_milestone_mutations(client, snapshot):
    """Keep milestone dates and duration synchronized and reject contradictory inputs."""
    project = snapshot["seed"]["project"]
    fields = ["milestone", "start_date", "due_date", "duration"]
    task = client.create("Task", {
        "project": project, "content": "milestone test",
        "milestone": True, "start_date": "2026-12-07",
    }, return_fields=fields)
    filters = [["id", "is", task["id"]]]
    try:
        assert [task[field] for field in fields] == [True, "2026-12-07", "2026-12-07", 0]
        assert client.update("Task", task["id"], {"duration": 480})["duration"] == 0
        client.update("Task", task["id"], {"due_date": "2026-12-10"})
        row = client.find_one("Task", filters, fields)
        assert [row[field] for field in fields] == [True, "2026-12-10", "2026-12-10", 0]
        with pytest.raises(Fault, match="Task.milestone set with non-matching"):
            client.update("Task", task["id"], {
                "milestone": True, "start_date": "2026-12-11", "due_date": "2026-12-12",
            })
        assert client.find_one("Task", filters, fields) == row
        client.update("Task", task["id"], {"start_date": None})
        row = client.find_one("Task", filters, fields)
        assert [row[field] for field in fields] == [True, None, None, 0]
    finally:
        client.delete("Task", task["id"])


def test_milestone_clears_existing_split_task(client, snapshot):
    """Read cloned split metadata and match the source milestone transition."""
    project = snapshot["seed"]["project"]
    task = client.create("Task", {"project": project, "content": "split milestone test"})
    splits = [{"start": "2026-12-07", "end": "2026-12-08"},
              {"start": "2026-12-10", "end": "2026-12-11"}]
    with sqlite3.connect(client._fake_sg_test_database) as database:
        database.execute(
            "UPDATE Task SET start_date = ?, due_date = ?, duration = ?, splits = ?, split_durations = ? WHERE id = ?",
            ("2026-12-07", "2026-12-11", 1920, json.dumps(splits), json.dumps([2, 1, 2]), task["id"]),
        )
    fields = ["start_date", "due_date", "duration", "milestone", "splits", "split_durations"]
    filters = [["id", "is", task["id"]]]
    try:
        assert client.find_one("Task", filters, fields)["splits"] == splits
        with pytest.raises(Fault, match="only one calendar day away"):
            client.update("Task", task["id"], {"due_date": "2026-12-09"})
        client.update("Task", task["id"], {"milestone": True})
        result = client.find_one("Task", filters, fields)
        assert [result[field] for field in fields] == [
            "2026-12-11", "2026-12-11", 0, True, None, [2, 1, 2],
        ]
    finally:
        client.delete("Task", task["id"])


def test_set_and_clear_split_task(client, snapshot):
    """Set split segments, validate their gaps, and clear them without losing duration."""
    project = snapshot["seed"]["project"]
    task = client.create("Task", {"project": project, "content": "split task test"})
    splits = [{"start": "2026-12-07", "end": "2026-12-08"},
              {"start": "2026-12-10", "end": "2026-12-11"}]
    fields = ["start_date", "due_date", "duration", "milestone", "splits", "split_durations"]
    filters = [["id", "is", task["id"]]]
    try:
        result = client.update("Task", task["id"], {
            "splits": splits, "start_date": "2026-12-01", "duration": 1,
        })
        assert result["splits"] == splits
        assert result["start_date"] == "2026-12-07"
        assert result["duration"] == 1920
        row = client.find_one("Task", filters, fields)
        assert [row[field] for field in fields] == [
            "2026-12-07", "2026-12-11", 1920, False, splits, [2, 1, 2],
        ]
        with sqlite3.connect(client._fake_sg_test_database) as database:
            database.execute(
                "UPDATE Task SET updated_at = ? WHERE id = ?", ("2001-01-01T00:00:00Z", task["id"]),
            )
        result = client.update("Task", task["id"], {
            "splits": splits, "milestone": True, "start_date": "2026-12-01",
        })
        assert result["milestone"] is False
        assert result["start_date"] == "2026-12-07"
        assert client.find_one("Task", filters, ["updated_at"])["updated_at"].year == 2001
        client.update("Task", task["id"], {
            "start_date": "2026-12-07", "due_date": "2026-12-11",
        })
        assert client.find_one("Task", filters, ["updated_at"])["updated_at"].year > 2001
        adjacent = [splits[0], {"start": "2026-12-09", "end": "2026-12-10"}]
        with pytest.raises(Fault, match="only one calendar day away"):
            client.update("Task", task["id"], {"splits": adjacent})
        assert client.find_one("Task", filters, fields) == row
        assert client.update("Task", task["id"], {"splits": None})["splits"] is None
        row = client.find_one("Task", filters, fields)
        assert [row[field] for field in fields] == [
            "2026-12-07", "2026-12-10", 1920, False, None, None,
        ]
    finally:
        client.delete("Task", task["id"])


@pytest.mark.parametrize(("initial", "update", "expected"), [
    ({"start_date": "2026-12-11", "duration": 481}, None, ("2026-12-11", "2026-12-14", 481)),
    ({"start_date": "2026-12-12", "duration": 960}, None, ("2026-12-12", "2026-12-15", 960)),
    ({"due_date": "2026-12-13", "duration": 480}, None, ("2026-12-11", "2026-12-13", 480)),
    ({"start_date": "2026-12-12", "due_date": "2026-12-13"}, None, ("2026-12-12", "2026-12-13", 0)),
    ({"start_date": "2026-12-11", "duration": 1}, {"due_date": "2026-12-11"},
     ("2026-12-11", "2026-12-11", 480)),
    ({"start_date": "2026-12-07", "duration": 960}, {"start_date": "2026-12-11"},
     ("2026-12-11", "2026-12-14", 960)),
    ({"start_date": "2026-12-07", "duration": 960}, {"due_date": "2026-12-10"},
     ("2026-12-07", "2026-12-10", 1920)),
    ({"start_date": "2026-12-07", "duration": 960}, {"due_date": "2026-12-06"},
     ("2026-12-03", "2026-12-06", 960)),
    ({"start_date": "2026-12-07", "duration": 960}, {"duration": None},
     ("2026-12-07", "2026-12-08", None)),
    ({"start_date": "2026-12-07", "duration": 960}, {"start_date": None},
     (None, "2026-12-08", 960)),
])
def test_unsplit_task_scheduling(client, snapshot, initial, update, expected):
    """Reproduce observed date and duration transitions using the cloned workweek."""
    project = snapshot["seed"]["project"]
    fields = ["start_date", "due_date", "duration", "milestone"]
    task = client.create("Task", {"project": project, "content": "schedule test", **initial},
                         return_fields=fields)
    try:
        if update is not None:
            client.update("Task", task["id"], update)
            task = client.find_one("Task", [["id", "is", task["id"]]], fields)
        assert tuple(task[field] for field in fields[:3]) == expected
        assert task["milestone"] is False
    finally:
        client.delete("Task", task["id"])


def test_task_schedule_respects_workday_settings(client, snapshot):
    """Use a dated holiday and a non-default workday length for duration calculations."""
    project = snapshot["seed"]["project"]
    path = client._fake_sg_test_database
    with sqlite3.connect(path) as database:
        database.execute("UPDATE _fake_sg_site_preferences SET value = 7.5 WHERE name = 'hours_per_day'")
        database.execute(
            "INSERT INTO _fake_sg_global_workday_rules VALUES (1, 0, '2026-12-07', '2026-12-07', 10, NULL)"
        )
        database.execute(
            "INSERT INTO _fake_sg_global_workday_rules VALUES (1, 0, NULL, NULL, 0, NULL)"
        )
    task = None
    try:
        task = client.create("Task", {
            "project": project, "content": "holiday schedule test",
            "start_date": "2026-12-07", "duration": 900,
        }, return_fields=["start_date", "due_date", "duration"])
        assert (task["start_date"], task["due_date"], task["duration"]) == (
            "2026-12-07", "2026-12-09", 900,
        )
    finally:
        if task is not None:
            client.delete("Task", task["id"])
        with sqlite3.connect(path) as database:
            database.execute("UPDATE _fake_sg_site_preferences SET value = 8 WHERE name = 'hours_per_day'")
            database.execute("DELETE FROM _fake_sg_global_workday_rules WHERE precedence = 10")
            database.execute(
                "DELETE FROM _fake_sg_global_workday_rules WHERE day_of_week = 1 AND working = 0 AND precedence = 0"
            )


def test_task_schedule_reference_mutations(client, snapshot):
    """Replay source Task scheduling transitions on the synthetic workweek."""
    project = snapshot["seed"]["entities"]["secondary_project"]
    fields = ["start_date", "due_date", "duration", "milestone"]
    for case in snapshot["task_schedule_mutations"]:
        task = client.create("Task", {
            "project": project, "content": "schedule reference replay", **case["initial"],
        })
        try:
            client.update("Task", task["id"], case["update"])
            result = client.find_one("Task", [["id", "is", task["id"]]], fields)
            assert {field: result[field] for field in fields} == case["result"], case
        finally:
            client.delete("Task", task["id"])


def test_task_create_schedule_reference_mutations(client, snapshot):
    """Replay source Task creation precedence for split and unsplit schedules."""
    project = snapshot["seed"]["entities"]["secondary_project"]
    fields = ["start_date", "due_date", "duration", "milestone", "splits", "split_durations"]
    for case in snapshot["task_create_mutations"]:
        task = client.create(
            "Task", {"project": project, "content": "create schedule replay", **case["data"]},
            return_fields=fields,
        )
        try:
            assert {field: task[field] for field in fields} == case["result"]
        finally:
            client.delete("Task", task["id"])


def test_task_split_reference_mutations(client, snapshot):
    """Replay source split transitions and confirm validation faults roll back."""
    project = snapshot["seed"]["entities"]["secondary_project"]
    fields = ["start_date", "due_date", "duration", "milestone", "splits", "split_durations"]
    for case in snapshot["task_split_mutations"]:
        task = client.create("Task", {"project": project, "content": "split reference replay"})
        try:
            setup = case["setup"]
            for step in (setup if isinstance(setup, list) else [setup]):
                if step:
                    client.update("Task", task["id"], step)
            if "error" in case:
                with pytest.raises(Fault) as caught:
                    client.update("Task", task["id"], case["update"])
                assert str(caught.value).replace(f"Task: {task['id']}", "Task: <id>") == case["error"]
            else:
                response = client.update("Task", task["id"], case["update"])
                assert {field: response[field] for field in case["update"]} == case["update_result"], case
            result = client.find_one("Task", [["id", "is", task["id"]]], fields)
            assert {field: result[field] for field in fields} == case["result"], case
        finally:
            client.delete("Task", task["id"])


def test_task_schedule_rejects_unavailable_workday_rules(client, snapshot):
    """Fail atomically rather than inventing a schedule when calendar data is incomplete."""
    project = snapshot["seed"]["project"]
    path = client._fake_sg_test_database
    with sqlite3.connect(path) as database:
        database.execute(
            "UPDATE _fake_sg_site_preferences SET value = 0 WHERE name = 'workday_rules_complete'"
        )
    try:
        with pytest.raises(Fault, match="requires a full-data clone"):
            client.create("Task", {
                "project": project, "content": "incomplete calendar",
                "start_date": "2026-12-07", "duration": 480,
            })
        assert client.find_one("Task", [["content", "is", "incomplete calendar"]]) is None
    finally:
        with sqlite3.connect(path) as database:
            database.execute(
                "UPDATE _fake_sg_site_preferences SET value = 1 WHERE name = 'workday_rules_complete'"
            )


def test_task_schedule_uses_project_workday_exceptions(client, snapshot):
    """Apply a project's dated exception without affecting another project."""
    project = snapshot["seed"]["project"]
    other_project = snapshot["seed"]["entities"]["secondary_project"]
    path = client._fake_sg_test_database
    with sqlite3.connect(path) as database:
        database.execute(
            "INSERT INTO WorkDayRule (id, project__type, project__id, day_of_week, working, "
            "start_date, end_date, precedence) VALUES "
            "(-100, 'Project', ?, 3, 0, '2026-12-09', '2026-12-09', 1)",
            (project["id"],),
        )
    tasks = []
    try:
        for owner, due in ((project, "2026-12-10"), (other_project, "2026-12-09")):
            task = client.create("Task", {
                "project": owner, "content": "project calendar",
                "start_date": "2026-12-07", "duration": 1440,
            }, return_fields=["due_date"])
            tasks.append(task)
            assert task["due_date"] == due
        client.update("Task", tasks[1]["id"], {"project": project, "duration": 1440})
        moved = client.find_one("Task", [["id", "is", tasks[1]["id"]]], ["due_date"])
        assert moved["due_date"] == "2026-12-10"
        with sqlite3.connect(path) as database:
            database.execute("UPDATE WorkDayRule SET working = 1, precedence = 10 WHERE id = -100")
            database.execute(
                "INSERT INTO _fake_sg_global_workday_rules VALUES "
                "(3, 0, '2026-12-09', '2026-12-09', 1, NULL)"
            )
        task = client.create("Task", {
            "project": project, "content": "project calendar precedence",
            "start_date": "2026-12-07", "duration": 1440,
        }, return_fields=["due_date"])
        tasks.append(task)
        assert task["due_date"] == "2026-12-09"
    finally:
        for task in tasks:
            client.delete("Task", task["id"])
        with sqlite3.connect(path) as database:
            database.execute("DELETE FROM WorkDayRule WHERE id = -100")
            database.execute("DELETE FROM _fake_sg_global_workday_rules WHERE precedence = 1")


def test_project_calendar_reference_mutations(client, snapshot):
    """Replay source Task scheduling against a project-specific holiday."""
    project = snapshot["seed"]["project"]
    path = client._fake_sg_test_database
    with sqlite3.connect(path) as database:
        database.execute(
            "INSERT INTO WorkDayRule (id, project__type, project__id, day_of_week, working, "
            "start_date, end_date, precedence) VALUES "
            "(-100, 'Project', ?, 3, 0, '2026-12-09', '2026-12-09', 1)",
            (project["id"],),
        )
    fields = ["start_date", "due_date", "duration", "splits", "split_durations"]
    try:
        for case in snapshot["project_calendar_mutations"]:
            task = client.create("Task", {
                "project": project, "content": "project calendar replay", **case["initial"],
            })
            try:
                if case["update"]:
                    client.update("Task", task["id"], case["update"])
                result = client.find_one("Task", [["id", "is", task["id"]]], fields)
                assert {field: result[field] for field in fields} == case["result"], case
            finally:
                client.delete("Task", task["id"])
    finally:
        with sqlite3.connect(path) as database:
            database.execute("DELETE FROM WorkDayRule WHERE id = -100")


def test_task_schedule_uses_assignee_workday_exceptions(client, snapshot):
    """Use assigned-user exceptions and the union of multiple assignee calendars."""
    project = snapshot["seed"]["project"]
    first = snapshot["seed"]["entities"]["recipient"]
    second = snapshot["seed"]["entities"]["second_recipient"]
    path = client._fake_sg_test_database
    with sqlite3.connect(path) as database:
        database.execute(
            "INSERT INTO WorkDayRule (id, user__type, user__id, day_of_week, working, "
            "start_date, end_date, precedence) VALUES "
            "(-101, 'HumanUser', ?, 3, 0, '2026-12-09', '2026-12-09', 1)",
            (first["id"],),
        )
    tasks = []
    try:
        for assignees, due in (([], "2026-12-09"), ([first], "2026-12-10"),
                               ([second], "2026-12-09"), ([first, second], "2026-12-09")):
            task = client.create("Task", {
                "project": project, "content": "assignee calendar",
                "task_assignees": assignees, "start_date": "2026-12-07", "duration": 1440,
            }, return_fields=["due_date"])
            tasks.append(task)
            assert task["due_date"] == due
        client.update("Task", tasks[0]["id"], {"task_assignees": [first]})
        assert client.find_one("Task", [["id", "is", tasks[0]["id"]]], ["due_date"])["due_date"] == "2026-12-10"
        client.update("Task", tasks[0]["id"], {"task_assignees": []})
        assert client.find_one("Task", [["id", "is", tasks[0]["id"]]], ["due_date"])["due_date"] == "2026-12-09"
        with sqlite3.connect(path) as database:
            connection_id = database.execute(
                "SELECT id FROM TaskAssigneeConnection WHERE source__id = ? AND target__id = ?",
                (tasks[1]["id"], first["id"]),
            ).fetchone()[0]
            database.execute(
                "INSERT INTO _fake_sg_retired_entities VALUES ('TaskAssigneeConnection', ?)",
                (connection_id,),
            )
        client.update("Task", tasks[1]["id"], {"duration": 1440})
        assert client.find_one("Task", [["id", "is", tasks[1]["id"]]], ["due_date"])["due_date"] == "2026-12-09"
        with sqlite3.connect(path) as database:
            database.execute(
                "DELETE FROM _fake_sg_retired_entities WHERE entity_type = 'TaskAssigneeConnection' AND entity_id = ?",
                (connection_id,),
            )
            database.execute(
                "INSERT INTO _fake_sg_retired_entities VALUES ('HumanUser', ?)", (first["id"],),
            )
        client.update("Task", tasks[1]["id"], {"duration": 1440})
        assert client.find_one("Task", [["id", "is", tasks[1]["id"]]], ["due_date"])["due_date"] == "2026-12-09"
    finally:
        with sqlite3.connect(path) as database:
            database.execute(
                "DELETE FROM _fake_sg_retired_entities WHERE entity_type = 'HumanUser' AND entity_id = ?",
                (first["id"],),
            )
            database.execute(
                "DELETE FROM _fake_sg_retired_entities WHERE entity_type = 'TaskAssigneeConnection' AND entity_id IN "
                "(SELECT id FROM TaskAssigneeConnection WHERE source__id IN (%s))" % ",".join("?" * len(tasks)),
                [task["id"] for task in tasks],
            )
        for task in tasks:
            client.delete("Task", task["id"])
        with sqlite3.connect(path) as database:
            database.execute("DELETE FROM WorkDayRule WHERE id = -101")


def test_user_calendar_reference_mutations(client, snapshot):
    """Replay source user overrides, multiple assignees, and split reassignment."""
    project = snapshot["seed"]["project"]
    users = [snapshot["seed"]["entities"][key] for key in ("recipient", "second_recipient")]
    path = client._fake_sg_test_database
    with sqlite3.connect(path) as database:
        database.execute(
            "INSERT INTO WorkDayRule (id, project__type, project__id, day_of_week, working, "
            "start_date, end_date, precedence) VALUES "
            "(-100, 'Project', ?, 3, 0, '2026-12-09', '2026-12-09', 1)", (project["id"],),
        )
        database.execute(
            "INSERT INTO WorkDayRule (id, user__type, user__id, day_of_week, working, "
            "start_date, end_date, precedence) VALUES "
            "(-101, 'HumanUser', ?, 3, 1, '2026-12-09', '2026-12-09', 1)", (users[0]["id"],),
        )
    fields = ["start_date", "due_date", "duration", "splits", "split_durations"]
    try:
        for case in snapshot["user_calendar_mutations"]:
            task = client.create("Task", {
                "project": project, "content": "user calendar replay",
                "start_date": "2026-12-07", "duration": 1440,
                "task_assignees": [users[index] for index in case["initial_users"]],
            })
            try:
                if case["splits"]:
                    client.update("Task", task["id"], {"splits": case["splits"]})
                if case["updated_users"] is not None:
                    client.update("Task", task["id"], {
                        "task_assignees": [users[index] for index in case["updated_users"]],
                    })
                result = client.find_one("Task", [["id", "is", task["id"]]], fields)
                assert {field: result[field] for field in fields} == case["result"], case
            finally:
                client.delete("Task", task["id"])
    finally:
        with sqlite3.connect(path) as database:
            database.execute("DELETE FROM WorkDayRule WHERE id IN (-100, -101)")


def test_recurring_calendar_reference_mutations(client, snapshot):
    """Replay recurring project and user rules, including open and inclusive bounds."""
    project = snapshot["seed"]["project"]
    user = snapshot["seed"]["entities"]["recipient"]
    path = client._fake_sg_test_database
    fields = ["start_date", "due_date", "duration"]
    for case in snapshot["recurring_calendar_mutations"]:
        assert case["owner"] in {"project", "user"}
        owner = project if case["owner"] == "project" else user
        with sqlite3.connect(path) as database:
            database.execute(
                f"INSERT INTO WorkDayRule (id, {case['owner']}__type, {case['owner']}__id, "
                "day_of_week, working, start_date, end_date, precedence) "
                "VALUES (-100, ?, ?, 3, 0, ?, ?, 1)",
                (owner["type"], owner["id"], case["start"], case["end"]),
            )
        try:
            task = client.create("Task", {
                "project": project, "content": "recurring calendar replay",
                "start_date": "2026-12-07", "duration": 1440,
                "task_assignees": [user] if case["owner"] == "user" else [],
            }, return_fields=fields)
            try:
                assert {field: task[field] for field in fields} == case["result"], case
            finally:
                client.delete("Task", task["id"])
        finally:
            with sqlite3.connect(path) as database:
                database.execute("DELETE FROM WorkDayRule WHERE id = -100")


def test_calendar_precedence_reference_mutations(client, snapshot):
    """Match source precedence and creation-order ties for scoped calendar rules."""
    project = snapshot["seed"]["project"]
    user = snapshot["seed"]["entities"]["recipient"]
    path = client._fake_sg_test_database
    for case in snapshot["calendar_precedence_mutations"]:
        with sqlite3.connect(path) as database:
            for index, (owner, working, precedence) in enumerate(case["rules"]):
                assert owner in {"project", "user"}
                link = project if owner == "project" else user
                database.execute(
                    f"INSERT INTO WorkDayRule (id, {owner}__type, {owner}__id, "
                    "day_of_week, working, precedence) VALUES (?, ?, ?, 3, ?, ?)",
                    (-100 + index, link["type"], link["id"], working, precedence),
                )
        try:
            task = client.create("Task", {
                "project": project, "content": "calendar precedence replay",
                "start_date": "2026-12-07", "duration": 1440,
                "task_assignees": [user] if any(rule[0] == "user" for rule in case["rules"]) else [],
            }, return_fields=["due_date"])
            try:
                assert task["due_date"] == case["due_date"], case
            finally:
                client.delete("Task", task["id"])
        finally:
            with sqlite3.connect(path) as database:
                database.execute("DELETE FROM WorkDayRule WHERE id IN (-100, -99)")


def test_site_workday_rule_reschedules_tasks_across_projects(client, snapshot):
    """Match the isolated reference's site-wide rule creation, retirement, and revival."""
    projects = [snapshot["seed"]["project"], snapshot["seed"]["entities"]["secondary_project"]]
    tasks = []
    rule = None
    try:
        for project in projects:
            tasks.append(client.create("Task", {
                "project": project, "content": "site calendar lifecycle",
                "start_date": "2031-02-03", "duration": 1440,
            }))

        def due_dates():
            """Read the dates affected by the temporary site-wide exception."""
            return [
                client.find_one("Task", [["id", "is", task["id"]]], ["due_date"])["due_date"]
                for task in tasks
            ]

        assert due_dates() == ["2031-02-05", "2031-02-05"]
        rule = client.create("WorkDayRule", {
            "day_of_week": 3, "working": False, "precedence": 1,
            "start_date": "2031-02-05", "end_date": "2031-02-05",
        })
        assert due_dates() == ["2031-02-06", "2031-02-06"]
        assert client.delete("WorkDayRule", rule["id"])
        assert due_dates() == ["2031-02-05", "2031-02-05"]
        assert client.revive("WorkDayRule", rule["id"])
        assert due_dates() == ["2031-02-06", "2031-02-06"]
    finally:
        for task in tasks:
            client.delete("Task", task["id"])
        if rule is not None:
            client.delete("WorkDayRule", rule["id"])


def test_site_workday_rule_missing_calendar_entry_rolls_back(client):
    """Keep the rule active when its cloned calendar entry is unexpectedly missing."""
    rule = client.create("WorkDayRule", {
        "day_of_week": 3, "working": False, "precedence": 11,
        "start_date": "2031-02-05", "end_date": "2031-02-05",
    })
    try:
        with sqlite3.connect(client._fake_sg_test_database) as database:
            database.execute("DELETE FROM _fake_sg_global_workday_rules WHERE precedence = 11")
        with pytest.raises(Fault, match="missing from the cloned calendar"):
            client.delete("WorkDayRule", rule["id"])
        assert client.find_one("WorkDayRule", [["id", "is", rule["id"]]]) is not None
    finally:
        with sqlite3.connect(client._fake_sg_test_database) as database:
            database.execute(
                "INSERT INTO _fake_sg_global_workday_rules VALUES (3, 0, '2031-02-05', '2031-02-05', 11, NULL)"
            )
        client.delete("WorkDayRule", rule["id"])


def test_site_workday_rule_requires_complete_calendar(client):
    """Reject site-wide mutations if the clone did not copy all workday rules."""
    path = client._fake_sg_test_database
    with sqlite3.connect(path) as database:
        database.execute(
            "UPDATE _fake_sg_site_preferences SET value = 0 WHERE name = 'workday_rules_complete'"
        )
    try:
        with pytest.raises(Fault, match="requires a full-data clone"):
            client.create("WorkDayRule", {
                "day_of_week": 3, "working": False, "precedence": 1,
                "start_date": "2031-02-05", "end_date": "2031-02-05",
            })
    finally:
        with sqlite3.connect(path) as database:
            database.execute(
                "UPDATE _fake_sg_site_preferences SET value = 1 WHERE name = 'workday_rules_complete'"
            )


def test_site_workday_rule_precedence_and_duplicates(client, snapshot):
    """Keep scoped tie precedence and retain an identical remaining site rule."""
    projects = [snapshot["seed"]["project"], snapshot["seed"]["entities"]["secondary_project"]]
    tasks = []
    rules = []
    try:
        for project in projects:
            tasks.append(client.create("Task", {
                "project": project, "content": "site calendar precedence",
                "start_date": "2031-02-03", "duration": 1440,
            }))
        date_rule = {
            "day_of_week": 3, "precedence": 1,
            "start_date": "2031-02-05", "end_date": "2031-02-05",
        }
        rules.append(client.create("WorkDayRule", {**date_rule, "project": projects[0], "working": True}))
        rules.append(client.create("WorkDayRule", {**date_rule, "working": False}))
        rules.append(client.create("WorkDayRule", {**date_rule, "working": False}))
        assert client.delete("WorkDayRule", rules[1]["id"])
        assert [
            client.find_one("Task", [["id", "is", task["id"]]], ["due_date"])["due_date"]
            for task in tasks
        ] == ["2031-02-05", "2031-02-06"]
    finally:
        for task in tasks:
            client.delete("Task", task["id"])
        for rule in reversed(rules):
            client.delete("WorkDayRule", rule["id"])


def test_site_workday_rule_batch_rollback(client, snapshot):
    """Roll back calendar rows and rescheduled tasks when a later batch operation fails."""
    project = snapshot["seed"]["project"]
    task = client.create("Task", {
        "project": project, "content": "site calendar batch rollback",
        "start_date": "2031-02-03", "duration": 1440,
    })
    try:
        with pytest.raises(Fault):
            client.batch([
                {"request_type": "create", "entity_type": "WorkDayRule", "data": {
                    "day_of_week": 3, "working": False, "precedence": 19,
                    "start_date": "2031-02-05", "end_date": "2031-02-05",
                }},
                {"request_type": "update", "entity_type": "Task", "entity_id": task["id"],
                 "data": {"start_date": "invalid-date"}},
            ])
        assert client.find_one("Task", [["id", "is", task["id"]]], ["due_date"])["due_date"] == "2031-02-05"
        with sqlite3.connect(client._fake_sg_test_database) as database:
            assert database.execute(
                "SELECT COUNT(*) FROM _fake_sg_global_workday_rules WHERE precedence = 19"
            ).fetchone() == (0,)
    finally:
        client.delete("Task", task["id"])


def test_workday_rule_reference_mutations(client, snapshot):
    """Replay scheduling side effects of creating, deleting, and reviving scoped rules."""
    project = snapshot["seed"]["project"]
    user = snapshot["seed"]["entities"]["recipient"]
    fields = ["start_date", "due_date", "duration", "milestone", "splits", "split_durations"]
    tasks = []
    try:
        for assigned, initial in (
            (False, {"start_date": "2026-12-07", "duration": 1440}),
            (True, {"start_date": "2026-12-07", "duration": 1440}),
            (True, {"start_date": "2026-12-07"}),
            (True, {"start_date": "2026-12-09", "milestone": True}),
            (True, {"start_date": "2026-12-07", "duration": 1440}),
        ):
            tasks.append(client.create("Task", {
                "project": project, "content": "rule lifecycle replay",
                "task_assignees": [user] if assigned else [], **initial,
            }))
        client.update("Task", tasks[-1]["id"], {"splits": [
            {"start": "2026-12-07", "end": "2026-12-08"},
            {"start": "2026-12-14", "end": "2026-12-15"},
        ]})

        def capture():
            """Read only schedule fields for comparison with the source."""
            rows = []
            for task in tasks:
                row = client.find_one("Task", [["id", "is", task["id"]]], fields)
                rows.append({field: row[field] for field in fields})
            return rows

        for case in snapshot["workday_rule_mutations"]:
            owner = case["owner"]
            rule = client.create("WorkDayRule", {
                owner: user if owner == "user" else project,
                "day_of_week": 3, "working": False, "precedence": 1,
            })
            try:
                assert capture() == case["created"], case
                assert client.delete("WorkDayRule", rule["id"])
                assert capture() == case["deleted"], case
                assert client.revive("WorkDayRule", rule["id"])
                assert capture() == case["revived"], case
            finally:
                client.delete("WorkDayRule", rule["id"])
    finally:
        for task in tasks:
            if task == tasks[-1]:
                client.update("Task", task["id"], {"splits": None})
            client.delete("Task", task["id"])


def test_workday_rule_split_recalculation_rolls_back(client, snapshot):
    """Roll back rule deletion when split reflow would produce adjacent segments."""
    project = snapshot["seed"]["project"]
    rule = client.create("WorkDayRule", {
        "project": project, "day_of_week": 3, "working": False, "precedence": 1,
        "start_date": "2026-12-09", "end_date": "2026-12-09",
    })
    task = client.create("Task", {"project": project, "content": "split rule rollback"})
    splits = [
        {"start": "2026-12-07", "end": "2026-12-08"},
        {"start": "2026-12-10", "end": "2026-12-11"},
    ]
    try:
        client.update("Task", task["id"], {"splits": splits})
        with pytest.raises(Fault, match="only one calendar day away"):
            client.delete("WorkDayRule", rule["id"])
        assert client.find_one("WorkDayRule", [["id", "is", rule["id"]]]) is not None
        assert client.find_one("Task", [["id", "is", task["id"]]], ["splits"])["splits"] == splits
    finally:
        client.update("Task", task["id"], {"splits": None})
        client.delete("Task", task["id"])
        client.delete("WorkDayRule", rule["id"])


def test_workday_rule_reflows_only_matching_split_dates(client, snapshot):
    """Keep unrelated splits intact but reflow even a matching unchanged workday."""
    project = snapshot["seed"]["project"]
    task = client.create("Task", {"project": project, "content": "split rule range"})
    splits = [
        {"start": "2026-12-07", "end": "2026-12-08"},
        {"start": "2026-12-14", "end": "2026-12-15"},
    ]
    try:
        client.update("Task", task["id"], {"splits": splits})
        future = client.create("WorkDayRule", {
            "project": project, "day_of_week": 3, "working": False, "precedence": 1,
            "start_date": "2027-01-06", "end_date": "2027-01-06",
        })
        try:
            assert client.find_one("Task", [["id", "is", task["id"]]], ["splits"])["splits"] == splits
        finally:
            client.delete("WorkDayRule", future["id"])
        matching = client.create("WorkDayRule", {
            "project": project, "day_of_week": 3, "working": True, "precedence": 1,
        })
        try:
            result = client.find_one("Task", [["id", "is", task["id"]]], ["splits", "split_durations"])
            assert result["splits"] == [
                splits[0], {"start": "2026-12-12", "end": "2026-12-15"},
            ]
            assert result["split_durations"] == [2, 3, 2]
        finally:
            client.delete("WorkDayRule", matching["id"])
    finally:
        client.update("Task", task["id"], {"splits": None})
        client.delete("Task", task["id"])


def test_workday_rule_creation_defaults(client, snapshot):
    """Apply observed default weekday, working flag, precedence, and display name to new rules."""
    project = snapshot["seed"]["project"]
    fields = ["day_of_week", "working", "precedence", "description", "cached_display_name"]
    rule = client.create("WorkDayRule", {"project": project}, return_fields=fields)
    try:
        assert {field: rule[field] for field in fields} == {
            "day_of_week": 0, "working": False, "precedence": 0,
            "description": None, "cached_display_name": "Work Day Rule",
        }
    finally:
        client.delete("WorkDayRule", rule["id"])
    described = client.create(
        "WorkDayRule", {"project": project, "description": "  Studio Holiday  "},
        return_fields=["description", "cached_display_name"],
    )
    try:
        assert described["description"] == "Studio Holiday"
        assert described["cached_display_name"] == "Studio Holiday"
    finally:
        client.delete("WorkDayRule", described["id"])
    for field in ("day_of_week", "precedence"):
        with pytest.raises(Fault, match="cannot be null"):
            client.create("WorkDayRule", {"project": project, field: None})


def test_work_schedule_api_reference(client, snapshot):
    """Replay real-server work_schedule_read, work_schedule_update, duration recalculation, and faults."""
    ref = snapshot["work_schedule_api"]
    project = client.create("Project", {"name": "work schedule api replay"})
    user = client.create("HumanUser", {"firstname": "Schedule", "lastname": "Replay"})
    proj_ref = {"type": "Project", "id": project["id"]}
    user_ref = {"type": "HumanUser", "id": user["id"]}
    created_rules = []
    created_tasks = []
    fields = ["start_date", "due_date", "duration", "milestone", "splits", "split_durations"]
    try:
        # 1. Studio read before scoped rules
        studio_case = ref["read_cases"][0]
        assert client.work_schedule_read(
            studio_case["start_date"], studio_case["end_date"],
        ) == studio_case["result"]

        # 2. Scoped rules, reasons, and date-bound precedence tie-breaking
        for spec in ref["rule_specs"]:
            data = {k: v for k, v in spec.items() if k != "owner"}
            if spec["owner"] in ("project", "both"):
                data["project"] = proj_ref
            if spec["owner"] in ("user", "both"):
                data["user"] = user_ref
            created_rules.append(client.create("WorkDayRule", data)["id"])
        for case in ref["read_cases"][1:]:
            actual = client.work_schedule_read(
                case["start_date"], case["end_date"],
                project=proj_ref if case["use_project"] else None,
                user=user_ref if case["use_user"] else None,
            )
            assert actual == case["result"], f"Mismatch in read case {case['label']}"
        for rule_id in created_rules:
            client.delete("WorkDayRule", rule_id)
        created_rules.clear()

        # 3. work_schedule_update replacement and return payloads
        upd_1 = client.work_schedule_update(
            "2026-12-08", False, description="  synthetic holiday  ", project=proj_ref,
        )
        upd_2 = client.work_schedule_update(
            "2026-12-08", True, description="", project=proj_ref,
        )
        upd_user = client.work_schedule_update(
            "2026-12-12", True, description="synthetic sat", user=user_ref,
        )
        actual_payloads = [
            {
                "date": res["date"], "working": res["working"], "description": res["description"],
                "has_project": res["project"] is not None, "has_user": res["user"] is not None,
            }
            for res in (upd_1, upd_2, upd_user)
        ]
        assert actual_payloads == ref["update_payloads"]
        assert client.work_schedule_read("2026-12-08", "2026-12-08", project=proj_ref) == (
            ref["after_updates_read"]["project"]
        )
        assert client.work_schedule_read("2026-12-12", "2026-12-12", user=user_ref) == (
            ref["after_updates_read"]["user"]
        )
        for owner_field, owner in (("project", proj_ref), ("user", user_ref)):
            for rule in client.find("WorkDayRule", [[owner_field, "is", owner]], ["id"]):
                client.delete("WorkDayRule", rule["id"])

        # 4. recalculate_field="duration" vs "due_date" on unsplit, split, and milestone tasks
        tasks = []
        for spec in ref["task_specs"]:
            task = client.create(
                "Task", {"project": proj_ref, "content": f"ws {spec['label']}", **spec["initial"]},
            )
            created_tasks.append(task["id"])
            if spec["splits"]:
                client.update("Task", task["id"], {"splits": spec["splits"]})
            tasks.append((spec["label"], task["id"]))

        def snapshot_tasks():
            """Read scheduling fields for all replay tasks."""
            return {
                label: {
                    field: client.find_one("Task", [["id", "is", tid]], fields)[field]
                    for field in fields
                }
                for label, tid in tasks
            }

        client.work_schedule_update(
            "2026-12-09", False, description="synthetic dur off",
            project=proj_ref, recalculate_field="duration",
        )
        assert snapshot_tasks() == ref["after_dur_off"]
        client.work_schedule_update(
            "2026-12-09", True, description="synthetic dur on",
            project=proj_ref, recalculate_field="duration",
        )
        assert snapshot_tasks() == ref["after_dur_on"]
        client.work_schedule_update(
            "2026-12-09", False, description="synthetic due off",
            project=proj_ref, recalculate_field="due_date",
        )
        assert snapshot_tasks() == ref["after_due_off"]

        # 5. Validation faults
        fault_calls = {
            "read_reversed": (
                "work_schedule_read",
                {"start_date": "2026-12-10", "end_date": "2026-12-08", "project": None, "user": None},
            ),
            "read_bad_format": (
                "work_schedule_read",
                {"start_date": "bad", "end_date": "2026-12-08", "project": None, "user": None},
            ),
            "read_invalid_date": (
                "work_schedule_read",
                {"start_date": "2026-12-08", "end_date": "2026-02-30", "project": None, "user": None},
            ),
            "read_wrong_project_type": (
                "work_schedule_read",
                {"start_date": "2026-12-08", "end_date": "2026-12-08",
                 "project": {"type": "Shot", "id": 1}, "user": None},
            ),
            "read_missing_project_id": (
                "work_schedule_read",
                {"start_date": "2026-12-08", "end_date": "2026-12-08",
                 "project": {"type": "Project"}, "user": None},
            ),
            "update_both_owners": (
                "work_schedule_update",
                {"date": "2026-12-09", "working": False, "description": None,
                 "project": proj_ref, "user": user_ref, "recalculate_field": None},
            ),
            "update_bad_recalc": (
                "work_schedule_update",
                {"date": "2026-12-09", "working": False, "description": None,
                 "project": proj_ref, "user": None, "recalculate_field": "start_date"},
            ),
            "update_bad_working": (
                "work_schedule_update",
                {"date": "2026-12-09", "working": "yes", "description": None,
                 "project": proj_ref, "user": None, "recalculate_field": None},
            ),
            "update_missing_project": (
                "work_schedule_update",
                {"date": "2026-12-09", "working": False, "description": None,
                 "project": {"type": "Project", "id": 99999999}, "user": None,
                 "recalculate_field": None},
            ),
            "update_missing_user": (
                "work_schedule_update",
                {"date": "2026-12-09", "working": False, "description": None,
                 "project": None, "user": {"type": "HumanUser", "id": 99999999},
                 "recalculate_field": None},
            ),
        }
        for case in ref["error_cases"]:
            method, params = fault_calls[case["label"]]
            with pytest.raises(Fault) as exc_info:
                client._call_rpc(method, params)
            expected_prefix = case["error"].splitlines()[0]
            assert str(exc_info.value).splitlines()[0] == expected_prefix
    finally:
        for tid in created_tasks:
            try:
                client.update("Task", tid, {"splits": None})
            except Fault:
                pass
            client.delete("Task", tid)
        for owner_field, owner in (("project", proj_ref), ("user", user_ref)):
            for rule in client.find("WorkDayRule", [[owner_field, "is", owner]], ["id"]):
                client.delete("WorkDayRule", rule["id"])
        for rule_id in created_rules:
            try:
                client.delete("WorkDayRule", rule_id)
            except Fault:
                pass
        client.delete("HumanUser", user["id"])
        client.delete("Project", project["id"])


def test_work_schedule_studio_update_and_incomplete_clone(client, snapshot):
    """Support studio-wide work_schedule_update and enforce full-data clone for scoped reads/updates."""
    project = snapshot["seed"]["project"]
    try:
        res = client.work_schedule_update("2099-01-05", False, description="  Studio Break  ")
        assert res == {
            "date": "2099-01-05", "working": False, "description": "Studio Break",
            "project": None, "user": None,
        }
        assert client.work_schedule_read("2099-01-05", "2099-01-05") == {
            "2099-01-05": {
                "working": False, "description": "Studio Break", "reason": "STUDIO_EXCEPTION",
            },
        }
        # Replacing the same studio date updates the global rule cleanly.
        res2 = client.work_schedule_update("2099-01-05", True, description="Back to work")
        assert res2["working"] is True
        assert client.work_schedule_read("2099-01-05", "2099-01-05") == {
            "2099-01-05": {
                "working": True, "description": "Back to work", "reason": "STUDIO_EXCEPTION",
            },
        }
    finally:
        for rule in client.find(
            "WorkDayRule",
            [["start_date", "is", "2099-01-05"], ["end_date", "is", "2099-01-05"]],
            ["id"],
        ):
            client.delete("WorkDayRule", rule["id"])
    assert client.work_schedule_read("2099-01-05", "2099-01-05") == {
        "2099-01-05": {"working": True, "description": None, "reason": "STUDIO_WORK_WEEK"},
    }
    # Incomplete clone still permits studio work_schedule_read, but rejects scoped read and update.
    with sqlite3.connect(client._fake_sg_test_database) as database:
        database.execute(
            "UPDATE _fake_sg_site_preferences SET value = 0 WHERE name = 'workday_rules_complete'"
        )
    try:
        assert client.work_schedule_read("2026-12-07", "2026-12-07") == {
            "2026-12-07": {"working": True, "description": None, "reason": "STUDIO_WORK_WEEK"},
        }
        with pytest.raises(Fault, match="full-data clone"):
            client.work_schedule_read("2026-12-07", "2026-12-07", project=project)
        with pytest.raises(Fault, match="full-data clone"):
            client.work_schedule_update("2026-12-07", False, project=project)
    finally:
        with sqlite3.connect(client._fake_sg_test_database) as database:
            database.execute(
                "UPDATE _fake_sg_site_preferences SET value = 1 WHERE name = 'workday_rules_complete'"
            )


def test_task_schedule_combined_project_user_rule(client, snapshot):
    """Apply combined rules only to matching assignments, including lifecycle and precedence."""
    project = snapshot["seed"]["project"]
    other_project = snapshot["seed"]["entities"]["secondary_project"]
    user, other_user = [snapshot["seed"]["entities"][key] for key in ("recipient", "second_recipient")]
    tasks = []
    rules = []
    try:
        for owner, assignees in ((project, [user]), (project, [other_user]),
                                 (other_project, [user]), (project, [])):
            tasks.append(client.create("Task", {
                "project": owner, "content": "combined calendar rule",
                "task_assignees": assignees, "start_date": "2026-12-07", "duration": 1440,
            }))

        def due_dates():
            """Read the tasks' current end dates after a rule mutation."""
            return [client.find_one("Task", [["id", "is", task["id"]]], ["due_date"])["due_date"]
                    for task in tasks]

        assert due_dates() == ["2026-12-09"] * 4
        combined = client.create("WorkDayRule", {
            "project": project, "user": user, "day_of_week": 3, "working": False, "precedence": 1,
        })
        rules.append(combined)
        assert due_dates() == ["2026-12-10", "2026-12-09", "2026-12-09", "2026-12-09"]
        assert client.delete("WorkDayRule", combined["id"])
        assert due_dates() == ["2026-12-09"] * 4
        assert client.revive("WorkDayRule", combined["id"])
        assert due_dates()[0] == "2026-12-10"
        other = client.create("WorkDayRule", {
            "user": user, "day_of_week": 3, "working": True, "precedence": 1,
        })
        rules.append(other)
        assert due_dates()[0] == "2026-12-10"
        stronger = client.create("WorkDayRule", {
            "user": user, "day_of_week": 3, "working": True, "precedence": 2,
        })
        rules.append(stronger)
        assert due_dates()[0] == "2026-12-09"
    finally:
        for task in tasks:
            client.delete("Task", task["id"])
        for rule in reversed(rules):
            client.delete("WorkDayRule", rule["id"])


def test_split_task_noop_assignee_update_reflows(client, snapshot):
    """Reflow split dates even when the submitted assignment leaves links unchanged."""
    project = snapshot["seed"]["project"]
    user = snapshot["seed"]["entities"]["recipient"]
    task = client.create("Task", {
        "project": project, "content": "split no-op assignee", "task_assignees": [user],
    })
    try:
        client.update("Task", task["id"], {"splits": [
            {"start": "2026-12-07", "end": "2026-12-08"},
            {"start": "2026-12-14", "end": "2026-12-15"},
        ]})
        for mode, assignees in (("set", [user]), ("add", [user]), ("remove", [])):
            client.update("Task", task["id"], {"task_assignees": assignees},
                          multi_entity_update_modes={"task_assignees": mode})
            saved = client.find_one("Task", [["id", "is", task["id"]]],
                                    ["splits", "split_durations", "duration"])
            assert saved["splits"] == [
                {"start": "2026-12-07", "end": "2026-12-08"},
                {"start": "2026-12-12", "end": "2026-12-15"},
            ]
            assert saved["split_durations"] == [2, 3, 2]
            assert saved["duration"] == 1920
    finally:
        client.update("Task", task["id"], {"splits": None})
        client.delete("Task", task["id"])


def test_image_clear_also_clears_filmstrip(client, snapshot):
    """Return stored image URLs and clear both thumbnail fields together."""
    project = snapshot["seed"]["project"]
    asset = client.create("Asset", {"project": project, "code": "image clear"})
    try:
        with sqlite3.connect(client._fake_sg_test_database) as database:
            database.execute(
                "UPDATE Asset SET image = ?, filmstrip_image = ? WHERE id = ?",
                ("https://example.invalid/image", "https://example.invalid/filmstrip", asset["id"]),
            )
        before = client.find_one("Asset", [["id", "is", asset["id"]]], ["image", "filmstrip_image"])
        assert before["image"] == "https://example.invalid/image"
        assert before["filmstrip_image"] == "https://example.invalid/filmstrip"
        assert client.update("Asset", asset["id"], {"image": None})["image"] is None
        after = client.find_one("Asset", [["id", "is", asset["id"]]], ["image", "filmstrip_image"])
        assert after["image"] is None
        assert after["filmstrip_image"] is None
    finally:
        client.delete("Asset", asset["id"])


def test_thumbnail_uploads_through_create_and_update(client, snapshot, tmp_path):
    """Upload, read, and clear image and filmstrip fields through the Python client."""
    project = snapshot["seed"]["project"]
    path = tmp_path / "synthetic.png"
    contents = base64.b64decode(
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="
    )
    path.write_bytes(contents)
    asset = client.create("Asset", {
        "project": project, "code": "thumbnail upload", "image": str(path),
        "filmstrip_image": str(path),
    })
    try:
        assert asset["image"].startswith(f"{client.base_url}/thumbnail/api_image/")
        assert asset["filmstrip_image"] == f"{client.base_url}/thumbnail/filmstrip/Asset/{asset['id']}"
        with urlopen(asset["image"]) as response:
            assert response.headers["Content-Type"] == "image/jpeg"
            assert response.read().startswith(b"\xff\xd8")
        with urlopen(asset["filmstrip_image"]) as response:
            assert response.read() == contents
        result = client.update("Asset", asset["id"], {"image": str(path)})
        assert result["image"].split("?")[0] != asset["image"].split("?")[0]
        row = client.find_one("Asset", [["id", "is", asset["id"]]], ["image", "filmstrip_image"])
        assert row["image"].split("?")[0] == result["image"].split("?")[0]
        assert row["filmstrip_image"] == asset["filmstrip_image"]
        bad = tmp_path / "invalid.png"
        bad.write_bytes(b"not an image")
        with pytest.raises(ShotgunError):
            client.upload_thumbnail("Asset", asset["id"], str(bad))
        assert client.find_one("Asset", [["id", "is", asset["id"]]], ["image"])["image"].split("?")[0] == result["image"].split("?")[0]
        with pytest.raises(ShotgunError):
            client.upload_thumbnail("Asset", 2_000_000_000, str(path))
        client.update("Asset", asset["id"], {"image": None})
        cleared = client.find_one("Asset", [["id", "is", asset["id"]]], ["image", "filmstrip_image"])
        observed = {
            "image_path_matches": asset["image"].startswith(f"{client.base_url}/thumbnail/api_image/"),
            "filmstrip_path_matches": asset["filmstrip_image"] == f"{client.base_url}/thumbnail/filmstrip/Asset/{asset['id']}",
            "both_cleared": cleared["image"] is None and cleared["filmstrip_image"] is None,
        }
        assert observed == snapshot["thumbnail_mutations"]
        with pytest.raises(HTTPError) as error:
            urlopen(asset["filmstrip_image"])
        assert error.value.code == 404
    finally:
        client.delete("Asset", asset["id"])


def test_share_thumbnails_and_filmstrips(client, snapshot, tmp_path):
    """Share stored images atomically and retain original IDs through repeated shares."""
    project = snapshot["seed"]["project"]
    path = tmp_path / "synthetic.png"
    contents = base64.b64decode(
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="
    )
    path.write_bytes(contents)
    assets = []
    try:
        for code in ("share source", "share target", "share second target"):
            assets.append(client.create("Asset", {"project": project, "code": code}))
        source, target, second = assets
        image_id = client.upload_thumbnail("Asset", source["id"], str(path))
        film_id = client.upload_filmstrip_thumbnail("Asset", source["id"], str(path))
        with pytest.raises(ShotgunError):
            client.share_thumbnail(
                [target, {"type": "Asset", "id": 2_000_000_000}], source_entity=source,
            )
        target_before = client.find_one("Asset", [["id", "is", target["id"]]], ["image"])
        shared_image = client.share_thumbnail([target], source_entity=source)
        shared_film = client.share_thumbnail([target], source_entity=source, filmstrip_thumbnail=True)
        source_row = client.find_one("Asset", [["id", "is", source["id"]]], ["image", "filmstrip_image"])
        target_row = client.find_one("Asset", [["id", "is", target["id"]]], ["image", "filmstrip_image"])
        with urlopen(target_row["filmstrip_image"]) as response:
            assert response.read() == contents
        chained_film = client.share_thumbnail([second], source_entity=target, filmstrip_thumbnail=True)
        client.update("Asset", source["id"], {"image": None})
        empty_result = client.share_thumbnail([target], source_entity=source)
        cleared = client.find_one("Asset", [["id", "is", target["id"]]], ["image", "filmstrip_image"])
        assert {
            "invalid_is_atomic": target_before["image"] is None,
            "image_id_matches": shared_image == image_id,
            "film_id_matches": shared_film == film_id,
            "image_url_matches": target_row["image"].split("?")[0] == source_row["image"].split("?")[0],
            "film_url_targets_entity": target_row["filmstrip_image"].endswith(f"/Asset/{target['id']}"),
            "chained_film_id_matches": chained_film == film_id,
            "empty_clears_only_image": empty_result is None and cleared["image"] is None
            and cleared["filmstrip_image"] == target_row["filmstrip_image"],
        } == snapshot["thumbnail_sharing"]
        upload_id = client.share_thumbnail([target, second], thumbnail_path=str(path))
        shared = [
            client.find_one("Asset", [["id", "is", asset["id"]]], ["image"])["image"]
            for asset in (target, second)
        ]
        assert shared[0].split("?")[0] == shared[1].split("?")[0]
        assert shared[0].split("?")[0].endswith(f"/{upload_id}")
        with sqlite3.connect(client._fake_sg_test_database) as database:
            database.execute(
                "UPDATE Asset SET filmstrip_image = ? WHERE id = ?",
                ("https://example.invalid/filmstrip", source["id"]),
            )
        with pytest.raises(ShotgunError, match="Source filmstrip bytes are unavailable"):
            client.share_thumbnail([target], source_entity=source, filmstrip_thumbnail=True)
        assert client.find_one("Asset", [["id", "is", target["id"]]], ["filmstrip_image"])[
            "filmstrip_image"
        ] == target_row["filmstrip_image"]
    finally:
        for asset in reversed(assets):
            client.delete("Asset", asset["id"])


def test_local_url_attachment_reference_mutations(client, snapshot):
    """Replay local URL path mapping and linked Attachment results from the source."""
    project = snapshot["seed"]["project"]
    roots = {
        "linux": "/fake_sg_local_synthetic",
        "mac": "/Volumes/fake_sg_local_synthetic",
        "windows": "Z:\\fake_sg_local_synthetic",
    }
    storage = client.create("LocalStorage", {
        "code": "synthetic local storage", **{f"{key}_path": value for key, value in roots.items()},
    })
    asset = client.create("Asset", {"project": project, "code": "local attachment replay"})
    attachments = []

    def clean(value):
        """Normalize storage identities and platform roots for fixture comparison."""
        result = {key: item for key, item in value.items() if key not in {"id", "type", "local_path", "url"}}
        if result.get("local_storage") is not None:
            assert result["local_storage"]["id"] == storage["id"]
            result["local_storage"] = "<storage>"
        for platform, root in roots.items():
            key = f"local_path_{platform}"
            if isinstance(result.get(key), str):
                result[key] = result[key].replace(root, f"<{platform}>")
        return result

    try:
        for case in snapshot["local_url_attachments"]:
            value = dict(case["value"])
            for platform, root in roots.items():
                value["local_path"] = value["local_path"].replace(f"<{platform}>", root)
            result = client.update("Asset", asset["id"], {"sg_creative_brief": value})
            assert clean(result["sg_creative_brief"]) == case["result"], case
            attachments = client.find(
                "Attachment", [["attachment_links", "is", asset]],
                ["this_file", "attachment_links", "local_storage"],
                order=[{"field_name": "id", "direction": "asc"}],
            )
            assert all(row["local_storage"]["id"] == storage["id"] for row in attachments)
            observed = [{
                "file": clean(row["this_file"]),
                "file_identity_matches": (
                    row["this_file"].get("type") == "Attachment"
                    and row["this_file"].get("id") == row["id"]
                ),
                "linked_to_asset": any(
                    link["type"] == "Asset" and link["id"] == asset["id"]
                    for link in row["attachment_links"]
                ),
            } for row in attachments]
            assert observed == case["attachments"], case
        previous_count = len(attachments)
        client.update("Asset", asset["id"], {"sg_creative_brief": result["sg_creative_brief"]})
        attachments = client.find("Attachment", [["attachment_links", "is", asset]])
        assert len(attachments) == previous_count + 1
        client.update("LocalStorage", storage["id"], {"windows_path": "Z:\\changed_synthetic"})
        result = client.find_one("Asset", [["id", "is", asset["id"]]], ["sg_creative_brief"])
        assert result["sg_creative_brief"]["local_path_windows"] == "Z:\\changed_synthetic\\folder\\a.txt"
        with pytest.raises(Fault, match="doesn't match any defined Local Storage"):
            client.update("Asset", asset["id"], {"sg_creative_brief": {"local_path": "/not_a_storage/file.txt"}})
    finally:
        for attachment in attachments:
            client.delete("Attachment", attachment["id"])
        client.delete("Asset", asset["id"])
        client.delete("LocalStorage", storage["id"])


def test_local_url_storage_selection(client, snapshot):
    """Choose the longest live storage root and reject non-boundary matches."""
    project = snapshot["seed"]["project"]
    first = client.create("LocalStorage", {
        "code": "synthetic root", "linux_path": "/fake_sg_root",
    })
    second = client.create("LocalStorage", {
        "code": "synthetic nested", "linux_path": "/fake_sg_root/nested",
    })
    asset = client.create("Asset", {"project": project, "code": "storage selection"})
    attachments = []
    try:
        value = client.update("Asset", asset["id"], {
            "sg_creative_brief": {"local_path": "/fake_sg_root/nested/test.txt"},
        })["sg_creative_brief"]
        assert value["local_storage"]["id"] == second["id"]
        assert value["relative_path"] == "test.txt"
        assert value["local_path_windows"] is None
        assert client.delete("LocalStorage", second["id"])
        value = client.update("Asset", asset["id"], {
            "sg_creative_brief": {"local_path": "/fake_sg_root/nested/next.txt"},
        })["sg_creative_brief"]
        assert value["local_storage"]["id"] == first["id"]
        assert value["relative_path"] == "nested/next.txt"
        for path in ("/fake_sg_root", "/fake_sg_root_other/file.txt"):
            with pytest.raises(Fault, match="doesn't match any defined Local Storage"):
                client.update("Asset", asset["id"], {"sg_creative_brief": {"local_path": path}})
        with pytest.raises(Fault, match="invalid/missing url hash string 'local_path'"):
            client.update("Asset", asset["id"], {"sg_creative_brief": {"local_path": ""}})
    finally:
        attachments = client.find("Attachment", [["attachment_links", "is", asset]])
        for attachment in attachments:
            client.delete("Attachment", attachment["id"])
        client.delete("Asset", asset["id"])
        client.delete("LocalStorage", first["id"])
        client.delete("LocalStorage", second["id"])


def test_direct_attachment_local_storage_override(client, snapshot):
    """Derive implicit storage, but preserve an explicit Attachment storage override."""
    project = snapshot["seed"]["project"]
    storage = client.create("LocalStorage", {"code": "direct storage", "linux_path": "/fake_sg_direct"})
    attachments = []
    try:
        for supplied in (None, storage):
            attachment = client.create("Attachment", {
                "project": project,
                "this_file": {"local_path": "/fake_sg_direct/file.txt"},
                "local_storage": supplied,
            }, return_fields=["this_file", "local_storage"])
            attachments.append(attachment)
            assert attachment["local_storage"]["id"] == storage["id"]
            expected = "file.txt" if supplied is None else "/fake_sg_direct/file.txt"
            assert attachment["this_file"]["relative_path"] == expected
            assert attachment["this_file"]["id"] == attachment["id"]
    finally:
        for attachment in attachments:
            client.delete("Attachment", attachment["id"])
        client.delete("LocalStorage", storage["id"])


def test_local_url_unix_root_storage(client, snapshot):
    """Match paths below a Unix root while rejecting the root itself."""
    project = snapshot["seed"]["project"]
    storage = client.create("LocalStorage", {"code": "root storage", "linux_path": "/"})
    asset = client.create("Asset", {"project": project, "code": "root storage URL"})
    try:
        value = client.update("Asset", asset["id"], {
            "sg_creative_brief": {"local_path": "/synthetic/file.txt"},
        })["sg_creative_brief"]
        assert value["local_storage"]["id"] == storage["id"]
        assert value["relative_path"] == "synthetic/file.txt"
        assert value["local_path_linux"] == "/synthetic/file.txt"
        with pytest.raises(Fault, match="doesn't match any defined Local Storage"):
            client.update("Asset", asset["id"], {"sg_creative_brief": {"local_path": "/"}})
    finally:
        for attachment in client.find("Attachment", [["attachment_links", "is", asset]]):
            client.delete("Attachment", attachment["id"])
        client.delete("Asset", asset["id"])
        client.delete("LocalStorage", storage["id"])


def test_uploaded_attachment_round_trip(client, snapshot, tmp_path):
    """Upload a file, read its Attachment and owner, and download the stored bytes."""
    project = snapshot["seed"]["project"]
    asset = client.create("Asset", {"project": project, "code": "upload owner"})
    path = tmp_path / "synthetic.txt"
    contents = b"synthetic upload contents"
    path.write_bytes(contents)
    attachment_id = None
    other_attachment_id = None
    tags = []
    try:
        attachment_id = client.upload(
            "Asset", asset["id"], str(path), field_name="sg_creative_brief",
            display_name="Synthetic Display",
            created_at=datetime(2020, 1, 2, 3, 4, 5, 999999, tzinfo=timezone(timedelta(hours=3))),
            tag_list="synthetic_upload_tag, synthetic_upload_tag, , synthetic_upload_tag_other",
        )
        attachment = client.find_one("Attachment", [["id", "is", attachment_id]], [
            "this_file", "file_size", "created_at", "project", "attachment_links", "tags",
        ])
        tags = list(attachment["tags"])
        assert {tag["name"] for tag in tags} == {"synthetic_upload_tag", "synthetic_upload_tag_other"}
        other_attachment_id = client.upload(
            "Asset", asset["id"], str(path),
            tag_list="SYNTHETIC_UPLOAD_TAG,Synthetic_Upload_CASE,synthetic_upload_case",
        )
        other_attachment = client.find_one("Attachment", [["id", "is", other_attachment_id]], ["tags"])
        assert next(tag for tag in tags if tag["name"] == "synthetic_upload_tag") in other_attachment["tags"]
        new_tag = next(tag for tag in other_attachment["tags"] if tag["name"] == "synthetic_upload_case")
        tags.append(new_tag)
        value = attachment["this_file"]
        assert value == {
            "type": "Attachment", "id": attachment_id, "link_type": "upload",
            "url": f"{client.base_url}/file_serve/attachment/{attachment_id}",
            "name": "Synthetic Display", "content_type": "text/plain",
        }
        assert attachment["file_size"] == len(contents)
        assert attachment["created_at"] == datetime(2020, 1, 2, 0, 4, 5)
        assert attachment["project"]["id"] == project["id"]
        assert any(link["id"] == asset["id"] and link["type"] == "Asset"
                   for link in attachment["attachment_links"])
        owner = client.find_one("Asset", [["id", "is", asset["id"]]], ["sg_creative_brief"])
        assert owner["sg_creative_brief"] == value
        reference = {
            "name": value["name"], "content_type": value["content_type"], "link_type": value["link_type"],
            "file_size": attachment["file_size"],
            "created_at": attachment["created_at"].strftime("%Y-%m-%dT%H:%M:%SZ"),
            "attachment_identity_matches": value["type"] == "Attachment" and value["id"] == attachment_id,
            "download_path_matches": value["url"].endswith(f"/file_serve/attachment/{attachment_id}"),
            "owner_value_matches": owner["sg_creative_brief"] == value,
            "project_matches": attachment["project"]["id"] == project["id"],
            "linked_to_asset": any(link["type"] == "Asset" and link["id"] == asset["id"]
                                   for link in attachment["attachment_links"]),
            "tag_names": sorted(tag["name"].replace("synthetic_upload_tag", "<tag>")
                                for tag in attachment["tags"]),
        }
        assert reference == snapshot["uploaded_attachment"]
        assert client.download_attachment(value) == contents
        assert client.download_attachment(attachment_id) == contents
        with pytest.raises(Fault, match="can't refer to an uploaded file"):
            client.update("Asset", asset["id"], {"sg_creative_brief": value})
        with pytest.raises(Fault, match="can't refer to an uploaded file"):
            client.batch([{"request_type": "update", "entity_type": "Asset",
                           "entity_id": asset["id"], "data": {"sg_creative_brief": value}}])
        assert client.delete("Attachment", attachment_id)
        with pytest.raises(ShotgunFileDownloadError):
            client.download_attachment(attachment_id)
        assert client.revive("Attachment", attachment_id)
        assert client.download_attachment(attachment_id) == contents
        other_client = Shotgun(client.base_url.replace("127.0.0.1", "localhost"),
                               login="test", password="test")
        try:
            other = other_client.find_one("Attachment", [["id", "is", attachment_id]], ["this_file"])
            assert other["this_file"]["url"] == f"{other_client.base_url}/file_serve/attachment/{attachment_id}"
            assert other_client.download_attachment(other["this_file"]) == contents
        finally:
            other_client.close()
    finally:
        if attachment_id is not None:
            client.delete("Attachment", attachment_id)
        if other_attachment_id is not None:
            client.delete("Attachment", other_attachment_id)
        for tag in tags:
            client.delete("Tag", tag["id"])
        client.delete("Asset", asset["id"])


def test_upload_failures_are_atomic(client, snapshot, tmp_path):
    """Reject invalid owners, fields, and unsupported options without leaving Attachments."""
    project = snapshot["seed"]["project"]
    asset = client.create("Asset", {"project": project, "code": "invalid upload owner"})
    path = tmp_path / "synthetic.txt"
    path.write_text("synthetic", encoding="utf-8")
    try:
        for kwargs in ({"field_name": "code"}, {"field_name": "missing"}):
            with pytest.raises(ShotgunError):
                client.upload("Asset", asset["id"], str(path), **kwargs)
        with pytest.raises(ShotgunError):
            client.upload("Asset", 999999999, str(path))
        assert client.find("Attachment", [["attachment_links", "is", asset]]) == []
    finally:
        client.delete("Asset", asset["id"])


def test_web_url_attachment_reference_mutations(client, snapshot):
    """Replay web URL writes and their Attachment records and owner links."""
    project = snapshot["seed"]["project"]
    asset = client.create("Asset", {"project": project, "code": "web attachment replay"})
    attachments = []
    try:
        for case in snapshot["web_url_attachments"]:
            result = client.update("Asset", asset["id"], {"sg_creative_brief": case["value"]})
            assert result["sg_creative_brief"] == case["result"]
            attachments = client.find(
                "Attachment", [["attachment_links", "is", asset]], ["this_file", "attachment_links"],
                order=[{"field_name": "id", "direction": "asc"}],
            )
            observed = [{
                "file": {key: row["this_file"][key] for key in ("url", "name", "content_type", "link_type")},
                "file_identity_matches": (
                    row["this_file"].get("type") == "Attachment"
                    and row["this_file"].get("id") == row["id"]
                ),
                "linked_to_asset": any(
                    link["type"] == "Asset" and link["id"] == asset["id"]
                    for link in row["attachment_links"]
                ),
            } for row in attachments]
            assert observed == case["attachments"]
    finally:
        for attachment in attachments:
            client.delete("Attachment", attachment["id"])
        client.delete("Asset", asset["id"])


def test_web_url_attachment_creation_and_batch_rollback(client, snapshot):
    """Create the linked Attachment with its owner and roll it back with a failed batch."""
    project = snapshot["seed"]["project"]
    asset = client.create("Asset", {
        "sg_creative_brief": {"url": "https://example.invalid/create"},
        "project": project, "code": "web attachment create",
    })
    try:
        def linked():
            """Read the Attachments generated for this disposable owner."""
            return client.find(
                "Attachment", [["attachment_links", "is", asset]], ["project", "this_file"],
            )

        before = linked()
        assert len(before) == 1
        assert before[0]["project"]["id"] == project["id"]
        assert before[0]["this_file"]["id"] == before[0]["id"]
        client.update("Asset", asset["id"], {"sg_creative_brief": {
            **before[0]["this_file"], "url": "https://example.invalid/reassigned",
            "storage": "ignored", "relative_path": "ignored", "local_path_linux": None,
        }})
        reassigned = linked()
        assert len(reassigned) == 2
        assert any(row["this_file"]["url"] == "https://example.invalid/reassigned" for row in reassigned)
        with pytest.raises(Fault):
            client.batch([
                {"request_type": "update", "entity_type": "Asset", "entity_id": asset["id"],
                 "data": {"sg_creative_brief": {"url": "https://example.invalid/rollback"}}},
                {"request_type": "update", "entity_type": "Asset", "entity_id": asset["id"],
                 "data": {"missing_field": "invalid"}},
            ])
        assert linked() == reassigned
        assert client.find_one("Asset", [["id", "is", asset["id"]]], ["sg_creative_brief"])[
            "sg_creative_brief"
        ]["url"] == "https://example.invalid/reassigned"
    finally:
        for attachment in client.find("Attachment", [["attachment_links", "is", asset]]):
            client.delete("Attachment", attachment["id"])
        client.delete("Asset", asset["id"])


def test_web_url_mutations_and_readback(client, snapshot):
    """Round-trip web URL objects and reject malformed URLs without changing the value."""
    project = snapshot["seed"]["project"]
    record = client.create("Asset", {
        "project": project, "code": "web URL",
        "sg_creative_brief": {"url": "https://example.invalid/test"},
    })
    filters = [["id", "is", record["id"]]]
    expected = {
        "url": "https://example.invalid/test", "name": "https://example.invalid/test",
        "content_type": None, "link_type": "web",
    }
    try:
        assert record["sg_creative_brief"] == expected
        expected["name"] = "Example"
        expected["content_type"] = "text/plain"
        result = client.update("Asset", record["id"], {"sg_creative_brief": {
            "url": expected["url"], "name": "Example", "content_type": "text/plain",
        }})
        assert result["sg_creative_brief"] == expected
        with pytest.raises(Fault, match="invalid/missing url hash string 'url'"):
            client.update("Asset", record["id"], {
                "sg_fake_sg_text": "must roll back", "sg_creative_brief": {"url": "not-url"},
            })
        assert client.find_one("Asset", filters, ["sg_creative_brief"])["sg_creative_brief"] == expected
        assert client.find_one("Asset", filters, ["sg_fake_sg_text"])["sg_fake_sg_text"] is None
        assert client.update("Asset", record["id"], {
            "sg_creative_brief": {"link_type": "local", "url": expected["url"]},
        })["sg_creative_brief"] == expected
        assert client.update("Asset", record["id"], {
            "sg_creative_brief": {"url": expected["url"], "name": None, "content_type": None},
        })["sg_creative_brief"] == expected
        assert client.update("Asset", record["id"], {
            "sg_creative_brief": {"url": expected["url"], "name": "", "content_type": ""},
        })["sg_creative_brief"] == {
            "url": expected["url"], "name": expected["url"], "content_type": None, "link_type": "web",
        }
        with pytest.raises(Fault, match="doesn't match any defined Local Storage"):
            client.update("Asset", record["id"], {
                "sg_creative_brief": {"local_path": "/synthetic"},
            })
        assert client.update("Asset", record["id"], {"sg_creative_brief": None})["sg_creative_brief"] is None
    finally:
        client.delete("Asset", record["id"])


@pytest.mark.parametrize("kind", ["Project", "Department", "Step"])
def test_color_mutations(client, snapshot, kind):
    """Preserve color strings and reject malformed or out-of-range components."""
    entity_id = snapshot["seed"]["entities"]["secondary_project"]["id"] if kind == "Project" else 1
    try:
        assert client.update(kind, entity_id, {"color": "01,2,3"})["color"] == "01,2,3"
        for value, category in (("red", "format for"), ("256,2,3", "range in")):
            with pytest.raises(Fault, match=f"invalid {category} color value"):
                client.update(kind, entity_id, {"color": value})
        assert client.find_one(kind, [["id", "is", entity_id]], ["color"])["color"] == "01,2,3"
        assert client.update(kind, entity_id, {"color": None})["color"] is None
    finally:
        client.update(kind, entity_id, {"color": None})


def test_entity_type_mutations(client):
    """Return valid entity types and reject names absent from the source schema."""
    action = client.create("ActionMenuItem", {"title": "entity type test"})
    try:
        assert client.update("ActionMenuItem", action["id"], {"entity_type": "Project"})["entity_type"] == "Project"
        with pytest.raises(Fault, match="not a valid entity type"):
            client.update("ActionMenuItem", action["id"], {"entity_type": "AssetSiblingConnection"})
        assert client.find_one("ActionMenuItem", [["id", "is", action["id"]]], ["entity_type"])["entity_type"] == "Project"
        assert client.update("ActionMenuItem", action["id"], {"entity_type": None})["entity_type"] is None
    finally:
        client.delete("ActionMenuItem", action["id"])


def test_entity_type_filters(client):
    """Match entity types case-sensitively and handle nulls in direct and dotted filters."""
    ids = [900000001, 900000002, 900000003]
    with sqlite3.connect(client._fake_sg_test_database) as database:
        database.executemany("INSERT INTO Step (id, entity_type) VALUES (?, ?)",
                             zip(ids, [None, "Asset", "Shot"]))
        database.executemany("INSERT INTO Task (id, step__type, step__id) VALUES (?, 'Step', ?)",
                             ((ident, ident) for ident in ids))
    try:
        def matches(kind, field, relation, value):
            """Return only the synthetic IDs matching a direct or linked field."""
            return {row["id"] for row in client.find(
                kind, [["id", "in", ids], [field, relation, value]], ["id"])}

        for kind, field in (("Step", "entity_type"), ("Task", "step.Step.entity_type")):
            assert matches(kind, field, "is", "Asset") == {ids[1]}
            assert matches(kind, field, "is", "asset") == set()
            assert matches(kind, field, "is", None) == {ids[0]}
            assert matches(kind, field, "is", "") == {ids[0]}
            assert matches(kind, field, "is_not", "Asset") == {ids[0], ids[2]}
            assert matches(kind, field, "in", ["Asset", "Shot"]) == {ids[1], ids[2]}
            assert matches(kind, field, "not_in", ["Asset"]) == {ids[0], ids[2]}
            with pytest.raises(Fault):
                matches(kind, field, "in", [None])
            with pytest.raises(Fault):
                matches(kind, field, "contains", "Asset")
    finally:
        with sqlite3.connect(client._fake_sg_test_database) as database:
            database.executemany("DELETE FROM Task WHERE id = ?", ((ident,) for ident in ids))
            database.executemany("DELETE FROM Step WHERE id = ?", ((ident,) for ident in ids))


def test_jsonb_reads_and_filters(client):
    """Read JSONB and match structural equality, containment, nulls, and dotted fields."""
    ids = [900000001, 900000002, 900000003, 900000004]
    value = {"b": [1, 2], "a": {"x": 1, "y": True}}
    with sqlite3.connect(client._fake_sg_test_database) as database:
        database.executemany("INSERT INTO Note (id, meta) VALUES (?, ?)",
                             zip(ids, [None, json.dumps(value), "{}", '"scalar"']))
        database.executemany("INSERT INTO Reply (id, entity__type, entity__id) VALUES (?, 'Note', ?)",
                             ((ident, ident) for ident in ids))
    try:
        def matches(kind, field, relation, operand):
            """Return synthetic IDs matching the supplied JSONB condition."""
            return {row["id"] for row in client.find(
                kind, [["id", "in", ids], [field, relation, operand]], ["id"])}

        assert client.find_one("Note", [["id", "is", ids[1]]], ["meta"])["meta"] == value
        assert client.find_one("Note", [["id", "is", ids[3]]], ["meta"])["meta"] == "scalar"
        for kind, field in (("Note", "meta"), ("Reply", "entity.Note.meta")):
            assert matches(kind, field, "is", None) == {ids[0]}
            assert matches(kind, field, "is", "") == {ids[0]}
            assert matches(kind, field, "is_not", None) == set(ids[1:])
            assert matches(kind, field, "is", {"a": {"y": True, "x": 1.0}, "b": [1, 2]}) == {ids[1]}
            assert matches(kind, field, "is", "{}") == {ids[2]}
            assert matches(kind, field, "is_not", {}) == {ids[0], ids[1], ids[3]}
            assert matches(kind, field, "contains", {"a": {"x": 1}, "b": [2]}) == {ids[1]}
            assert matches(kind, field, "contains", {"b": [2, 1, 1]}) == {ids[1]}
            assert matches(kind, field, "contains", {"b": 2}) == set()
            assert matches(kind, field, "contains", {}) == {ids[1], ids[2]}
            assert matches(kind, field, "not_contains", {}) == {ids[0], ids[3]}
            if kind == "Note":
                assert matches(kind, field, "contains", "") == set()
                assert matches(kind, field, "not_contains", "") == set()
            else:
                assert matches(kind, field, "contains", "") == set(ids)
                assert matches(kind, field, "not_contains", "") == set()
            for relation, operand in (("contains", None), ("is", "invalid"),
                                      ("is", 1), ("in", [{}])):
                with pytest.raises(Fault):
                    matches(kind, field, relation, operand)
        assert client.find_one("Reply", [["id", "is", ids[1]]],
                               ["entity.Note.meta"])["entity.Note.meta"] == value
    finally:
        with sqlite3.connect(client._fake_sg_test_database) as database:
            database.executemany("DELETE FROM Reply WHERE id = ?", ((ident,) for ident in ids))
            database.executemany("DELETE FROM Note WHERE id = ?", ((ident,) for ident in ids))


def test_jsonb_multi_link_empty_filters(client):
    """Match empty JSONB operands across populated and missing multi-entity links."""
    ids = [900000001, 900000002, 900000003]
    with sqlite3.connect(client._fake_sg_test_database) as database:
        database.executemany("INSERT INTO Asset (id) VALUES (?)", ((ident,) for ident in ids))
        database.execute("INSERT INTO Note (id, meta) VALUES (?, NULL)", [ids[0]])
        database.execute("INSERT INTO Note (id, meta) VALUES (?, '{}')", [ids[1]])
        database.executemany(
            "INSERT INTO NoteLink (id, source__type, source__id, target__type, target__id) "
            "VALUES (?, 'Note', ?, 'Asset', ?)", ((ident, ident, ident) for ident in ids[:2]))
    try:
        for relation, value, expected in (
            ("is", None, {ids[0], ids[2]}), ("is", "", {ids[0], ids[2]}),
            ("is_not", "", {ids[1]}), ("contains", "", set(ids)),
            ("not_contains", "", set()),
        ):
            result = client.find(
                "Asset", [["id", "in", ids], ["notes.Note.meta", relation, value]], ["id"])
            assert {row["id"] for row in result} == expected
    finally:
        with sqlite3.connect(client._fake_sg_test_database) as database:
            database.executemany("DELETE FROM NoteLink WHERE id = ?", ((ident,) for ident in ids[:2]))
            database.executemany("DELETE FROM Note WHERE id = ?", ((ident,) for ident in ids[:2]))
            database.executemany("DELETE FROM Asset WHERE id = ?", ((ident,) for ident in ids))


def test_project_tracking_settings_mutations(client, snapshot):
    """Round-trip nested tracking settings and preserve them when a write fails."""
    project_id = snapshot["seed"]["entities"]["secondary_project"]["id"]
    settings = {"nested": {"enabled": True}, "values": [1, None]}
    try:
        assert client.update("Project", project_id, {"tracking_settings": settings})["tracking_settings"] == settings
        with pytest.raises(Fault, match="no implicit conversion"):
            client.update("Project", project_id, {"tracking_settings": []})
        assert client.find_one("Project", [["id", "is", project_id]], ["tracking_settings"])["tracking_settings"] == settings
        assert client.update("Project", project_id, {"tracking_settings": None})["tracking_settings"] is None
    finally:
        client.update("Project", project_id, {"tracking_settings": None})


def test_saved_filter_mutations(client):
    """Round-trip object and array filters without accepting scalar values."""
    saved = client.create("SavedFilter", {"code": "synthetic filter", "entity_type": "Asset"})
    try:
        for value in ({"nested": [1, None]}, [], [1, {"value": True}]):
            assert client.update("SavedFilter", saved["id"], {"filters": value})["filters"] == value
            assert client.find_one("SavedFilter", [["id", "is", saved["id"]]], ["filters"])["filters"] == value
        with pytest.raises(Fault, match="expected \\[Hash"):
            client.update("SavedFilter", saved["id"], {"filters": "invalid"})
        assert client.update("SavedFilter", saved["id"], {"filters": None})["filters"] is None
    finally:
        client.delete("SavedFilter", saved["id"])


def test_mutation_timestamps(client, snapshot):
    """Set creation timestamps and advance modification time only for real changes."""
    project = snapshot["seed"]["project"]
    asset = client.create("Asset", {"project": project, "code": "timestamp test"},
                          return_fields=["created_at", "updated_at"])
    old = "2001-01-01T00:00:00Z"
    shot = snapshot["seed"]["mutation_shot"]
    filters = [["id", "is", asset["id"]]]

    def backdate(kind, ident):
        """Set a known old timestamp without waiting for wall-clock seconds."""
        with sqlite3.connect(client._fake_sg_test_database) as database:
            database.execute(f'UPDATE "{kind}" SET updated_at = ? WHERE id = ?', (old, ident))

    def modified(retired=False):
        """Read the current timestamp from the selected retirement state."""
        return client.find_one("Asset", filters, ["updated_at"], retired_only=retired)["updated_at"]

    try:
        assert asset["created_at"] is not None and asset["updated_at"] is not None
        assert asset["created_at"] == asset["updated_at"]
        backdate("Asset", asset["id"])
        baseline = modified()
        client.update("Asset", asset["id"], {"code": "timestamp test"})
        assert modified() == baseline
        client.update("Asset", asset["id"], {"code": "timestamp changed"})
        assert modified() > baseline
        backdate("Asset", asset["id"])
        client.update("Asset", asset["id"], {"shots": [shot]})
        assert modified() > baseline
        backdate("Asset", asset["id"])
        client.update("Asset", asset["id"], {"shots": [shot]})
        assert modified() == baseline
        with pytest.raises(Fault):
            client.batch([
                {"request_type": "update", "entity_type": "Asset", "entity_id": asset["id"],
                 "data": {"code": "rolled back"}},
                {"request_type": "update", "entity_type": "Asset", "entity_id": asset["id"],
                 "data": {"sg_fake_sg_list": "invalid synthetic value"}},
            ])
        assert modified() == baseline
        client.delete("Asset", asset["id"])
        assert modified(True) > baseline
        backdate("Asset", asset["id"])
        assert client.delete("Asset", asset["id"]) is False
        assert modified(True) == baseline
        client.revive("Asset", asset["id"])
        assert modified() > baseline
    finally:
        client.delete("Asset", asset["id"])


def test_reverse_and_cascade_timestamps(client, snapshot):
    """Touch reverse-linked children and automatically retired dependents."""
    project = snapshot["seed"]["project"]
    parent = client.create("Asset", {"project": project, "code": "timestamp parent"})
    child = client.create("Asset", {"project": project, "code": "timestamp child"})
    task = client.create("Task", {"project": project, "content": "timestamp task", "entity": parent})
    old = "2001-01-01T00:00:00Z"
    try:
        with sqlite3.connect(client._fake_sg_test_database) as database:
            database.execute("UPDATE Asset SET updated_at = ? WHERE id = ?", (old, child["id"]))
            database.execute("UPDATE Task SET updated_at = ? WHERE id = ?", (old, task["id"]))
        client.update("Asset", parent["id"], {"sg_assets": [child]})
        assert client.find_one("Asset", [["id", "is", child["id"]]], ["updated_at"])["updated_at"].year > 2001
        client.delete("Asset", parent["id"])
        assert client.find_one("Task", [["id", "is", task["id"]]], ["updated_at"], retired_only=True)["updated_at"].year > 2001
        with sqlite3.connect(client._fake_sg_test_database) as database:
            database.execute("UPDATE Task SET updated_at = ? WHERE id = ?", (old, task["id"]))
        client.revive("Asset", parent["id"])
        assert client.find_one("Task", [["id", "is", task["id"]]], ["updated_at"])["updated_at"].year > 2001
    finally:
        client.delete("Task", task["id"])
        client.delete("Asset", child["id"])
        client.delete("Asset", parent["id"])


@pytest.mark.parametrize("kind", [
    "Sequence", "Episode", "Playlist", "PublishedFile", "Composition", "Cut", "CutItem",
    "Level", "MocapPass", "MocapSetup", "MocapTake", "MocapTakeRange", "Performer",
    "Routine", "TimeLog", "WorkDayRule", "Booking", "Attachment",
    "FilesystemLocation", "PipelineConfiguration",
])
def test_project_retirement_children(client, kind):
    """Distinguish earlier retirements from the Project's same-second retirement window."""
    project = client.create("Project", {"name": "project retirement test"})
    extra = {"start_date": "2031-02-04", "end_date": "2031-02-06"} if kind == "Booking" else {}
    child = client.create(kind, {"project": project, "code": "project retirement child", **extra})
    same_second = client.create(kind, {"project": project, "code": "same-second child", **extra})
    later = client.create(kind, {"project": project, "code": "later retired child", **extra})
    active = client.create(kind, {"project": project, "code": "active project retirement child", **extra})
    filters = [["id", "is", child["id"]]]
    try:
        client.delete(kind, child["id"])
        client.delete(kind, same_second["id"])
        with sqlite3.connect(client._fake_sg_test_database) as database:
            database.execute(
                "UPDATE _fake_sg_retirement_times SET retired_at = retired_at - 10 "
                "WHERE entity_type = ? AND entity_id = ?", (kind, child["id"]),
            )
        client.delete("Project", project["id"])
        client.revive(kind, later["id"])
        client.delete(kind, later["id"])
        with sqlite3.connect(client._fake_sg_test_database) as database:
            database.execute(
                "UPDATE _fake_sg_retirement_times SET retired_at = "
                "(SELECT retired_at FROM _fake_sg_retirement_times WHERE entity_type = 'Project' AND entity_id = ?) "
                "WHERE entity_type = ? AND entity_id = ?", (project["id"], kind, same_second["id"]),
            )
            database.execute(
                "UPDATE _fake_sg_retirement_times SET retired_at = "
                "(SELECT retired_at + 10 FROM _fake_sg_retirement_times WHERE entity_type = 'Project' AND entity_id = ?) "
                "WHERE entity_type = ? AND entity_id = ?", (project["id"], kind, later["id"]),
            )
        assert client.find_one(kind, filters, [], retired_only=True, include_archived_projects=True)
        assert client.find_one(kind, [["id", "is", active["id"]]], [],
                               retired_only=True, include_archived_projects=True)
        client.revive("Project", project["id"])
        assert client.find_one(kind, filters, [], include_archived_projects=True) is None
        assert client.find_one(kind, [["id", "is", same_second["id"]]], [], include_archived_projects=True)
        assert client.find_one(kind, [["id", "is", later["id"]]], [], include_archived_projects=True) is None
        assert client.find_one(kind, [["id", "is", active["id"]]], [], include_archived_projects=True)
    finally:
        client.delete(kind, child["id"])
        client.delete(kind, same_second["id"])
        client.delete(kind, later["id"])
        client.delete(kind, active["id"])
        client.delete("Project", project["id"])


def test_delete_and_revive(client, snapshot):
    """Retirement toggles visibility without losing values and reports missing records."""
    entity_id = snapshot["seed"]["entities"]["asset_beta"]["id"]
    filters = [["id", "is", entity_id]]
    before = client.find_one("Asset", filters, ["code"])
    try:
        assert client.delete("Asset", entity_id) is True
        assert client.delete("Asset", entity_id) is False
        assert client.find_one("Asset", filters, ["code"]) is None
        assert client.find_one("Asset", filters, ["code"], retired_only=True) == before
        assert client.revive("Asset", entity_id) is True
        assert client.revive("Asset", entity_id) is False
        assert client.find_one("Asset", filters, ["code"]) == before
        for operation in (client.delete, client.revive):
            with pytest.raises(Fault, match="CRUD ERROR #3"):
                operation("Asset", -1)
    finally:
        client.revive("Asset", entity_id)


def test_read_options_and_faults(client, snapshot):
    """Preserve paging, retired filtering and explicit errors for unsupported filters."""
    project = snapshot["seed"]["project"]
    filters = [["project", "is", project], ["sg_fake_sg_checkbox", "is", True]]
    first = client.find("Asset", filters, ["code"], limit=1, page=1)
    second = client.find("Asset", filters, ["code"], limit=1, page=2)
    assert len(first) == len(second) == 1
    assert first[0]["id"] < second[0]["id"]
    assert client.find_one("Asset", [["id", "is", snapshot["seed"]["entities"]["asset_retired"]["id"]]]) is None
    retired = client.find_one(
        "Asset", [["id", "is", snapshot["seed"]["entities"]["asset_retired"]["id"]]],
        retired_only=True,
    )
    assert retired["id"] == snapshot["seed"]["entities"]["asset_retired"]["id"]
    with pytest.raises(Fault, match=r"^API read\(\) Asset.sg_fake_sg_checkbox's 'checkbox' data type doesn't support 'greater_than' 'relation':"):
        client.find("Asset", [["sg_fake_sg_checkbox", "greater_than", True]])


def test_non_retireable_entities_delete_and_revive(client):
    """Non-retireable entities match Shotgun's delete faults and revive behavior."""
    event = client.find_one("EventLogEntry", [], ["id"])
    assert event is not None
    with pytest.raises(Fault, match=r"CRUD ERROR #4: Entity of type EventLogEntry can not be deleted"):
        client.delete("EventLogEntry", event["id"])
    with pytest.raises(Fault, match=r"CRUD ERROR #4: Entity of type EventLogEntry can not be revived"):
        client.revive("EventLogEntry", event["id"])
    for kind in ("PageHit", "PageSetting"):
        record = client.find_one(kind, [], ["id"])
        assert record is not None
        with pytest.raises(
            Fault,
            match=rf"CRUD ERROR #10: Delete failed for \[{kind} with id={record['id']}\]: Entity type {kind} doesn't respond to retirement",
        ):
            client.delete(kind, record["id"])
        assert client.revive(kind, record["id"]) is False
        for op in (client.delete, client.revive):
            with pytest.raises(Fault, match=r"CRUD ERROR #3"):
                op(kind, 999999999)


def test_revive_unique_constraints_human_user_and_published_file_type(client):
    """HumanUser.login (case-insensitive) and PublishedFileType.code (case-sensitive) block conflicting revives."""
    first_user = client.create("HumanUser", {"login": "ReviveUniqueUser", "firstname": "First", "lastname": "User"})
    second_user = None
    first_pft = client.create("PublishedFileType", {"code": "ReviveUniquePft"})
    second_pft = case_pft = None
    try:
        assert client.delete("HumanUser", first_user["id"]) is True
        second_user = client.create(
            "HumanUser", {"login": "reviveuniqueuser", "firstname": "Second", "lastname": "User"}
        )
        with pytest.raises(
            Fault,
            match=r"Can't revive the Person because the column 'Login' \(login\) has a non-unique value 'ReviveUniqueUser'\.",
        ):
            client.revive("HumanUser", first_user["id"])
        assert client.delete("HumanUser", second_user["id"]) is True
        assert client.revive("HumanUser", first_user["id"]) is True

        assert client.delete("PublishedFileType", first_pft["id"]) is True
        case_pft = client.create("PublishedFileType", {"code": "reviveuniquepft"})
        assert client.revive("PublishedFileType", first_pft["id"]) is True
        assert client.delete("PublishedFileType", first_pft["id"]) is True
        second_pft = client.create("PublishedFileType", {"code": "ReviveUniquePft"})
        with pytest.raises(Fault, match=r"(?s)PG::InFailedSqlTransaction.*'PublishedFileType'"):
            client.revive("PublishedFileType", first_pft["id"])
        assert client.delete("PublishedFileType", second_pft["id"]) is True
        assert client.revive("PublishedFileType", first_pft["id"]) is True
    finally:
        for kind, record in (
            ("HumanUser", first_user),
            ("HumanUser", second_user),
            ("PublishedFileType", first_pft),
            ("PublishedFileType", second_pft),
            ("PublishedFileType", case_pft),
        ):
            if record:
                client.delete(kind, record["id"])


def test_task_and_task_template_retirement_cascades(client, snapshot):
    """Task retirement cascades to both TaskDependency sides; TaskTemplate cascades to template Tasks."""
    project = snapshot["seed"]["project"]
    asset = client.create("Asset", {"project": project, "code": "cascade task asset"})
    t1 = client.create("Task", {"project": project, "entity": asset, "content": "t1"})
    t2 = client.create("Task", {"project": project, "entity": asset, "content": "t2"})
    t3 = client.create("Task", {"project": project, "entity": asset, "content": "t3"})
    t4 = client.create("Task", {"project": project, "entity": asset, "content": "t4"})
    td_down = client.create("TaskDependency", {"task": t1, "dependent_task": t2})
    td_up = client.create("TaskDependency", {"task": t3, "dependent_task": t1})
    td_manual = client.create("TaskDependency", {"task": t1, "dependent_task": t4})
    template = client.create("TaskTemplate", {"code": "cascade template"})
    t_template = client.create("Task", {"task_template": template, "content": "from template"})
    t_entity = client.create("Task", {"project": project, "entity": template, "content": "entity template"})
    v_entity = client.create("Version", {"project": project, "entity": template, "code": "version template"})
    note_template = client.create("Note", {"project": project, "subject": "note template", "note_links": [template]})
    try:
        assert client.delete("TaskDependency", td_manual["id"]) is True
        assert client.delete("Task", t1["id"]) is True
        for td in (td_down, td_up):
            assert client.find_one("TaskDependency", [["id", "is", td["id"]]]) is None
            assert client.find_one("TaskDependency", [["id", "is", td["id"]]], retired_only=True) is not None
        assert client.revive("Task", t1["id"]) is True
        for td in (td_down, td_up):
            assert client.find_one("TaskDependency", [["id", "is", td["id"]]]) is not None
        assert client.find_one("TaskDependency", [["id", "is", td_manual["id"]]]) is None

        assert client.delete("TaskTemplate", template["id"]) is True
        assert client.find_one("Task", [["id", "is", t_template["id"]]]) is None
        assert client.find_one("Task", [["id", "is", t_template["id"]]], retired_only=True) is not None
        assert client.find_one("Task", [["id", "is", t_entity["id"]]]) is not None
        assert client.find_one("Version", [["id", "is", v_entity["id"]]]) is not None
        assert client.find_one("Note", [["id", "is", note_template["id"]]]) is None
        assert client.revive("TaskTemplate", template["id"]) is True
        assert client.find_one("Task", [["id", "is", t_template["id"]]]) is not None
        assert client.find_one("Note", [["id", "is", note_template["id"]]]) is not None
    finally:
        for kind, record in (
            ("Note", note_template),
            ("Version", v_entity),
            ("Task", t_entity),
            ("Task", t_template),
            ("TaskTemplate", template),
            ("TaskDependency", td_down),
            ("TaskDependency", td_up),
            ("TaskDependency", td_manual),
            ("Task", t1),
            ("Task", t2),
            ("Task", t3),
            ("Task", t4),
            ("Asset", asset),
        ):
            client.delete(kind, record["id"])


def test_project_retirement_cascades_to_page_and_connections(client):
    """Retiring a Project also retires its Pages and Connection rows, restoring them on revive."""
    project = client.create("Project", {"name": "project page and conn cascade"})
    page = client.create("Page", {"name": "project cascade page", "project": project, "entity_type": "Asset"})
    user = client.create("HumanUser", {"login": "proj_conn_cascade_user", "firstname": "Proj", "lastname": "User"})
    puc = client.create("ProjectUserConnection", {"project": project, "user": user})
    asset = client.create("Asset", {"project": project, "code": "proj cascade asset"})
    shot = client.create("Shot", {"project": project, "code": "proj cascade shot"})
    asc = client.create("AssetShotConnection", {"asset": asset, "shot": shot})
    try:
        assert client.delete("Project", project["id"]) is True
        for kind, record in (
            ("Page", page),
            ("ProjectUserConnection", puc),
            ("AssetShotConnection", asc),
        ):
            assert client.find_one(kind, [["id", "is", record["id"]]], include_archived_projects=True) is None
            assert (
                client.find_one(
                    kind, [["id", "is", record["id"]]], retired_only=True, include_archived_projects=True
                )
                is not None
            )
        assert client.revive("Project", project["id"]) is True
        for kind, record in (
            ("Page", page),
            ("ProjectUserConnection", puc),
            ("AssetShotConnection", asc),
        ):
            assert client.find_one(kind, [["id", "is", record["id"]]], include_archived_projects=True) is not None
    finally:
        client.delete("HumanUser", user["id"])
        client.delete("Project", project["id"])


def test_connection_endpoint_cascades_and_duplicate_revive_rules(client, snapshot):
    """Endpoint deletes cascade to Connections (with Shotgun exceptions), and duplicate revives match Shotgun."""
    project = snapshot["seed"]["project"]
    asset = client.create("Asset", {"project": project, "code": "conn cascade asset"})
    shot = client.create("Shot", {"project": project, "code": "conn cascade shot"})
    episode = client.create("Episode", {"project": project, "code": "conn cascade episode"})
    playlist = client.create("Playlist", {"project": project, "code": "conn cascade playlist"})
    version = client.create("Version", {"project": project, "code": "conn cascade version"})
    cut = client.create("Cut", {"project": project, "code": "conn cascade cut"})
    group = client.create("Group", {"code": "conn cascade group"})
    user = client.create("HumanUser", {"login": "conn_cascade_user", "firstname": "Conn", "lastname": "User"})
    pf1 = client.create("PublishedFile", {"project": project, "code": "conn cascade pf1"})
    pf2 = client.create("PublishedFile", {"project": project, "code": "conn cascade pf2"})

    asc = client.create("AssetShotConnection", {"asset": asset, "shot": shot})
    pvc = client.create("PlaylistVersionConnection", {"playlist": playlist, "version": version})
    cvc = client.create("CutVersionConnection", {"cut": cut, "version": version})
    guc = client.create("GroupUserConnection", {"group": group, "user": user})
    svg = client.create("Shot_sg_vendor_groups_Connection", {"shot": shot, "group": group})
    pfd = client.create("PublishedFileDependency", {"published_file": pf1, "dependent_published_file": pf2})
    aep1 = client.create("AssetEpisodeConnection", {"asset": asset, "episode": episode})
    aep2 = asc2 = svg2 = None
    try:
        # Endpoint delete retires Connection; deleting both endpoints and reviving the first restores it.
        assert client.delete("Asset", asset["id"]) is True
        assert client.find_one("AssetShotConnection", [["id", "is", asc["id"]]]) is None
        assert client.find_one("AssetShotConnection", [["id", "is", asc["id"]]], retired_only=True) is not None
        assert client.delete("Shot", shot["id"]) is True
        assert client.revive("Asset", asset["id"]) is True
        assert client.find_one("AssetShotConnection", [["id", "is", asc["id"]]]) is not None
        assert client.revive("Shot", shot["id"]) is True

        # Playlist, Group, and Shot_sg_vendor_groups_Connection cascade on endpoint delete/revive.
        assert client.delete("Playlist", playlist["id"]) is True
        assert client.find_one("PlaylistVersionConnection", [["id", "is", pvc["id"]]], retired_only=True) is not None
        assert client.revive("Playlist", playlist["id"]) is True
        assert client.find_one("PlaylistVersionConnection", [["id", "is", pvc["id"]]]) is not None

        assert client.delete("Group", group["id"]) is True
        assert client.find_one("GroupUserConnection", [["id", "is", guc["id"]]], retired_only=True) is not None
        assert client.find_one("Shot_sg_vendor_groups_Connection", [["id", "is", svg["id"]]], retired_only=True) is not None
        assert client.revive("Group", group["id"]) is True
        assert client.find_one("GroupUserConnection", [["id", "is", guc["id"]]]) is not None
        assert client.find_one("Shot_sg_vendor_groups_Connection", [["id", "is", svg["id"]]]) is not None

        # CutVersionConnection and PublishedFileDependency do NOT cascade on endpoint delete.
        assert client.delete("Cut", cut["id"]) is True
        assert client.find_one("CutVersionConnection", [["id", "is", cvc["id"]]]) is not None
        assert client.revive("Cut", cut["id"]) is True
        assert client.delete("PublishedFile", pf1["id"]) is True
        assert client.find_one("PublishedFileDependency", [["id", "is", pfd["id"]]]) is not None
        assert client.revive("PublishedFile", pf1["id"]) is True

        # Exact unique index name on duplicate revive for unique Connections.
        assert client.delete("AssetShotConnection", asc["id"]) is True
        asc2 = client.create("AssetShotConnection", {"asset": asset, "shot": shot})
        with pytest.raises(Fault, match=r"unique index: sgcu_asset_shot_conn$"):
            client.revive("AssetShotConnection", asc["id"])

        assert client.delete("Shot_sg_vendor_groups_Connection", svg["id"]) is True
        svg2 = client.create("Shot_sg_vendor_groups_Connection", {"shot": shot, "group": group})
        with pytest.raises(Fault, match=r"unique index: sgcu_shot_sg_vendor_groups_conn$"):
            client.revive("Shot_sg_vendor_groups_Connection", svg["id"])

        # Non-unique Connections allow duplicate create and duplicate revive.
        assert client.delete("AssetEpisodeConnection", aep1["id"]) is True
        aep2 = client.create("AssetEpisodeConnection", {"asset": asset, "episode": episode})
        assert client.revive("AssetEpisodeConnection", aep1["id"]) is True
    finally:
        for kind, record in (
            ("AssetShotConnection", asc),
            ("AssetShotConnection", asc2),
            ("Shot_sg_vendor_groups_Connection", svg),
            ("Shot_sg_vendor_groups_Connection", svg2),
            ("AssetEpisodeConnection", aep1),
            ("AssetEpisodeConnection", aep2),
            ("PlaylistVersionConnection", pvc),
            ("CutVersionConnection", cvc),
            ("GroupUserConnection", guc),
            ("PublishedFileDependency", pfd),
            ("PublishedFile", pf1),
            ("PublishedFile", pf2),
            ("Cut", cut),
            ("Version", version),
            ("Playlist", playlist),
            ("Episode", episode),
            ("Shot", shot),
            ("Asset", asset),
            ("Group", group),
            ("HumanUser", user),
        ):
            if record:
                client.delete(kind, record["id"])


def test_unicode_text_filters(client, snapshot):
    """Match the server's Unicode lowercase behavior without folding accents or sharp s."""
    project = snapshot["seed"]["project"]
    asset = client.create(
        "Asset",
        {"project": project, "code": "unicode-filter-test", "sg_fake_sg_text": "\u00c9cole \u0130 Stra\u00dfe \u03a3"},
    )
    try:
        scope = [["id", "is", asset["id"]]]
        for relation, value in [
            ("is", "\u00e9COLE i stra\u00dfe \u03c3"),
            ("contains", "\u00e9COLE"),
            ("contains", "\u03c3"),
            ("starts_with", "\u00e9c"),
            ("ends_with", "\u03c3"),
            ("in", ["\u00e9cole i stra\u00dfe \u03c3"]),
        ]:
            assert client.find_one("Asset", scope + [["sg_fake_sg_text", relation, value]])
        for relation, value in [
            ("is", "ecole i strasse \u03c3"),
            ("contains", "STRASSE"),
            ("not_contains", "\u00e9COLE"),
            ("is_not", "\u00e9COLE i stra\u00dfe \u03c3"),
            ("not_in", ["\u00e9cole i stra\u00dfe \u03c3"]),
        ]:
            assert client.find_one("Asset", scope + [["sg_fake_sg_text", relation, value]]) is None
    finally:
        client.delete("Asset", asset["id"])


def test_latest_version_preset_uses_filtered_records(client, snapshot):
    """Pick the latest filtered Version per linked entity and omit unlinked Versions."""
    project = snapshot["seed"]["project"]
    first = snapshot["seed"]["entities"]["asset_alpha"]
    second = snapshot["seed"]["entities"]["asset_beta"]
    versions = []
    try:
        for index, (entity, year) in enumerate((
            (first, 2020), (first, 2019), (second, 2019), (None, 2019), (first, 2020),
        )):
            versions.append(client.create(
                "Version",
                {
                    "project": project, "entity": entity, "code": f"preset-version-{index}",
                    "created_at": datetime(year, 1, 1, tzinfo=timezone.utc),
                },
            ))
        ids = [version["id"] for version in versions]
        preset = [{"preset_name": "LATEST", "latest_by": "ENTITIES_CREATED_AT"}]
        def find_latest(candidates):
            """Query only the specified candidates with the latest-per-entity preset."""
            return [
                row["id"] for row in client.find(
                    "Version", [["id", "in", candidates]],
                    additional_filter_presets=preset,
                )
            ]
        assert find_latest(ids) == [ids[2], ids[4]]
        assert find_latest(ids[:2]) == [ids[0]]
        assert find_latest(ids[:1]) == [ids[0]]
        assert find_latest(ids[3:4]) == []
        with pytest.raises(Fault):
            client.find("Asset", [], additional_filter_presets=preset)
    finally:
        for version in versions:
            client.delete("Version", version["id"])


def test_latest_version_preset_for_same_second_creates(client, snapshot):
    """Prefer the most recently created Version when timestamps share a second."""
    project = snapshot["seed"]["project"]
    entity = snapshot["seed"]["entities"]["asset_alpha"]
    versions = client.batch([
        {
            "request_type": "create", "entity_type": "Version",
            "data": {"project": project, "entity": entity, "code": f"same-second-{index}"},
        }
        for index in range(6)
    ])
    ids = [version["id"] for version in versions]
    try:
        rows = client.find("Version", [["id", "in", ids]], ["created_at"])
        timestamps = {}
        for row in rows:
            timestamps.setdefault(row["created_at"], []).append(row["id"])
        same_second = next((group for group in timestamps.values() if len(group) > 1), None)
        assert same_second is not None, "Batch did not create multiple Versions in one second"
        result = client.find(
            "Version", [["id", "in", same_second]],
            additional_filter_presets=[{"preset_name": "LATEST", "latest_by": "ENTITIES_CREATED_AT"}],
        )
        assert [row["id"] for row in result] == [max(same_second)]
    finally:
        for entity_id in ids:
            client.delete("Version", entity_id)


def test_color_presence_filters(client):
    """Filter colors by presence and exact value, validating the value format."""
    department = client.create("Department", {"name": "color-filter-test", "color": "255,0,0"})
    scope = [["id", "is", department["id"]]]
    try:
        assert client.find_one("Department", scope + [["color", "is_not", None]])
        assert client.find_one("Department", scope + [["color", "is", None]]) is None
        assert client.find_one("Department", scope + [["color", "in", ["255,0,0"]]])
        assert client.find_one("Department", scope + [["color", "is", "1,2,3"]]) is None
        with pytest.raises(Fault, match="invalid format for color value"):
            client.find("Department", scope + [["color", "is", "x"]])
        client.update("Department", department["id"], {"color": None})
        assert client.find_one("Department", scope + [["color", "is", None]])
    finally:
        client.delete("Department", department["id"])


def test_latest_version_preset_ignores_retired_link(client, snapshot):
    """A Version linked to a retired entity is excluded even when reading retired records."""
    project = snapshot["seed"]["project"]
    asset = client.create("Asset", {"project": project, "code": "retired-preset-asset"})
    version = None
    try:
        version = client.create("Version", {"project": project, "entity": asset, "code": "retired-preset-version"})
        client.delete("Asset", asset["id"])
        preset = [{"preset_name": "LATEST", "latest_by": "ENTITIES_CREATED_AT"}]
        assert client.find_one(
            "Version", [["id", "is", version["id"]]],
            retired_only=True, additional_filter_presets=preset,
        ) is None
    finally:
        if version:
            client.delete("Version", version["id"])
        client.delete("Asset", asset["id"])


def test_unicode_link_name_filters(client, snapshot):
    """Apply Unicode-insensitive matching to linked entity display names."""
    project = snapshot["seed"]["project"]
    asset = client.create("Asset", {"project": project, "code": "\u00c9cole"})
    task = None
    try:
        task = client.create("Task", {"project": project, "entity": asset, "content": "unicode-link"})
        scope = [["id", "is", task["id"]]]
        assert client.find_one("Task", scope + [["entity", "name_is", "\u00e9COLE"]])
        assert client.find_one("Task", scope + [["entity", "name_contains", "\u00e9CO"]])
        assert client.find_one("Task", scope + [["entity", "name_not_contains", "\u00e9CO"]]) is None
    finally:
        if task:
            client.delete("Task", task["id"])
        client.delete("Asset", asset["id"])
