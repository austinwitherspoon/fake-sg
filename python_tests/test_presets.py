"""Exercise additional filter presets with synthetic relationship and ranking data."""

import sqlite3

import pytest
from shotgun_api3 import Shotgun
from shotgun_api3.shotgun import Fault


@pytest.fixture(scope="module")
def preset_client(tmp_path_factory):
    """Start an isolated server containing the cases observed on the real server."""
    from fake_sg import start_server

    path = tmp_path_factory.mktemp("presets") / "presets.sqlite"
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
            CREATE TABLE "Version" (
                id INTEGER PRIMARY KEY, entity__type TEXT, entity__id INTEGER,
                sg_task__type TEXT, sg_task__id INTEGER, created_at TEXT
            );
            CREATE TABLE "Task" (id INTEGER PRIMARY KEY, step__type TEXT, step__id INTEGER);
            CREATE TABLE "Step" (id INTEGER PRIMARY KEY, list_order INTEGER);
            CREATE TABLE "Cut" (
                id INTEGER PRIMARY KEY, code TEXT, entity__type TEXT, entity__id INTEGER,
                revision_number INTEGER
            );
            CREATE TABLE "CutItem" (
                id INTEGER PRIMARY KEY, cut__type TEXT, cut__id INTEGER,
                shot__type TEXT, shot__id INTEGER
            );
            CREATE TABLE "PublishedFile" (
                id INTEGER PRIMARY KEY, entity__type TEXT, entity__id INTEGER,
                task__type TEXT, task__id INTEGER,
                published_file_type__type TEXT, published_file_type__id INTEGER,
                name TEXT, version_number INTEGER, created_at TEXT
            );
            CREATE TABLE "Asset" (id INTEGER PRIMARY KEY);
            CREATE TABLE "Shot" (id INTEGER PRIMARY KEY);
            CREATE TABLE "PublishedFileType" (id INTEGER PRIMARY KEY);
            INSERT INTO "Asset" VALUES (10), (11);
            INSERT INTO "Shot" VALUES (101), (102), (103);
            INSERT INTO "PublishedFileType" VALUES (1), (2);
            INSERT INTO "Step" VALUES (1, 10), (2, 20);
            INSERT INTO "Task" VALUES (1, 'Step', 1), (2, 'Step', 2), (3, NULL, NULL);
            INSERT INTO "Version" VALUES
                (101, 'Shot', 101, 'Task', 1, '2022-01-01T00:00:00Z'),
                (102, 'Shot', 101, 'Task', 2, '2020-01-01T00:00:00Z'),
                (103, 'Shot', 101, 'Task', 2, '2021-01-01T00:00:00Z'),
                (104, 'Shot', 102, NULL, NULL, '2024-01-01T00:00:00Z'),
                (105, 'Shot', 101, NULL, NULL, '2023-01-01T00:00:00Z'),
                (106, NULL, NULL, NULL, NULL, '2025-01-01T00:00:00Z'),
                (107, 'Shot', 101, 'Task', 3, '2024-01-01T00:00:00Z'),
                (108, 'Shot', 103, NULL, NULL, '2024-01-01T00:00:00Z'),
                (109, 'Shot', 101, NULL, NULL, '2025-01-01T00:00:00Z'),
                (110, 'Shot', 101, NULL, NULL, '2025-01-01T00:00:00Z');
            INSERT INTO "Cut" VALUES
                (1, 'A', 'Asset', 10, 1),
                (2, 'A', 'Asset', 10, 3),
                (3, 'A', 'Asset', 10, 3),
                (4, 'A', 'Asset', 11, 2),
                (5, 'B', 'Asset', 10, 4),
                (6, 'C', NULL, NULL, NULL),
                (7, 'C', NULL, NULL, NULL),
                (8, 'a', 'Asset', 10, 5),
                (200, 'retired cut', NULL, NULL, 1),
                (201, 'another cut', NULL, NULL, 1);
            INSERT INTO "CutItem" VALUES
                (1, 'Cut', 200, 'Shot', 101),
                (2, 'Cut', 201, 'Shot', 102),
                (3, 'Cut', 200, 'Shot', 102),
                (4, 'Cut', 200, 'Shot', 103);
            INSERT INTO _fake_sg_retired_entities VALUES
                ('Cut', 200), ('CutItem', 3), ('Shot', 103), ('Version', 108);
            INSERT INTO "PublishedFile" VALUES
                (201, 'Asset', 10, 'Task', 1, 'PublishedFileType', 1, 'A', 1, '2022-01-01T00:00:00Z'),
                (202, 'Asset', 10, 'Task', 1, 'PublishedFileType', 1, 'A', 3, '2020-01-01T00:00:00Z'),
                (203, 'Asset', 10, 'Task', 1, 'PublishedFileType', 1, 'A', 3, '2021-01-01T00:00:00Z'),
                (204, 'Asset', 10, 'Task', 2, 'PublishedFileType', 1, 'A', 2, '2020-01-01T00:00:00Z'),
                (205, 'Asset', 11, 'Task', 1, 'PublishedFileType', 1, 'A', 2, '2020-01-01T00:00:00Z'),
                (206, 'Asset', 10, 'Task', 1, 'PublishedFileType', 2, 'A', 2, '2020-01-01T00:00:00Z'),
                (207, 'Asset', 10, 'Task', 1, 'PublishedFileType', 1, 'B', 2, '2020-01-01T00:00:00Z'),
                (208, 'Asset', 10, NULL, NULL, 'PublishedFileType', 1, 'A', 2, '2020-01-01T00:00:00Z'),
                (209, 'Asset', 10, 'Task', 1, NULL, NULL, 'A', 2, '2020-01-01T00:00:00Z'),
                (210, NULL, NULL, 'Task', 1, 'PublishedFileType', 1, 'A', 2, '2020-01-01T00:00:00Z'),
                (211, 'Asset', 10, 'Task', 1, 'PublishedFileType', 1, NULL, 2, '2020-01-01T00:00:00Z'),
                (212, 'Asset', 10, 'Task', 1, 'PublishedFileType', 1, 'C', 2, '2025-01-01T00:00:00Z'),
                (213, 'Asset', 10, 'Task', 1, 'PublishedFileType', 1, 'C', 2, '2025-01-01T00:00:00Z');
        """)
        for kind in ("Version", "Task", "Step", "Cut", "CutItem", "PublishedFile",
                     "Asset", "Shot", "PublishedFileType"):
            database.execute(
                "INSERT INTO _fake_sg_entities (name, official_schema) VALUES (?, '{}')",
                (kind,),
            )
        scalar_fields = {
            "Version": {"created_at": "date_time"},
            "Step": {"list_order": "number"},
            "Cut": {"code": "text", "revision_number": "number"},
            "PublishedFile": {"name": "text", "version_number": "number", "created_at": "date_time"},
        }
        for kind, fields in scalar_fields.items():
            for name, data_type in fields.items():
                database.execute(
                    "INSERT INTO _fake_sg_display_columns "
                    "(entity_type, name, data_type, value_column) VALUES (?, ?, ?, ?)",
                    (kind, name, data_type, name),
                )
        link_fields = {
            "Version": ("entity", "sg_task"),
            "Task": ("step",),
            "Cut": ("entity",),
            "CutItem": ("cut", "shot"),
            "PublishedFile": ("entity", "task", "published_file_type"),
        }
        for kind, names in link_fields.items():
            for name in names:
                database.execute(
                    "INSERT INTO _fake_sg_display_columns "
                    "(entity_type, name, data_type, entity_type_column, entity_id_column) "
                    "VALUES (?, ?, 'entity', ?, ?)",
                    (kind, name, name + "__type", name + "__id"),
                )
    port = start_server(str(path)).port
    return Shotgun(f"http://127.0.0.1:{port}", script_name="test", api_key="test")


def find_ids(client, kind, ids, presets, **options):
    """Return matching IDs in the default order for a scoped preset query."""
    return [
        row["id"] for row in client.find(
            kind, [["id", "in", ids]], ["id"], additional_filter_presets=presets, **options,
        )
    ]


def test_latest_cut_revision(preset_client):
    """Group Cuts by case-sensitive code and entity, choosing the last tied revision."""
    preset = [{"preset_name": "LATEST", "latest_by": "REVISION_NUMBER"}]
    assert find_ids(preset_client, "Cut", list(range(1, 9)), preset) == [3, 4, 5, 7, 8]
    assert find_ids(preset_client, "Cut", [1, 2], preset) == [2]
    assert find_ids(preset_client, "Cut", [6, 7], preset) == [7]


@pytest.mark.parametrize(
    ("by", "expected", "pair"),
    [
        ("ENTITIES_CREATED_AT", [201, 204, 205, 206, 207], [203]),
        ("VERSION_NUMBER", [202, 204, 205, 206, 207], [202]),
    ],
)
def test_latest_published_files(preset_client, by, expected, pair):
    """Group publishes by entity, task, type and name; omit missing grouping fields."""
    preset = [{"preset_name": "LATEST", "latest_by": by}]
    assert find_ids(preset_client, "PublishedFile", list(range(201, 212)), preset) == expected
    assert find_ids(preset_client, "PublishedFile", [202, 203], preset) == pair
    assert find_ids(preset_client, "PublishedFile", list(range(201, 212)), preset, limit=1, page=2) == [expected[1]]


def test_version_pipeline_preset_and_precedence(preset_client):
    """Prioritize pipeline step before creation time and let the last LATEST preset win."""
    created = {"preset_name": "LATEST", "latest_by": "ENTITIES_CREATED_AT"}
    pipeline = {"preset_name": "LATEST", "latest_by": "BY_PIPELINE_STEP_NUMBER_AND_ENTITIES_CREATED_AT"}
    ids = list(range(101, 108))
    assert find_ids(preset_client, "Version", ids, [pipeline]) == [103, 104]
    assert find_ids(preset_client, "Version", [105, 107], [pipeline]) == [107]
    assert find_ids(preset_client, "Version", [101, 102], [created, pipeline]) == [102]
    assert find_ids(preset_client, "Version", [101, 102], [pipeline, created]) == [101]


def test_creation_time_preset_breaks_same_second_ties_by_id(preset_client):
    """Prefer the later ID for timestamps that only have second precision."""
    for kind, ids in (("Version", [109, 110]), ("PublishedFile", [212, 213])):
        preset = [{"preset_name": "LATEST", "latest_by": "ENTITIES_CREATED_AT"}]
        assert find_ids(preset_client, kind, ids, preset) == [ids[-1]]
    pipeline = [{"preset_name": "LATEST", "latest_by": "BY_PIPELINE_STEP_NUMBER_AND_ENTITIES_CREATED_AT"}]
    assert find_ids(preset_client, "Version", [109, 110], pipeline) == [110]
    version_number = [{"preset_name": "LATEST", "latest_by": "VERSION_NUMBER"}]
    assert find_ids(preset_client, "PublishedFile", [212, 213], version_number) == [212]


def test_cut_shot_versions_and_latest(preset_client):
    """Follow active CutItems even for a retired Cut and combine them with latest."""
    cut = {"preset_name": "CUT_SHOT_VERSIONS", "cut_id": 200}
    pipeline = {"preset_name": "LATEST", "latest_by": "BY_PIPELINE_STEP_NUMBER_AND_ENTITIES_CREATED_AT"}
    ids = list(range(101, 108))
    assert find_ids(preset_client, "Version", ids, [cut]) == [101, 102, 103, 105, 107]
    assert find_ids(preset_client, "Version", ids, [cut, pipeline]) == [103]
    assert find_ids(preset_client, "Version", ids, [pipeline, cut]) == [103]
    assert find_ids(preset_client, "Version", [108], [cut], retired_only=True) == []
    assert find_ids(preset_client, "Version", ids, [{"preset_name": "CUT_SHOT_VERSIONS", "cut_id": "200"}]) == [101, 102, 103, 105, 107]
    for value in (None, "invalid", -1):
        assert find_ids(preset_client, "Version", ids, [{"preset_name": "CUT_SHOT_VERSIONS", "cut_id": value}]) == []
    with pytest.raises(Fault):
        find_ids(preset_client, "Version", ids, [cut, cut])
    with pytest.raises(Fault):
        find_ids(preset_client, "Cut", [1], [pipeline])
