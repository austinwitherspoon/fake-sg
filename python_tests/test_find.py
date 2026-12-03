"""Replay captured query cases against a small local SQLite-backed server."""

import pickle
import sqlite3
from pathlib import Path

import pytest
from shotgun_api3 import Shotgun
from shotgun_api3.shotgun import Fault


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
                javascript_schema TEXT, inferred_schema TEXT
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
            CREATE TABLE Asset (
                id INTEGER PRIMARY KEY, code TEXT, sg_fake_sg_checkbox INTEGER,
                sg_fake_sg_number INTEGER,
                sg_fake_sg_text TEXT,
                sg_fake_sg_float REAL,
                sg_fake_sg_currency REAL,
                sg_fake_sg_duration INTEGER,
                sg_fake_sg_percent REAL,
                project__type TEXT, project__id INTEGER
            );
            INSERT INTO _fake_sg_entities (name, official_schema) VALUES ('Asset', '{}');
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
                       ('Asset', 'project', 'entity', NULL, 'project__type', 'project__id');
        """)
        for operation in snapshot["seed"]["operations"]:
            if operation["method"] != "create" or operation.get("entity_type") != "Asset":
                continue
            data = operation["data"]
            project = data["project"]
            database.execute(
                "INSERT INTO Asset VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                (operation["id"], data["code"], data.get("sg_fake_sg_checkbox"),
                 data.get("sg_fake_sg_number"),
                 data.get("sg_fake_sg_text") or None,
                 data.get("sg_fake_sg_float"),
                 data.get("sg_fake_sg_currency"),
                 data.get("sg_fake_sg_duration"),
                 data.get("sg_fake_sg_percent"),
                 project["type"], project["id"]),
            )
        retired = snapshot["seed"]["entities"]["asset_retired"]["id"]
        database.execute("INSERT INTO _fake_sg_retired_entities VALUES ('Asset', ?)", (retired,))
    port = start_server(str(path))
    shotgun = Shotgun(
        f"http://127.0.0.1:{port}", login="test", password="test",
        convert_datetimes_to_utc=False,
    )
    yield shotgun
    shotgun.close()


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
    with pytest.raises(Fault, match="not implemented"):
        client.find("Asset", [["sg_fake_sg_checkbox", "greater_than", True]])
