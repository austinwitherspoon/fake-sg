"""Replay captured find queries and check filter, sort, and read behavior.

Reference cases come from the tracked synthetic snapshot and run against the
shared synthetic site from ``conftest.py``.
"""

import json
import sqlite3
from datetime import datetime, timedelta, timezone

import pytest
from shotgun_api3.shotgun import Fault, ShotgunError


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


def test_summarize_reports_unsupported_addressing_relation(client):
    """Keep summarize's method name when a filter builder rejects a relation."""
    with pytest.raises(Fault) as error:
        client.summarize(
            "Note",
            [["addressings_to", "contains", {"type": "Group", "id": -1}]],
            [{"field": "id", "type": "record_count"}],
        )
    assert str(error.value).startswith(
        "API summarize() Note.addressings_to's 'multi_entity' "
        "data type doesn't support 'contains' 'relation':"
    )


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
