"""Replay captured REST read exchanges against fake-sg's REST API.

The reference REST capture records simple ``filter[...]`` list reads
(``rest_simple_filters``), ``_search`` reads made by the REST client's
``find`` (``queries``), and record, relationship, and file-field reads
(``rest_records``). Each is replayed here on a standard-schema server with
the capture's synthetic custom fields, and every response is compared with
the snapshot through ``rest_reference``.
"""

from __future__ import annotations

import json
import mimetypes
import sqlite3
from typing import Any
from unittest import mock
from uuid import uuid4

import pytest
from shotgun_api3 import Shotgun

from rest_reference import replay_rest_cases, replay_seeded_rest_cases
from scripts.shotgun_rest_client import RestShotgun
from test_standard_mutations import CALLER_LOGIN, build_database

# The fixture caller's login and name, which the capture records as ``<caller>``.
CALLER_VALUES = [CALLER_LOGIN, "Synthetic Author"]

# Date operators whose results depend on the current time.
CLOCK_RELATIVE = {
    "in_last", "not_in_last", "in_next", "not_in_next",
    "in_calendar_day", "in_calendar_week", "in_calendar_month", "in_calendar_year",
}

# Captured record cases that only read, in capture order; the rest of ``rest_records``
# writes. ``list_all_fields``, ``single_default``, and ``single_all_fields`` return every
# Asset field, including the reference site's own custom fields, which the standard-schema
# fixture does not have, so they are left out.
RECORD_READ_CASES = [
    "list_default", "direct_and_dotted",
    "relationship_project", "relationship_shots", "relationship_code",
    "relationship_sg_fake_sg_no_such_field", "relationship_missing_record",
    "file_non_file", "file_default", "file_original", "file_thumbnail", "file_invalid",
]


class JsonRpcUploads(RestShotgun):
    """A REST client whose setup uploads go through JSON-RPC.

    REST uploads are not implemented yet, and the file-field cases only need
    the stored Attachment, which a JSON-RPC upload creates the same way.
    """

    def __init__(self, base_url: str, setup: Shotgun, **kwargs: Any) -> None:
        """Connect to ``base_url`` over REST and keep ``setup`` for uploads."""
        super().__init__(base_url, **kwargs)
        self._setup = setup

    def upload(self, *args: Any, **kwargs: Any) -> int:
        """Upload a file through the JSON-RPC client and return the Attachment ID.

        The REST client sends no content type, so the reference stored
        ``application/octet-stream``; JSON-RPC would guess one from the name.
        """
        with mock.patch.object(mimetypes, "guess_type", return_value=(None, None)):
            return self._setup.upload(*args, **kwargs)


def add_project_code(path) -> None:
    """Add the standard ``Project.code`` text field, which the REST seed sets.

    The exported standard schema leaves it out; its metadata copies
    ``Project.name`` with the field's own name and without ``mandatory``.
    """
    with sqlite3.connect(path) as database:
        row = database.execute(
            "SELECT official_schema, javascript_schema FROM _fake_sg_display_columns "
            "WHERE entity_type = 'Project' AND name = 'name'"
        ).fetchone()
        official, javascript = (json.loads(value) if value else None for value in row)
        if official:
            official["name"] = {"value": "Code", "editable": True}
            official["mandatory"] = {"value": False, "editable": False}
        database.execute(
            "INSERT INTO _fake_sg_display_columns (entity_type, name, data_type, value_column, "
            "official_schema, javascript_schema) VALUES ('Project', 'code', 'text', 'code', ?, ?)",
            (json.dumps(official) if official else None, json.dumps(javascript) if javascript else None),
        )
        database.execute('ALTER TABLE "Project" ADD COLUMN "code" TEXT')


@pytest.fixture(scope="module")
def rest_site(rest_snapshot: dict[str, Any], tmp_path_factory) -> tuple[RestShotgun, Shotgun]:
    """Start a standard-schema server with the capture's custom fields and connect to it.

    Returns a REST client and a JSON-RPC client for the same caller; the
    JSON-RPC client recreates the synthetic seed and each case's setup.
    """
    from fake_sg import start_server

    path = tmp_path_factory.mktemp("rest-reads") / "schema.sqlite"
    build_database(path)
    add_project_code(path)
    port = start_server(str(path)).port
    base = f"http://127.0.0.1:{port}"
    setup = Shotgun(base, login=CALLER_LOGIN, password="not-checked", convert_datetimes_to_utc=False)
    existing = {
        (entity_type, name)
        for entity_type in {field["entity_type"] for field in rest_snapshot["seed"]["schema_fields"]}
        for name in setup.schema_field_read(entity_type)
    }
    for field in rest_snapshot["seed"]["schema_fields"]:
        if (field["entity_type"], field["field"]) in existing:
            continue
        created = setup.schema_field_create(
            field["entity_type"], field["data_type"], field["display_name"], field["properties"] or None,
        )
        assert created == field["field"]
    # The file-field cases read the reference site's own attachment field.
    if "sg_creative_brief" not in setup.schema_field_read("Asset"):
        assert setup.schema_field_create("Asset", "url", "Creative Brief") == "sg_creative_brief"
    rest = JsonRpcUploads(base, setup, login=CALLER_LOGIN, password="not-checked")
    yield rest, setup
    setup.close()


def test_simple_filter_reads_match_reference(
    rest_snapshot: dict[str, Any], rest_site: tuple[RestShotgun, Shotgun],
) -> None:
    """Replay every captured ``filter[...]`` list read on a fresh copy of the seed."""
    rest, setup = rest_site
    replay_seeded_rest_cases(
        rest, setup, rest_snapshot["seed"], rest_snapshot["rest_simple_filters"],
        caller_values=CALLER_VALUES,
    )


def test_search_reads_match_reference(
    rest_snapshot: dict[str, Any], rest_site: tuple[RestShotgun, Shotgun],
) -> None:
    """Replay the captured ``_search`` reads made by the REST client's ``find``.

    Results of filters relative to the current time depend on when the
    capture ran, because the seed's dates are fixed, so those are left out
    as in the JSON-RPC replays; ``test_find.py`` covers the operators.
    """
    rest, setup = rest_site
    cases = [
        case for case in rest_snapshot["queries"]
        if case.get("rest_exchanges")
        and not (case.get("operator") in CLOCK_RELATIVE and case.get("outcome") == "result")
    ]
    replay_seeded_rest_cases(rest, setup, rest_snapshot["seed"], cases, caller_values=CALLER_VALUES)


def test_record_reads_match_reference(
    rest_snapshot: dict[str, Any], rest_site: tuple[RestShotgun, Shotgun],
) -> None:
    """Replay the captured single-record, relationship, and file-field reads in order.

    The first case's setup creates the records that the later cases read.
    """
    rest, setup = rest_site
    records = rest_snapshot["rest_records"]
    cases = [case for case in records if case["label"] in RECORD_READ_CASES]
    assert [case["label"] for case in cases] == RECORD_READ_CASES
    assert cases[0] is records[0] and cases[0]["setup"]
    caller_id = setup.find_one("HumanUser", [["login", "is", CALLER_LOGIN]])["id"]
    replay_rest_cases(
        rest, setup, cases, caller_values=CALLER_VALUES, entities={"<caller_id>": caller_id},
        substitutions={"<uuid>": uuid4().hex},
    )


def test_dotted_fields_report_unfollowed_links(rest_site: tuple[RestShotgun, Shotgun]) -> None:
    """Report dotted fields that cannot follow their links in ``statuses``, as the reference does.

    Observed on the reference: an empty or other-type first link is
    ``no_bubble_source``, a retired first link target is ``blocked_entity``,
    and any later link that cannot be followed is ``no_bubble_source``. Rows
    are numbered within the page, fields keep the request's order, and the
    key is left out when every link was followed.
    """
    rest, setup = rest_site
    project = setup.create("Project", {"name": f"bubble statuses {uuid4().hex}"})
    sequence, retired = (
        setup.create("Sequence", {"code": f"bubble {index}", "project": project}) for index in range(2)
    )
    shots = [
        setup.create("Shot", {"code": f"bubble {index}", "project": project, "sg_sequence": link})
        for index, link in enumerate([sequence, None, retired])
    ]
    asset = setup.create("Asset", {"code": "bubble asset", "project": project})
    tasks = [
        setup.create("Task", {"content": f"bubble {index}", "project": project, "entity": link})
        for index, link in enumerate([shots[0], shots[1], asset, None, shots[2]])
    ]
    setup.delete("Sequence", retired["id"])

    def search(path: str, ids: list[int], fields: list[str]) -> dict[str, Any]:
        """Run an array ``_search`` for ``ids`` and return the response body."""
        response = rest.raw(
            "POST", f"/entity/{path}/_search",
            json_body={"filters": [["id", "in", ids]], "fields": fields},
            headers={"Accept": "application/json", "Content-Type": "application/vnd+shotgun.api3_array+json"},
        )
        assert response.status == 200, response.body
        return json.loads(response.body)

    body = search("shots", [shot["id"] for shot in shots], ["sg_sequence.Sequence.code", "sg_sequence.Sequence.shots"])
    assert body["statuses"] == {
        "sg_sequence.Sequence.code": [[1, "no_bubble_source"], [2, "blocked_entity"]],
        "sg_sequence.Sequence.shots": [[1, "no_bubble_source"], [2, "blocked_entity"]],
    }
    body = search(
        "tasks", [task["id"] for task in tasks],
        ["entity.Shot.code", "entity.Shot.sg_sequence.Sequence.code", "entity.Asset.code"],
    )
    assert body["statuses"] == {
        "entity.Shot.code": [[2, "no_bubble_source"], [3, "no_bubble_source"]],
        "entity.Shot.sg_sequence.Sequence.code": [[index, "no_bubble_source"] for index in (1, 2, 3, 4)],
        "entity.Asset.code": [[index, "no_bubble_source"] for index in (0, 1, 3, 4)],
    }
    assert "statuses" not in search("shots", [shots[0]["id"]], ["sg_sequence.Sequence.code"])
    single = json.loads(rest.raw(
        "GET", f"/entity/tasks/{tasks[2]['id']}", query=[("fields", "entity.Shot.code")],
        headers={"Accept": "application/json"},
    ).body)
    assert single["statuses"] == {"entity.Shot.code": [[0, "no_bubble_source"]]}
